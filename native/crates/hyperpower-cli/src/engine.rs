//! 控制引擎 —— worker 的"一步"逻辑
//!
//! 把主循环里**所有有判断的部分**集中在这里，外壳（定时器、信号、进程管理）
//! 单独放在 `worker.rs`。这样做的目的是让核心逻辑**可以在 CI 上测试**：
//! 只要给一棵假节点树（`HYPERPOWER_SYSFS_ROOT`），就能跑完整的
//! 「采样 → 决策 → 钳位 → 写入 → 回读」链路，无需真机、无需 root。
//!
//! # 每拍做什么（固定顺序）
//!
//! ```text
//! ① 控制通道 poll（处理客户端请求，**绝不阻塞**）
//! ② 采样电池状态           ← 读失败则累计计数，不写节点
//! ③ 温控决策（内核纯函数）  ← 当前拍决定"要不要写、写什么"
//! ④ 写入 + 回读校验         ← 失败累计；连续失败达阈值则交回官方
//! ⑤ 附加功能调度            ← 与温控**完全独立**，各自出错各自熔断
//! ⑥ 运行快照（节流落盘）
//! ```

use hyperpower_ipc::device::EffectiveProfile;
use serde_json::{json, Value};

use hyperpower_core::config::{Actuator, Mode, SensorSource, CURR_MAX_UA};
use hyperpower_core::{Decision, Reason, Sample, State};

use crate::config_store::ConfigStore;
use crate::night::{NightAction, NightState};
use crate::observability::{kind, EventLog, SnapshotWriter};
use crate::sysfs::{GearTable, Nodes, WriteOutcome};

/// 连续失败多少次后交回官方（fail-closed）
pub const FAIL_LIMIT: u32 = 5;

/// 夜间模式切换失败后的退避秒数（进程内，不落盘）
///
/// # 为什么需要它
///
/// 空闲休眠的定时器由 [`Engine::night_next_transition_in_s`] 决定：只要
/// 「当前是否在窗口内」与 [`NightState::active`] 不一致，它就返回 **1 秒** ——
/// 这是为了开机补切 / 结束点已过时立刻纠正。
///
/// 但 `switch_mode` 失败时状态会被回滚成 `active = false`，于是「在窗口内但
/// 未激活」永远成立 ⇒ 若不加退避，worker 会**每秒醒一次、每秒重试一次**，
/// 整夜如此。触发条件很窄（`night.mode` 非法，例如手改 `config.json`），
/// 但代价是整夜不睡，必须挡住。
///
/// 退避期间定时器仍会在到期时醒来（不会漏掉恢复），只是不再每秒重试。
pub const NIGHT_RETRY_BACKOFF_S: i64 = 300;

/// 档位回读是否算"写入生效"
///
/// # 判据是「**不松于目标**」，不是「等于目标」
///
/// 档位数字的含义：**越大越严**（`0` = 最松/最大电流，表尾 = 最紧）。
///
/// 官方 `MONITOR-BAT` 会在充电中**竞争写**同一节点（真机实测：
/// 模块写 `0` 后读回 `3`/`7`/`11`/`14`，见 `docs/03` §2C.4）。
/// 这种"比目标更严"的覆盖：
///
/// | 回读 | 语义 | 是否算我们的失败 |
/// |---|---|---|
/// | `≥` 目标 | 不比目标松（被官方压得更紧，或就是我们的值） | ❌ 不算 —— 更严对安全无害 |
/// | `<` 目标 | 比目标松（该收紧的没紧上去） | ✅ 算 —— 这才是真没生效 |
///
/// 旧实现用 `==`，于是官方每次覆盖都记一次写失败；连续 5 拍就
/// `release_now` 把**整场充电**交回官方（2026-10-21 真机事件
/// `1792554354~1792554369`：充电开始 34 秒后温控自废）。
fn gear_verified(read_back: i64, target: u8) -> bool {
    read_back >= i64::from(target)
}

/// 常规档位切换是否需要等待 `control.shift_s`；安全/释放动作永不延迟。
fn should_defer_gear_change(
    current: u8,
    requested: u8,
    reason: Reason,
    release: bool,
    last_change_s: Option<i64>,
    now_s: i64,
    shift_s: u32,
) -> bool {
    if current == requested
        || release
        || shift_s == 0
        || matches!(reason, Reason::HardProtect | Reason::VirtGuard)
    {
        return false;
    }
    let Some(last) = last_change_s else {
        return false;
    };
    now_s.saturating_sub(last) < i64::from(shift_s)
}

/// 应用功率闭环稳定期；配置值为0时完全关闭，最大60秒。
fn apply_power_settle(
    decision: &mut Decision,
    previous_cap_ua: Option<i32>,
    now_s: i64,
    configured_s: u32,
    settle_until_s: &mut i64,
) {
    if decision.reason != Reason::PowerLimit {
        return;
    }

    let settle_s = i64::from(configured_s.min(60));
    let changed = decision.power_cap_ua.is_some() && decision.power_cap_ua != previous_cap_ua;
    if changed && now_s >= *settle_until_s {
        *settle_until_s = now_s + settle_s;
    } else if now_s < *settle_until_s {
        if let Some(held) = previous_cap_ua {
            decision.curr_ua = held;
            decision.power_cap_ua = Some(held);
        }
    }
}

/// 采样结果
#[derive(Debug, Clone, PartialEq)]
pub struct SampleOutcome {
    /// 采样值（全部读成功时才有）
    pub sample: Option<Sample>,
    /// 失败原因（读失败时才有）
    pub error: Option<String>,
}

/// 一拍的结果（供测试断言与日志）
#[derive(Debug, Clone, PartialEq)]
pub struct StepReport {
    /// 采样是否成功
    pub sampled: bool,
    /// 决策原因（采样成功时才有）
    pub reason: Option<Reason>,
    /// 是否执行了写入
    pub wrote: bool,
    /// 写入是否回读通过
    pub verified: bool,
    /// 本拍运行的附加功能标识
    pub addons_ran: Vec<String>,
    /// 本拍处理的命令数
    pub commands: usize,
    /// 本拍的错误（人话，供事件流）
    pub errors: Vec<String>,
}

impl StepReport {
    /// 空报告
    pub fn idle() -> Self {
        Self {
            sampled: false,
            reason: None,
            wrote: false,
            verified: false,
            addons_ran: Vec::new(),
            commands: 0,
            errors: Vec::new(),
        }
    }
}

/// 控制引擎
pub struct Engine {
    /// 探测得到的节点
    pub nodes: Nodes,
    /// 配置
    pub cfg: ConfigStore,
    /// 生效档案
    pub profile: EffectiveProfile,
    /// 档位表（设备树读取结果，可能为空）
    pub gear_table: Option<GearTable>,
    /// 温控状态机（跨拍）
    pub state: State,
    /// 附加功能调度器
    pub addons: hyperpower_addons::runner::AddonRunner,
    /// 附加功能的 I/O（**看门狗包装**，跨拍复用同一个 I/O 线程）
    ///
    /// ⚠️ 为什么必须跨拍复用：看门狗的"挂起"判定是**粘性**的 ——
    /// 一旦某次写入无响应，底层线程就永远卡在 D 状态，
    /// 此后所有调用都必须立即失败，不能重新起线程再试（会不断制造卡死线程）。
    pub addon_io: crate::io_watchdog::WatchedIo,
    /// 事件流
    pub events: EventLog,
    /// 运行快照
    pub snapshot: SnapshotWriter,
    /// 充电历史记录器（**纯观测**，不参与任何决策）
    ///
    /// 见 [`crate::history`] 模块文档：它与 `device.json` 完全无关，
    /// 只是把每次充电的过程曲线归档供界面展示。
    pub history: crate::history::HistoryStore,
    /// 控制通道（Unix 下才有）
    #[cfg(unix)]
    pub server: Option<crate::server::ControlServer>,
    /// 本次运行的起始时刻（单调秒）
    pub started_at_s: i64,
    /// 上一拍有效采样时刻（单调秒），用于按真实秒数累计超温延迟
    last_sample_s: Option<i64>,
    /// 上一拍是否超过当前传感器的收紧阈值
    last_sample_hot: bool,
    /// 计时所用配置；传感器/阈值变更后重启连续计时
    last_sample_condition: Option<(SensorSource, f32)>,
    /// 上一次成功应用档位变化的单调时刻（秒），用于 `control.shift_s`
    last_gear_change_s: Option<i64>,
    /// 已完成的拍数
    pub ticks: u64,
    /// 采样连续失败次数
    pub read_failures: u32,
    /// 写入连续失败次数
    pub write_failures: u32,
    /// 是否已交回官方（因连续失败）
    ///
    /// # 🔴 粘性标志必须按**充电会话**复位（2026-11-01 发布前审计 H-01）
    ///
    /// 原实现只有「初始 `false`」与「`release_now` 里置 `true`」两处，
    /// **全仓没有任何 `= false`** ⇒ 一旦因「写入连续失败 5 次」或
    /// 「档位回读连续更松 5 次」交回官方，此后**整个 worker 生命周期**
    /// 内所有写决策都被 [`Self::step`] 的 `if decision.should_write && !self.released`
    /// 吞掉 —— **包括 `HardProtect`**（它返回 `should_write: true, release: false`）。
    /// 后果：硬保护不再写节点，只剩 supervisor 崩溃兜底，只有重启进程能恢复。
    ///
    /// 现在两条保障：
    ///
    /// | 保障 | 位置 | 作用 |
    /// |---|---|---|
    /// | 安全路径绕过 | [`Self::step`] 的 `!self.released` 判据 | `HardProtect`/`VirtGuard` **永远不受 `released` 限制** |
    /// | 会话边沿复位 | [`Self::reset_release_latch`] | 重新开始充电（非活跃 → 活跃）时清掉，让下一场充电能正常控制 |
    ///
    /// 为什么不"每拍自动清"：连续失败说明写入通道确实坏了，
    /// 每拍重试会刷爆事件流并反复写节点（真机事故：档位 `==` 判定导致
    /// 整场充电失去温控）。**一个充电会话内只交回一次**是对的语义。
    pub released: bool,
    /// **学到的电流能力上限**（μA）——由"写探"得来
    ///
    /// # 为什么需要它（2026-10-20 真机实测）
    ///
    /// 标准 `power_supply` 机型（K70 Pro）上，档案里的
    /// `current.max_ua` 只有 **6 A** —— 那是 `constant_charge_current`
    /// 的**默认值**，不是能力上限。而驱动实际接受 **15.95 A**：
    ///
    /// | 写入 | 驱动实际 | USB 电压 | 电池功率 |
    /// |---|---|---|---|
    /// | 6 A | 6 A | 8.4 V | **23.6 W** |
    /// | 12 A | 12 A | 16.8 V | 31.3 W |
    /// | 20 A | **15.95 A**（钳位） | 17.4 V | **50.3 W** |
    ///
    /// 注意第三行：**电流限制还连带压低了电压协商** —— 电流给小了，
    /// 充电头就只肯给 8 V。所以这个值太小不只是"限流"，而是
    /// 直接把快充能力废掉了。
    ///
    /// # 怎么学
    ///
    /// 温度正常时先写 [`CURR_MAX_UA`]（30 A 物理上限），再读回：
    /// 驱动会把值**钳到真实能力**（实测 15.95 A），把读回值记下来，
    /// 之后就用它当目标 —— 于是每台机器自动得到自己的真实上限，
    /// 不需要任何机型数据。
    ///
    /// ⚠️ 依赖"驱动会钳位"这一前提。这是驱动的硬件保护职责，
    ///    K70 Pro 实测成立（20 A → 15.95 A）。
    pub learned_curr_max: Option<i32>,
    /// **电流通道是否已经放开**（不再限制）
    ///
    /// # 为什么光靠"值不同就写"不够（2026-10-20 真机踩坑）
    ///
    /// 电量接近上限时，驱动会**自己**小幅调整
    /// `constant_charge_current`（实测在 6.0 / 7.5 / 12.3 A 之间变）。
    /// 而 `apply_dual` 的 `write_if_different` 一看"节点值 ≠ 我们的目标"
    /// 就写回去 —— 于是模块和驱动互相追着写，**每 3 秒触发一次
    /// 充电协商重置**。
    ///
    /// 真机现象：
    ///
    /// - `curr_limit` 在 6.00 / 7.50 / 12.30 A 之间跳
    /// - USB 电压在 5 V / 9 V / 15 V / 17 V 之间跳
    /// - 电池电流在 ±0.1 A 抖动（甚至倒流）
    ///
    /// ⇒ 一旦确认"不需要限制"，就写一次放开值并把本标记置位，
    ///   之后**不再碰电流节点** —— 驱动想怎么调由它去。
    ///   需要重新限制时（收紧 / 用户设了更低的功率上限）清掉标记。
    ///
    /// ⚠️ 只对**电流节点**成立 —— **档位仍须每拍校正**：
    ///    档位不是驱动自适应量，而是官方 `MONITOR-BAT` 会竞争写的节点
    ///    （40.5℃ → 14，`docs/03` §2C.2）。档位 14/15 会把电荷泵从
    ///    4:1 切成 2:1（功率 44W → 1.9W），漏掉校正的后果是
    ///    「温度没到阈值却只剩十几瓦」（2026-10-22 真机报告）。
    ///    见 `apply()` 的 `curr_opened` 分支与 `Nodes::ensure_gear`。
    pub curr_opened: bool,
    /// 本场充电是否已上报过「电流被驱动反转」警告（去重）
    ///
    /// # 为什么需要（2026-11-21 真机实测，K90 Pro Max）
    ///
    /// 向 `wired_chg_curr` 写 `0` 会被驱动解释成「**解除限制**」：
    /// `0.2 s` 后回读变成 `18400000`（本机能力上限），电池电流从 0.74 A
    /// 跳到 1.93 A —— 用户设「降到 0W 停止充电」，实际得到的是满速充电。
    ///
    /// 决策层已改成**永不下发 0**（见 `hyperpower_core::decision::CURR_FLOOR_ABS_UA`），
    /// 但驱动/官方策略仍可能在任何时刻把节点回填成上限。这条检查是**第二道防线**：
    /// 收紧后回读一次，若读到接近上限就上报一次（每场充电一条，不刷屏）。
    pub backfill_warned: bool,
    /// **功率闭环稳定期**截止单调时刻（秒，消费 `control.stabilize_s`）
    ///
    /// # 为什么需要（2026-11-21 真机实测，K90 Pro Max，目标 18 W）
    ///
    /// 功率闭环每拍按 ±25% 修正，但硬件（PD_PPS 协商 + 电荷泵）的响应
    /// 滞后 1~3 秒 —— 闭环在"还没看到上一拍效果"时就继续修，越过目标后
    /// 再往回追，形成**极限环**。实测 17 秒内：27.8 W → 32 W → 12.4 W → 20.5 W：
    ///
    /// | 拍 | 写入电流 | 实际电池电流 | 实际功率 |
    /// |---|---|---|---|
    /// | 1 | 15.0 A | 6.59 A | 27.8 W |
    /// | 5 | 5.1 A | 6.63 A | 28.0 W | ← 写入降了 3 倍，实际纹丝不动 |
    /// | 11 | 2.1 A | 3.00 A | 12.4 W | ← 终于降下去，但已严重过冲 |
    /// | 18 | 5.9 A | 3.97 A | 16.6 W |
    ///
    /// 这就是用户看到的「上限 18W，功率却在 12~32W 之间来回跳」。
    ///
    /// 稳定期内**沿用上一拍的功率目标**，让硬件有时间跑完，
    /// 下一拍再根据新读数决定是否继续修正。
    ///
    /// ⚠️ 只作用于 `Reason::PowerLimit`（纯体验问题）；
    ///    `Tighten` / 硬保护是**安全路径**，绝不延迟。
    pub power_settle_until_s: i64,
    /// **上一次采样时的充电状态**（缓存）
    ///
    /// # 为什么需要缓存
    ///
    /// worker 主循环要靠它决定"这一轮做什么"（见 `worker` 的三态省电策略）：
    ///
    /// | 状态 | 行为 |
    /// |---|---|
    /// | 充电中 | 全拍（温控闭环） |
    /// | 未充电 + 有客户端 | 轻拍（只响应请求） |
    /// | 未充电 + 无客户端 | **深度休眠**（不跑任何拍） |
    ///
    /// 但"深度休眠"的意义就是**不做采样** —— 若为了判定状态而每轮都采样，
    /// 休眠就失去意义了。因此：**这个值在跑完拍之后更新，休眠期间用缓存**。
    ///
    /// 休眠被唤醒（uevent / 客户端）后会跑一次全拍，届时就刷新了。
    pub last_charging: bool,
    /// 本拍是否因**充电上限已达标**而挂起了主控制环
    ///
    /// 只用于调试日志（`trace` 的 `soc_hold` 列）。判据见
    /// [`Engine::soc_limit_holds`]。
    pub soc_hold_active: bool,
    /// 已上报过的**写入层非致命警告**（原文去重）
    ///
    /// # 为什么需要去重（2026-10-23 真机：K70）
    ///
    /// 电流节点（`constant_charge_current`）对 `ksu` 域只读时，
    /// 未充电的每一拍都会尝试"交回官方"并产生同一条警告。
    /// 若每拍都写事件，事件流几十秒就被同一条刷满（与
    /// `release` 事件在拍迁移时才记同一类问题）。
    ///
    /// ⇒ 同一句话只在**本次进程**里记一次；节点恢复可写后
    /// （例如重启后 sepolicy 生效）新的警告文案自然不同（含路径/原因），
    /// 不影响下次诊断。
    pub reported_warnings: std::collections::BTreeSet<String>,
    /// 夜间模式状态（跨重启恢复「进入前的模式」）
    pub night: NightState,
    /// 夜间状态文件路径（`night.json`）
    pub night_path: std::path::PathBuf,
    /// 测试用：注入"一天中的分钟数"
    ///
    /// 单测不能依赖真实时钟（否则只有恰好在窗口内跑才通过），因此留这个钩子；
    /// **生产路径永远是 `None`**（用系统本地时间）。
    pub night_clock: Option<u32>,
    /// 夜间切换失败后的退避截止时刻（**仅进程内**，不落盘）
    ///
    /// 见 [`NIGHT_RETRY_BACKOFF_S`]。`None` = 没有待退避的失败。
    pub night_retry_at_s: Option<i64>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("ticks", &self.ticks)
            .field("read_failures", &self.read_failures)
            .field("write_failures", &self.write_failures)
            .field("released", &self.released)
            .finish()
    }
}

/// 引擎的初始输入
///
/// 收成一个结构体而非一长串参数：字段名即语义，新增字段不会改变调用签名，
/// 也避免"第 5 个参数是电流还是电压"这类误读。
#[derive(Debug)]
pub struct EngineInit {
    /// 配置
    pub cfg: ConfigStore,
    /// 生效档案
    pub profile: EffectiveProfile,
    /// 探测得到的节点
    pub nodes: Nodes,
    /// 档位表（设备树读取结果；失败为 `None`）
    pub gear_table: Option<GearTable>,
    /// 附加功能调度器
    pub addons: hyperpower_addons::runner::AddonRunner,
    /// 事件流
    pub events: EventLog,
    /// 运行快照
    pub snapshot: SnapshotWriter,
    /// 充电历史归档文件的路径
    ///
    /// ⚠️ 之所以从外面传进来（而不是在 `Engine::new` 里写死），
    /// 是为了与 `events` / `snapshot` 保持一致 —— 它们是同样的观测设施，
    /// 都应当可在测试里指向假节点树内的临时文件。
    pub history_path: std::path::PathBuf,
    /// 充电历史草稿文件的路径
    pub history_draft_path: std::path::PathBuf,
    /// 夜间模式状态文件（`night.json`）
    ///
    /// 与 history 路径一样从外面传入 —— 测试可指向假节点树内的临时文件。
    pub night_state_path: std::path::PathBuf,
    /// 启动时刻（单调秒）
    pub now_s: i64,
}

impl Engine {
    /// 构造引擎（**只做加载与探测，不写任何节点**）
    pub fn new(init: EngineInit) -> Self {
        // ⚠️ 必须在 `init.cfg` 被 move 之前取配置
        let mut history = crate::history::HistoryStore::new(
            init.history_path,
            init.history_draft_path,
            init.cfg.history_cfg(),
        );

        // 上次运行若留下未完成的会话，继续累积（worker 重启 ≠ 充电中断）
        if history.restore_draft() {
            log::info!("充电历史：已恢复上次未完成的会话");
        }

        Self {
            nodes: init.nodes,
            cfg: init.cfg,
            profile: init.profile,
            gear_table: init.gear_table,
            state: State::default(),
            addons: init.addons,
            // 附加功能的 I/O 走看门狗线程：写节点若把内核拖入 D 状态，
            // 卡住的是那个线程，温控主循环毫发无伤（详见 io_watchdog 模块文档）
            addon_io: crate::io_watchdog::WatchedIo::spawn(Box::new(crate::addon_host::SysfsIo)),
            events: init.events,
            snapshot: init.snapshot,
            history,
            #[cfg(unix)]
            server: None,
            started_at_s: init.now_s,
            last_sample_s: None,
            last_sample_hot: false,
            last_sample_condition: None,
            last_gear_change_s: None,
            ticks: 0,
            read_failures: 0,
            write_failures: 0,
            released: false,
            // `None` = 还没探测过 ⇒ 第一次温度正常时会写探一次
            learned_curr_max: None,
            curr_opened: false,
            backfill_warned: false,
            power_settle_until_s: 0,
            // 初值为 `false`（未充电）⇒ 启动后第一轮会走"轻拍"，随后
            // 立刻由拍到的一次采样纠正。**刻意不用"启动即跑一拍"**：
            // worker 的启动路径已经显式跑过首拍了。
            last_charging: false,
            soc_hold_active: false,
            reported_warnings: std::collections::BTreeSet::new(),
            // 夜间状态从磁盘恢复：worker 在夜间窗口内重启时仍能记住
            // 「进入前是什么模式」，从而在窗口结束时正确恢复。
            night: crate::night::load(&init.night_state_path),
            night_path: init.night_state_path,
            night_clock: None,
            night_retry_at_s: None,
        }
    }

    /// 内核所需的能力边界（由生效档案转换而来）
    ///
    /// # 🔴 用"学到的电流上限"覆盖档案值（2026-10-20）
    ///
    /// 档案里的 `current.max_ua` 在标准 `power_supply` 机型上只是
    /// `constant_charge_current` 的**默认值**（6 A），不是能力上限。
    /// 而决策层的 `Bounds.curr_max` 就是它 —— 于是：
    ///
    /// | 用户设置 | 结果 |
    /// |---|---|
    /// | 不设功率上限（`Normal`） | 电流取 `curr_max` = 6 A ⇒ 24 W |
    /// | 设了 120 W（`PowerLimit`） | `pcap = min(120W÷4.14V=29A, 6A)` = 6 A ⇒ 还是 24 W |
    ///
    /// 两条路都被这 6 A 卡住 —— 这也解释了为什么用户反馈
    /// 「设不设上限都只有 24W」。
    ///
    /// ⇒ 一旦通过写探学到真实上限（实测 15.95 A），就用它替换档案值，
    ///   让 `power_cap_curr` 的钳位上界变成真实能力。
    pub fn caps(&self) -> hyperpower_core::Capabilities {
        let mut c = crate::profile_io::to_core_caps(&self.profile.profile.capabilities);
        if let Some(learned) = self.learned_curr_max {
            c.current.max_ua = learned;
        }
        c
    }

    /// 写探是否**允许**（安全门禁）
    ///
    /// 2026-10-31 真机事故（Xiaomi 17T，1% / 3.12V / 45.4℃）后新增。
    /// 写探会真的向电流节点写值，因此必须同时满足：
    ///
    /// | 条件 | 理由 |
    /// |---|---|
    /// | 温度 < `hardware_max_c - 2℃` | 高温下驱动本来就会压流，探不出能力；大电流还会继续抬温 |
    /// | SOC ≥ 5% | 弱电时大电流请求会把电池端电压拉到欠压 |
    /// | 电压 ≥ 3.4V | 同上（锂电接近截止电压时禁止大电流） |
    /// | 充电器**非弱充** | 弱充（电脑 USB / 未协商出协议）承载不了大电流，写探会造成"插上又断开" |
    ///
    /// 电压/电量读失败时 `sample` 里是 0 ⇒ 一律拒绝（fail-closed，不猜）。
    /// 注意：`PowerSource::read()` 是只读、每次只读几个节点，且只在
    /// `learned_curr_max == None` 时调用一次，成本可忽略。
    fn probe_allowed(&self, sample: &hyperpower_core::Sample) -> bool {
        let hw_max = self.caps().thermal.hardware_max_c;
        sample.temp_c < hw_max - 2.0
            && sample.soc >= 5
            && sample.voltage_uv >= 3_400_000
            && !crate::sysfs::PowerSource::read().weak
    }

    /// 写探请求的电流值
    ///
    /// 用**本机档案上限**（检测得到的 `current.max_ua`），不再用 30A 物理常量 ——
    /// 后者在本机可能远超电池/充电器能力。档案缺失（0）时才退回
    /// [`CURR_MAX_UA`]（物理护栏，仅作兜底）。
    fn probe_curr_ua(&self) -> i32 {
        let v = self.profile.profile.capabilities.current.max_ua;
        if v > 0 {
            v
        } else {
            CURR_MAX_UA
        }
    }

    /// 硬保护时是否允许写**档位**
    ///
    /// 只有档位上限来自**本机节点直读**（`ValueSource::Node`）时才允许。
    /// 检测失败时 `gear.max = gear.safe = 30` 是硬编码兜底（见 `detect.rs`），
    /// 而驱动**不做范围校验**（`docs/02` §5.1 / `docs/03` §2C.3 实测接受
    /// 40A 这类越界值）—— 向档位节点写一个未经本机验证的 30 属于未定义行为。
    fn gear_safe_verified(&self) -> bool {
        matches!(
            self.profile.profile.capabilities.sources.gear_max,
            hyperpower_ipc::device::ValueSource::Node
        )
    }

    /// 交回官方时用的电流上限（合并档案值与本场写探学到的能力值）
    pub fn release_curr_ua(&self) -> i32 {
        let max_ua = self.caps().current.max_ua;
        if max_ua > 0 {
            max_ua
        } else {
            700_000
        }
    }

    /// 充电上限是否已经把充电**停住**了（⇒ 主控制环应当挂起）
    ///
    /// # 为什么需要它（2026-10-22 真机事故）
    ///
    /// 到达设定 SOC（例：85%）后，系统已经把充电停掉
    /// （`dumpsys battery` 的 `Max charging current = 0`，
    /// 电池侧功率 `0.02~0.4W`）。此时若仍照常跑主控制环：
    ///
    /// | 现象 | 后果 |
    /// |---|---|
    /// | 功率闭环把 0.3W 噪声当成"远低于目标 100W" | 电流上限被按 1.25 倍逐拍放大 |
    /// | 与"无反馈回退前馈"交替 | **23.2A ↔ 29A 极限环**（详见 `power_cap_curr`） |
    /// | 每 3 秒一次无效写 | debug 日志 20 分钟涨到 950KB；可能扰动 `smart_chg` 状态机 |
    ///
    /// ⇒ 达到上限且确实停充时应**不写**，直到 SOC 回落到目标以下。
    ///
    /// # 判据（必须全部满足）
    ///
    /// | 条件 | 理由 |
    /// |---|---|
    /// | 插槽存在、已启用、本机支持、未熔断 | 未启用 / 熔断时不能信任它的状态 |
    /// | `soc_in_effect == true` | 目标已写入且被**回读**确认（不是自说自话） |
    /// | `sample.soc >= soc_target` | 实际电量已达设定上限 |
    /// | `power_w < ` [`SOC_HOLD_POWER_W`] | **安全阀**：证明确实已经不在充电 |
    ///
    /// # 为什么最后一条必须有
    ///
    /// `soc_in_effect` 依赖 `soc_limit` 节点的回读。万一把节点漂移误判成
    /// "已生效"，而系统其实还在大功率充电 —— 没有这条就会把主控制环
    /// 整个挂起，温度保护也随之失效。用"实测功率极低"兜底：
    /// **只要还在充，就不挂起**。
    ///
    /// ⚠️ 只在"已停充"时挂起，因此不存在"用户想充却充不进"的副作用：
    ///    功率恢复（例如拔插后重新开始充电）时判据自动失效，主环立刻恢复。
    fn soc_limit_holds(&self, sample: &Sample) -> bool {
        /// 低于此功率（W）才认为"真的没在充电"
        ///
        /// 真机停充后是 `0.02~0.9W`，而充电中最低也有 10W 以上，
        /// 取 2W 留足余量。
        const SOC_HOLD_POWER_W: f32 = 2.0;

        let Some(slot) = self.addons.slot("soc_limit") else {
            return false;
        };
        if slot.is_tripped() {
            return false;
        }
        let status = slot.status();
        if !status.enabled || !status.supported {
            return false;
        }
        let d = &status.detail;
        // 🔋 满充进行中实际写的是 100%，不能用用户设定值判断"已停充"
        //
        // `soc_effective_target` 是本次新增的字段（满充时 = 100%）；
        // 老版本后端没有它，回退到 `soc_target` 保持兼容。
        let Some(target) = d
            .get("soc_effective_target")
            .or_else(|| d.get("soc_target"))
            .and_then(Value::as_u64)
        else {
            return false;
        };
        let in_effect = d
            .get("soc_in_effect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        in_effect && u64::from(sample.soc) >= target && sample.power_w() < SOC_HOLD_POWER_W
    }

    /// 跑一拍
    pub fn step(&mut self, now_s: i64) -> StepReport {
        let mut rep = StepReport::idle();
        self.ticks = self.ticks.saturating_add(1);

        // ① 控制通道（先处理请求，让 status/ctl 及时响应）
        rep.commands = self.poll_server(now_s);
        // 把上一拍产生的事件推给 watch 订阅者
        self.publish_events();

        // ①-b 按配置同步调试模式的**写入器开关**
        //
        // ⚠️ 必须在 `poll_server` **之后**：`ctl debug on` 是通过命令队列
        //    改配置的，放前面会晚一拍才生效。
        //
        // ⚠️ 也必须在**本进程**做（而不是让 CLI 直接开）：
        //    写入器是进程内的静态状态，CLI 开了 worker 也看不见。
        //    worker 是唯一的写者 ⇒ 它自己按配置决定记不记。
        self.sync_debug_mode();

        // ①-c 夜间模式：到点切换 / 时段结束恢复
        //
        // ⚠️ 必须在采样与决策**之前**：切换会改变 `self.cfg`，
        //    本拍必须用切换后的配置决策（否则会晚一拍生效）。
        self.tick_night(now_s);

        // ② 采样
        let outcome = self.sample();
        let Some(sample) = outcome.sample else {
            self.state.over_temp_s = 0;
            self.last_sample_s = None;
            self.last_sample_hot = false;
            self.last_sample_condition = None;
            self.read_failures = self.read_failures.saturating_add(1);
            let msg = outcome.error.unwrap_or_else(|| "采样失败".to_string());
            if self.read_failures == 1 || self.read_failures % 10 == 0 {
                self.events.emit(
                    kind::READ_FAIL,
                    &msg,
                    json!({
                        "failures": self.read_failures
                    }),
                );
            }
            rep.errors.push(msg);

            // 采样不可用 ⇒ 仍要跑附加功能（它不依赖温控采样）
            rep.addons_ran = self.tick_addons(now_s);
            self.write_snapshot(now_s, false);
            return rep;
        };
        self.read_failures = 0;
        rep.sampled = true;

        // 记住本拍的充电状态 —— worker 靠它决定下一轮要不要深度休眠
        //
        // 🔴 同时用于**复位 `released` 粘性标志**（2026-11-01 审计 H-01）：
        //    必须在覆盖 `last_charging` **之前**取旧值来判断边沿。
        let was_charging = self.last_charging;
        self.last_charging = sample.status.is_active();
        if sample.status.is_active() && !was_charging {
            self.state.over_temp_s = 0;
            self.last_sample_s = None;
            self.last_sample_hot = false;
            self.last_sample_condition = None;
            self.reset_release_latch(&sample);
        }

        // ③ 决策（纯函数；配置非法会返回 Err）
        let cfg = match self.cfg.to_core() {
            Ok(c) => c,
            Err(e) => {
                self.state.over_temp_s = 0;
                self.last_sample_s = None;
                self.last_sample_hot = false;
                self.last_sample_condition = None;
                rep.errors.push(e.to_string());
                self.events.emit(kind::CONFIG, &e.to_string(), json!({}));
                self.write_snapshot(now_s, false);
                return rep;
            }
        };

        // ── ① 首次充电时做一次**写探**，学习真实电流上限 ──
        //
        // 🔴 **必须在 `caps()` 之前**（2026-10-20 真机踩坑，两版才修对）
        //
        // 第一版把写探放在 `apply()` 里，问题是 `decision` 在那之前
        // **已经用旧的 `caps` 算好了**：
        //
        // ```text
        // decision.curr_ua = 6A   （旧 cap）
        // 随后 apply 里写探 → learned = 30A → cap 变 30A
        // ⇒ need_limit = (6 < 30) = true ⇒ 又写回 6A   ← 前功尽弃
        // ```
        //
        // 所以必须先把 learned 探出来，`caps()` 才会返回真实上限，
        // 决策层算出的 `curr_ua` 才是对的。
        //
        // # 为什么学习不能挂在某个 reason 上
        //
        // 第一版放在 `Reason::Normal` 分支里，而用户的配置是
        // **功率上限 120W** ⇒ 走 `PowerLimit`，学习分支永远进不去，
        // 而 `PowerLimit` 算出的电流又被 `curr_max=6A` 钳住 ——
        // 于是"设了上限"和"没设上限"都是 24W。
        //
        // ⚠️ 依赖"驱动会钳位"（K70 Pro 实测：写 30A → 15.95A / 21.8A）。
        // ⚠️ **只在真正的 `Charging` 时探**（2026-10-20 真机踩坑）：
        //
        // 第一版用的是 `is_active()`，而它把 `Full` 也算"活跃"。
        // 于是满电时也写探了一次，驱动当然只肯给 6 A ⇒ 学到 6 A
        // 并**固定下来**，下次低电量充电时又是 24W。
        //
        // 真机日志就是这么写的：`学到电流能力上限：6 A`。
        //
        // ⇒ 只有 `Charging`（真正在充）才有参考价值：
        //   `Full` / `NotCharging` 时驱动本来就压着电流，探不出能力。
        // 🔴 写探的**门禁与写值**（2026-10-31 真机事故补强）
        //
        // 原实现只查 4 条（learned 未学到 / Charging / detected / !observe_only），
        // 于是：
        //   · 关闭模块（`enabled=false`）仍写探；
        //   · 官方模式（`mode=official`）仍写探；
        //   · 45.2℃ 高温、1% 弱电、弱充电器仍然写 30A；
        //   · 写的是 30A 物理常量，而不是本机档案上限。
        //
        // 真机（Xiaomi 17T）在 1% / 3.12V 时插电，写探 30A 把电池拉到
        // 欠压 ⇒ 反复重启。⇒ 现在必须同时满足：已启用、非官方模式、
        // 非只读执行器、温度安全、电量/电压安全、充电器非弱充。
        if self.learned_curr_max.is_none()
            && sample.status == hyperpower_core::ChargingStatus::Charging
            && self.profile.profile.capabilities.detected
            && cfg.enabled
            && cfg.mode != Mode::Official
            && cfg.actuator != Actuator::Readonly
            && !cfg.observe_only
            && self.probe_allowed(&sample)
        {
            let probe_ua = self.probe_curr_ua();
            if let Some(c) = &self.nodes.curr {
                if c.write_i64(i64::from(probe_ua)).is_ok() {
                    if let Ok(v) = c.read_i64() {
                        if let Ok(v32) = i32::try_from(v) {
                            if v32 > 0 {
                                log::info!(
                                    "[engine] 写探：请求 {} A，回读 {} A（记为能力上限）",
                                    f64::from(probe_ua) / 1e6,
                                    f64::from(v32) / 1e6
                                );
                                self.learned_curr_max = Some(v32);
                            }
                        }
                    }
                }
            }
        }

        let caps = self.caps();

        let prev_phase = self.state.phase;
        let mut decision = match hyperpower_core::decide_with(&sample, &cfg, &self.state, &caps) {
            Ok(d) => d,
            Err(e) => {
                self.state.over_temp_s = 0;
                self.last_sample_s = None;
                self.last_sample_hot = false;
                self.last_sample_condition = None;
                rep.errors.push(e.to_string());
                self.events
                    .emit(kind::CONFIG, &format!("配置校验失败：{e}"), json!({}));
                self.write_snapshot(now_s, false);
                return rep;
            }
        };
        if should_defer_gear_change(
            self.state.gear,
            decision.gear,
            decision.reason,
            decision.release,
            self.last_gear_change_s,
            now_s,
            self.cfg.get_u32("control.shift_s"),
        ) {
            // 常规调档防抖：保留当前档位，仅继续应用本拍电流控制。
            decision.gear = self.state.gear;
        }
        rep.reason = Some(decision.reason);
        let control_temp_c = match cfg.sensor {
            SensorSource::Cell => sample.temp_c,
            SensorSource::Virt => sample.virt_c.unwrap_or(sample.temp_c),
        };
        let same_condition = self
            .last_sample_condition
            .is_some_and(|(sensor, threshold)| {
                sensor == cfg.sensor && threshold == cfg.tighten_temp
            });
        let elapsed_s = if same_condition && self.last_sample_hot {
            self.last_sample_s
                .map(|last| u32::try_from(now_s.saturating_sub(last).max(0)).unwrap_or(u32::MAX))
                .unwrap_or(0)
        } else {
            0
        };
        self.last_sample_s = Some(now_s);
        self.last_sample_hot = sample.status.is_active()
            && control_temp_c.is_finite()
            && control_temp_c >= cfg.tighten_temp;
        self.last_sample_condition = Some((cfg.sensor, cfg.tighten_temp));

        // ③-b 功率闭环**稳定期**（消费 `control.stabilize_s` —— 此前是死键）
        //
        // 详细理由见字段 [`Self::power_settle_until_s`] 的文档：硬件响应滞后
        // 1~3 秒，而闭环每拍都在 ±25% 修正 ⇒ 极限环（实测 12~32W 来回跳）。
        //
        // 判据：
        //
        // | 情况 | 行为 |
        // |---|---|
        // | `PowerLimit` + 目标变了 + 不在稳定期 | 采用新目标，**开启**稳定期 |
        // | `PowerLimit` + 在稳定期内 | **沿用上一拍目标**（不追） |
        // | `Normal` / `Tighten` / 硬保护 | 原样执行（安全路径不延迟） |
        apply_power_settle(
            &mut decision,
            self.state.power_cap_ua,
            now_s,
            self.cfg.get_u32("control.stabilize_s"),
            &mut self.power_settle_until_s,
        );

        // ④ 写入
        //
        // 🔴 充电上限已达标 ⇒ **主控制环挂起**（2026-10-22 真机修复）
        //
        // 达到设定 SOC 后系统已经把充电停掉，继续写电流节点没有意义，
        // 而且会因"功率极低"触发闭环放大 → `23.2A ↔ 29A` 极限环，
        // 每 3 秒一次无效写。判据与安全阀见 [`Self::soc_limit_holds`]。
        //
        // ⚠️ 只拦"正常控制"路径；`release`（交回官方 / 未充电 / 官方模式）
        //    必须照常执行 —— 那是安全出口，不是控制动作。
        let soc_hold = decision.should_write && !decision.release && self.soc_limit_holds(&sample);
        if soc_hold {
            decision.should_write = false;
        }
        self.soc_hold_active = soc_hold;
        let mut control_applied = false;

        // 🔴 安全路径**永不受 `released` 限制**（2026-11-01 审计 H-01）
        //
        // `released` 的语义是「常规控制已交回官方，别再用控制律干预」。
        // 但 `HardProtect` / `VirtGuard` 不是控制律 —— 它们是**安全出口**：
        // 温度已到硬件上限，必须把电流压到最小。若被 `released` 挡住，
        // 一次历史上发生过的写失败就会让整个进程**永久失去过热保护**
        // （硬保护 `should_write: true, release: false`，正好被旧判据吞掉）。
        let safety_path = matches!(decision.reason, Reason::HardProtect | Reason::VirtGuard);
        if decision.should_write && (safety_path || !self.released) {
            let (wrote, verified, err) = self.apply(&sample, &decision);
            rep.wrote = wrote;
            rep.verified = verified;
            control_applied = wrote && verified && err.is_none();
            if let Some(e) = err {
                rep.errors.push(e);
            }
        }
        if control_applied && decision.gear != self.state.gear {
            self.last_gear_change_s = Some(now_s);
        }

        // 状态迁移（超温按实际秒数累计，阈值与传感器取自**配置**）
        self.state = next_state(
            &self.state,
            &sample,
            &decision,
            cfg.tighten_temp,
            cfg.sensor,
            elapsed_s,
            control_applied,
        );

        // 相位变化记为事件（稀疏，有价值）
        if decision.phase != prev_phase {
            self.events.emit(
                kind::STATE,
                // ⚠️ 用 `Phase::label()`（中文）而不是 `{:?}`（Debug）
                //
                // 用户反馈（2026-10-16）：「最近事件内的英文显示全部转换成中文」
                // 根因就是这里原先用了 `{:?}`，界面上显示成 `Normal → Tightening`。
                // 详见 `hyperpower_core::state::Phase::label` 的文档。
                &format!("{} → {}", prev_phase.label(), decision.phase.label()),
                json!({
                    "from": format!("{:?}", prev_phase).to_lowercase(),
                    "to": format!("{:?}", decision.phase).to_lowercase(),
                    "reason": format!("{:?}", decision.reason),
                    "temp_c": sample.temp_c,
                }),
            );
            if decision.phase == hyperpower_core::state::Phase::HardProtect {
                self.events.emit(
                    kind::HARD_PROTECT,
                    "触发硬保护",
                    json!({ "temp_c": sample.temp_c, "gear": decision.gear }),
                );
            }
            // 交回官方也只在**迁移进入**时记一次（否则未充电期间每拍都会记）
            if decision.release {
                self.events.emit(
                    kind::RELEASE,
                    "已交回官方控制",
                    json!({ "reason": format!("{:?}", decision.reason) }),
                );
            }
        }

        // ⑤ 附加功能（与温控完全独立）
        rep.addons_ran = self.tick_addons(now_s);

        // ⑥ 充电历史（**纯观测** —— 只读本拍结果并归档，不参与决策）
        //
        //    刻意放在 `publish_events` **之前**：会话开始/归档会产生
        //    lifecycle 事件，这样它们能在本拍就被推给 `watch` 订阅者。
        self.record_history(now_s, &sample, &decision);

        // ⑦ 把本拍产生的事件推给 watch 订阅者
        self.publish_events();

        // ⑧ 调试模式：记下**本拍的完整决策链**
        //
        // 用户要求（2026-10-17）：「开启调试模式会记录更详细的数据，
        // 方便你抓包分析」。
        //
        // 事件流只在**状态变化时**记一条，所以排查"看起来没生效"这类
        // 问题时，中间那几十拍的输入与输出全都看不到 —— 而那恰恰是
        // 判断"算错了"还是"写了没生效"的唯一依据。
        //
        // ⚠️ 放在 `publish_events` **之后**：这样 `dt_ms` 能覆盖本拍
        //    几乎全部工作（含事件推送），更接近真实的单拍耗时。
        self.trace_debug(&sample, &decision);

        // ⑨ 快照
        self.write_snapshot(now_s, false);

        rep
    }

    /// 按配置同步调试模式（每拍调用，**幂等**）
    ///
    /// # 为什么要"每拍同步"而不是"配置变更时同步一次"
    ///
    /// | 场景 | 只做"变更时"会怎样 |
    /// |---|---|
    /// | worker 重启 | 配置里开着，但新进程的写入器是关的 ⇒ **不再记录**，用户以为还在记 |
    /// | 配置被外部改（手改 `config.json`） | 同上 |
    ///
    /// 而每拍同步的成本只是一次配置读 + 一次原子比较，可忽略。
    ///
    /// ⚠️ [`crate::debug_log::enable`] 本身是幂等的（路径相同只更新上限），
    ///    所以每拍调用不会重置计数或清空文件。
    fn sync_debug_mode(&self) {
        let want = self.cfg.get_bool("debug.enabled");
        if want {
            let max_mb = u16::try_from(self.cfg.get_i64("debug.max_mb"))
                .unwrap_or(crate::debug_log::DEFAULT_MAX_MB);
            crate::debug_log::enable(crate::paths::debug_jsonl(), max_mb);
        } else if crate::debug_log::is_enabled() {
            crate::debug_log::disable();
        }
    }

    /// 未开启调试模式时是**空操作**（一次原子读）
    ///
    /// # 记什么、为什么
    ///
    /// 这一行的目标是：**只看它就能判断"为什么最后是那个电流"**。
    ///
    /// | 字段 | 为什么需要 |
    /// |---|---|
    /// | `temp` / `soc` / `volt` / `curr` / `power` | 决策的**全部输入** |
    /// | `phase` / **`reason`** | 决策结果的性质 —— 见下 |
    /// | `pcap_ua` | 功率上限单独算出的电流上限 |
    /// | `final_ua` | 与实际写入值一致（两者取严 + 钳位之后） |
    /// | `gear` | 档位（虽不参与收紧，但要能看到它是否被改） |
    /// | `gear_actual` | 档位节点的**真实读值** —— 官方竞争写会与 `gear` 不一致（2026-10-22 新增） |
    /// | `should_write` / `release` | 本拍到底有没有动作 |
    /// | `peak_c` | 收紧期的峰值温度 |
    ///
    /// # 为什么没有"温度诉求"那一列
    ///
    /// 判断"降速失效"的关键是分清两种完全不同的故障：
    ///
    /// | 故障 | 症状 | 本次能看出吗 |
    /// |---|---|---|
    /// | **算错了** | 控制律本身给出的值就不对 | ✅ `reason = Tighten` |
    /// | **被盖住了** | 控制律对，但功率上限更严 | ✅ `reason = PowerLimit` |
    ///
    /// `Reason` 枚举**本身**就回答了"谁在起作用"这个问题
    /// （`Tighten` / `PowerLimit` / `Normal` / `HardProtect`…），
    /// 再配合 `pcap_ua` 与 `final_ua`，已经够定位。
    ///
    /// 要精确到"温度诉求是 20.81 A"则需要给 `hyperpower_core::Decision`
    /// 加字段，而那要改 **14 处构造点**、动的是决策内核的公开契约 ——
    /// 为一个诊断字段付这个代价不划算。真到需要时再加。
    fn trace_debug(&self, sample: &hyperpower_core::Sample, decision: &hyperpower_core::Decision) {
        if !crate::debug_log::is_enabled() {
            return;
        }
        // ── 外部环境快照（调试模式专用）──
        //
        // 决策链记的都是**模块自己的视角**，而排查 2026-10-17 那次
        // 「充电功率异常」时真正缺的是外部信息：充电器是不是降级了、
        // 屏幕是不是灭的、温控场景有没有切。
        //
        // ⚠️ 全部尽力而为（见 `sysfs::EnvSnapshot`）—— 读不到就是 null，
        //    绝不影响控制。这四个读操作**只在调试模式开启时**发生。
        let env = crate::sysfs::EnvSnapshot::read();

        crate::debug_log::write(
            "trace",
            json!({
                "temp": crate::observability::round_json(f64::from(sample.temp_c), 1),
                "soc": sample.soc,
                "status": format!("{:?}", sample.status),
                "volt_uv": sample.voltage_uv,
                "curr_ua": sample.current_ua,
                "power_w": crate::observability::round_json(f64::from(sample.power_w()), 2),
                "phase": format!("{:?}", decision.phase),
                "reason": format!("{:?}", decision.reason),
                "pcap_ua": decision.power_cap_ua,
                "final_ua": decision.curr_ua,
                "gear": decision.gear,
                // 🔴 节点**真实档位**（2026-10-22 新增）
                //
                // `gear` 是决策意图；官方 `MONITOR-BAT` 会竞争写同一节点，
                // 两者可能不一致。没有这一列就无法判断"模块以为放开了、
                // 实际却被官方压在 14 档"—— 2026-10-22 的「41℃ 只有十几瓦」
                // 报告就缺这个关键证据（报告里 `gear_now` 只是意图值）。
                // 只在调试模式开启时读（一次 sysfs read）。
                "gear_actual": self.nodes.ctrl.as_ref().and_then(|n| n.read_i64().ok()),
                "should_write": decision.should_write,
                // 充电上限达标导致主环挂起（2026-10-22 新增）
                //
                // 与 `reason` 配合看：本列为 true 时，`should_write` 被强制
                // 改成 false，`reason` 仍是决策层原本给出的值（通常
                // `PowerLimit`）—— 没有这一列就分不清"算错了"还是"主动挂起"。
                "soc_hold": self.soc_hold_active,
                "release": decision.release,
                "peak_c": self.state.peak_c,
                // ── 外部环境（2026-10-17 新增）──
                //
                // | 字段 | 用途 |
                // |---|---|
                // | `screen` | 用户怀疑「息屏降速」时要能自证/排除 |
                // | `usb_v` / `usb_a` | **一眼看出充电器是否降级**（实测 9V→5V 时功率掉到 1/6） |
                // | `usb_type` | 协议（`USB_PD` / `USB` / `Unknown`） |
                // | `sconfig` | 温控场景编号（实测 `-1` ↔ `0` 时官方策略完全不同） |
                "screen": env.screen_on.map(|on| if on { "on" } else { "off" }),
                "usb_v": env
                    .usb_voltage_uv
                    .map(|v| crate::observability::round_json(v as f64 / 1e6, 3)),
                "usb_a": env
                    .usb_current_ua
                    .map(|v| crate::observability::round_json(v as f64 / 1e6, 3)),
                "usb_type": env.usb_type,
                "sconfig": env.sconfig,
            }),
        );
    }

    /// 把本拍结果记入充电历史（**纯观测**）
    ///
    /// # 与决策的解耦
    ///
    /// 本方法**只读**决策结果，不回写任何东西。`HistoryStore` 内部
    /// 所有 I/O 失败都只记日志（同 `EventLog` 的纪律）——
    /// 观测手段的故障绝不该影响温控。
    ///
    /// # 为什么这么折算"档位/电流"
    ///
    /// | 本拍 | 取值 | 理由 |
    /// |---|---|---|
    /// | 写了节点 | 决策值 | 那就是真正写下去的值 |
    /// | 没写（只观测 / 未检测） | `state` 里的值 | 即节点上**真实存在**的值 |
    ///
    /// 这样曲线上的 `limit_ua` 始终代表"模块此刻施加的限制"，
    /// 而不是"模块想施加但没施加的"。
    fn record_history(
        &mut self,
        now_s: i64,
        sample: &hyperpower_core::Sample,
        decision: &hyperpower_core::Decision,
    ) {
        let gear = if decision.should_write {
            decision.gear
        } else {
            self.state.gear
        };
        let limit_ua = if decision.should_write {
            i64::from(decision.curr_ua)
        } else {
            i64::from(self.state.curr_ua)
        };
        let phase = crate::history::phase_str(decision.phase);

        match self.history.observe(now_s, sample, gear, limit_ua, phase) {
            crate::history::ObserveOutcome::Started => self.events.emit(
                kind::LIFECYCLE,
                "开始记录充电会话",
                json!({ "soc": sample.soc, "temp_c": sample.temp_c }),
            ),
            crate::history::ObserveOutcome::Finished(energy) => self.events.emit(
                kind::LIFECYCLE,
                "充电会话已归档",
                json!({ "energy_wh": energy }),
            ),
            crate::history::ObserveOutcome::None | crate::history::ObserveOutcome::Sampled => {}
        }
    }

    /// **轻拍**：只处理控制通道请求，不做采样 / 决策 / 落盘
    ///
    /// # 什么时候用它
    ///
    /// **未充电 + 有客户端**（用户打开着 WebUI 但没插充电器）。
    ///
    /// # 为什么这样是安全的
    ///
    /// | 常规拍的环节 | 未充电时是否需要 | 依据 |
    /// |---|---|---|
    /// | 处理客户端请求 | ✅ **必须** | 否则 `status` 都没人应答 |
    /// | 采样 | ❌ | `ctl status` **自己会实时读节点**（见 `commands::status`） |
    /// | 决策 | ❌ | 未充电时决策恒为"交回官方"，无事可做 |
    /// | 写节点 | ❌ | 同上 |
    /// | 附加功能 | ❌ | SOC 上限只在充电时需要巡检 |
    /// | 充电历史 | ❌ | 只在充电时记录 |
    /// | 快照落盘 | ❌ | 状态没变化，落盘只是白写闪存 |
    ///
    /// # 界面数据会变陈旧吗
    ///
    /// 不会。`ctl status` 是**每次调用都实时采样**的
    /// （`read_battery`），界面每 3 秒拉一次就拿到 3 秒内的真实读数 ——
    /// 与 worker 跑不跑拍无关。
    ///
    /// ⚠️ 唯一"陈旧"的是 `state.gear` / `state.curr_ua` / `ticks`：
    /// 它们停在上一次全拍的值。未充电时这三个本就该是"已交回官方"
    /// 的静止状态，不会误导用户。
    pub fn light_step(&mut self, now_s: i64) -> StepReport {
        let mut rep = StepReport::idle();

        // ① 控制通道 —— 这是轻拍的**唯一目的**
        rep.commands = self.poll_server(now_s);

        // ①-b 夜间模式：未充电时打开界面（轻拍）也要到点切换
        //
        // 为什么不能只在全拍里查：夜里没插充电器、用户打开 WebUI 时走的是
        // 轻拍；若这里不查，就要等到插电才切换 —— 与"到点自动切换"的直觉不符。
        // 深度休眠（无客户端）仍然不唤醒：不控制充电时切换没有意义。
        self.tick_night(now_s);

        // ② 把事件推给 `watch` 订阅者
        //
        // 客户端可能正连着 `watch`（日志页），别让事件卡在缓冲里。
        self.publish_events();

        // ③ 注意：**不增加 `ticks`**
        //
        // `ticks` 的语义是"跑了多少拍控制逻辑"。轻拍没有跑控制逻辑，
        // 若也计数，界面上的"累计 N 拍"会被客户端的轮询灌水。
        rep
    }

    /// 夜间模式调度：每拍（全拍 + 轻拍）检查一次
    ///
    /// # 语义（详见 [`crate::night`]）
    ///
    /// | 时刻 | 行为 |
    /// |---|---|
    /// | 进入时段 | 记住当前模式 → 切到 `night.mode` |
    /// | 离开时段 | 切回进入前的模式 |
    /// | 时段内用户手动切换 | 尊重用户：本次不再自动恢复（记 `user_override`） |
    /// | 进入时已在目标模式 | 不切换；离开也不恢复 |
    /// | 跨午夜（22:00~07:00） | 支持 |
    ///
    /// 状态变化时写 `night.json`（跨 worker 重启恢复）。切换失败时回滚状态、
    /// 本时段不再重试（避免每拍刷事件），并**只记一次**事件。
    fn tick_night(&mut self, now_s: i64) {
        // 切换失败后的退避：到期前不再重试
        //
        // 没有这一条时，「在窗口内但 `active == false`」会让空闲休眠的定时器
        // 一直算出 1 秒 ⇒ 每秒醒一次、每秒再失败一次（见 `NIGHT_RETRY_BACKOFF_S`）。
        if let Some(at) = self.night_retry_at_s {
            if now_s < at {
                return;
            }
            self.night_retry_at_s = None;
        }

        let now_min = self
            .night_clock
            .unwrap_or_else(|| crate::night::local_minutes(now_s));

        let in_win = self.cfg.get_bool("night.enabled")
            && crate::night::parse_hhmm(self.cfg.get_str("night.start"))
                .zip(crate::night::parse_hhmm(self.cfg.get_str("night.end")))
                .is_some_and(|(s, e)| crate::night::in_window(now_min, s, e));

        let target = self.cfg.get_str("night.mode").to_string();
        let current = self.cfg.current_mode().to_string();

        let before = self.night.clone();
        let action = crate::night::transition(&mut self.night, in_win, &target, &current);

        match action {
            NightAction::Enter => self.apply_night_mode(&target, "夜间模式开始", now_s),
            NightAction::Leave(mode) => self.apply_night_mode(&mode, "夜间模式结束", now_s),
            NightAction::Override => {
                self.events.emit(
                    kind::CONFIG,
                    "夜间模式：检测到手动切换，本次时段不再自动恢复",
                    json!({ "night": true, "current": current, "target": target }),
                );
            }
            NightAction::EnterAlready | NightAction::LeaveNoop | NightAction::None => {}
        }

        if before != self.night {
            if let Err(e) = crate::night::save(&self.night_path, &self.night) {
                // 保存失败只影响"跨重启恢复"，不影响本次切换 —— 记日志即可
                log::warn!("夜间状态保存失败（本次切换仍生效）：{e}");
            }
        }
    }

    /// 执行一次夜间模式切换（成功 / 失败都留痕）
    fn apply_night_mode(&mut self, target: &str, why: &str, now_s: i64) {
        let from = self.cfg.current_mode().to_string();
        match self.cfg.switch_mode(target) {
            Ok((_from, to)) => {
                self.night_retry_at_s = None;
                let to_label = crate::config_store::mode_label(&to);
                let from_label = crate::config_store::mode_label(&from);
                if let Err(e) = self.cfg.save() {
                    self.events.emit(
                        kind::CONFIG,
                        &format!("{why}：已切到「{to_label}」，但保存失败：{e:#}"),
                        json!({ "night": true, "from": from, "to": to, "persisted": false }),
                    );
                } else {
                    self.events.emit(
                        kind::CONFIG,
                        &format!("{why}：{from_label} → {to_label}"),
                        json!({ "night": true, "from": from, "to": to, "persisted": true }),
                    );
                }
            }
            Err(e) => {
                // 切换失败（配置非法等）：回滚状态 + 退避，事件只记一次。
                //
                // ⚠️ 旧注释写的是"本时段不再重复尝试"，但实现其实会把状态清空
                //    ⇒ 下一拍仍会重试。空闲休眠下这等于每秒一次（见
                //    `NIGHT_RETRY_BACKOFF_S`），所以现在显式退避。
                self.night.active = false;
                self.night.applied = false;
                self.night.prev_mode = None;
                self.night.user_override = false;
                self.night_retry_at_s = Some(now_s.saturating_add(NIGHT_RETRY_BACKOFF_S));

                let msg = format!("{why}切换失败：{e}");
                if self.reported_warnings.insert(msg.clone()) {
                    self.events
                        .emit(kind::CONFIG, &msg, json!({ "night": true, "fatal": false }));
                }
            }
        }
    }

    /// 夜间模式是否启用（worker 空闲休眠时据此缩短唤醒间隔）
    pub fn night_enabled(&self) -> bool {
        self.cfg.get_bool("night.enabled")
    }

    /// 下一次夜间模式边界还有多少秒（用于空闲休眠精确设置 `timerfd`）
    ///
    /// 返回 `None`：夜间模式未启用 / 时间配置非法 / 窗口长度为零 ——
    /// 调用方退回 `worker` 的 5 分钟兜底间隔。
    ///
    /// ⚠️ 调用方**仍要**用兜底间隔截短返回值：兜底是"uevent 不上报"的保险丝，
    ///    不能因为算出了边界就把它去掉（见 `worker.rs` 的 `wait_ms`）。
    ///
    /// 边界只算"下一次状态该翻转的时刻"，具体判断在
    /// [`crate::night::next_boundary_s`]（纯函数，有单测）。
    pub fn night_next_transition_in_s(&self, now_s: i64) -> Option<u64> {
        if !self.cfg.get_bool("night.enabled") {
            return None;
        }
        // 切换失败后的退避：到点再试，绝不每秒重试
        if let Some(at) = self.night_retry_at_s {
            if now_s < at {
                return Some((at - now_s) as u64);
            }
        }
        let start = crate::night::parse_hhmm(self.cfg.get_str("night.start"))?;
        let end = crate::night::parse_hhmm(self.cfg.get_str("night.end"))?;
        // 注入时钟（测试）只有"分钟"精度 ⇒ 秒按 0 算
        let (now_min, sec_in_min) = match self.night_clock {
            Some(m) => (m, 0),
            None => (
                crate::night::local_minutes(now_s),
                now_s.rem_euclid(60) as u64,
            ),
        };
        crate::night::next_boundary_s(now_min, sec_in_min, start, end, self.night.active)
    }

    /// 上一次采样时的充电状态（缓存值，见字段文档）
    pub fn is_charging(&self) -> bool {
        self.last_charging
    }

    /// 当前是否处于**收紧态**（正在降功率）
    ///
    /// # 为什么需要它（2026-11-21 真机实测，K90 Pro Max）
    ///
    /// 官方 `mca_strategy_buckchg` 在高温档会**每约 2 秒**把 `wired_chg_curr`
    /// 抬回 `SIC-BAT` 的下限（42.2℃ 档最低 3 A）。模块默认 3 秒一拍，
    /// 中间约 1 秒的窗口里实际功率是官方的值（3 A ≈ 12 W），
    /// 于是用户看到的是「设了 3W，功率在 3W / 12W 之间跳」。
    ///
    /// 收紧态把拍间隔压到 1 秒，目的就是抢在官方覆写之前把目标值压回去。
    /// 只在收紧态生效 —— 正常充电路径仍用 3 秒，避免无谓的节点写入。
    pub fn is_tightening(&self) -> bool {
        self.last_charging && self.state.tightening
    }

    /// 把待推送事件广播给 `watch` 订阅者
    ///
    /// ⚠️ 消费过慢的客户端由 [`crate::server::ControlServer`] 按背压策略断开，
    /// **绝不阻塞控制循环**。
    #[cfg(unix)]
    pub fn publish_events(&mut self) {
        let events = self.events.drain_recent();
        if events.is_empty() {
            return;
        }
        if let Some(server) = self.server.as_mut() {
            for e in events {
                server.broadcast(&e);
            }
        }
    }

    #[cfg(not(unix))]
    pub fn publish_events(&mut self) {
        // 非 Unix 平台没有控制通道，直接丢弃（仍会落盘）
        let _ = self.events.drain_recent();
    }

    /// ② 采样：读电池观测节点
    ///
    /// ⚠️ 任一必需项读失败即视为采样失败（fail-closed）——
    /// 宁可这一拍不动作，也不基于残缺数据写节点。
    pub fn sample(&self) -> SampleOutcome {
        let Some(temp_node) = &self.nodes.battery_temp else {
            return SampleOutcome {
                sample: None,
                error: Some("电池温度节点不可用".to_string()),
            };
        };
        let Some(status_node) = &self.nodes.battery_status else {
            return SampleOutcome {
                sample: None,
                error: Some("电池状态节点不可用".to_string()),
            };
        };

        let temp_raw = match temp_node.read_i64() {
            Ok(v) => v,
            Err(e) => {
                return SampleOutcome {
                    sample: None,
                    error: Some(format!("读取电池温度失败：{e}")),
                }
            }
        };
        let status_raw = match status_node.read() {
            Ok(v) => v,
            Err(e) => {
                return SampleOutcome {
                    sample: None,
                    error: Some(format!("读取电池状态失败：{e}")),
                }
            }
        };

        // ⚠️ 取**绝对值**：内核的符号约定与直觉相反 —— 真机实测充电中
        //    `current_now` 为负数（如 -9599000），放电中为正数。
        //    统一规范化为"电流大小"，方向由 status 表达（见 Sample 文档）。
        let current_ua = self
            .nodes
            .battery_current
            .as_ref()
            .and_then(|n| n.read_i64().ok())
            .and_then(|v| i32::try_from(v).ok())
            .map(i32::abs)
            .unwrap_or(0);
        let voltage_uv = self
            .nodes
            .battery_voltage
            .as_ref()
            .and_then(|n| n.read_i64().ok())
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let soc = self
            .nodes
            .battery_capacity
            .as_ref()
            .and_then(|n| n.read_i64().ok())
            .and_then(|v| u8::try_from(v.clamp(0, 100)).ok())
            .unwrap_or(0);
        // 机身温度（可选）：单位兼容与范围校验见 `sysfs::board_temp_to_c`
        //
        // ⚠️ 必须与 `ctl status` 用的是**同一个函数** —— 否则状态页显示的
        //    机身温度会和历史曲线里记的对不上（这类不一致极难察觉）。
        let board_c = self
            .nodes
            .board_temp
            .as_ref()
            .and_then(|n| n.read_i64().ok())
            .and_then(crate::sysfs::board_temp_to_c);

        SampleOutcome {
            sample: Some(Sample {
                temp_c: temp_raw as f32 / 10.0, // 节点单位 0.1℃
                virt_c: board_c,
                current_ua,
                voltage_uv,
                soc,
                status: hyperpower_core::ChargingStatus::parse(&status_raw),
            }),
            error: None,
        }
    }

    /// ④ 写入并回读校验
    ///
    /// 返回 `(是否写了, 是否校验通过, 错误)`
    fn apply(&mut self, sample: &Sample, decision: &Decision) -> (bool, bool, Option<String>) {
        let result = if decision.release {
            self.curr_opened = false;
            // 交回官方 ⇒ 丢掉学到的电流上限，下次充电重新探
            //
            // # 为什么要清（2026-10-20）
            //
            // 学到的值只对**当时的电量/温度/协议**成立。如果一直留着：
            //
            // · 满电时学到 6 A（驱动本来就在压电流）⇒ 下次低电量还是 24 W
            // · 拔掉换了另一个充电器 ⇒ 能力可能完全不同
            //
            // 而重探的代价只有"插电后写一次电流节点"，可以忽略。
            self.learned_curr_max = None;
            self.nodes
                .release_control(self.caps().gear.open, self.release_curr_ua())
        } else if decision.reason == Reason::HardProtect || decision.reason == Reason::VirtGuard {
            // 硬保护是**故意**收紧，标记必须清掉，否则后续放松时会被"已放开"挡住
            self.curr_opened = false;
            // 🔴 档位只有**本机实测过上限**时才写（2026-10-31 真机事故）
            //
            // 检测失败时 `gear_safe` 是硬编码兜底 30（`sources.gear_max = Default`），
            // 而驱动**不做范围校验**（`docs/02` §5.1 / `docs/03` §2C.3 实测
            // 接受 40A 这类越界值）—— 向档位节点写未经本机验证的 30 属于
            // 未定义行为。档位收紧只是保护辅助（R11：温度收紧只调电流），
            // 跳过它不会削弱电流通道的保护。
            let r = if self.gear_safe_verified() {
                self.nodes
                    .apply_hard_protect(decision.gear, decision.curr_ua)
            } else {
                self.nodes.apply_hard_protect_current(decision.curr_ua)
            };
            // 硬保护只有 `Result<()>`：写入失败必须显式失败（安全路径）
            r.map(|()| WriteOutcome::default())
        } else if decision.reason == Reason::Normal || decision.reason == Reason::PowerLimit {
            // ── 判断"到底需不需要限制电流" ──
            //
            // `decision.curr_ua` 已经是决策层算好的目标（`Normal` 时是
            // `curr_max`，`PowerLimit` 时是功率换算后的 pcap）。
            //
            // 如果它 **不小于** 学到的能力上限，说明这个目标等于"不限制"
            // —— 那就只需要写一次放开值，之后不再碰节点。
            //
            // 为什么必须这样（真机实测）：
            //
            // | 做法 | 结果 |
            // |---|---|
            // | 每拍写目标值 | 驱动会自己微调 6.0/7.5/12.3 A，我们追着写 ⇒ **每 3 秒重置协商** |
            // | 写一次放开值后撒手 | 驱动自己稳在某个值，协商稳定 |
            //
            // 而"真需要限制"（用户设了 50W 这种低于能力的上限）时，
            // 每条拍都必须把值压回去 —— 否则驱动会自己冲上去。
            // ⚠️ 基准必须用 `caps().current.max_ua`（决策层实际用的那个值），
            //    不能用 `CURR_MAX_UA`。否则首次运行时两者不一致：
            //    `curr_ua = 6A`（档案值）< `CURR_MAX_UA = 30A` ⇒ 判成
            //    "需要限制" ⇒ 永远写 6A ⇒ **永远学不到真实上限**（死锁）。
            let cap = self.caps().current.max_ua;
            let need_limit = decision.curr_ua < cap;

            if need_limit {
                // 要限制：每次都强制写精确目标
                self.curr_opened = false;
                self.nodes
                    .apply_dual(decision.gear, decision.curr_ua)
                    .map(|()| WriteOutcome::default())
            } else if self.curr_opened {
                // 电流已放开：**不碰电流节点**（避免每 3 秒协商重置，见字段文档），
                // 但档位必须每拍压制官方竞争写。
                //
                // 🔴 2026-10-22 真机报告：极速模式、41℃、亮屏只有十几瓦。
                //    官方 `MONITOR-BAT` 在 40.5℃ 把档位竞争写成 14
                //    （`docs/03` §2C.2），而档位 14/15 会把电荷泵从 4:1
                //    切到 2:1（功率 44W → 1.9W，§2A.3）。旧实现这里直接
                //    `Ok(())`，等于把档位也一起撒手 ⇒ 官方收紧后没人纠正。
                //
                // 🔴 2026-10-22 第二次真机实测（10.0.0.18）：档位已经是 0，
                //    但官方 `mca_strategy_buckchg` 每 2 秒把 `wired_chg_curr`
                //    压到 3~5A（40~42.2℃ 档），模块仍只有 18W。
                //    ⇒ 电流也必须"被明显压流时写回"，但仍保留 90% 死区，
                //      避免把驱动的小幅自适应（6.0/7.5/12.3A）误当成压流。
                // 🔴 2026-10-22 第三次真机实测：写回能到 40W，但模块每 3 秒
                //    写一次 18.4A，官方高温策略随即 `stop charge`（协商），
                //    tdie 冲到 63.5℃。
                //
                // 🔴 2026-10-22 用户定稿：**电池 < 硬件保护温度时全程压制，
                //    无视电荷泵温度；达到/超过硬件保护温度才交给官方**。
                //    `hardware_max_c` 来自检测档案（本机 48℃），不是写死常量。
                //    超过时 decision 会走 HardProtect（写安全值），本分支
                //    主要在 `hardware_protect = false` 时兜底：也不写。
                let hw_max = self.caps().thermal.hardware_max_c;
                if sample.temp_c >= hw_max {
                    return (false, true, None);
                }
                let gear_r = self.nodes.ensure_gear(decision.gear);
                let curr_r = self.nodes.ensure_curr(decision.curr_ua);
                if let Err(e) = gear_r {
                    // ⚠️ 档位压制失败**不**递增 `write_failures`：
                    //
                    //    官方 `MONITOR-BAT` 会竞争写同一节点，偶发 EBUSY
                    //    属常态。若按 R5「连续 5 次失败 ⇒ 交回官方」处理，
                    //    就会重演 D-035 那类「整场充电被交回官方」的事故 ——
                    //    而电流通道此刻仍在正常控制，档位压制只是辅助。
                    //
                    //    ⇒ 记一条事件留痕，下一拍照常重试。
                    let msg = format!("压制官方档位失败：{e:#}");
                    self.events.emit(
                        kind::WRITE_FAIL,
                        &msg,
                        json!({ "gear": decision.gear, "fatal": false }),
                    );
                    return (false, true, Some(msg));
                }
                if let Err(e) = curr_r {
                    // 同上：电流写回失败也不升级为整场 release。
                    let msg = format!("写回被官方压低的电流失败：{e:#}");
                    self.events.emit(
                        kind::WRITE_FAIL,
                        &msg,
                        json!({ "curr_ua": decision.curr_ua, "fatal": false }),
                    );
                    return (false, true, Some(msg));
                }
                Ok(WriteOutcome::default())
            } else {
                // 首次放开：写**本机档案上限**（不再写 30A 物理常量）
                //
                // ⚠️ 档位也要一并放到本机最松档（`gear_open`），否则
                //    官方压在 3 档时，电流放开也会被档位卡住。
                //
                // 🔴 低电量 / 高温 / 弱充电器时**不放开**（2026-10-31 真机事故）：
                //    放开值（档案 22A）在 1% / 3.12V 的电池上同样会把端电压
                //    拉到欠压。此分支不写、也不置 `curr_opened`，下一拍继续
                //    等待安全条件。
                if !self.probe_allowed(sample) {
                    return (false, true, None);
                }
                let r = self
                    .nodes
                    .release_control(self.caps().gear.open, self.release_curr_ua());
                if r.is_ok() {
                    self.curr_opened = true;
                }
                r
            }
        } else {
            self.nodes
                .apply_dual(decision.gear, decision.curr_ua)
                .map(|()| WriteOutcome::default())
        };

        // ④-b 写入层的**非致命**问题（电流节点只读等）→ 记事件留痕
        //
        // ⚠️ 必须在 `if let Err(e) = result` **之前** —— 那里会把 result move 掉。
        // ⚠️ 不递增 `write_failures`：档位（主通道）写成功了，这不算写入失败；
        //    否则未充电时每拍 +1 ⇒ 5 拍后误触发"交回官方"。
        if let Ok(out) = &result {
            self.report_write_warnings("写入", out);
        }

        // ② 🔴 读回值**只用来学一次**，绝不跟着波动走（2026-10-20 真机踩坑）
        //
        // # 为什么"跟随读回值"是错的
        //
        // 上一版让 `learned_curr_max` 每拍跟随读回值，结果变成这样：
        //
        // | 拍 | 我们写 | 驱动给 | 学到 |
        // |---|---|---|---|
        // | 1 | 30 A | 6 A | 6 A |
        // | 2 | 6 A | 7.5 A | 7.5 A |
        // | 3 | 7.5 A | 6 A | 6 A |
        // | … | **来回追，每拍都写** | | |
        //
        // 电量接近上限时，驱动本来就会自己小幅调整
        // `constant_charge_current` —— 模块跟着它跑，等于每 3 秒
        // 触发一次协商重置。真机现象：`curr_limit` 在
        // 6.00 / 7.50 / 12.30 A 之间跳，USB 电压 5/9/15/17 V 乱跳，
        // 电池电流在 ±0.1 A 抖动。
        //
        // ⇒ 只在**还没学到**时记一次（写探的结果），之后固定不动。
        //
        // ⚠️ 2026-10-31 文案修正：这里读的是 **release 之后**的节点值，
        //    不是写探的钳位结果。旧文案同样写「写探 30 A」，导致诊断报告里
        //    5 条日志被误读成 5 次 30A 写探（真机报告排查了两轮）。
        //
        // 🔴 2026-10-31 范围修正：**只有 release 分支才允许读回学习**。
        //    旧实现对 HardProtect 也执行，而硬保护刚把电流写到 0.75A，
        //    读回就把 0.75A 当成"能力上限"（新进程首拍即硬保护时永久限速）。
        if decision.release && result.is_ok() && self.learned_curr_max.is_none() {
            if let Some(c) = &self.nodes.curr {
                if let Ok(v) = c.read_i64() {
                    if let Ok(v32) = i32::try_from(v) {
                        if v32 > 0 {
                            log::info!(
                                "[engine] 交回官方后读回电流基准：{} A（非写探）",
                                f64::from(v32) / 1e6
                            );
                            self.learned_curr_max = Some(v32);
                        }
                    }
                }
            }
        }

        if let Err(e) = result {
            self.write_failures = self.write_failures.saturating_add(1);
            let msg = format!("{e:#}");
            self.events.emit(
                kind::WRITE_FAIL,
                &msg,
                json!({ "failures": self.write_failures, "gear": decision.gear }),
            );

            let safety_path = matches!(decision.reason, Reason::HardProtect | Reason::VirtGuard);
            if self.write_failures >= FAIL_LIMIT && !self.released && !safety_path {
                self.release_now("连续写入失败达阈值");
            }
            return (false, false, Some(msg));
        }

        // 回读校验（只校验档位：电流在未充电时读的是能力上限，不可作为判据）
        //
        // ⚠️ 判据见 [`gear_verified`]：**不松于目标**即通过。
        //    官方 `MONITOR-BAT` 会把档位竞争写成更严的值（3/7/11/14），
        //    用 `==` 会把这种常态覆盖误判成写入失败 ⇒ 连续 5 拍
        //    `release_now` ⇒ 整场充电交回官方（真机事故）。
        let read_back = self.nodes.ctrl.as_ref().and_then(|n| n.read_i64().ok());
        let verified = read_back.is_none_or(|v| gear_verified(v, decision.gear));

        if verified {
            self.write_failures = 0;
            // ⚠️ `release` 事件**不在这里**记 —— 见 `step` 里的状态迁移处理。
            //    未充电时每拍都会交回官方（决策优先级 ③），若每拍都记一条，
            //    事件流会被同一件事刷爆（实测空闲两分钟写上百条重复记录）。
        } else {
            self.write_failures = self.write_failures.saturating_add(1);
            // `verified == false` ⇒ `read_back` 必为 `Some`（`None` 走通过）
            let actual = read_back.unwrap_or(-1);
            let msg = format!(
                "写入后档位比目标更松（期望 ≥{}，实得 {}）",
                decision.gear, actual
            );
            self.events.emit(
                kind::WRITE_FAIL,
                &msg,
                json!({
                    "failures": self.write_failures,
                    "gear": decision.gear,
                    "read_back": actual,
                }),
            );
            let safety_path = matches!(decision.reason, Reason::HardProtect | Reason::VirtGuard);
            if self.write_failures >= FAIL_LIMIT && !self.released && !safety_path {
                self.release_now("档位回读连续更松达阈值");
            }
        }

        // ④-c 电流回填检测（只观测、只上报，不参与控制）
        //
        // ⚠️ 必须在 `write_failures` 归零/递增**之后**：这条警告不改变
        //    "本拍写入是否成功"的判定（R5 的判据仍是档位）。
        let backfill = self.check_curr_backfill(sample, decision);

        (true, verified, backfill)
    }

    /// 收紧后**回读电流**，识别「驱动把收紧值反转成满档」
    ///
    /// # 为什么需要（2026-11-21 真机实测，K90 Pro Max）
    ///
    /// `wired_chg_curr` 对 `0` 的解释是「**解除限制**」而不是「零电流」：
    ///
    /// ```text
    /// printf 0 > wired_chg_curr   # 返回成功
    /// 0.2 s 回读 : 18400000       # 本机能力上限
    /// 电池电流    : 0.74 A → 1.93 A
    /// ```
    ///
    /// 决策层已改为永不下发 0（`CURR_FLOOR_ABS_UA`），但**驱动与官方策略仍可能
    /// 任何时刻回填**。这条检查是第二道防线：只观测、只上报，不参与控制，
    /// 也不递增 `write_failures`（那种回填属官方竞争写，不该导致整场交回官方）。
    ///
    /// # 判据（必须同时满足，否则会误报）
    ///
    /// | 条件 | 理由 |
    /// |---|---|
    /// | 本拍**确实在收紧**（目标 < 上限 90%） | `Normal` 时目标就等于上限，回读等于上限是正常的 |
    /// | 充电中（`is_active`） | R5：未充电时电流节点读的是**能力上限**，不能当判据 |
    /// | 回读 ≥ 上限 90% | 被反转的特征是"回到满档"，不是"略高一点" |
    ///
    /// 每场充电最多上报一次（`backfill_warned`），避免刷爆事件流。
    fn check_curr_backfill(&mut self, sample: &Sample, decision: &Decision) -> Option<String> {
        if self.backfill_warned || decision.release {
            return None;
        }
        // 未充电 ⇒ 视为会话结束，为下一场充电复位去重标记
        if !sample.status.is_active() {
            self.backfill_warned = false;
            return None;
        }
        let cap = self.caps().current.max_ua;
        // 只有"目标明显低于上限"才谈得上被反转
        if i64::from(decision.curr_ua) * 10 >= i64::from(cap) * 9 {
            return None;
        }
        let node = self.nodes.curr.as_ref()?;
        let back = node.read_i64().ok()?;
        if back * 10 < i64::from(cap) * 9 {
            return None;
        }

        self.backfill_warned = true;
        let msg = format!(
            "电流收紧被驱动反转：目标 {:.3} A，回读 {:.3} A（接近本机上限 {:.3} A）。\
             该节点把过小的值当作「解除限制」并回填满档 —— \
             设「降到 0W」会得到满速充电，模块已改用本机最小电流",
            f64::from(decision.curr_ua) / 1e6,
            back as f64 / 1e6,
            f64::from(cap) / 1e6,
        );
        self.events.emit(
            kind::WRITE_FAIL,
            &msg,
            json!({
                "target_ua": decision.curr_ua,
                "read_back_ua": back,
                "cap_ua": cap,
                "fatal": false,
            }),
        );
        Some(msg)
    }

    /// 复位「已交回官方」粘性标志（**充电会话边沿**调用）
    ///
    /// 见 [`Self::released`] 的文档：该标志一个会话内只置一次是对的，
    /// 但**跨会话必须复位**，否则第一次写失败后整个进程都失去控制能力
    /// （包括硬保护）。
    ///
    /// # 复位条件（2026-11-01 审计 H-01）
    ///
    /// 只在「非活跃 → 活跃」边沿调用，且要求：
    ///
    /// | 条件 | 原因 |
    /// |---|---|
    /// | 真的在充电（`is_active`）| 拔电/满电期间复位没有意义，只会让 release 反复执行 |
    /// | 同一场充电内**不重复**复位 | 写入通道真坏时每拍重试会刷爆事件流（真机事故） |
    ///
    /// 复位时同时清 `write_failures`，否则残留的 4 次失败会让新会话
    /// 第一次写失败就立刻再次交回官方（阈值是 5）。
    fn reset_release_latch(&mut self, sample: &Sample) {
        if !self.released {
            return;
        }
        self.released = false;
        self.write_failures = 0;
        log::info!("[engine] 新的充电会话开始，解除「已交回官方」标记，恢复控制");
        self.events.emit(
            kind::RELEASE,
            "新的充电会话开始：恢复温控（此前曾交回官方）",
            json!({
                "resumed": true,
                "soc": sample.soc,
                "temp_c": sample.temp_c,
            }),
        );
    }

    /// 附加功能收尾（进程退出 / 交回官方时调用）
    ///
    /// # 设计背景（2026-11-01 审计 H-02，后续已闭环）
    ///
    /// H-02 首次发现 `AddonRunner::release_all` 没有调用点；现在 worker
    /// 收到退出信号时会调用本方法（`worker.rs:697`），卸载脚本也会独立还原
    /// 相关节点（`module/src/uninstall.sh:368-409`），形成退出与卸载两层收尾。
    ///
    /// | 节点 | 谁写的 | 未还原的后果 |
    /// |---|---|---|
    /// | `fake_soc` | `soc_limit` | 电池图标停在虚假电量 |
    /// | `charge_control_en` | `soc_limit` | 标准框架上限一直有效，用户充不满 |
    /// | `pd_verifed` | `pps` | 驱动跳过认证的状态残留 |
    ///
    /// 收尾是**尽力而为**：单个 addon 报错只告警，不阻塞退出流程
    /// （进程都要没了，卡在收尾里没有意义）。
    pub fn release_addons(&mut self, reason: &str) {
        log::info!("[engine] 附加功能收尾（{reason}）");
        self.addons.release_all(&mut self.addon_io);
        self.events.emit(
            kind::RELEASE,
            &format!("附加功能已收尾：{reason}"),
            json!({ "reason": reason }),
        );
    }

    /// 立即交回官方（安全出口）    ///
    /// # ⚠️ 档位释放成功即算成功（2026-10-23 真机：K70）
    ///
    /// 旧实现只要 `release_control` 返回 `Err`（哪怕只是电流节点
    /// `Permission denied`）就不置 `released`、每拍重试，用户看到的是
    /// 永远刷不完的「交回官方失败」。现在 `release_control` 把电流 /
    /// curr2 / 移除标记的失败降级为 [`WriteOutcome::warnings`]：
    ///
    /// | 情况 | `Err` | 行为 |
    /// |---|---|---|
    /// | 档位写不进去 | 是 | 真失败 ⇒ 不置 `released`，记事件（下一拍再试） |
    /// | 仅电流写不进去 | 否 | 档位已放开 ⇒ 置 `released`，warning 留痕 |
    pub fn release_now(&mut self, reason: &str) {
        if self.released {
            return;
        }
        let result = self
            .nodes
            .release_control(self.caps().gear.open, self.release_curr_ua());
        match result {
            Ok(out) => {
                self.released = true;
                self.state.reset();
                // 先记 warning（含"该怎么办"），再记 release 事件
                self.report_write_warnings("交回官方", &out);
                self.events.emit(
                    kind::RELEASE,
                    &format!("交回官方：{reason}"),
                    json!({ "reason": reason, "warnings": out.warnings }),
                );
                if out.is_clean() {
                    log::warn!("已交回官方控制：{reason}");
                } else {
                    log::warn!(
                        "已交回官方控制：{reason}（{} 项非致命问题，见最近事件）",
                        out.warnings.len()
                    );
                }
            }
            Err(e) => {
                self.events.emit(
                    kind::WRITE_FAIL,
                    &format!("交回官方失败：{e:#}"),
                    json!({ "reason": reason }),
                );
            }
        }
    }

    /// 上报写入层的**非致命**警告（同一句话本次进程只记一次）
    ///
    /// 未充电时"交回官方"每拍都会执行；若每拍都把同一条警告写进事件流，
    /// 几十秒就能刷满近千条（与 [`Self::step`] 里 `release` 事件只记
    /// 状态迁移是同一类处理）。
    fn report_write_warnings(&mut self, scene: &str, out: &WriteOutcome) {
        for w in &out.warnings {
            if !self.reported_warnings.insert(w.clone()) {
                continue;
            }
            log::warn!("[{scene}] {w}");
            self.events.emit(
                kind::WRITE_FAIL,
                w,
                json!({ "scene": scene, "fatal": false }),
            );
        }
    }

    /// ⑤ 附加功能调度
    ///
    /// # ⚠️ I/O 必走看门狗
    ///
    /// 这里**不能**直接 `let mut io = SysfsIo;` —— 真机实测写 `smart_chg`
    /// 会让内核驱动死锁，把调用线程拖进 `D` 状态（不可中断）。
    /// 那样整个温控主循环会一起停摆，违背"附加功能与温控不搅在一起"。
    /// 详见 [`crate::io_watchdog`]。
    fn addon_ticks_allowed(&self) -> bool {
        Self::addon_tick_allowed(
            self.cfg.get_bool("enabled"),
            self.cfg.get_bool("observe_only"),
            self.profile.profile.capabilities.detected,
            self.cfg.to_core().is_ok(),
        )
    }

    fn addon_tick_allowed(
        enabled: bool,
        observe_only: bool,
        detected: bool,
        config_valid: bool,
    ) -> bool {
        enabled && !observe_only && detected && config_valid
    }

    fn tick_addons(&mut self, now_s: i64) -> Vec<String> {
        // addon 虽与温控决策独立，但必须遵守模块开关、observe_only、检测门禁；
        // 配置非法时不产生附加功能的节点写入。
        if !self.addon_ticks_allowed() {
            return Vec::new();
        }
        let ran = self.addons.tick_due(&mut self.addon_io, now_s);

        // I/O 被判定挂起 → 记一条醒目事件，并让用户知道该功能已停用
        if let Some(detail) = self.addon_io.take_stuck_detail() {
            self.events.emit(
                kind::ADDON_TRIP,
                "附加功能的节点 I/O 已停用（写入无响应）",
                json!({ "detail": detail, "io_timeout_s": crate::io_watchdog::IO_TIMEOUT.as_secs() }),
            );
            log::error!("{detail}；已停用附加功能的节点写入，温控不受影响");
        }

        // 熔断状态变化 → 记事件（只记一次：由 slot 自己维持 tripped 标志）
        for id in &ran {
            if let Some(slot) = self.addons.slot(id) {
                if slot.is_tripped() {
                    let label = slot.status().label;
                    self.events.emit(
                        kind::ADDON_TRIP,
                        &format!("附加功能「{label}」连续失败已自动停用"),
                        json!({ "id": id, "failures": slot.consecutive_failures() }),
                    );
                }
            }
        }
        ran.iter().map(|s| (*s).to_string()).collect()
    }

    /// ⑥ 运行快照（节流落盘）
    pub fn write_snapshot(&mut self, now_s: i64, force: bool) -> bool {
        let snap = self.snapshot_json(now_s);
        self.snapshot.maybe_write(&snap, now_s, force)
    }

    /// 构造快照 JSON
    ///
    /// # ⚠️ 浮点必须取整（真机踩到过）
    ///
    /// `s.temp_c` / `s.power_w()` 是 `f32`，直接塞进 `json!` 会变成
    /// **`f64` 展开后的长尾**，例如真机实测落盘的：
    ///
    /// ```json
    /// "power_w": 3.582210063934326,
    /// "temp_c": 32.29999923706055
    /// ```
    ///
    /// 这类尾巴有三个害处：
    ///
    /// | 害处 | 说明 |
    /// |---|---|
    /// | 文件变大 | 每个数多 10~15 字符，快照每 5 秒写一次 |
    /// | 界面显示脏 | 谁读这个文件都会看到一串无意义尾数 |
    /// | **浮点相等判断失效** | 用 `temp_c == 32.3` 比较永远为假 |
    ///
    /// 项目统一用 [`observability::round_json_f32`] 取整 ——
    /// `ctl status` 早就这么做了，**但快照漏了**（本函数曾直接输出原值）。
    /// 同一份数据走两条输出路径、只修了一条，是很容易漏的形态。
    pub fn snapshot_json(&self, now_s: i64) -> Value {
        let sample = self.sample().sample;
        let battery = sample.as_ref().map_or_else(
            || json!({ "temp_c": 0.0, "status": "Unknown" }),
            |s| {
                json!({
                    // 温度：0.1℃ 精度足够（与 `ctl status` 保持一致）
                    "temp_c": crate::observability::round_json_f32(s.temp_c, 1),
                    "soc": s.soc,
                    // 功率：0.01W 精度足够（`power_w()` 返回 f32 ⇒ 用 f32 版包装）
                    "power_w": crate::observability::round_json_f32(s.power_w(), 2),
                    "status": format!("{:?}", s.status),
                })
            },
        );

        json!({
            "ts": now_s,
            "state": format!("{:?}", self.state.phase).to_lowercase(),
            "daemon": "running",
            "battery": battery,
            "control": {
                "gear_now": self.state.gear,
                "curr_now": self.state.curr_ua,
            },
            "uptime_s": now_s.saturating_sub(self.started_at_s).max(0),
            "ticks": self.ticks,
            "released": self.released,
        })
    }

    /// ① 控制通道轮询（返回处理的命令数）
    #[cfg(unix)]
    fn poll_server(&mut self, now_s: i64) -> usize {
        // 借用拆分：先把 server 取出来，让 handler 可以借用 self 的其余字段
        let mut server = match self.server.take() {
            Some(s) => s,
            None => return 0,
        };

        let (handled, pending) = {
            let ctx = crate::commands::Ctx {
                cfg: &self.cfg,
                profile: &self.profile,
                nodes: &self.nodes,
                gear_table: self.gear_table.as_ref(),
                state: &self.state,
                ticks: self.ticks,
                started_at_s: self.started_at_s,
                released: self.released,
                addons: &self.addons,
                // 把 worker 内存里的实时历史给命令面 —— 否则
                // `history list` 只能读到最多滞后 10 分钟的草稿快照
                history: &self.history,
                pending: std::cell::RefCell::new(Vec::new()),
                now_s,
            };
            let mut handler = |cmd: &str, args: &Value, stream: bool| {
                crate::commands::dispatch(&ctx, cmd, args, stream)
            };
            let n = server.poll(now_s, &mut handler).len();
            let p = ctx.pending.into_inner();
            (n, p)
        };

        self.server = Some(server);
        self.apply_pending(pending, now_s);
        handled
    }

    #[cfg(not(unix))]
    fn poll_server(&mut self, _now_s: i64) -> usize {
        0
    }

    /// 应用命令面收集到的写操作（**配置只由 worker 写**的单写者纪律）
    pub fn apply_pending(&mut self, pending: Vec<crate::commands::Pending>, now_s: i64) {
        use crate::commands::Pending;

        let mut config_dirty = false;
        for p in pending {
            match p {
                Pending::SetKey { key, value } => match self.cfg.set(&key, &value) {
                    Ok(()) => config_dirty = true,
                    Err(e) => self.events.emit(
                        kind::CONFIG,
                        &format!("配置写入被拒：{e}"),
                        json!({ "key": key, "value": value }),
                    ),
                },
                Pending::SetBatch(pairs) => match self.cfg.set_batch(&pairs) {
                    Ok(()) => config_dirty = true,
                    Err(e) => self.events.emit(
                        kind::CONFIG,
                        &format!("批量写入被拒（整批未生效）：{e}"),
                        json!({ "count": pairs.len() }),
                    ),
                },
                Pending::Reload => {
                    let path = self.cfg.path().to_path_buf();
                    let fresh = crate::config_store::ConfigStore::load(&path);
                    self.cfg = fresh;
                    config_dirty = true;
                }
                Pending::AddonRecover(id) => {
                    if let Some(slot) = self.addons.slot_mut(&id) {
                        let was = slot.recover();
                        self.events.emit(
                            kind::ADDON,
                            &format!("附加功能 {id} 熔断已解除"),
                            json!({ "id": id, "was_tripped": was }),
                        );
                    }
                }
                Pending::SwitchMode(id) => match self.cfg.switch_mode(&id) {
                    Ok((from, to)) => {
                        config_dirty = true;
                        // ⚠️ 消息里用**中文模式名**，不能用 id
                        //
                        // 用户看到的原先是「模式切换：custom → conservative」——
                        // 那两个词对用户毫无意义（用户反馈 2026-10-16：
                        // 「最近事件内的英文显示全部转换成中文」）。
                        // `data` 里仍保留 id，供程序化解析。
                        self.events.emit(
                            kind::CONFIG,
                            &format!(
                                "模式切换：{} → {}",
                                crate::config_store::mode_label(&from),
                                crate::config_store::mode_label(&to)
                            ),
                            json!({ "from": from, "to": to }),
                        );
                    }
                    Err(e) => self.events.emit(
                        kind::CONFIG,
                        &format!("模式切换被拒：{e}"),
                        json!({ "mode": id }),
                    ),
                },
                Pending::HistoryClear => match self.history.clear() {
                    Ok(n) => self.events.emit(
                        kind::CONFIG,
                        &format!("充电历史已清空（{n} 条记录）"),
                        json!({ "removed": n }),
                    ),
                    Err(e) => self.events.emit(
                        kind::CONFIG,
                        &format!("清空充电历史失败：{e:#}"),
                        json!({}),
                    ),
                },
                // ── 清空全部记录 ──
                //
                // 🔴 顺序很重要，见下方注释。
                Pending::RecordsClear => {
                    // ① 充电历史 —— 复用 `HistoryStore::clear()`
                    //
                    // ⚠️ 它**刻意保留**正在进行的会话草稿：用户点"清空"是清理
                    //    旧记录，不该顺手毁掉他此刻正在观察的这一条。
                    let (hist_n, hist_err) = match self.history.clear() {
                        Ok(n) => (n, None),
                        Err(e) => (0, Some(format!("{e:#}"))),
                    };

                    // ② 其余记录文件（诊断报告 / 打点 / 开机记录）
                    //
                    // 清单来自 `paths::clearable_records()` —— **唯一真源**，
                    // 界面弹窗里展示的文案由同一份数据生成，不可能不一致。
                    let mut files_removed = 0_usize;
                    for rec in crate::paths::clearable_records() {
                        if std::fs::remove_file(&rec.path).is_ok() {
                            files_removed += 1;
                        }
                    }

                    // ③ 事件流 —— **必须放最后**
                    //
                    // 因为它会连同磁盘上的事件一起清掉；而下面第 ④ 步要
                    // **紧接着补记一条**，所以这里不能提前 emit 任何东西
                    // （否则那条也会被自己清掉）。
                    let ev_removed = self.events.clear();

                    // ④ 补记一条"已清空"
                    //
                    // 不补的话，用户点完只看一片空白，无法确认操作**是否发生过**、
                    // 也无法知道"清了多少"。这条会写进刚清空的文件，成为新起点。
                    self.events.emit(
                        kind::CONFIG,
                        &format!(
                            "已清空全部记录（历史 {hist_n} 条 · 事件 {ev_removed} 个文件 · \
                             其它 {files_removed} 个文件）"
                        ),
                        json!({
                            "history_sessions": hist_n,
                            "event_files": ev_removed,
                            "other_files": files_removed,
                        }),
                    );

                    // ⑤ 历史清空失败要**明确报出来**
                    //
                    // 其余几步都是"尽力而为"，唯独历史失败会让用户以为
                    // 全清干净了、实际旧记录还在。再补一条错误事件。
                    if let Some(e) = hist_err {
                        self.events.emit(
                            kind::CONFIG,
                            &format!("清空充电历史失败（其余记录已清）：{e}"),
                            json!({}),
                        );
                    }
                }
            }
        }

        if config_dirty {
            // ① 落盘（原子写）
            if let Err(e) = self.cfg.save() {
                self.events
                    .emit(kind::CONFIG, &format!("配置落盘失败：{e:#}"), json!({}));
            }
            // ② 把新配置推给附加功能实例（下一拍生效）
            crate::addon_host::reload_config(&mut self.addons, &self.cfg);
            // ③ 记录版本号，供前端检测"另一端改了配置"
            self.events.emit(
                kind::CONFIG,
                "配置已更新",
                json!({ "cfg_ver": self.cfg.ver }),
            );
        }

        let _ = now_s;
    }
}

/// 由本拍结果推出下一拍的状态
///
/// ⚠️ 内核是纯函数、**不修改**传入的 `State`；跨拍状态的维护是 I/O 层的职责
/// （见 `hyperpower-core/src/state.rs` 文档）。
/// 温度源必须与内核的 `Config::sensor` 一致；`elapsed_s` 来自单调时钟，
/// 所以 `delay_s` 按实际持续秒数累计，不依赖 worker 的轮询频率。
/// `control_applied=false` 时保留上一拍已应用的档位/电流/功率上限，
/// 避免把失败写入的目标伪装成设备当前状态。
fn next_state(
    prev: &State,
    sample: &Sample,
    d: &Decision,
    tighten_temp: f32,
    sensor: SensorSource,
    elapsed_s: u32,
    control_applied: bool,
) -> State {
    let mut s = prev.clone();
    s.phase = d.phase;
    if control_applied {
        s.gear = d.gear;
        s.curr_ua = d.curr_ua;
        // 功率闭环状态只有目标成功应用后才提交；失败时保留上次有效目标。
        s.power_cap_ua = d.power_cap_ua;
    }
    s.tightening = matches!(
        d.phase,
        hyperpower_core::state::Phase::Tightening | hyperpower_core::state::Phase::HardProtect
    );

    let control_temp_c = match sensor {
        SensorSource::Cell => sample.temp_c,
        SensorSource::Virt => sample.virt_c.unwrap_or(sample.temp_c),
    };
    if sample.status.is_active() && control_temp_c.is_finite() && control_temp_c >= tighten_temp {
        s.over_temp_s = s.over_temp_s.saturating_add(elapsed_s);
    } else {
        s.over_temp_s = 0;
    }

    // 峰值温度：使用与决策相同的温度源，仅收紧期内记录。
    if s.tightening {
        s.peak_c = Some(match s.peak_c {
            Some(p) if p > control_temp_c => p,
            _ => control_temp_c,
        });
    } else {
        s.peak_c = None;
    }

    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn next_state_test(prev: &State, sample: &Sample, d: &Decision, tighten_temp: f32) -> State {
        next_state(prev, sample, d, tighten_temp, SensorSource::Cell, 1, true)
    }

    #[test]
    fn 调档最小间隔只延迟普通控制() {
        assert!(should_defer_gear_change(
            4,
            8,
            Reason::Tighten,
            false,
            Some(100),
            105,
            6,
        ));
        assert!(!should_defer_gear_change(
            4,
            8,
            Reason::Tighten,
            false,
            Some(100),
            106,
            6,
        ));
        assert!(!should_defer_gear_change(
            4,
            8,
            Reason::HardProtect,
            false,
            Some(100),
            101,
            6,
        ));
        assert!(!should_defer_gear_change(
            4,
            8,
            Reason::Tighten,
            true,
            Some(100),
            101,
            6,
        ));
        assert!(!should_defer_gear_change(
            4,
            8,
            Reason::Tighten,
            false,
            Some(100),
            101,
            0,
        ));
    }

    #[test]
    fn 稳定期配置零到六十秒均生效() {
        let mut disabled = Decision {
            should_write: true,
            gear: 0,
            curr_ua: 6_000_000,
            release: false,
            reason: Reason::PowerLimit,
            phase: hyperpower_core::state::Phase::Normal,
            power_cap_ua: Some(6_000_000),
        };
        let mut until = 0;
        apply_power_settle(&mut disabled, Some(3_000_000), 100, 0, &mut until);
        assert_eq!(until, 100, "0秒应关闭稳定期");
        assert_eq!(disabled.curr_ua, 6_000_000, "关闭稳定期时采用新目标");

        let mut first = Decision {
            curr_ua: 6_000_000,
            power_cap_ua: Some(6_000_000),
            ..disabled.clone()
        };
        apply_power_settle(&mut first, Some(3_000_000), 100, 60, &mut until);
        assert_eq!(until, 160, "60秒配置应保持完整时长");
        assert_eq!(first.curr_ua, 6_000_000, "新目标首拍允许应用");

        let mut during = Decision {
            curr_ua: 7_000_000,
            power_cap_ua: Some(7_000_000),
            ..disabled
        };
        apply_power_settle(&mut during, Some(6_000_000), 101, 60, &mut until);
        assert_eq!(during.curr_ua, 6_000_000, "稳定期内沿用上一拍目标");
        assert_eq!(during.power_cap_ua, Some(6_000_000));
    }

    #[test]
    fn addon全局门禁覆盖关闭观测未检测和非法配置() {
        assert!(Engine::addon_tick_allowed(true, false, true, true));
        assert!(
            !Engine::addon_tick_allowed(false, false, true, true),
            "模块关闭时不运行"
        );
        assert!(
            !Engine::addon_tick_allowed(true, true, true, true),
            "observe_only 时不运行"
        );
        assert!(
            !Engine::addon_tick_allowed(true, false, false, true),
            "未检测时不运行"
        );
        assert!(
            !Engine::addon_tick_allowed(true, false, true, false),
            "配置非法时不运行"
        );
    }

    #[test]
    fn 下一拍状态跟随决策() {
        let prev = State::default();
        let sample = Sample {
            temp_c: 44.0,
            virt_c: None,
            current_ua: 1_000_000,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: true,
            gear: 12,
            curr_ua: 500_000,
            release: false,
            reason: Reason::Tighten,
            phase: hyperpower_core::state::Phase::Tightening,
            power_cap_ua: None,
        };
        let next = next_state_test(&prev, &sample, &d, 43.0);
        assert_eq!(next.gear, 12);
        assert_eq!(next.curr_ua, 500_000);
        assert!(next.tightening);
        assert_eq!(next.peak_c, Some(44.0));
        assert!(next.over_temp_s > 0);
    }

    // ────────────────────────────────────────────────────────────
    //  超温秒数的阈值必须跟随配置和传感器选择
    //
    //  真机踩过的坑：这里曾硬编码 43.0，于是当用户把阈值设成 38 时，
    //  40.5℃ 的温度永远累加不到 delay_s，**永远卡在延迟门禁、永不收紧**。
    // ────────────────────────────────────────────────────────────

    #[test]
    fn 超温秒数阈值低于四十三时仍能累加() {
        let prev = State::default();
        let sample = Sample {
            temp_c: 40.5, // 高于 38 的配置阈值，但低于旧的硬编码 43
            virt_c: None,
            current_ua: 5_000_000,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: false,
            gear: 0,
            curr_ua: 5_000_000,
            release: false,
            reason: Reason::DelayPending,
            phase: hyperpower_core::state::Phase::Normal,
            power_cap_ua: None,
        };

        // 配置阈值 38 ⇒ 40.5 属于"超温"，本次模拟经过1秒
        let next = next_state_test(&prev, &sample, &d, 38.0);
        assert_eq!(
            next.over_temp_s, 1,
            "阈值 38 时 40.5℃ 应被累计为1秒超温（否则永远触发不了收紧）"
        );

        // 配置阈值 45 ⇒ 40.5 不超温，不应累计
        let next = next_state_test(&prev, &sample, &d, 45.0);
        assert_eq!(next.over_temp_s, 0, "阈值 45 时 40.5℃ 不算超温");
    }

    #[test]
    fn 超温秒数阈值高于四十三时不会提前累加() {
        let prev = State::default();
        let sample = Sample {
            temp_c: 44.0, // 高于旧硬编码的 43，但低于配置的 45
            virt_c: None,
            current_ua: 5_000_000,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: false,
            gear: 0,
            curr_ua: 5_000_000,
            release: false,
            reason: Reason::DelayPending,
            phase: hyperpower_core::state::Phase::Normal,
            power_cap_ua: None,
        };
        let next = next_state_test(&prev, &sample, &d, 45.0);
        assert_eq!(
            next.over_temp_s, 0,
            "阈值 45 时 44℃ 不应累计（否则实际延迟会短于配置）"
        );
    }

    #[test]
    fn 超温累计使用所选传感器并按实际秒数() {
        let prev = State::default();
        let sample = Sample {
            temp_c: 40.0,
            virt_c: Some(44.0),
            current_ua: 5_000_000,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: false,
            gear: 0,
            curr_ua: 5_000_000,
            release: false,
            reason: Reason::DelayPending,
            phase: hyperpower_core::state::Phase::Normal,
            power_cap_ua: None,
        };
        let virt = next_state(&prev, &sample, &d, 43.0, SensorSource::Virt, 3, false);
        assert_eq!(virt.over_temp_s, 3, "虚拟传感器超过阈值3秒应累计3秒");
        assert_eq!(virt.gear, prev.gear, "未应用写入不得覆盖档位状态");

        let cell = next_state(&prev, &sample, &d, 43.0, SensorSource::Cell, 3, false);
        assert_eq!(cell.over_temp_s, 0, "Cell温度低于阈值，不应累计");
    }

    #[test]
    fn 写入失败时保留上次已应用的控制目标() {
        let prev = State {
            gear: 3,
            curr_ua: 5_000_000,
            power_cap_ua: Some(4_000_000),
            ..State::default()
        };
        let sample = Sample {
            temp_c: 50.0,
            virt_c: None,
            current_ua: 5_000_000,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: true,
            gear: 15,
            curr_ua: 700_000,
            release: false,
            reason: Reason::HardProtect,
            phase: hyperpower_core::state::Phase::HardProtect,
            power_cap_ua: Some(1_000_000),
        };
        let next = next_state(&prev, &sample, &d, 43.0, SensorSource::Cell, 3, false);
        assert_eq!(next.gear, prev.gear);
        assert_eq!(next.curr_ua, prev.curr_ua);
        assert_eq!(next.power_cap_ua, prev.power_cap_ua);
    }

    #[test]
    fn 未收紧时不记峰值() {
        let prev = State::default();
        let sample = Sample {
            temp_c: 30.0,
            virt_c: None,
            current_ua: 0,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Charging,
        };
        let d = Decision {
            should_write: true,
            gear: 0,
            curr_ua: 18_400_000,
            release: false,
            reason: Reason::Normal,
            phase: hyperpower_core::state::Phase::Normal,
            power_cap_ua: None,
        };
        let next = next_state_test(&prev, &sample, &d, 43.0);
        assert_eq!(next.peak_c, None, "非收紧期不该有峰值");
        assert_eq!(next.over_temp_s, 0);
    }

    #[test]
    fn 未充电时超温秒数归零() {
        let prev = State {
            over_temp_s: 10,
            ..State::default()
        };
        let sample = Sample {
            temp_c: 50.0,
            virt_c: None,
            current_ua: 0,
            voltage_uv: 4_000_000,
            soc: 50,
            status: hyperpower_core::ChargingStatus::Discharging,
        };
        let d = Decision {
            should_write: true,
            gear: 0,
            curr_ua: 18_400_000,
            release: true,
            reason: Reason::NotCharging,
            phase: hyperpower_core::state::Phase::Idle,
            power_cap_ua: None,
        };
        assert_eq!(next_state_test(&prev, &sample, &d, 43.0).over_temp_s, 0);
    }

    #[test]
    fn 观测模块可用性判断() {
        let nodes = Nodes::default();
        assert!(!nodes.can_control(), "空节点集不可控制");
        assert!(!nodes.can_observe(), "空节点集不可观测");
        assert!(!nodes.can_limit_soc(), "空节点集不支持 SOC 上限");
        assert_eq!(nodes.missing_required().len(), 4, "应报出 4 项必需节点缺失");
    }

    // ============================================================
    //  端到端：假节点树上的完整链路
    //
    //  这一组测试跑的是"真代码 + 假文件"，覆盖：
    //    运行期节点探测 → 档位表解析 → 采样 → 决策 → 钳位 → 写入 → 回读
    //  因此不需要真机、不需要 root，在任意平台（含 Windows）都能跑。
    //
    //  ⚠️ 必须**串行执行**：`HYPERPOWER_SYSFS_ROOT` 是进程级环境变量，
    //     并行跑会让几个测试互相覆盖对方的假节点树
    //     （cargo test 默认多线程）。因此用一把互斥锁把整组锁起来。
    // ============================================================

    /// 端到端测试的串行锁
    static E2E_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 持锁运行，并保证退出时清掉环境变量（含 panic 路径）
    fn with_fake_root<T>(root: &std::path::Path, f: impl FnOnce() -> T) -> T {
        let _guard = E2E_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("HYPERPOWER_SYSFS_ROOT", root);

        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                std::env::remove_var("HYPERPOWER_SYSFS_ROOT");
            }
        }
        let _cleanup = Cleanup;

        f()
    }

    /// 一棵可控的假节点树
    struct FakeSysfs {
        root: std::path::PathBuf,
    }

    impl FakeSysfs {
        /// 造出与真机同构的节点树（路径与 `sysfs.rs` 的候选表一致）
        fn new(tag: &str) -> Self {
            let mut root = std::env::temp_dir();
            root.push(format!("hyperpower_e2e_{tag}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);

            let dirs = [
                // 温控控制节点组（必须同目录）
                "sys/class/xm_power/charger/charger_thermal",
                // SOC 上限节点（独立目录）
                "sys/class/xm_power/charger/smart_charge",
                // 电池观测
                "sys/class/power_supply/battery",
                // 供电来源（写探门禁会读 `weak`）
                "sys/class/power_supply/usb",
                // 电荷泵温度（温度门控用）
                "sys/class/xm_power/cp_master",
                // 档位表（设备树）
                "sys/firmware/devicetree/base/soc/mca_charger_thermal",
                // 场景
                "sys/class/thermal/thermal_message",
            ];
            for d in dirs {
                std::fs::create_dir_all(root.join(d)).unwrap();
            }

            let s = Self { root };
            // 初始状态：未限速、充电中、温度 30℃
            s.write(
                "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit",
                "0",
            );
            s.write(
                "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
                "18400000",
            );
            s.write(
                "sys/class/xm_power/charger/charger_thermal/wired_chg_curr2",
                "18400000",
            );
            s.write(
                "sys/class/xm_power/charger/charger_thermal/wired_thermal_remove",
                "0",
            );
            s.write("sys/class/xm_power/charger/smart_charge/smart_chg", "80");
            s.write("sys/class/xm_power/charger/smart_charge/soc_limit", "80");
            s.write("sys/class/power_supply/battery/temp", "300");
            s.write("sys/class/xm_power/cp_master/tdie", "400");
            s.write("sys/class/power_supply/battery/status", "Charging");
            s.write("sys/class/power_supply/battery/capacity", "50");
            s.write("sys/class/power_supply/battery/current_now", "2000000");
            s.write("sys/class/power_supply/battery/voltage_now", "4000000");
            // 供电来源：默认**非弱充**（写探门禁会读 `weak`）
            //
            // `PowerSource::read` 的弱充判据：协议读不到时看 `usb/type`，
            // `USB` / `Unknown` / 缺失都算弱充。这里写 `USB_PD` 表示正常充电器，
            // 需要验证弱充行为的测试自行改回 `USB`。
            s.write("sys/class/power_supply/usb/type", "USB_PD");
            s.write("sys/class/thermal/thermal_message/sconfig", "0");
            s.write_gear_table();
            s
        }

        fn path(&self, rel: &str) -> std::path::PathBuf {
            self.root.join(rel)
        }

        fn write(&self, rel: &str, value: &str) {
            std::fs::write(self.path(rel), value.as_bytes()).unwrap();
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.path(rel))
                .unwrap()
                .trim()
                .to_string()
        }

        /// 造一张 15 档的档位表（每档 10 个 32 位大端整数，第 5 个字段为电流上限 mA）
        fn write_gear_table(&self) {
            const LIMITS_MA: [u32; 15] = [
                13500, 11000, 9000, 8000, 7000, 6000, 5000, 4000, 3500, 3000, 2500, 2000, 1500,
                1000, 500,
            ];
            let mut bytes = Vec::new();
            for ma in LIMITS_MA {
                for field in 0..10usize {
                    let v = if field == 4 { ma } else { 0 };
                    bytes.extend_from_slice(&v.to_be_bytes());
                }
            }
            std::fs::write(
                self.path("sys/firmware/devicetree/base/soc/mca_charger_thermal/wired_thermal"),
                bytes,
            )
            .unwrap();
        }
    }

    impl Drop for FakeSysfs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// 在假节点树上组装引擎
    ///
    /// ⚠️ 调用方必须已持有 [`E2E_LOCK`]（内部通过 [`with_fake_root`] 保证）。
    fn engine_on(fake: &FakeSysfs) -> Engine {
        engine_on_with_curr(fake, None)
    }

    /// 构造引擎，可指定档案里的**电流能力上限**（μA）
    ///
    /// `None` = 用通用档案的默认值（`CURR_MAX_UA`）。
    ///
    /// # 为什么需要可调（2026-10-20）
    ///
    /// 真机（标准 `power_supply` 机型）上档案的 `current.max_ua` 只有
    /// **6A**（`constant_charge_current` 的默认值），而驱动实际允许 12A+。
    /// "只放宽不收紧"这条行为**只有在 `driven > 档案值` 时才看得出来** ——
    /// 用默认的 30A 档案测不出来。
    fn engine_on_with_curr(fake: &FakeSysfs, curr_max: Option<i32>) -> Engine {
        let nodes = Nodes::detect(None);
        let (table, _path) = GearTable::detect().expect("假档位表应当可解析");

        let events = EventLog::new(fake.path("events.jsonl"), 512);
        let snapshot = SnapshotWriter::new(fake.path("runtime.json"));

        let cfg = ConfigStore::load(fake.path("config.json"));

        // ⚠️ 标记"已检测"
        //
        // 决策层的门禁 0 会拒绝一切"未检测"状态的写入（用户要求：
        // 未跑检测不得有任何控制行为）。这些 E2E 测试要验证的是
        // **检测之后**的控制逻辑，因此必须把测试档案标为已检测。
        //
        // 专门验证门禁本身的测试见 `端到端_未检测时零写入`。
        let mut p = crate::profile_io::generic_profile(Default::default());
        p.capabilities.detected = true;
        if let Some(c) = curr_max {
            p.capabilities.current.max_ua = c;
        }
        let profile = hyperpower_ipc::device::EffectiveProfile {
            profile: p,
            source: hyperpower_ipc::device::ProfileSource::Generic,
        };

        let (slots, _) = hyperpower_addons::registry::build_all(cfg.raw());
        let addons = hyperpower_addons::runner::AddonRunner::new(slots);

        Engine::new(EngineInit {
            cfg,
            profile,
            nodes,
            gear_table: Some(table),
            addons,
            events,
            snapshot,
            history_path: fake.path("history.json"),
            history_draft_path: fake.path("history.current.jsonl"),
            night_state_path: fake.path("night.json"),
            now_s: 1000,
        })
    }

    #[test]
    fn 端到端_运行期探测能命中假节点树() {
        let fake = FakeSysfs::new("detect");
        with_fake_root(&fake.root, || {
            let nodes = Nodes::detect(None);
            assert!(nodes.can_control(), "档位与电流节点应被探测到");
            assert!(nodes.can_observe(), "电池观测节点应被探测到");
            assert!(nodes.can_limit_soc(), "SOC 上限节点应被探测到");
            assert!(nodes.missing_required().is_empty());

            // SOC 读取节点应取"控制节点同目录"的 soc_limit
            let read = nodes
                .soc_read
                .as_ref()
                .map(crate::sysfs::Node::path_str)
                .unwrap_or_default();
            assert!(
                read.ends_with("smart_charge/soc_limit"),
                "读取节点应取同目录的 soc_limit，实得 {read}"
            );

            // 档位数由表长度决定（此处 15），且最大功率档位是电流上限最大者
            let (table, _) = GearTable::detect().unwrap();
            assert_eq!(table.len(), 15);
            assert_eq!(table.max_power_gear(), Some(0));
            assert_eq!(table.current_limit_ua(0), Some(13_500_000));
        });
    }

    /// 标准 `power_supply` 框架的假节点树（2026-10-19 真机那一类）
    ///
    /// 与 [`FakeSysfs`] 的关键区别：**没有** `xm_power` 封装层，
    /// **没有**档位表，**没有** `soc_limit`。全部能力都由电池节点自己提供：
    ///
    /// | 能力 | 节点 |
    /// |---|---|
    /// | 档位 | `battery/charge_control_limit`（0~16） |
    /// | 档位上限 | `battery/charge_control_limit_max` |
    /// | 电流 | `battery/constant_charge_current`（μA） |
    /// | SOC 上限 | `battery/charge_control_end_threshold`（百分比） |
    fn make_standard_power_supply_tree(tag: &str) -> std::path::PathBuf {
        let mut root = std::env::temp_dir();
        root.push(format!("hyperpower_std_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        const DIR: &str = "sys/class/power_supply/battery";
        std::fs::create_dir_all(root.join(DIR)).unwrap();
        let w = |name: &str, v: &str| {
            std::fs::write(root.join(format!("{DIR}/{name}")), v.as_bytes()).unwrap();
        };
        w("charge_control_limit", "0");
        w("charge_control_limit_max", "16");
        w("constant_charge_current", "18400000");
        w("constant_charge_current_max", "18400000");
        w("charge_control_end_threshold", "100");
        w("temp", "300");
        w("status", "Charging");
        w("capacity", "50");
        w("current_now", "2000000");
        w("voltage_now", "4000000");
        root
    }

    /// 标准框架的节点必须被认作"可控制 / 可限制 SOC"
    ///
    /// # 这一条守的是 2026-10-19 的两个改动
    ///
    /// | # | 曾经的问题 | 表现 |
    /// |---|---|---|
    /// | 1 | 控制节点组只认 `wired_ctrl_limit` / `wired_chg_curr` | 标准框架机型整个"控速节点不可用"，档位/电流全测不到 |
    /// | 2 | `soc_read` 无条件拼同目录的 `soc_limit` | 拿到一条**不存在的路径**；`ctl nodes` 显示已映射，实际每次读都失败 |
    #[test]
    fn 标准power_supply框架的节点也能被探测到() {
        let root = make_standard_power_supply_tree("nodes");
        with_fake_root(&root, || {
            let nodes = Nodes::detect(None);

            assert!(
                nodes.can_control(),
                "标准框架的 charge_control_limit / constant_charge_current 应被认作控制节点组"
            );
            assert!(
                nodes
                    .ctrl
                    .as_ref()
                    .is_some_and(|n| n.path_str().ends_with("charge_control_limit")),
                "档位节点应命中 charge_control_limit"
            );
            assert!(
                nodes
                    .curr
                    .as_ref()
                    .is_some_and(|n| n.path_str().ends_with("constant_charge_current")),
                "电流节点应命中 constant_charge_current"
            );

            // SOC 上限：标准接口下**控制节点自己就是生效值**
            assert!(nodes.can_limit_soc(), "标准框架应判定为支持 SOC 上限");
            let read = nodes
                .soc_read
                .as_ref()
                .map(crate::sysfs::Node::path_str)
                .unwrap_or_default();
            assert!(
                read.ends_with("charge_control_end_threshold"),
                "标准框架的生效值节点应是控制节点自身（而不是不存在的 soc_limit），实得 {read}"
            );
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 小米 17T / chagall：机身温度在 `usb/board_temp`，不在 battery 下
    ///
    /// 真机只读 dump：`/sys/class/power_supply/usb/board_temp = 43452`（毫摄氏度）。
    /// 这条测试用假节点树锁住候选表 + 单位换算，不需要真机。
    #[test]
    fn chagall_usb_board_temp_candidate_hits() {
        let root = make_standard_power_supply_tree("chagall_board");
        std::fs::create_dir_all(root.join("sys/class/power_supply/usb")).unwrap();
        std::fs::write(root.join("sys/class/power_supply/usb/board_temp"), b"43452").unwrap();
        with_fake_root(&root, || {
            let nodes = Nodes::detect(None);
            let p = nodes
                .board_temp
                .as_ref()
                .map(crate::sysfs::Node::path_str)
                .unwrap_or_default();
            assert!(
                p.ends_with("power_supply/usb/board_temp"),
                "应命中 usb/board_temp，实得 {p}"
            );
            let raw = nodes.board_temp.as_ref().unwrap().read_i64().unwrap();
            let c = crate::sysfs::board_temp_to_c(raw).unwrap();
            assert!((c - 43.452).abs() < 0.001, "实得 {c}");
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 小米 17T / chagall：硬件温度上限在标准 battery/max_life_temp
    ///
    /// 真机只读 dump：`/sys/class/power_supply/battery/max_life_temp = 58`（℃）。
    /// 用假节点树验证候选表命中，并确认不会退回 45℃ 兜底。
    #[test]
    fn chagall_battery_max_life_temp_candidate_hits() {
        let root = make_standard_power_supply_tree("chagall_max_temp");
        std::fs::write(
            root.join("sys/class/power_supply/battery/max_life_temp"),
            b"58",
        )
        .unwrap();
        with_fake_root(&root, || {
            let got = crate::detect::read_hardware_max_temp();
            assert_eq!(got.map(|(c, _)| c), Some(58.0));
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 端到端_延迟门禁期间不写节点() {
        let fake = FakeSysfs::new("delay");
        // 把温度抬到收紧阈值（默认 43.0℃）之上
        fake.write("sys/class/power_supply/battery/temp", "430");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            // delay_s 默认 5 秒：前 5 拍应当"保持现状、不写"
            for i in 0..5 {
                let rep = engine.step(1000 + i);
                assert!(rep.sampled, "第 {i} 拍应采样成功");
                assert!(!rep.wrote, "第 {i} 拍处于延迟门禁期，不该写节点");
            }
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "延迟期内档位不得被改动"
            );
        });
    }

    #[test]
    fn 端到端_超过延迟后按线性过渡收紧并双写() {
        let fake = FakeSysfs::new("tighten");
        // 44.0℃ —— 落在过渡区中点（默认 tighten=43、ramp_span=2 ⇒ 43~45）
        fake.write("sys/class/power_supply/battery/temp", "440");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            let mut wrote = false;
            for i in 0..12 {
                if engine.step(1000 + i).wrote {
                    wrote = true;
                    break;
                }
            }
            assert!(wrote, "延迟过后应当执行写入");

            // 契约：档位与电流是两层并联，**必须同时写**
            let gear = fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit");
            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            // ⚠️ 与**档案上限**比较，不能写死 18400000
            //    （测试档案的 `current.max_ua` = CURR_MAX_UA = 30000000；
            //     写死旧值会让这条断言恒真、失去意义 —— 真机踩过同类问题）
            assert_ne!(curr, "30000000", "电流层应被收紧（不能只改档位）");
            assert!(gear.parse::<u32>().is_ok(), "档位必须是整数，实得 {gear}");

            // 默认律是 `ramp`（线性过渡），44.0℃ 处于 43~45 区间的中点：
            //
            //   ratio = (44 - 43) / (45 - 43) = 0.5
            //   上限  = 30000000（测试档案的 `current.max_ua` = CURR_MAX_UA）
            //   目标  = 出厂默认 `tighten_power_w` 换算后的电流
            //         = 3 W ÷ 4.0 V = 0.75 A ⇒ 750000 μA
            //   v = 30000000 - (30000000 - 750000) × 0.5 = 15375000
            //
            // ⚠️ 此处曾断言 `5000000`（旧 `curve` 律的段值）。改成 `ramp` 后
            //    界面上「降到多少」那个滑块才真正生效 —— 见 `ControlLaw` 文档。
            //
            // ⚠️ 也曾是 `15350000` —— 那时「降到多少」是 **0.7 A** 的电流默认值。
            //    改成功率后默认值是 **3 W**，在 4.0 V 下等于 0.75 A ⇒ 结果随之变化。
            //    **这是预期的**，不是回归。
            assert_eq!(
                curr, "15375000",
                "44.0℃ 应取线性过渡的中点值（上限与目标的中间）"
            );
        });
    }

    /// 🔴 **回归守卫**：温度正常时写**本机档案上限**（不再写 30A 物理常量）
    ///
    /// # 2026-10-31 真机事故后的修正
    ///
    /// 原实现写 `CURR_MAX_UA`（30A），并依赖"驱动会钳位"这个已被
    /// `docs/02` §5.1 / `docs/03` §2C.3 更正的错误前提。真机（Xiaomi 17T）
    /// 在 1% / 3.12V 时插电，写探 30A 直接把电池拉到欠压 ⇒ 反复重启。
    ///
    /// ⇒ 写探值改为**本机档案上限**（检测得到的 `current.max_ua`）：
    ///   档案多少就写多少，不再越界。
    ///
    /// # 历史真机证据（2026-10-20，K70 Pro + 第三方 PPS 头）
    ///
    /// | 写入电流 | 驱动实际接受 | USB 电压 | 电池功率 |
    /// |---|---|---|---|
    /// | 6 A（档案值） | 6 A | 8.4 V | **23.6 W** |
    /// | 12 A | 12 A | 16.8 V | 31.3 W |
    /// | 20 A | **15.95 A**（钳位） | 17.4 V | **50.3 W** |
    ///
    /// 但"钳位"本身存疑（见上），因此现在**不依赖**钳位：
    /// 档案上限是多少就写多少，驱动若钳位则读到钳位值。
    #[test]
    fn 端到端_温度正常时写档案上限() {
        let fake = FakeSysfs::new("relax_only");

        with_fake_root(&fake.root, || {
            // 档案里只有 6A（那只是个默认值）
            let mut engine = engine_on_with_curr(&fake, Some(6_000_000));

            let rep = engine.step(1000);
            assert!(rep.sampled, "应采样成功");

            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(
                curr, "6000000",
                "写探应写本机档案上限（6A），不能再写 30A 物理常量 —— \
                 2026-10-31 真机在 1% / 3.12V 时因写 30A 反复欠压重启"
            );
        });
    }

    /// 学到的上限会被记住，后续不再反复写探
    ///
    /// 假节点树没有真实驱动，写入即生效，所以读回就是档案值
    /// —— 这正好用来验证"学到之后走学到的值"这条路径不再变。
    #[test]
    fn 端到端_学到上限后保持一致() {
        let fake = FakeSysfs::new("learned");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(6_000_000));

            engine.step(1000);
            let first = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(first, "6000000");

            // 再跑几拍：不应被改回别的值
            for i in 1..4 {
                engine.step(1000 + i);
            }
            let later = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(later, "6000000", "学到的上限必须保持");
        });
    }

    /// 🔴 2026-10-31 真机事故回归：**高温不写探**
    ///
    /// 真机 Xiaomi 17T：电池 45.2℃ ≥ `hardware_max_c`（兜底 45.0℃）时
    /// 插电，写探 30A 与硬保护同时发生，插电 3 秒后卡死重启。
    ///
    /// 写探在 45.2℃ 必须被温度门禁拦住（阈值 = `hardware_max_c - 2℃`），
    /// 只保留硬保护的电流收紧。
    #[test]
    fn 端到端_高温不写探() {
        let fake = FakeSysfs::new("probe_hot");
        fake.write("sys/class/power_supply/battery/temp", "452"); // 45.2℃

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            let rep = engine.step(1000);
            assert!(rep.wrote, "硬保护仍应动作");

            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(
                curr, "750000",
                "45.2℃ 不能写探（旧版会先写 30A）；只允许硬保护收紧到 3W÷4V=0.75A"
            );
            assert!(
                engine.learned_curr_max.is_none(),
                "高温下不应学习到能力上限（驱动本来就在压流，学到的是假值）"
            );
        });
    }

    /// 🔴 2026-10-31 真机事故回归：**低电量零写入**
    ///
    /// 真机电池 1% / 3.12V 时插电，旧版仍写 release（22A）与硬保护，
    /// 反复欠压重启。低电量时一个节点都不许写。
    #[test]
    fn 端到端_低电量零写入() {
        let fake = FakeSysfs::new("probe_low_battery");
        fake.write("sys/class/power_supply/battery/capacity", "1");
        fake.write("sys/class/power_supply/battery/voltage_now", "3120000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            let rep = engine.step(1000);

            assert!(!rep.wrote, "低电量时必须零写入（连 release 都不能写）");
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "18400000",
                "1% / 3.12V 时电流节点必须保持原值"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "低电量时档位节点必须保持原值"
            );
        });
    }

    /// 🔴 2026-10-31 真机事故回归：**弱充电器不写探**
    ///
    /// 报告里的充电器 `protocol=Unknown / weak=true`。弱充承载不了大电流，
    /// 写探会造成"插上又断开"。门禁生效后：不写探、也不做首次放开。
    #[test]
    fn 端到端_弱充电器不写探() {
        let fake = FakeSysfs::new("probe_weak");
        // `USB` 在 `PowerSource` 的弱充判据里算弱充（电脑 USB 口）
        fake.write("sys/class/power_supply/usb/type", "USB");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            let rep = engine.step(1000);

            assert!(!rep.wrote, "弱充电器下不写探、也不放开电流");
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "18400000",
                "弱充电器下电流节点必须保持原值"
            );
            assert!(
                engine.learned_curr_max.is_none(),
                "弱充电器不应学习能力上限"
            );
        });
    }

    #[test]
    fn release电流上限合并档案值与学习值() {
        let fake = FakeSysfs::new("release_learned_curr");
        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(6_000_000));
            assert_eq!(engine.release_curr_ua(), 6_000_000);

            engine.learned_curr_max = Some(12_300_000);
            assert_eq!(
                engine.release_curr_ua(),
                12_300_000,
                "交回官方应使用本场写探确认过的能力上限"
            );
        });
    }

    /// 🔴 2026-10-31：首次放开写**档案上限**，不写 30A 物理常量
    ///
    /// 旧实现每次从"非充电"回到"充电"都会 `release_control(gear_open, CURR_MAX_UA)`，
    /// 在档案 22A 的机型上写 30A —— 与写探一样是越界写入。
    #[test]
    fn 端到端_首次放开写档案上限() {
        let fake = FakeSysfs::new("open_profile_curr");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(22_000_000));
            // 跳过写探：直接给到档案上限，模拟"已学到"
            engine.learned_curr_max = Some(22_000_000);

            let rep = engine.step(1000);
            assert!(rep.wrote, "温度正常时应放开电流");

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "22000000",
                "首次放开必须写档案上限（22A），不能写 30A 物理常量"
            );
        });
    }

    /// 🔴 **回归守卫**：已放开之后，值一致就**绝不重复写**
    ///
    /// # 真机踩坑（2026-10-20，K70 Pro）
    ///
    /// 上一版每拍都按"值不同就写"处理，而电量接近上限时驱动会**自己**
    /// 小幅调整 `constant_charge_current`（实测 6.0 / 7.5 / 12.3 A 之间变）
    /// —— 模块跟着追，就变成每 3 秒写一次，每次都触发充电协商重置。
    ///
    /// 真机现象：
    ///
    /// - `curr_limit` 在 6.00 / 7.50 / 12.30 A 之间跳
    /// - USB 电压在 5 V / 9 V / 15 V / 17 V 之间跳
    /// - 电池电流在 ±0.1 A 抖动（甚至倒流）
    ///
    /// ⇒ 放开一次之后就不再碰电流节点，让驱动自己管。
    #[test]
    fn 端到端_已放开后不再重复写() {
        let fake = FakeSysfs::new("opened");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(6_000_000));

            // 模拟"已放开 + 已学到真机实测的 12.3A"
            engine.learned_curr_max = Some(12_300_000);
            engine.curr_opened = true;
            fake.write(
                "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
                "12300000",
            );

            // 多跑几拍：任何一次重写都会触发协商重置
            for i in 0..5 {
                engine.step(1000 + i);
                assert_eq!(
                    fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                    "12300000",
                    "第 {i} 拍：已放开后不该再写电流节点"
                );
            }
        });
    }

    /// 🔴 **回归守卫**：电流已放开后，官方收紧的**档位**仍必须每拍压制
    ///
    /// # 真机报告（2026-10-22）
    ///
    /// 用户：极速模式、电池 **41℃**、亮屏充电功率**只有十几瓦**。
    ///
    /// 链路（全部有实测依据）：
    ///
    /// | 步骤 | 事实 | 依据 |
    /// |---|---|---|
    /// | ① | 极速模式 `target_power_w = 70`，低功率时闭环把电流放宽到上限 ⇒ `need_limit = false` ⇒ `curr_opened = true` | `apply()` 的放开分支 |
    /// | ② | 旧实现该分支直接 `Ok(())` —— **电流与档位一起撒手** | 本提交前 |
    /// | ③ | 官方 `MONITOR-BAT` 在 **40.5℃** 竞争写档位 **14** | `docs/03` §2C.2 |
    /// | ④ | 档位 14/15 把电荷泵 4:1 切成 2:1，功率 **44W → 1.9W** | `docs/03` §2A.3 |
    /// | ⑤ | 模块不再纠正 ⇒ 快充被官方切断，只剩十几瓦 | ①+②+③+④ |
    ///
    /// ⇒ 修复后：电流仍不碰（避免每 3 秒协商重置），但档位每拍检查，
    ///   被官方写严就写回本机最松档。
    #[test]
    fn 端到端_已放开后仍压制官方收紧的档位() {
        const CTRL: &str = "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit";
        const CURR: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";

        let fake = FakeSysfs::new("gear_suppress");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(12_300_000));

            // 模拟"电流已放开 + 已学到 12.3A"
            engine.learned_curr_max = Some(12_300_000);
            engine.curr_opened = true;
            fake.write(CURR, "12300000");

            // 温度 30℃（默认配置收紧线 43℃）⇒ 本拍应为 Normal 放行
            // 官方 MONITOR-BAT 在 40.5℃ 已把档位竞争写成 14
            fake.write(CTRL, "14");

            engine.step(1000);

            assert_eq!(
                fake.read(CTRL),
                "0",
                "官方收紧的档位必须被写回本机最松档（gear_open=0）"
            );
            assert_eq!(
                fake.read(CURR),
                "12300000",
                "电流已放开时仍不应碰电流节点（避免触发协商重置）"
            );
        });
    }

    /// 🔴 **回归守卫**：电流已放开后，官方把电流**明显压低**时必须写回
    ///
    /// # 真机实测（2026-10-22，10.0.0.18 / myron）
    ///
    /// 档位已修好（`wired_ctrl_limit = 0`），但官方 `mca_strategy_buckchg`
    /// **每 2 秒**把 `wired_chg_curr` 写成 3~5 A（`SIC-BAT` 40~42.2℃ 档
    /// 上限 5 A），模块 `curr_opened = true` 不写电流 ⇒ 功率锁在 18 W。
    ///
    /// ⇒ 被压到目标 90% 以下时必须写回目标电流（`Nodes::ensure_curr`）。
    #[test]
    fn 端到端_已放开后写回被官方压低的电流() {
        const CURR: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";
        const CURR2: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr2";

        let fake = FakeSysfs::new("curr_repress");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(30_000_000));
            engine.learned_curr_max = Some(30_000_000);
            engine.curr_opened = true;

            // 官方把电流压到 5A（远低于 30A 的 90% = 27A）
            fake.write(CURR, "5000000");
            fake.write(CURR2, "5000000");

            engine.step(1000);

            assert_eq!(fake.read(CURR), "30000000", "被压到 5A 必须写回 30A");
            assert_eq!(fake.read(CURR2), "30000000", "curr2 也要写回 30A");
        });
    }

    /// 驱动小幅自适应（≥ 目标 90%）**不追写**，避免协商重置
    ///
    /// 2026-10-20 K70 Pro 真机教训：电量接近上限时驱动会在
    /// 6.0 / 7.5 / 12.3 A 之间自己调，追着写会每 3 秒触发协商重置。
    #[test]
    fn 端到端_电流小幅自适应不追写() {
        const CURR: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";
        const CURR2: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr2";

        let fake = FakeSysfs::new("curr_deadband");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(30_000_000));
            engine.learned_curr_max = Some(30_000_000);
            engine.curr_opened = true;

            // 96.7% ≥ 90% ⇒ 视为驱动自适应，不写
            fake.write(CURR, "29000000");
            fake.write(CURR2, "29000000");

            engine.step(1000);

            assert_eq!(fake.read(CURR), "29000000", "90% 以内不该追写");
            assert_eq!(fake.read(CURR2), "29000000", "curr2 同样不该追写");
        });
    }

    /// 用户定稿（2026-10-22）：电池 < 硬件保护温度时**全程压制**，
    /// 无视电荷泵温度；达到/超过硬件保护温度才交给官方。
    ///
    /// 测试档案的 `hardware_max_c = 45℃`。
    #[test]
    fn 端到端_低于硬件保护温度全程压制_无视电荷泵() {
        const CTRL: &str = "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit";
        const CURR: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";

        let fake = FakeSysfs::new("temp_gate_cell");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(18_400_000));
            engine.learned_curr_max = Some(18_400_000);
            engine.curr_opened = true;

            // 电池 42℃（< 45℃ 硬件保护），电荷泵 55℃：仍要压制
            fake.write("sys/class/power_supply/battery/temp", "420");
            fake.write("sys/class/xm_power/cp_master/tdie", "550");
            fake.write(CURR, "5000000");
            fake.write(CTRL, "15");

            engine.step(1000);

            assert_eq!(fake.read(CURR), "18400000", "低于硬件保护温度应写回电流");
            assert_eq!(fake.read(CTRL), "0", "低于硬件保护温度应写回档位");
        });
    }

    /// 电荷泵温度再高，只要电池 < 硬件保护温度，仍然压制
    #[test]
    fn 端到端_电荷泵高温仍压制() {
        const CTRL: &str = "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit";
        const CURR: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";

        let fake = FakeSysfs::new("temp_gate_cp");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on_with_curr(&fake, Some(18_400_000));
            engine.learned_curr_max = Some(18_400_000);
            engine.curr_opened = true;

            // 电荷泵 70℃ 也不看：电池 30℃ < 45℃ ⇒ 仍写回
            fake.write("sys/class/xm_power/cp_master/tdie", "700");
            fake.write("sys/class/power_supply/battery/temp", "300");
            fake.write(CURR, "5000000");
            fake.write(CTRL, "15");

            engine.step(1000);

            assert_eq!(fake.read(CURR), "18400000", "电荷泵高温仍应写回电流");
            assert_eq!(fake.read(CTRL), "0", "电荷泵高温仍应写回档位");
        });
    }

    #[test]
    fn 端到端_硬保护收紧到最紧档() {
        let fake = FakeSysfs::new("hard");
        // 45.0℃ = 模块硬上限
        fake.write("sys/class/power_supply/battery/temp", "450");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 档位上限必须来自**本机实测**，硬保护才允许写档位
            // （2026-10-31：检测失败时 gear_safe=30 是硬编码兜底，不允许写）
            engine.profile.profile.capabilities.sources.gear_max =
                hyperpower_ipc::device::ValueSource::Node;
            let rep = engine.step(1000);
            assert!(rep.wrote, "达硬上限应立即动作（不受延迟门禁影响）");

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "15",
                "应使用档案里的最紧档位"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                // 出厂默认 `tighten_power_w = 3` W ÷ 4.0 V（测试档案电压）= 0.75 A
                "750000",
                "应使用「降到多少」换算出的电流（3 W ÷ 4.0 V = 0.75 A）"
            );
        });
    }

    /// 🔴 **2026-10-31 真机事故回归**：档位上限来源不可信时，硬保护**不写档位**
    ///
    /// 真机（Xiaomi 17T）检测失败 ⇒ `gear.max = gear.safe = 30`（硬编码兜底），
    /// 而驱动不做范围校验（`docs/02` §5.1 / `docs/03` §2C.3）。插电 45.2℃
    /// 进入硬保护后写档位 30，属于未定义行为（疑似卡死/重启触发点）。
    ///
    /// ⇒ 档位上限不是 `ValueSource::Node` 时：只收紧电流，档位保持原值。
    #[test]
    fn 端到端_硬保护不写未验证档位() {
        let fake = FakeSysfs::new("hard_unverified");
        fake.write("sys/class/power_supply/battery/temp", "450");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 默认档案：sources 全是 Unknown（检测未成功）
            engine.profile.profile.capabilities.sources.gear_max =
                hyperpower_ipc::device::ValueSource::Default;

            let rep = engine.step(1000);
            assert!(rep.wrote, "硬保护仍应写电流");

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "档位上限来源不可信（兜底 30）时不能写档位 —— 驱动不校验范围，越界写入是未定义行为"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "750000",
                "硬保护的电流收紧必须照常执行（温度保护主通道）"
            );
        });
    }

    // ────────────────────────────────────────────────────────────
    //  快照文件的浮点必须取整（真机踩坑回归测试）
    //
    //  真机落盘的原始内容：
    //    "power_w": 3.582210063934326,
    //    "temp_c": 32.29999923706055
    //
    //  根因：`ctl status` 走了 `observability::round_json`，
    //  而 `snapshot_json`（写 runtime.json 的那条路）**漏了** ——
    //  同一份数据两条输出路径、只修了一条。
    // ────────────────────────────────────────────────────────────

    /// 快照里的温度/功率不得带浮点长尾
    #[test]
    fn 快照浮点已取整() {
        let fake = FakeSysfs::new("snap_round");
        fake.write("sys/class/power_supply/battery/temp", "323");
        fake.write("sys/class/power_supply/battery/current_now", "-11082000");
        fake.write("sys/class/power_supply/battery/voltage_now", "3234000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.step(1000);
            let snap = engine.snapshot_json(1000);

            let t = snap["battery"]["temp_c"].as_f64().unwrap_or_default();
            // 32.3 的 f32 展开是 32.29999923706055 ⇒ 取整后必须**恰好**是 32.3
            assert_eq!(
                t, 32.3,
                "温度应取整到 0.1℃，实得 {t}（未取整时会带 23706055 尾巴）"
            );

            let p = snap["battery"]["power_w"].as_f64().unwrap_or_default();
            // 小数位不得超过 2 位（`p * 100` 必须接近整数）
            let scaled = p * 100.0;
            assert!(
                (scaled - scaled.round()).abs() < 1e-6,
                "功率应取整到 0.01W，实得 {p}"
            );

            // 反向断言：JSON 文本里不得出现长尾数字
            let text = snap.to_string();
            assert!(
                !text.contains("29999923706055"),
                "快照文本里仍出现 f32 长尾：{text}"
            );
        });
    }

    // ────────────────────────────────────────────────────────────
    //  配置温度源/阈值与真实秒数必须贯穿到闭环（真机踩坑回归测试）
    //
    //  真机现象：把收紧阈值设成 38℃ 后，温度稳定在 40.5℃（已超阈值），
    //  模块却始终停在 normal 一动不动。
    //
    //  根因：延迟门禁曾使用硬编码阈值；修正后按所选传感器与实时时钟累计。
    // ────────────────────────────────────────────────────────────

    #[test]
    fn 端到端_低于四十三度的阈值仍然会触发收紧() {
        let fake = FakeSysfs::new("low_threshold");
        // 40.5℃：高于 38 的配置阈值，但**低于**旧的硬编码 43
        fake.write("sys/class/power_supply/battery/temp", "405");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine
                .cfg
                .set_batch(&[
                    ("thermal.tighten_temp".into(), "38".into()),
                    ("thermal.relax_temp".into(), "37".into()),
                ])
                .expect("38/37 组合应合法");

            // 跑到超过 delay_s（默认 5）+ 余量
            let mut wrote = false;
            for i in 0..12 {
                if engine.step(1000 + i).wrote {
                    wrote = true;
                    break;
                }
            }

            assert!(
                wrote,
                "阈值 38℃ 而温度 40.5℃ —— 必须触发收紧（真机曾在同一场景下永久卡住）"
            );

            // 38℃ 落在曲线「t_max=38.0 → 18_400_000」那一段
            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_ne!(
                curr, "18400000",
                "闭环应当真的改变电流，而不只是写了个相同的值"
            );
        });
    }

    #[test]
    fn 端到端_高于四十三度的阈值不会过早收紧() {
        let fake = FakeSysfs::new("high_threshold");
        // 44.0℃：高于旧硬编码的 43，但**低于**配置的 45
        fake.write("sys/class/power_supply/battery/temp", "440");
        // 先把电流节点设成一个"收紧态"值，便于观察它是否被改回放开值
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            "1000000",
        );

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine
                .cfg
                .set_batch(&[
                    ("thermal.tighten_temp".into(), "45".into()),
                    ("thermal.relax_temp".into(), "44".into()),
                ])
                .expect("45/44 组合应合法");

            for i in 0..8 {
                let rep = engine.step(1000 + i);
                assert_eq!(
                    rep.reason,
                    Some(Reason::Normal),
                    "第 {i} 拍：44℃ 未达阈值 45℃，应判为「正常放行」而非收紧"
                );
            }

            // ⚠️ normal 状态**仍会写**（契约要求周期写回以抵抗系统覆盖），
            //    但写的是**放开值**，而不是曲线里的收紧值。
            //    44℃ 若被误判为"超温"，曲线段 t_max=44 会给出 2_500_000。
            assert_ne!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "2500000",
                "44℃ 不该套用曲线（那说明阈值被当成了 43）"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "未收紧时档位应保持最松（0）"
            );
        });
    }

    /// 官方 `MONITOR-BAT` 会把档位**竞争写**成更严的值（真机实测：写 0 后读回 3/7/11/14）
    ///
    /// 这类"比目标更严"的覆盖**不是**模块的写入失败：
    ///
    /// | 回读值 | 语义 | 处理 |
    /// |---|---|---|
    /// | `≥` 目标 | 不比目标松（可能被官方压得更紧） | 接受（更严对安全无害） |
    /// | `<` 目标 | 比目标松（该紧的没紧上去） | 才算失败 |
    ///
    /// 旧实现只要"不等于目标"就计一次写失败，于是官方把 0 覆盖成 3 后
    /// 连续 5 拍误判 ⇒ `release_now` ⇒ **整个充电会话交回官方**（真机事故）。
    #[test]
    fn 官方把档位覆盖得更严时不算写入失败() {
        let fake = FakeSysfs::new("gear_official_override");
        let ctrl = "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit";

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            // 第 1 拍：正常放行，模块写档位 0（最松）
            let rep = engine.step(1000);
            assert!(rep.wrote, "正常放行应当写节点");
            assert_eq!(fake.read(ctrl), "0", "档位应被写成最松档 0");

            // 模拟官方 `MONITOR-BAT` 在模块写完之后覆盖成更严的 3 档
            fake.write(ctrl, "3");

            // 之后连续 6 拍（超过 FAIL_LIMIT=5）：官方覆盖不该累计写失败
            for i in 0..6 {
                engine.step(1004 + i * 4);
            }

            assert_eq!(
                engine.write_failures, 0,
                "官方把档位压得更严不是写入失败，不该累计（实得 {}）",
                engine.write_failures
            );
            assert!(
                !engine.released,
                "不得因官方竞争写档位而交回官方（那会让整个充电会话失去温控）"
            );
        });
    }

    /// 档位回读判据：**更严通过、更松失败**
    ///
    /// 单独锁死纯函数的两个方向，避免以后又改回 `==`。
    #[test]
    fn 档位回读判据_更严通过_更松失败() {
        assert!(gear_verified(0, 0), "等于目标应通过");
        assert!(gear_verified(3, 0), "官方把最松档 0 覆盖成 3（更严）应通过");
        assert!(gear_verified(15, 3), "比目标更严应通过");
        assert!(!gear_verified(2, 3), "比目标更松必须判失败");
        assert!(
            !gear_verified(0, 15),
            "硬保护档位被放松（15 → 0）必须判失败"
        );
    }

    // ────────────────────────────────────────────────────────────
    //  负电流（真机符号约定）回归测试
    //
    //  真机实测：**充电中 `current_now` 为负数**（如 -9599000），与直觉相反。
    //  曾经 detect.rs 因 `curr <= 0` 判定失败，报"明明在充电却未实测"。
    // ────────────────────────────────────────────────────────────
    #[test]
    fn 端到端_负电流仍能算出正功率() {
        let fake = FakeSysfs::new("neg_current");
        fake.write("sys/class/power_supply/battery/temp", "390");
        fake.write("sys/class/power_supply/battery/status", "Charging");
        // 真机实测值：充电时电流为负
        fake.write("sys/class/power_supply/battery/current_now", "-9599000");
        fake.write("sys/class/power_supply/battery/voltage_now", "4434000");

        with_fake_root(&fake.root, || {
            let engine = engine_on(&fake);
            let out = engine.sample();
            let s = out
                .sample
                .unwrap_or_else(|| panic!("应能采样，实得错误：{:?}", out.error));

            assert_eq!(
                s.current_ua, 9_599_000,
                "电流应被规范化为**非负**大小（真机充电时原始值为负）"
            );

            let w = s.power_w();
            assert!(
                (42.0..43.0).contains(&w),
                "9.599A × 4.434V ≈ 42.6W，实得 {w}W —— 负数未取绝对值会算成负功率"
            );
        });
    }

    /// **未检测 ⇒ 零控制**
    ///
    /// 用户要求："在使用模块之前未进行测试的，不要进行任何控制行为"。
    ///
    /// # 这个测试防的是什么
    ///
    /// 未检测时档案是**兜底值**，用它控制必然出错（真机两种都踩过）：
    ///
    /// | 兜底值 | 后果 |
    /// |---|---|
    /// | 18.4A（K90PM 实测值） | 67W 机型**超限** |
    /// | 5A（保守猜测） | 用户什么都没设却被**限到约 22W** |
    ///
    /// 正确行为：**一个节点都不写**，完全交给系统原有逻辑。
    #[test]
    fn 端到端_未检测时零写入() {
        let fake = FakeSysfs::new("undetected");
        // 造一个"高温 + 充电中"的场景：若允许控制，它必然会写节点
        fake.write("sys/class/power_supply/battery/temp", "460");
        fake.write("sys/class/power_supply/battery/status", "Charging");

        with_fake_root(&fake.root, || {
            // 与 `engine_on` 相同，但**不**标 detected
            let nodes = Nodes::detect(None);
            let (table, _) = GearTable::detect().expect("假档位表应当可解析");
            let events = EventLog::new(fake.path("events.jsonl"), 512);
            let snapshot = SnapshotWriter::new(fake.path("runtime.json"));
            let cfg = ConfigStore::load(fake.path("config.json"));
            let profile = hyperpower_ipc::device::EffectiveProfile {
                profile: crate::profile_io::generic_profile(Default::default()),
                source: hyperpower_ipc::device::ProfileSource::Generic,
            };
            let (slots, _) = hyperpower_addons::registry::build_all(cfg.raw());
            let addons = hyperpower_addons::runner::AddonRunner::new(slots);

            let mut engine = Engine::new(EngineInit {
                cfg,
                profile,
                nodes,
                gear_table: Some(table),
                addons,
                events,
                snapshot,
                history_path: fake.path("history.json"),
                history_draft_path: fake.path("history.current.jsonl"),
                night_state_path: fake.path("night.json"),
                now_s: 2000,
            });

            let before_ctrl =
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit");
            let before_curr =
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");

            for i in 0..5 {
                let rep = engine.step(2000 + i);
                assert!(rep.sampled, "第 {i} 拍应采样成功（采样不受门禁影响）");
                assert!(
                    !rep.wrote,
                    "第 {i} 拍：未检测时**不得写任何节点**（实际写了）"
                );
            }

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                before_ctrl,
                "档位节点不得被改动"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                before_curr,
                "电流节点不得被改动"
            );
        });
    }

    /// 只观测模式下零写入
    #[test]
    fn 端到端_只观测模式零写入() {
        let fake = FakeSysfs::new("observe");
        fake.write("sys/class/power_supply/battery/temp", "450"); // 即使硬保护也不该写

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("observe_only", "true").unwrap();

            for i in 0..5 {
                let rep = engine.step(1000 + i);
                assert!(rep.sampled, "第 {i} 拍应采样成功");
            }

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "只观测模式下不得写入任何节点"
            );
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "18400000",
                "只观测模式下电流也不得被改动"
            );
        });
    }

    /// **H-01 回归**：`released` 在新充电会话开始时必须复位
    ///
    /// # 防的事故（2026-11-01 审计 H-01）
    ///
    /// `released` 原是**粘性一次性标志**：全仓只有「初始 false」与
    /// 「`release_now` 置 true」两处，**没有任何 `= false`**。于是：
    ///
    /// ```text
    /// 第 1 场充电：写入连续失败 5 次 → release_now → released = true
    /// 拔电、再插电（新会话）：released 仍是 true
    /// ⇒ if decision.should_write && !self.released  永远为假
    /// ⇒ 整个 worker 生命周期不再写任何节点，只有重启进程才恢复
    /// ```
    ///
    /// 本测试用「人工把 released 置 true」模拟该状态，然后从
    /// `Discharging` 切到 `Charging`（充电会话边沿），断言标志被复位。
    #[test]
    fn 新充电会话复位已交回官方标记() {
        let fake = FakeSysfs::new("release_latch");
        fake.write("sys/class/power_supply/battery/status", "Discharging");
        // 写探/学习需要的能力值（够用即可）
        fake.write("sys/class/power_supply/battery/current_now", "2000000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            // ① 先跑一拍，让 last_charging = false
            engine.step(1000);
            assert!(!engine.released, "初始不应处于已交回状态");

            // ② 人工制造「上一场充电失败后交回官方」的状态
            engine.released = true;
            engine.write_failures = 4;

            // ③ 切到充电中 —— 这是充电会话边沿
            fake.write("sys/class/power_supply/battery/status", "Charging");
            engine.step(1010);

            assert!(
                !engine.released,
                "新充电会话开始时 released 必须复位，否则整场充电都不会再控制"
            );
            assert_eq!(
                engine.write_failures, 0,
                "复位时失败计数也要清零（否则新会话首拍失败就立刻再次交回）"
            );
        });
    }

    /// **H-01 安全路径**：`released` 为 true 时，**硬保护仍必须写节点**
    ///
    /// 这是 H-01 里最危险的一半：`HardProtect` 返回
    /// `should_write: true, release: false`，正好被旧的
    /// `if decision.should_write && !self.released` 吞掉 ——
    /// 一次历史写失败就能让进程**永久失去过热保护**。
    #[test]
    fn 已交回官方时硬保护仍然写入() {
        let fake = FakeSysfs::new("hard_after_release");
        // 45℃ ≥ 档案 hardware_max_c(48) 之下，改用更高温确保触发硬保护
        fake.write("sys/class/power_supply/battery/status", "Charging");
        fake.write("sys/class/power_supply/battery/temp", "500"); // 50℃ > 48℃
        fake.write("sys/class/power_supply/battery/current_now", "2000000");
        // 先把电流设成很大，便于观察"被压小"
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            "18400000",
        );

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 模拟「此前因失败交回官方」
            engine.released = true;
            // 保持 released：本拍是从 Discharging→Charging 的第一拍，
            // 复位会把它清掉；因此先跑一拍建立 last_charging=true 的基线。
            engine.step(1000);
            engine.released = true; // 重新置位，模拟"同一场充电内已交回"

            let rep = engine.step(1010);
            assert!(rep.sampled, "应采样成功");

            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            let v: i64 = curr.trim().parse().expect("电流应是数字");
            assert!(
                v < 18_400_000,
                "50℃ 触发硬保护，即使 released=true 也必须把电流压下来（实得 {curr}）"
            );
        });
    }

    /// 「交回官方」必须**只放宽、不收紧**
    ///
    /// # 这个测试防的是什么
    ///
    /// 档案来自**保守兜底**时（用户尚未跑检测），`curr_max` 会小于
    /// 节点当前值。若释放时照写，就成了"**交回官方反而限速**"：
    ///
    /// ```text
    /// 驱动默认 18400000 → 模块"释放"写 5000000
    /// ⇒ 用户装完模块什么都没设，充电却从 100W 掉到约 22W
    /// ```
    ///
    /// 上面那个测试（`端到端_只观测模式零写入`）正是这个场景 ——
    /// 假节点的 18400000 未被 5000000 覆盖。
    #[test]
    fn 端到端_释放不会收紧电流() {
        let fake = FakeSysfs::new("release");
        // 造出"模块之前收紧过"的状态：节点值为很小的电流
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            "700000",
        );
        // 未充电 ⇒ 决策为 release
        fake.write("sys/class/power_supply/battery/status", "Discharging");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.step(1000);

            let curr = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            let v: i64 = curr.trim().parse().expect("电流节点应是数字");
            assert!(v > 700_000, "释放时应把 700000 的收紧值放开来，实得 {curr}");
        });
    }

    /// **R6 反向用例**：节点现值 ≥ 目标值 ⇒ **一次都不写**（2026-11-01 审计 M-11）
    ///
    /// # 为什么这条比"会放开"更重要
    ///
    /// R6「电流释放**只放宽不收紧**」的全部实现，就是 `sysfs.rs` 的
    /// `release_curr_node` 里那个 `already_open` 分支：
    ///
    /// ```ignore
    /// let already_open = node.read_i64()
    ///     .map(|v| v >= i64::from(curr_max_ua))
    ///     .unwrap_or(false);
    /// if already_open { return; }        // ← 直接返回，不写
    /// ```
    ///
    /// 若这里判断写错（用了 `<`、或漏了分支），后果是真机事故：档案是
    /// 保守兜底，把 `curr_max` 直接写回节点会在检测偏差时**反而限速**
    /// —— 实测出现过 18.4 A 被写成 5 A。
    ///
    /// 既有测试只覆盖"节点值小 ⇒ 被放大"（正向），**没覆盖"节点值大 ⇒ 不动"**。
    /// 本测试补这一半。
    #[test]
    fn 端到端_释放时节点已足够大则一次都不写() {
        let fake = FakeSysfs::new("release_no_shrink");
        const NODE_BIG: &str = "18400000"; // 18.4 A —— 真机实测的驱动能力上限
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            NODE_BIG,
        );
        // 未充电 ⇒ 决策为 release
        fake.write("sys/class/power_supply/battery/status", "Discharging");

        with_fake_root(&fake.root, || {
            // 档案上限**远小于**节点现值（5 A < 18.4 A）—— 正是真机出事的组合
            let mut engine = engine_on_with_curr(&fake, Some(5_000_000));
            let rep = engine.step(1000);
            assert!(rep.sampled, "应采样成功");

            let after = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(
                after.trim(),
                NODE_BIG,
                "R6：节点现值 18.4A ≥ 档案上限 5A，释放时**不得**把它写小（实得 {after}）"
            );
        });
    }

    /// R6 边界：节点现值**恰好等于**目标值 ⇒ 也不写
    ///
    /// 判据是 `>=` 而不是 `>`：相等时写一次毫无收益，反而多一次 sysfs 写
    /// （每次写都可能触发驱动的充电协商）。
    #[test]
    fn 端到端_释放时节点等于目标也不写() {
        let fake = FakeSysfs::new("release_equal");
        const NODE_EQ: &str = "5000000"; // 5 A
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            NODE_EQ,
        );
        fake.write("sys/class/power_supply/battery/status", "Discharging");

        with_fake_root(&fake.root, || {
            // 档案上限 == 节点现值
            let mut engine = engine_on_with_curr(&fake, Some(5_000_000));
            engine.step(1000);

            let after = fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");
            assert_eq!(after.trim(), NODE_EQ, "R6：相等时不应再写一次");
        });
    }

    #[test]
    fn 端到端_未充电时交回官方() {
        let fake = FakeSysfs::new("idle");
        fake.write("sys/class/power_supply/battery/status", "Discharging");
        // 先制造一个"被限速"的现场
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit",
            "10",
        );
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            "1000000",
        );

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            let rep = engine.step(1000);
            assert!(rep.sampled);
            assert!(rep.wrote, "未充电应执行「交回官方」");

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "档位应归零"
            );
            assert_ne!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                "1000000",
                "电流应被放开，不能停留在旧的限速值"
            );
        });
    }

    /// 🔴 2026-10-23 真机（K70）：「交回官方失败：放开电流失败: 打开（写）失败:
    /// `/sys/class/power_supply/battery/constant_charge_current`: Permission denied」
    ///
    /// 根因：该节点在运行期对 `ksu` 域只读（SELinux 拒绝 `open`/驱动状态变化），
    /// 而旧实现把"电流放开失败"当成整个释放失败 ⇒ 每拍重试 ⇒ 事件刷屏。
    ///
    /// 本测试钉死修复后的行为：
    /// | 断言 | 含义 |
    /// |---|---|
    /// | `rep.errors` 为空 | 电流不可写不是致命错误 |
    /// | 档位被写成 0 | 主通道仍然完成"交回官方" |
    /// | 事件含"电流节点不可写" | 不静默（R17） |
    /// | 事件不含"交回官方失败" | 旧 bug 的直接回归断言 |
    #[test]
    fn 端到端_电流节点不可写时交回官方不算失败() {
        let fake = FakeSysfs::new("rel_curr_perm");
        fake.write("sys/class/power_supply/battery/status", "Discharging");
        // 制造"模块之前收紧过"的现场
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit",
            "10",
        );
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_chg_curr",
            "1000000",
        );

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 模拟真机：运行期电流节点对当前域只读。
            // 用假树里**不存在**的路径 ⇒ `open(O_WRONLY)` 失败，
            // 与真机 EACCES 走同一条"权限/不可写"降级分支（跨平台可测）。
            engine.nodes.curr = Some(crate::sysfs::Node::new(
                "/sys/class/power_supply/battery/constant_charge_current",
            ));
            // 同时让档案电流上限大于 0，确保会进入"需要放开"的分支
            engine.profile.profile.capabilities.current.max_ua = 6_000_000;

            let rep = engine.step(1000);
            assert!(rep.sampled);
            assert!(rep.wrote, "档位仍应被放开");
            assert!(
                rep.errors.is_empty(),
                "电流节点不可写不能算致命错误（旧实现会在这里报 Permission denied）：{:?}",
                rep.errors
            );

            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0",
                "档位必须已放开（交回官方的主通道）"
            );

            let events = std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                !events.contains("交回官方失败"),
                "电流节点不可写不应再被报成整体失败：\n{events}"
            );
            assert!(
                events.contains("电流节点不可写"),
                "必须留下可诊断的警告（R17 不静默）：\n{events}"
            );
        });
    }

    /// 档位（主通道）写不进去时，交回官方**仍然要报错** ——
    /// 修复不能把真正的失败也一起吞掉。
    #[test]
    fn 端到端_档位节点不可写时交回官方仍然报错() {
        let fake = FakeSysfs::new("rel_gear_perm");
        fake.write("sys/class/power_supply/battery/status", "Discharging");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.nodes.ctrl = Some(crate::sysfs::Node::new(
                "/sys/class/power_supply/battery/charge_control_limit",
            ));

            let rep = engine.step(1000);
            assert!(
                !rep.errors.is_empty(),
                "档位写不进去必须报错（那是主通道，不是可选节点）"
            );
            assert!(!rep.wrote || !rep.verified, "档位失败时不应报告写入成功");

            let events = std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                events.contains("打开（写）失败") || events.contains("放开档位失败"),
                "事件里应有可诊断的失败原因：\n{events}"
            );
        });
    }

    /// 充电中、电流节点不可写：**正常控制必须 fail-closed**。
    ///
    /// 温度收紧只调电流（D-017/R11），档位此时是最松档 —— 只写档位等于
    /// 假装在控温。因此本路径仍返回 `Err`，连续 5 拍后交回官方；
    /// 而交回官方本身已能容忍电流节点只读（见上一个测试），不会再刷
    /// 「交回官方失败」。
    #[test]
    fn 端到端_电流节点不可写时正常控制仍会交回官方() {
        let fake = FakeSysfs::new("curr_perm_control");
        fake.write("sys/class/power_supply/battery/temp", "440");
        fake.write(
            "sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit",
            "10",
        );

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.nodes.curr = Some(crate::sysfs::Node::new(
                "/sys/class/power_supply/battery/constant_charge_current",
            ));

            // 温度收紧有 `thermal.delay_s = 5` 的延迟（首拍是 DelayPending），
            // 再给足 5 拍让 `write_failures` 达到阈值
            for i in 0..=15 {
                engine.step(1000 + i);
            }
            assert!(
                engine.write_failures >= FAIL_LIMIT,
                "电流写不进去应累计失败并触发交回官方，实得 {}",
                engine.write_failures
            );
            assert!(
                engine.released,
                "达到阈值后必须已交回官方（fail-closed，不能假装在控温）"
            );

            // 交回官方本身不能失败：档位放开成功即算成功
            let events = std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                !events.contains("交回官方失败"),
                "电流节点只读不应让「交回官方」也失败：\n{events}"
            );
            assert!(events.contains("交回官方"), "应记录已交回官方：\n{events}");
        });
    }

    #[test]
    fn 端到端_硬保护连续写失败时不得交回官方() {
        let fake = FakeSysfs::new("hardprotect_write_failure");
        fake.write("sys/class/power_supply/battery/temp", "500");
        let curr_path = fake.path("sys/class/xm_power/charger/charger_thermal/wired_chg_curr");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            std::fs::remove_file(&curr_path).expect("移除假电流节点");
            std::fs::create_dir(&curr_path).expect("用目录模拟不可写电流节点");

            for i in 0..FAIL_LIMIT {
                let rep = engine.step(1000 + i64::from(i));
                assert_eq!(rep.reason, Some(Reason::HardProtect));
                assert!(!rep.errors.is_empty(), "失败必须留痕");
            }

            assert!(engine.write_failures >= FAIL_LIMIT);
            assert!(
                !engine.released,
                "HardProtect 写入失败不能触发 release 放开保护节点"
            );
            assert_eq!(engine.state.gear, 0, "失败的硬保护档位不能冒充已应用状态");
            assert_eq!(
                engine.state.curr_ua, 0,
                "失败的硬保护电流不能冒充已应用状态"
            );
            assert_eq!(engine.state.power_cap_ua, None, "失败拍不得提交闭环上限");
        });
    }

    // ────────────────────────────────────────────────────────────
    //  充电历史（**纯观测** —— 不得影响温控）
    // ────────────────────────────────────────────────────────────

    #[test]
    fn 端到端_充电时记录历史拔掉后归档() {
        let fake = FakeSysfs::new("hist");
        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            // ① 充电中 ⇒ 开始记录
            let mut t = 1000;
            for _ in 0..5 {
                engine.step(t);
                t += 30;
            }
            assert!(engine.history.is_recording(), "充电中应正在记录");

            // ② 拔掉充电器 ⇒ 归档
            fake.write("sys/class/power_supply/battery/status", "Discharging");
            engine.step(t);

            assert!(!engine.history.is_recording(), "拔掉后应归档");
            let sessions = engine.history.load_sessions();
            assert_eq!(sessions.len(), 1, "应归档出一条记录");
            assert_eq!(sessions[0].started_at, 1000);
            assert!(sessions[0].points.len() >= 2, "曲线应有多个采样点");
            assert!(sessions[0].ended_at > 0, "应记下结束时刻");
        });
    }

    #[test]
    fn 端到端_历史记录不影响控制行为() {
        // 关掉历史记录后，温控的节点写入必须**完全一样** ——
        // 证明历史是纯观测、不参与决策
        let run = |enable: bool| -> (String, String) {
            let fake = FakeSysfs::new(if enable { "hist_on" } else { "hist_off" });
            with_fake_root(&fake.root, || {
                let mut engine = engine_on(&fake);
                engine
                    .cfg
                    .set("history.enabled", if enable { "true" } else { "false" })
                    .unwrap();
                engine.history.configure(engine.cfg.history_cfg());

                for i in 0..5 {
                    engine.step(1000 + i * 30);
                }
                (
                    fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                    fake.read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr"),
                )
            })
        };

        let (ctrl_on, curr_on) = run(true);
        let (ctrl_off, curr_off) = run(false);
        assert_eq!(ctrl_on, ctrl_off, "开关历史不得改变档位写入");
        assert_eq!(curr_on, curr_off, "开关历史不得改变电流写入");
    }

    #[test]
    fn 端到端_关闭历史时不记录() {
        let fake = FakeSysfs::new("hist_disabled");
        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("history.enabled", "false").unwrap();
            engine.history.configure(engine.cfg.history_cfg());

            for i in 0..5 {
                engine.step(1000 + i * 30);
            }
            assert!(!engine.history.is_recording(), "关闭时不得记录");
            assert!(engine.history.load_sessions().is_empty());
        });
    }

    #[test]
    fn 端到端_进行中会话的点数实时可用() {
        // 🔴 真机暴露：命令面若只读**草稿文件**，而草稿每 10 分钟才落盘，
        //    界面会显示「充电 20 分钟只有 2 个采样点」。
        //
        //    修法是命令面直接用 worker 内存里的 `engine.history`。
        //    本测试守住"内存里的点数随拍数实时增长"。
        let fake = FakeSysfs::new("hist_live");
        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            let mut t = 1000;
            for _ in 0..10 {
                engine.step(t);
                t += 30;
            }

            let cur = engine
                .history
                .current_session_full()
                .expect("应有进行中会话");
            assert_eq!(
                cur.points.len(),
                10,
                "内存里的点数必须与拍数一致（1 首点 + 9 采样）"
            );

            // 快照接口也要报出实时数量与"正在记录"标志
            let snap = engine
                .history
                .current_session(t)
                .expect("快照应有进行中会话");
            assert_eq!(snap["points"], 10, "快照里的点数也必须是实时的");

            let st = engine.history.stats();
            assert_eq!(st["recording"], true, "stats 应报出正在记录");
        });
    }

    #[test]
    fn 端到端_历史里的限流值是模块真正写下去的值() {
        // 这条性质是充电历史**最有价值的用途**：把「温度」与「模块施加的限流」
        // 放在一起看，才能回答"温度上来后模块到底有没有降速"。
        // 若曲线里记的是别的值（比如档案上限），这个用途就不成立。
        let fake = FakeSysfs::new("hist_limit");
        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);

            // 造一个"必须收紧"的现场：电池温度超过硬保护（档案 48℃）
            fake.write("sys/class/power_supply/battery/temp", "500");

            let mut t = 1000;
            for _ in 0..4 {
                engine.step(t);
                t += 30;
            }

            // 从草稿文件读回最后一点
            //
            // ⚠️ 草稿是 **JSONL**（追加写）：第 1 行是头部，其余每行一个点。
            //    这样每个点立即落盘，worker 重启不丢数据。
            let text = std::fs::read_to_string(fake.path("history.current.jsonl"))
                .expect("进行中的会话应已落草稿");
            // 取最后一行（跳过头部）—— 用 rev + find，clippy 更认这个写法
            let last = text
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty() && !l.contains("\"h\":1"))
                .expect("草稿里应至少有一个点");
            let v: serde_json::Value = serde_json::from_str(last).unwrap();
            let limit = v["limit_ua"].as_i64().expect("曲线点里应有 limit_ua");

            let node_curr = fake
                .read("sys/class/xm_power/charger/charger_thermal/wired_chg_curr")
                .parse::<i64>()
                .expect("节点值应是整数");

            assert_eq!(limit, node_curr, "曲线里的限流值必须等于节点上真实写入的值");
        });
    }

    #[test]
    fn 端到端_附加功能与温控互不干扰() {
        let fake = FakeSysfs::new("addon");
        // ⚠️ 必须是**充电中**（2026-10-20 修正）
        //
        // 充电上限有一条设计纪律：**未充电时不巡检**（省电，见
        // `AddonIo::is_plugged` 的文档）。原先这里写 `Discharging`
        // 却期望 SOC 控制字被写入 —— 那个断言之所以一直能过，是因为
        // `WatchedIo` 漏实现了 `is_plugged()`，落到 trait 默认值
        // （永远 `true`）。补上实现后本测试立刻失败，正好暴露了
        // "测试依赖 bug" 这件事。
        fake.write("sys/class/power_supply/battery/status", "Charging");
        // 附加功能侧：初始生效值 80
        fake.write("sys/class/xm_power/charger/smart_charge/soc_limit", "80");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("limit.enabled", "true").unwrap();
            engine.cfg.set("limit.soc", "85").unwrap();
            crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);

            // 附加功能需要先探测（worker 启动时会做）；走引擎自己的看门狗 I/O
            engine.addons.probe_all(&mut engine.addon_io);

            let rep = engine.step(1000);

            // 两个循环各自干活：温控写了档位/电流，附加功能写了 SOC 控制字
            assert!(rep.wrote, "温控侧应当写入（交回官方）");
            assert!(
                rep.addons_ran.iter().any(|s| s == "soc_limit"),
                "附加功能应当被调度，实得 {:?}",
                rep.addons_ran
            );

            // 附加功能写的是**控制字**到 smart_chg（而不是直接写 soc_limit）
            let word = fake.read("sys/class/xm_power/charger/smart_charge/smart_chg");
            assert_eq!(
                word, "0x550011",
                "(85 << 16) | 0x11 的十六进制形式，实得 {word}"
            );

            // 温控侧的节点只被温控侧改，附加功能没碰
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "0"
            );

            // ⚠️ 假节点树**没有驱动**，所以 smart_chg 的写入不会让 soc_limit 跟着变。
            //    这恰好验证了契约里的关键点：**判断生效永远读 soc_limit** ——
            //    模块发现回读不符后必须报错（而不是盲目相信自己写成功了）。
            let slot = engine.addons.slot("soc_limit").expect("插槽应存在");
            assert_eq!(
                slot.consecutive_failures(),
                1,
                "回读不符必须计入失败（证明模块确实在读 soc_limit 校验）"
            );
            let err = slot.last_error().map(|e| e.to_string()).unwrap_or_default();
            assert!(
                err.contains("回读不符"),
                "错误信息应说明回读不符，实得：{err}"
            );
        });
    }

    #[test]
    fn 端到端_附加功能未启用时不写它的节点() {
        let fake = FakeSysfs::new("addon_off");
        fake.write("sys/class/xm_power/charger/smart_charge/soc_limit", "80");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 出厂默认就是关闭
            assert!(!engine.cfg.get_bool("limit.enabled"));
            engine.addons.probe_all(&mut engine.addon_io);

            for i in 0..3 {
                engine.step(1000 + i);
            }

            assert_eq!(
                fake.read("sys/class/xm_power/charger/smart_charge/soc_limit"),
                "80",
                "决策 B：功能关闭时对该节点**零写入**"
            );
        });
    }

    #[test]
    fn 端到端_全局门禁关闭只观测或未检测时附加功能零写入() {
        for (tag, gate) in [
            ("module_disabled", "enabled"),
            ("observe_only", "observe_only"),
            ("not_detected", "detected"),
        ] {
            let fake = FakeSysfs::new(tag);
            fake.write("sys/class/xm_power/charger/smart_charge/soc_limit", "80");
            with_fake_root(&fake.root, || {
                let mut engine = engine_on(&fake);
                engine.cfg.set("limit.enabled", "true").unwrap();
                engine.cfg.set("limit.soc", "85").unwrap();
                match gate {
                    "enabled" => engine.cfg.set("enabled", "false").unwrap(),
                    "observe_only" => engine.cfg.set("observe_only", "true").unwrap(),
                    "detected" => engine.profile.profile.capabilities.detected = false,
                    _ => unreachable!("测试门禁标签必须穷尽"),
                }
                crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);
                engine.addons.probe_all(&mut engine.addon_io);

                let report = engine.step(1000);
                assert!(
                    report.addons_ran.is_empty(),
                    "{tag} 门禁不通过时不得调度 addon，实得 {:?}",
                    report.addons_ran
                );
                assert_eq!(
                    fake.read("sys/class/xm_power/charger/smart_charge/smart_chg"),
                    "80",
                    "{tag} 门禁不通过时 SOC 控制字必须保持原值"
                );
            });
        }
    }

    // ────────────────────────────────────────────────────────────
    //  充电上限达标后主控制环挂起（2026-10-22 真机修复）
    //
    //  真机现象：85% 上限生效后系统已停充（电池 0.02~0.4W），模块仍每
    //  3 秒写一次 wired_chg_curr，值在 23.2A ↔ 29A 之间跳（闭环极限环）。
    //  写是无效的（驱动钳回 18.4A），但 debug 日志 20 分钟涨到 950KB。
    // ────────────────────────────────────────────────────────────

    const CURR_NODE: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr";
    const CURR2_NODE: &str = "sys/class/xm_power/charger/charger_thermal/wired_chg_curr2";

    /// 让假节点树处于"已到上限 + 系统停充 + 上限已生效"的状态
    fn fake_soc_reached(fake: &FakeSysfs, soc: u8, current_ua: &str) {
        fake.write("sys/class/power_supply/battery/capacity", &soc.to_string());
        fake.write("sys/class/power_supply/battery/status", "Charging");
        fake.write("sys/class/power_supply/battery/current_now", current_ua);
        // 生效值节点回读 == 目标 ⇒ `soc_in_effect = true`
        fake.write(
            "sys/class/xm_power/charger/smart_charge/soc_limit",
            &soc.to_string(),
        );
    }

    #[test]
    fn 端到端_充电上限达标停充后主环不再写电流节点() {
        let fake = FakeSysfs::new("soc_hold");
        // 85% + 0.086W：真机停充后的功率抖动区间
        fake_soc_reached(&fake, 85, "20000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("limit.enabled", "true").unwrap();
            engine.cfg.set("limit.soc", "85").unwrap();
            engine.cfg.set("control.target_power_w", "100").unwrap();
            // 跳过写探：直接给到真机学到的能力上限（30A）
            engine.learned_curr_max = Some(30_000_000);
            crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);
            engine.addons.probe_all(&mut engine.addon_io);

            // 第一拍：附加功能在 ⑤ 才 tick，本拍决策时还读不到生效值
            // ⇒ 允许写一次（这是"延迟一拍"的已知边界，不是缺陷）
            engine.step(1000);

            // 复位到官方值，观察"已生效"之后是否还会被改写
            fake.write(CURR_NODE, "18400000");
            fake.write(CURR2_NODE, "18400000");

            for i in 0..4 {
                let rep = engine.step(1001 + i);
                assert!(
                    !rep.wrote,
                    "已达上限且停充时不得写节点（第 {i} 拍，reason={:?}）",
                    rep.reason
                );
            }

            assert_eq!(
                fake.read(CURR_NODE),
                "18400000",
                "停充后电流节点应保持官方值，不得被闭环空写"
            );
            assert_eq!(
                fake.read(CURR2_NODE),
                "18400000",
                "curr2 同样不得被空写（否则双写通道仍在振荡）"
            );
            assert!(engine.soc_hold_active, "本拍应报告处于挂起状态");
        });
    }

    #[test]
    fn 端到端_未达充电上限时主环照常写() {
        let fake = FakeSysfs::new("soc_no_hold");
        // 60% 未到 85%，即使功率暂低也必须照常控制
        fake_soc_reached(&fake, 60, "20000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("limit.enabled", "true").unwrap();
            engine.cfg.set("limit.soc", "85").unwrap();
            engine.cfg.set("control.target_power_w", "100").unwrap();
            engine.learned_curr_max = Some(30_000_000);
            crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);
            engine.addons.probe_all(&mut engine.addon_io);

            engine.step(1000);
            fake.write(CURR_NODE, "18400000");
            fake.write(CURR2_NODE, "18400000");

            let rep = engine.step(1001);
            assert!(rep.wrote, "SOC 未达上限时主环必须照常控制");
            assert!(!engine.soc_hold_active, "未达上限不得挂起");
            assert_eq!(
                fake.read(CURR_NODE),
                "25000000",
                "100W ÷ 4.0V = 25A，应照常写入功率换算后的电流"
            );
        });
    }

    /// 挂起必须是**可逆**的：SOC 回落到上限以下、重新开始充电时自动接管
    ///
    /// 用户明确要求（2026-10-22）：「达到上限后停止控制，但回落后要自动恢复」。
    /// 若这条不成立，充电上限就变成"一次充电只能控制前半程"。
    #[test]
    fn 端到端_充电上限回落后主环自动恢复控制() {
        let fake = FakeSysfs::new("soc_hold_resume");
        fake_soc_reached(&fake, 85, "20000");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            engine.cfg.set("limit.enabled", "true").unwrap();
            engine.cfg.set("limit.soc", "85").unwrap();
            engine.cfg.set("control.target_power_w", "100").unwrap();
            engine.learned_curr_max = Some(30_000_000);
            crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);
            engine.addons.probe_all(&mut engine.addon_io);

            // 让附加功能读到生效值，并确认已挂起
            engine.step(1000);
            fake.write(CURR_NODE, "18400000");
            fake.write(CURR2_NODE, "18400000");
            let held = engine.step(1001);
            assert!(!held.wrote, "到上限且停充时应挂起");
            assert!(engine.soc_hold_active);

            // 模拟 SOC 回落到 84% 且重新开始充电（功率 6W）
            fake.write("sys/class/power_supply/battery/capacity", "84");
            fake.write("sys/class/power_supply/battery/current_now", "1500000");

            let resumed = engine.step(1002);
            assert!(resumed.wrote, "SOC 回落到上限以下必须自动恢复控制");
            assert!(!engine.soc_hold_active, "恢复后不得再报挂起");
            // 具体值不锁死：恢复后功率 6W 远低于目标 100W，闭环按设计
            // 放大到能力上限（驱动再钳位）。这里只验证"节点被重新接管"。
            assert_ne!(
                fake.read(CURR_NODE),
                "18400000",
                "恢复后电流节点应被重新写入，而不是保持挂起时的官方值"
            );
        });
    }

    // ────────────────────────────────────────────────────────────
    //  ★ 核心隔离命题：附加功能写入卡死时，温控必须照常工作
    //
    //  真机事故（2026-10-13）：写 smart_chg 让内核驱动 mca_smart_charge
    //  死锁在 cancel_delayed_work_sync → __flush_work，worker 进程陷入
    //  D 状态（不可中断），**整个温控停摆**且 kill -9 无效。
    //
    //  这违背了"附加功能不要与充电控制搅在一起"的要求 ——
    //  代码层隔离（crate 不依赖）做到了，运行期没有。
    //
    //  本测试用一个"写入即永久阻塞"的假 I/O 复现该场景，
    //  断言温控侧仍然正常决策与写入。
    // ────────────────────────────────────────────────────────────

    /// 写入指定路径就**永久阻塞**的假 I/O（等价于真机的 D 状态）
    #[derive(Debug)]
    struct HangingIo {
        inner: crate::addon_host::SysfsIo,
        hang_path: String,
    }

    impl hyperpower_addons::io::AddonIo for HangingIo {
        fn exists(&mut self, p: &str) -> bool {
            self.inner.exists(p)
        }
        fn writable(&mut self, p: &str) -> bool {
            self.inner.writable(p)
        }
        fn read(&mut self, p: &str) -> Result<String, String> {
            self.inner.read(p)
        }
        fn write(&mut self, p: &str, v: &str) -> Result<(), String> {
            if p == self.hang_path {
                // 永久阻塞 —— 与真机内核 D 状态等价
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(3600));
                }
            }
            self.inner.write(p, v)
        }
    }

    #[test]
    fn 端到端_附加功能写入卡死时温控不受影响() {
        let fake = FakeSysfs::new("hang_isolation");
        fake.write("sys/class/xm_power/charger/smart_charge/soc_limit", "80");
        // 温度超过阈值 → 温控侧本来就要动作，便于观察它是否还活着
        fake.write("sys/class/power_supply/battery/temp", "450");

        with_fake_root(&fake.root, || {
            let mut engine = engine_on(&fake);
            // 档位上限必须来自本机实测，硬保护才允许写档位（2026-10-31）
            engine.profile.profile.capabilities.sources.gear_max =
                hyperpower_ipc::device::ValueSource::Node;

            // 打开充电上限，让它去写 smart_chg（会卡死）
            engine.cfg.set("limit.enabled", "true").unwrap();
            engine.cfg.set("limit.soc", "85").unwrap();
            crate::addon_host::reload_config(&mut engine.addons, &engine.cfg);
            engine.addons.probe_all(&mut engine.addon_io);

            // ⚠️ 换成一个"写 smart_chg 即永久阻塞"的 I/O，模拟真机事故
            engine.addon_io = crate::io_watchdog::WatchedIo::spawn(Box::new(HangingIo {
                inner: crate::addon_host::SysfsIo,
                hang_path: "/sys/class/xm_power/charger/smart_charge/smart_chg".to_string(),
            }));

            // ── 跑到附加功能那一拍（会卡 3 秒然后超时）──
            let t0 = std::time::Instant::now();
            let rep = engine.step(1000);
            let elapsed = t0.elapsed();

            // 1) 调用方**返回了**（而不是永久挂起）—— 这是最关键的一条
            assert!(
                elapsed < std::time::Duration::from_secs(10),
                "附加功能写入卡死不得拖住主循环（耗时 {elapsed:?}）"
            );

            // 2) 温控侧照常写入（硬保护：档位收到最紧 + 电流收紧）
            assert!(rep.wrote, "温控必须照常动作");
            //    档位先放开到 0，再在下一拍收紧；此处只需确认它确实在动

            // 3) I/O 被判定挂起，并留下可诊断的描述
            //
            //    注意 `take_stuck_detail()` 已在 `tick_addons` 里取走过一次
            //    （用于记事件），因此这里改从**事件文件**里读证据 ——
            //    顺便验证"挂起确实被写进了用户可见的事件流"。
            assert!(engine.addon_io.is_stuck(), "I/O 应被标记为挂起");
            let events_text =
                std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                events_text.contains("io_timeout_s"),
                "应在事件流里记录 I/O 挂起（含超时秒数），实得：{events_text}"
            );
            assert!(
                events_text.contains("无响应") || events_text.contains("停用"),
                "事件应说明节点无响应/已停用，实得：{events_text}"
            );

            // 4) **温控继续工作**：后续拍仍然正常决策与写入
            for i in 1..4 {
                let rep = engine.step(1000 + i);
                assert!(rep.wrote, "第 {i} 拍：附加功能已停用，温控必须继续正常工作");
            }

            // 5) 温控最后把档位收到最紧（硬保护的预期行为）
            assert_eq!(
                fake.read("sys/class/xm_power/charger/charger_thermal/wired_ctrl_limit"),
                "15",
                "45℃ 达硬上限 → 档位应收到最紧，证明温控链路完好"
            );

            // 6) 附加功能侧：卡死导致回读失败 → 计入失败（最终会熔断）
            let slot = engine.addons.slot("soc_limit").expect("插槽应存在");
            assert!(
                slot.consecutive_failures() > 0,
                "卡死必须被计为失败，让它最终熔断停用"
            );
        });
    }

    // ────────────────────────────────────────────────────────────
    //  夜间模式（2026-10-26）
    // ────────────────────────────────────────────────────────────

    /// 用测试时钟构造一个已开启夜间模式的引擎
    ///
    /// `now_min` 是"一天中的分钟数"，由 `night_clock` 注入 ——
    /// 否则测试只有在真实时钟恰好落在窗口内才会通过。
    fn engine_with_night(fake: &FakeSysfs, now_min: u32) -> Engine {
        let mut engine = engine_on(fake);
        engine.cfg.set("night.enabled", "true").unwrap();
        engine.cfg.set("night.start", "22:00").unwrap();
        engine.cfg.set("night.end", "07:00").unwrap();
        engine.cfg.set("night.mode", "conservative").unwrap();
        engine.night_clock = Some(now_min);
        engine
    }

    #[test]
    fn 端到端_夜间模式到点切换并在结束后恢复() {
        let fake = FakeSysfs::new("night_basic");
        with_fake_root(&fake.root, || {
            let mut engine = engine_with_night(&fake, 22 * 60);
            assert_eq!(engine.cfg.current_mode(), "custom", "初始为自定义");

            // 22:00 进入窗口 → 切保守
            engine.step(1000);
            assert_eq!(
                engine.cfg.current_mode(),
                "conservative",
                "到点应自动切到夜间模式"
            );

            // 03:00 仍在窗口内 → 不重复切换
            engine.night_clock = Some(3 * 60);
            engine.step(1001);
            assert_eq!(engine.cfg.current_mode(), "conservative");

            // 07:00 离开窗口 → 恢复进入前的「自定义」
            engine.night_clock = Some(7 * 60);
            engine.step(1002);
            assert_eq!(
                engine.cfg.current_mode(),
                "custom",
                "时段结束应恢复到进入前的模式"
            );

            // 事件流里应能看出发生了什么
            let events = std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                events.contains("夜间模式开始") && events.contains("夜间模式结束"),
                "事件流应记录夜间模式的进入与退出：\n{events}"
            );
        });
    }

    /// 轻拍（未充电 + 有客户端）也要到点切换 ——
    /// 否则夜里打开界面会看不到模式变化，直到插电。
    #[test]
    fn 端到端_夜间模式在轻拍里也生效() {
        let fake = FakeSysfs::new("night_light");
        with_fake_root(&fake.root, || {
            let mut engine = engine_with_night(&fake, 23 * 60);
            engine.light_step(1000);
            assert_eq!(
                engine.cfg.current_mode(),
                "conservative",
                "轻拍也应检查夜间窗口"
            );
        });
    }

    /// 窗口内用户手动切换：尊重用户，本时段不再自动恢复
    #[test]
    fn 端到端_夜间模式内手动切换后不再自动恢复() {
        let fake = FakeSysfs::new("night_override");
        with_fake_root(&fake.root, || {
            let mut engine = engine_with_night(&fake, 23 * 60);

            engine.step(1000);
            assert_eq!(engine.cfg.current_mode(), "conservative");

            // 模拟用户在窗口内手动切到极速（命令面走 `switch_mode`）
            engine.cfg.switch_mode("turbo").unwrap();
            engine.night_clock = Some(23 * 60 + 1);
            engine.step(1001);
            assert_eq!(
                engine.cfg.current_mode(),
                "turbo",
                "不得把用户手动切换覆盖回夜间模式"
            );

            // 07:00 离开窗口：保持用户选择的极速（不恢复）
            engine.night_clock = Some(7 * 60);
            engine.step(1002);
            assert_eq!(
                engine.cfg.current_mode(),
                "turbo",
                "用户覆盖过 ⇒ 时段结束也不得改回"
            );

            let events = std::fs::read_to_string(fake.path("events.jsonl")).unwrap_or_default();
            assert!(
                events.contains("手动切换"),
                "应记录一次「检测到手动切换」：\n{events}"
            );
        });
    }

    /// 进出窗口只写一次 `night.json` 状态；跨重启等价于重新加载
    #[test]
    fn 端到端_夜间状态可跨重启恢复() {
        let fake = FakeSysfs::new("night_restart");
        with_fake_root(&fake.root, || {
            let mut engine = engine_with_night(&fake, 23 * 60);
            engine.step(1000);
            assert_eq!(engine.cfg.current_mode(), "conservative");

            let raw = std::fs::read_to_string(fake.path("night.json")).unwrap_or_default();
            assert!(
                raw.contains("\"active\": true") && !raw.contains("turbo"),
                "应保存 active 状态：{raw}"
            );
            assert!(raw.contains("\"prev_mode\""), "应保存进入前的模式：{raw}");

            // 重启：同一份配置 + 同一份 night.json
            let mut restarted = engine_with_night(&fake, 23 * 60);
            assert!(restarted.night.active, "重启后应恢复 active 状态");
            restarted.night_clock = Some(8 * 60); // 已离开窗口
            restarted.step(2000);
            assert_eq!(
                restarted.cfg.current_mode(),
                "custom",
                "重启后离开窗口仍应恢复进入前的模式"
            );
        });
    }
}
