//! 决策输出与评估逻辑
//!
//! 所有安全边界在此闭合：
//! - 电流钳位到 `0..=CURR_MAX_UA`
//! - 档位钳位到 `0..=GEAR_MAX`
//! - 达到硬上限必然硬保护
//! - 迟滞区不振荡

use crate::config::{Actuator, Config, ControlLaw, ABS_MAX_TEMP_C, CURR_MAX_UA, GEAR_MAX};
use crate::error::CoreError;
use crate::profile::Capabilities;
use crate::sample::Sample;
use crate::state::{Phase, State};

/// 低电量「零写入」阈值（SOC，%）
///
/// 2026-10-31 真机：1% / 3.12V 时插电，模块按常规路径写 30A ⇒ 反复欠压重启。
/// 低于此值**连 release 都不写**（见 [`Reason::LowBattery`]）。
pub const LOW_BATTERY_SOC_ZERO_WRITE: u8 = 3;

/// 低电压「零写入」阈值（μV）
///
/// 3.3 V 是锂电接近放电截止的电压；此时大电流请求会把端电压直接拉到欠压。
pub const LOW_BATTERY_VOLT_ZERO_WRITE_UV: i32 = 3_300_000;

/// 电压读不到时硬保护使用的**安全电流**（μA）
///
/// ⚠️ 不能用 `curr_max`：硬保护是安全路径，读数缺失时应当收紧，
/// 而 [`tighten_curr_ua`] 的「电压不可信 ⇒ 放行」语义只适用于普通收紧。
pub const SAFE_HARD_CURR_UA: i32 = 700_000;

/// **物理最小可生效电流**（μA）—— 收紧路径的绝对下界
///
/// # 为什么 0 不是合法目标值（2026-11-21 真机实测，K90 Pro Max）
///
/// 用户把「超温降到多少」拖到最左（`tighten_power_w == 0`，语义是"停止充电"），
/// 模块按设计向 `wired_chg_curr` 写 `0`。真机实测驱动对该值的处理是
/// **把它当成「解除限制」而不是「零电流」**：
///
/// ```text
/// printf 0 > wired_chg_curr        # 写入返回成功（rc=0）
/// 0.2 s 后回读 : 18400000          # 驱动直接回填到本机能力上限
/// 电池侧电流   : -1928000 → -2972000 μA（反而全速充）
/// ```
///
/// 同一组实验还给出驱动的**下限钳位**：
///
/// | 写入 μA | 回读 μA | 结论 |
/// |---|---|---|
/// | `0` | `18400000` | 0 = **解除限制**（最坏情况） |
/// | `100000` | `742000` | 被驱动钳到下限 |
/// | `300000` | `757000` | 被驱动钳到下限 |
/// | `700000` | `700000` | 接受 |
///
/// ⇒ 收紧路径**永远不能下发 0**，否则「降到 0W 停止充电」会被硬件反转成
///   「满功率充电」。这与用户意图完全相反，也是「功率总是降不下来」的主因。
///
/// # 为什么是 700 mA（而不是从档案读）
///
/// 这是**物理护栏**，不是机型数据（R3）：锂电在 CV 末期的最小有效充电电流
/// 量级约 `0.1C`，`700 mA` 是保守值；它同时也是 [`SAFE_HARD_CURR_UA`] 的值，
/// 语义一致（「仍能充、但绝不拉垮电池」）。
///
/// 真正的本机下限由检测写入 [`crate::profile::CurrentCapability::min_ua`]，
/// [`Bounds::from_caps`] 会取**两者中较大者**，因此换机型后仍以实测为准。
pub const CURR_FLOOR_ABS_UA: i32 = 700_000;

/// 决策原因（用于日志与可观测性）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// 模块已关闭
    Disabled,
    /// **官方模式** —— 用户选择"完全不管"，交回系统
    Official,
    /// **本机尚未跑过检测** —— 零控制（不写任何节点）
    NotDetected,
    /// 只观测模式
    ObserveOnly,
    /// 未充电
    NotCharging,
    /// **低电量 / 低电压** —— 零写入，交给系统慢充
    ///
    /// # 为什么需要（2026-10-31 真机事故：Xiaomi 17T）
    ///
    /// 用户设备在反复重启后电量降到 1%、电池电压 3.12V、温度 45.4℃。
    /// 这个状态下**任何**充电节点写入都可能把电池电压拉到欠压：
    ///
    /// | 写入路径 | 值 | 后果 |
    /// |---|---|---|
    /// | 写探 / 首次放开 | 30A（物理常量） | 充电 IC 按 30A 拉电流 ⇒ 欠压 |
    /// | 硬保护 | 档位兜底 30 + 0.8A | 档位越界 + 低电压 |
    /// | release | 22A（档案上限） | 同样是大电流请求 |
    ///
    /// ⇒ 低电量时**连 release 都不写**，完全交给系统自己的慢充策略。
    LowBattery,
    /// 正常放行
    Normal,
    /// **受功率上限约束**（温度正常，但用户设的功率上限在起作用）
    PowerLimit,
    /// 超限降速
    Tighten,
    /// 延迟未满，暂不动作
    DelayPending,
    /// 温度回落，恢复
    Relax,
    /// 硬上限保护
    HardProtect,
    /// 虚拟温度守卫触发
    VirtGuard,
    /// 温度读数非法（非有限值）⇒ 交回官方
    ///
    /// ⚠️ 语义是「**温度读不到/是 NaN**」，不是「读取失败达阈值」——
    /// 后者由 `engine` 自己的计数器处理（2026-11-01 审计 L-02 修正文档）。
    ReadFailure,
    // ⚠️ 已删除 `WriteFailure`（2026-11-01 审计 L-02）：
    //    全仓零构造点。写入失败由 `Engine::write_failures` 计数并触发
    //    `release_now`，从不产生这个 `Reason`。留着它会让读者以为
    //    决策层参与"写失败熔断"。
}

/// 一次决策结果
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    /// 是否要写节点
    pub should_write: bool,
    /// 目标档位
    pub gear: u8,
    /// 目标电流（μA）
    pub curr_ua: i32,
    /// 是否交回官方
    pub release: bool,
    /// 决策原因
    pub reason: Reason,
    /// 新的阶段
    pub phase: Phase,
    /// 功率闭环算出的电流上限（μA）；未启用功率限制时为 `None`
    ///
    /// 由调用方存入 [`crate::state::State::power_cap_ua`]，
    /// 供下一拍做比例校正。
    pub power_cap_ua: Option<i32>,
}

impl Decision {
    /// 构造"交回官方"决策
    ///
    /// `gear = 最松档位`（放开限速）+ `curr = 上限`（放开电流）⇒ 等价于不限速。
    /// 取值全部来自生效边界，而非写死常量。
    fn release(reason: Reason, b: Bounds) -> Self {
        Self {
            should_write: true,
            gear: b.gear_open,
            curr_ua: b.curr_max,
            release: true,
            reason,
            phase: Phase::Idle,
            power_cap_ua: None,
        }
    }
}

/// 生效钳位边界（从设备档案提取）
///
/// 把 `Capabilities` 降维成决策所需的最小集合，避免在热路径上反复查表。
#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    /// 电流上限（μA）—— 来自检测档案，而非写死常量
    pub curr_max: i32,
    /// **电流下限**（μA）—— 收紧路径的绝对下界
    ///
    /// 语义是「**本机最小可生效电流**」，不是「0」。取
    /// `max(档案 min_ua, `[`CURR_FLOOR_ABS_UA`]`)`。
    ///
    /// ⚠️ 收紧路径（温度 / 功率上限 / 硬保护）**一律不得低于它**。
    /// 真机实测：向 `wired_chg_curr` 写 `0` 会被驱动解释为「解除限制」
    /// 并回填成本机能力上限 —— 用户设「降到 0W 停止充电」得到的是
    /// **满功率充电**。详见 [`CURR_FLOOR_ABS_UA`]。
    ///
    /// ⚠️ **释放路径**（`Decision::release`）不受它约束：那条路径写的是
    /// `curr_max`，本来就远大于下限。
    pub curr_floor: i32,
    // ⚠️ 已删除 `gear_max`（2026-11-01 审计 L-02）：
    //    它被 `from_caps` 填了值但**没有任何读取点**。档位取值一律走
    //    `gear_open`（放开）或 `gear_safe`（硬保护），`gear.max` 只在
    //    `from_caps` 里用于校验 `gear_open/safe` 的合法性（已在那里完成）。
    //    旧注释声称"档位值取自 gear_open/gear_safe/gear_max 三个字段"，
    //    与代码不符，一并删除。
    /// 最松档位（放开限速时使用）
    pub gear_open: u8,
    /// 最紧档位（硬保护时使用）
    pub gear_safe: u8,
    /// 硬保护温度（℃）—— 来自检测档案的 `hardware_max_c`
    ///
    /// ⚠️ 不能用 [`ABS_MAX_TEMP_C`] 常量代替：那是 60℃ 的物理极限，
    /// 而本机实测是 48℃。用常量会让硬保护**晚 12℃ 才动作**。
    pub hardware_max_c: f32,
    /// 本机是否**跑过检测**
    ///
    /// `false` ⇒ **零控制**（决策一律 `should_write: false`）。
    /// 详见 [`crate::profile::Capabilities::detected`]。
    pub detected: bool,
}

impl Bounds {
    fn validate(self) -> Result<(), CoreError> {
        if self.curr_max < CURR_FLOOR_ABS_UA {
            return Err(CoreError::OutOfBounds(format!(
                "curr_max 必须不少于物理电流下限 {CURR_FLOOR_ABS_UA} μA"
            )));
        }
        if self.curr_floor < CURR_FLOOR_ABS_UA || self.curr_floor > self.curr_max {
            return Err(CoreError::OutOfBounds(format!(
                "curr_floor 必须在物理电流下限 {CURR_FLOOR_ABS_UA} μA 与 curr_max 之间"
            )));
        }
        if self.gear_open > self.gear_safe {
            return Err(CoreError::OutOfBounds(
                "gear_open、gear_safe 必须满足 open <= safe（档位表上限由档案 gear.max 保证）"
                    .into(),
            ));
        }
        if !self.hardware_max_c.is_finite() || self.hardware_max_c <= 0.0 {
            return Err(CoreError::OutOfBounds(
                "hardware_max_c 必须是有限正数".into(),
            ));
        }
        Ok(())
    }

    /// 从设备能力边界提取
    ///
    /// ⚠️ `curr_max` **对齐到 mA**（见 [`align_ma`]）：
    /// 档案里的值理论上已是整 mA，但档案可能由人工编辑或旧版本写入。
    /// 在这里对齐一次，`Decision::release` 等**不经 `clamp_curr`** 的
    /// 路径也就自动一致了。
    pub fn from_caps(caps: &Capabilities) -> Self {
        let curr_max = align_ma(caps.current.max_ua);
        Self {
            curr_max,
            // 下限取「档案实测值」与「物理护栏」的较大者：
            // - 档案没测出 min（旧版本写的 0）⇒ 用物理护栏兜底
            // - 档案测出更大值（某些机型的驱动下限更高）⇒ 用实测值
            // 最后再夹到 curr_max 之内，避免档案自身矛盾时出现 floor > max。
            curr_floor: align_ma(caps.current.min_ua)
                .max(CURR_FLOOR_ABS_UA)
                .min(curr_max),
            gear_open: caps.gear.open.min(caps.gear.max),
            gear_safe: caps.gear.safe.min(caps.gear.max),
            hardware_max_c: caps.thermal.hardware_max_c,
            detected: caps.detected,
        }
    }
}

impl Default for Bounds {
    /// **便捷 API 用的边界**（`decide()` / `evaluate()` 无档案参数时）
    ///
    /// ⚠️ 生产路径**不用**它 —— `engine` 一律走 [`Bounds::from_caps`]
    /// 按检测档案构造。
    ///
    /// # `detected: true` 的理由
    ///
    /// 这里的语义是"**假定有一份通用档案**"，而不是"未检测"：
    ///
    /// | 入口 | `detected` | 行为 |
    /// |---|---|---|
    /// | [`Bounds::from_caps`] + 真实档案 | 跟随档案 | 正常控制 |
    /// | [`Bounds::from_caps`] + 兜底档案 | `false` | **零控制** |
    /// | [`Bounds::default`] | `true` | 正常控制（测试/示例用） |
    ///
    /// 若这里填 `false`，`decide()` 就永远零写入 —— 那个 API 也就没意义了。
    fn default() -> Self {
        Self {
            curr_max: align_ma(CURR_MAX_UA),
            curr_floor: CURR_FLOOR_ABS_UA,
            gear_open: 0,
            gear_safe: GEAR_MAX,
            hardware_max_c: ABS_MAX_TEMP_C,
            detected: true,
        }
    }
}

/// 电流钳位（按生效边界）+ **向下对齐到 mA**
///
/// # 为什么在这里对齐（2026-10-14 真机实测）
///
/// 驱动只接受 **mA** 精度，且是**向下截断**而非四舍五入：
///
/// | 写入（μA） | 驱动回读 | 说明 |
/// |---|---|---|
/// | `3456789` | `3456000` | -789 |
/// | `1001501` | `1001000` | -501 |
/// | `1001000` | `1001000` | 原样 |
///
/// 而电流是**唯一的连续控制量**（温度收紧 / 功率上限都靠它），
/// 决策层由浮点算出的值几乎都不是整 mA：
///
/// ```text
/// 功率闭环：I = P / U ⇒ 12000000 / 4.2 = 2857142.857… μA
/// ```
///
/// 若不对齐，会出现两个问题：
///
/// | # | 问题 |
/// |---|---|
/// | 1 | 模块记录的 `state.curr_ua` 与**节点实际值**不一致（差几百 μA） |
/// | 2 | 历史曲线里画的是"想写的值"，不是"实际生效的值" —— 属静默偏差 |
///
/// 物理影响可忽略（<1 mA），但**记录必须诚实**。
/// 在决策层一次对齐，下游（写入 / 状态 / 历史 / 回读校验）全部一致。
///
/// # 🔴 下界是 `curr_floor` 而不是 `0`（2026-11-21）
///
/// 真机实测（K90 Pro Max）：`printf 0 > wired_chg_curr` 返回成功，
/// **0.2 秒后回读变成 `18400000`**（= 本机能力上限），电池电流从 0.74 A
/// 跳到 1.93 A。即这个节点上 `0` 的语义是「**解除限制**」，不是「零电流」。
///
/// 同组实验：`100000` → 回读 `742000`、`300000` → 回读 `757000`，
/// 说明该节点的**有效下界约 750 mA**，比它小的值一律被驱动钳位。
///
/// ⇒ 收紧路径统一钳到 `[curr_floor, curr_max]`，**永不下发 0**。
/// 释放路径不经过本函数（它直接写 `curr_max`）。
fn clamp_ctrl(v: i32, b: Bounds) -> i32 {
    align_ma(v).clamp(b.curr_floor, b.curr_max)
}

/// 向下对齐到整毫安（驱动的最小有效步进）
///
/// 用 `div_euclid` 而非 `/`：负数会被正确向下取整。
/// （电流在此处恒为非负，但负值输入不应产生**向上**的偏差。）
fn align_ma(ua: i32) -> i32 {
    ua.div_euclid(1_000) * 1_000
}

// 🔴 2026-10-14 删除 `clamp_gear()`
//
// 它的唯一调用点是已删除的 `gear_for_temp()`。现在决策里**所有**档位值
// 都直接取自 `Bounds` 的三个字段（`gear_open` / `gear_safe` / `gear_max`），
// 而这三个字段在 [`Bounds::from_caps`] 与 [`Bounds::default`] 构造时
// **已经**各自 `.min(caps.gear.max)` 过。
//
// ⇒ 钳位只在**构造 Bounds 时做一次**，而非在每个使用点重复。
//    若将来重新引入"按温度算档位"，记得同时恢复钳位 ——
//    驱动**不校验范围**（契约 §1.1 规则 3）。

/// 实测功率低于此值（W）视为"**没有有效的功率反馈**"
///
/// # 为什么是 1W
///
/// 真机实测（K90 Pro Max，2026-10-22）：到达充电上限、系统停止充电后，
/// 电池侧功率在 `0.02~0.9W` 之间抖动；而真正在充电时最低也有 10W 以上。
/// 阈值放在 1W 能把"停充抖动"与"低功率充电"分开。
///
/// 取值依据与极限环分析见 [`power_cap_curr`]。
const NO_FEEDBACK_W: f64 = 1.0;

/// 功率闭环：由**目标功率**算出当前的电流上限
///
/// # 语义
///
/// 用户设「最大充电功率 50W」⇒ **充电功率不超过 50W**。
/// 实现方式是**限制电流**（功率 = 电流 × 电压），档位不受影响
/// （档位保持放开 —— 它是台阶、且会切断快充，不适合做连续控制）。
///
/// # 为什么用闭环而不是纯公式
///
/// 理论上 `I = P / U` 就够，但实际有多个不确定因素：
///
/// | 因素 | 影响 |
/// |---|---|
/// | 电荷泵比例 | 部分机型是 2:1，写的电流与实际流入电池的不同 |
/// | 电池内阻 | 大电流下压降明显，`U` 会变 |
/// | 转换损耗 | 约 10% 的能量以热的形式损失 |
///
/// 这些**因机型而异**，无法靠公式算准。因此：
///
/// 1. **前馈**：首拍用 `I = P / U` 起步（`U` 是实时读的电池电压）
/// 2. **闭环**：之后每拍用实测功率按比例校正 —— 误差会自愈
///
/// 这满足"以机型自行检测出的数据为依据"：公式里的电压是实时值，
/// 电流上界来自检测档案，**没有任何机型相关的硬编码**。
///
/// # 返回值
///
/// `(电流上限 μA, 是否受功率限制)`
///
/// 第二个值为 `false` 表示"不限功率"，调用方应直接用 `b.curr_max`。
///
/// # 边界处理
///
/// | 情况 | 处理 | 理由 |
/// |---|---|---|
/// | `target_power_w == 0` | 不限制 | 约定：0 = 用户未启用功率上限 |
/// | 电压读不到（≤0.5V） | 不限制 | 无法换算时宁可放开，避免因读数缺失卡在低速 |
/// | 功率反馈缺失（≤[`NO_FEEDBACK_W`]） | 保持上一拍值，无历史才用前馈 | 刚插入 / 已达 SOC 上限 / 驱动拒绝，此时比例校正只会被噪声驱动 |
/// | 误差在目标 ±5% 内 | 保持不动 | 死区，避免在目标附近来回抖 |
fn power_cap_curr(sample: &Sample, config: &Config, state: &State, b: Bounds) -> (i32, bool) {
    let target = f64::from(config.target_power_w);
    if target <= 0.0 {
        return (b.curr_max, false);
    }

    // ---------- 前馈：I = P / U ----------
    //
    // 单位：P[W] / U[V] = I[A]；乘以 1e6 得 μA。
    let u_v = f64::from(sample.voltage_uv) / 1e6;
    let feedforward = if u_v > 0.5 {
        ((target / u_v) * 1e6) as i32
    } else {
        // 电压不可信 → 不限制（保守放行，而非盲目收紧）
        return (b.curr_max, false);
    };
    let feedforward = feedforward.clamp(0, b.curr_max);
    // ⚠️ 功率上限是**收紧路径** ⇒ 结果不得低于本机可生效电流
    //
    // 用户设「上限 1W」时 `I = 1/4.2 ≈ 0.24 A` 低于驱动下限，写下去要么被
    // 驱动钳位、要么（更糟）被当成异常值触发重新协商。用 `clamp_ctrl` 抬到
    // 本机最小值，并在 UI 上如实显示"已到本机最低"（见 `ControlPage`）。
    let feedforward = clamp_ctrl(feedforward, b);
    if !config.closed_loop {
        // 关闭闭环时仍保留目标功率的前馈上限，但不使用电流/功率反馈校正。
        return (feedforward, true);
    }

    // ---------- 闭环：按实测功率比例校正 ----------
    let actual = f64::from(sample.power_w());

    // 无有效功率反馈 → **保持上一拍的值**；没有历史才用前馈起步
    //
    // # 为什么是 1W 而不是 0.1W，且为什么不能每拍回退到前馈
    // （2026-10-22 真机实测，K90 Pro Max / 充电上限 85%）
    //
    // 到达充电上限、系统把充电停掉后，电池侧功率在 **0.02~0.9W** 之间
    // 抖动。旧实现（阈值 0.1W）的行为是：
    //
    // | 拍 | 实测 | 旧行为 | 结果 |
    // |---|---|---|---|
    // | N   | 0.4W | 走闭环，`ratio = 100/0.4 = 250` → 限幅 1.25 | 23.2A → 29A |
    // | N+1 | 0.02W | 无反馈 → 返回前馈 | 29A → 23.2A |
    // | N+2 | 0.3W | 又放大 | 23.2A → 29A |
    //
    // ⇒ 电流上限在 **23.2A ↔ 29A 之间形成极限环**，每拍一次无效写；
    //    debug 日志 20 分钟涨到 950KB。
    //
    // 改成"保持上一拍值"后，一旦停在某个值就不再动 —— 功率反馈恢复
    // （真正在充电）时闭环会自然继续校正。
    if actual <= NO_FEEDBACK_W {
        let held = clamp_ctrl(state.power_cap_ua.unwrap_or(feedforward), b);
        return (held, true);
    }

    // 基准：上一拍算的值；首拍用前馈
    let base = clamp_ctrl(state.power_cap_ua.unwrap_or(feedforward), b);

    // 比例：>1 说明实测低于目标（该放松），<1 说明超标（该收紧）
    let ratio = target / actual;

    // 死区 ±5%：已在目标附近就不折腾
    if (0.95..=1.05).contains(&ratio) {
        return (base, true);
    }

    // 单拍变化幅度限 ±25%：防止测量噪声导致大幅摆动
    let bounded = ratio.clamp(0.75, 1.25);
    let next = (f64::from(base) * bounded) as i32;
    (clamp_ctrl(next, b), true)
}

/// 核心评估（纯函数）
///
/// 使用默认（保守）能力边界。需要按设备档案约束时用 [`evaluate_with`]。
pub fn evaluate(sample: &Sample, config: &Config, state: &State) -> Result<Decision, CoreError> {
    evaluate_with(sample, config, state, &Bounds::default())
}

/// 核心评估（指定生效边界）
///
/// `bounds` 来自检测得到的设备档案 —— **所有钳位都按它执行**，
/// 而不是按写死的常量。这是"控制全部基于测出的数据"这条需求的落点。
pub fn evaluate_with(
    sample: &Sample,
    config: &Config,
    state: &State,
    bounds: &Bounds,
) -> Result<Decision, CoreError> {
    let b = *bounds;
    config.validate()?;

    // ---------- 门禁 0：未检测 ⇒ 零控制 ----------
    //
    // 用户要求："在使用模块之前未进行测试的，不要进行任何控制行为"。
    //
    // 这是**最高优先级**的门禁 —— 排在 `enabled` 之前，因为：
    // 用户装完模块、还没跑检测时，配置里的默认值不能成为"控制依据"。
    //
    // 为什么不能"用兜底值放行"：兜底值必然出错（真机两种都踩过）
    //
    // | 兜底值 | 后果 |
    // |---|---|
    // | 18.4A（K90PM 实测） | 67W 机型**超限** |
    // | 5A（保守猜测） | 用户什么都没设却被**限到约 22W** |
    //
    // ⇒ 宁可不控制（交给系统原有逻辑），也不要用猜的边界动真实硬件。
    if !b.detected {
        return Ok(Decision {
            should_write: false,
            gear: state.gear,
            curr_ua: state.curr_ua,
            release: false,
            reason: Reason::NotDetected,
            phase: Phase::Idle,
            power_cap_ua: None,
        });
    }

    // ---------- 低电量 / 低电压：零写入 ----------
    //
    // 2026-10-31 真机事故：Xiaomi 17T 电池 1% / 3.12V / 45.4℃ 时插电，
    // 模块写 30A（写探）与档位兜底 30（硬保护），反复欠压重启。
    //
    // 位置**必须在 `enabled` 之前**：用户关闭模块时本应写一次释放，
    // 但低电量时连释放（22A/30A）都可能把电池拉到欠压 —— 设备安全
    // 优先于"解除限制"，且限制通常是收紧方向，残留反而更安全。
    //
    // 电压读失败时 `voltage_uv` 为 0 ⇒ 也走这里（fail-closed，不猜）。
    if sample.soc <= LOW_BATTERY_SOC_ZERO_WRITE
        || sample.voltage_uv < LOW_BATTERY_VOLT_ZERO_WRITE_UV
    {
        return Ok(Decision {
            should_write: false,
            gear: state.gear,
            curr_ua: state.curr_ua,
            release: false,
            reason: Reason::LowBattery,
            phase: state.phase,
            power_cap_ua: None,
        });
    }
    b.validate()?;

    // ---------- 前置门禁 ----------
    if !config.enabled {
        return Ok(Decision::release(Reason::Disabled, b));
    }
    if config.observe_only || config.actuator == Actuator::Readonly {
        // ⚠️ 只观测 / 只读执行器 ⇒ **零写入**
        //
        // 这两种模式的语义是"**只看不动**"。初版复用了 `Decision::release`
        // （它 `should_write: true`），于是"只观测"也会去写节点 ——
        // 真机表现为：开了只观测，充电电流仍被改动。
        //
        // 与 `Disabled` 的区别：
        //
        // | 模式 | 是否写 | 理由 |
        // |---|---|---|
        // | `enabled: false`（模块关闭） | ✅ 写（释放） | 要解除模块此前加的限制 |
        // | `observe_only`（只观测） | ❌ **不写** | 用户明确要求"不要动" |
        return Ok(Decision {
            should_write: false,
            gear: state.gear,
            curr_ua: state.curr_ua,
            release: false,
            reason: Reason::ObserveOnly,
            phase: Phase::Idle,
            power_cap_ua: None,
        });
    }
    // ---------- 官方模式：完全放手 ----------
    //
    // 用户语义（2026-10-13 确认）：**「官方」= 模块完全不插手**。
    //
    // ⚠️ 与 `observe_only` 的区别（两者都在上面返回了，这里是第三种"不管"）：
    //
    // | 模式 | 是否写 | 理由 |
    // |---|---|---|
    // | `enabled: false` | ✅ 写（释放） | 要解除模块此前加的限制 |
    // | `observe_only` | ❌ **不写** | 用户明确要求"不要动" |
    // | **`mode: official`** | ✅ **写一次（释放）** | 同 `enabled: false` —— 必须先解除自己的限制，才算真的"不管" |
    //
    // 🔴 为什么不能直接零写入：
    //    模块此前可能已把档位/电流压紧。若"官方"只是自己不写，
    //    那些限制会**残留到系统覆盖之前**（实测 5~21 秒），
    //    用户看到的是"选了官方却还在被限速"。
    //    ⇒ 必须主动写回 `gear_open` + `curr_max` 才算交还控制权。
    //
    // 位置在 `observe_only` **之后**：用户若同时开了只观测，
    // 那是更强的"不要动"意愿，应优先（此时不释放）。
    if config.mode == crate::config::Mode::Official {
        return Ok(Decision::release(Reason::Official, b));
    }

    if !sample.status.is_active() {
        return Ok(Decision::release(Reason::NotCharging, b));
    }

    let temp = match config.sensor {
        crate::config::SensorSource::Cell => sample.temp_c,
        crate::config::SensorSource::Virt => sample.virt_c.unwrap_or(sample.temp_c),
    };
    if !temp.is_finite() {
        return Ok(Decision::release(Reason::ReadFailure, b));
    }

    // ---------- 硬保护（最高优先级） ----------
    //
    // ⚠️ 阈值取自 `b.hardware_max_c`（检测档案），**不是** `ABS_MAX_TEMP_C`
    //    常量。常量是 60℃ 的物理极限，本机实测硬件保护温度是 48℃ ——
    //    用常量会让硬保护晚 12℃ 才动作，等于没有保护。
    if config.hardware_protect && temp >= b.hardware_max_c {
        return Ok(Decision {
            should_write: true,
            gear: b.gear_safe,
            // ⚠️ 硬保护是**安全路径**：电压读不到时必须收紧，不能回退到 curr_max
            curr_ua: clamp_ctrl(hard_protect_curr(sample, config, b), b),
            release: false,
            reason: Reason::HardProtect,
            phase: Phase::HardProtect,
            // 硬保护期间不更新功率闭环：电流已被温度压到最紧，
            // 此时按功率误差调整会污染闭环状态
            power_cap_ua: state.power_cap_ua,
        });
    }

    // ---------- 虚拟温度守卫 ----------
    if config.virt_guard {
        if let Some(v) = sample.virt_c {
            if v.is_finite() && v >= config.virt_hard {
                return Ok(Decision {
                    should_write: true,
                    gear: b.gear_safe,
                    // 同硬保护：安全路径，电压不可信时必须收紧
                    curr_ua: clamp_ctrl(hard_protect_curr(sample, config, b), b),
                    release: false,
                    reason: Reason::VirtGuard,
                    phase: Phase::HardProtect,
                    power_cap_ua: state.power_cap_ua,
                });
            }
        }
    }

    // ---------- 迟滞判定 ----------
    // 已收紧：需回落到 relax_temp 以下才恢复
    // 未收紧：需超过 tighten_temp 才收紧
    let should_tighten = if state.tightening {
        temp >= config.relax_temp
    } else {
        temp >= config.tighten_temp
    };

    if !should_tighten {
        let recovering = state.tightening;

        // ---------- 功率上限（温度正常时的唯一约束） ----------
        //
        // 温度未达收紧线时，电流不再无脑取 `b.curr_max`，而要过一道
        // 功率闸门 —— 这正是"用户设 50W 就不许超过 50W"的落点。
        //
        // ⚠️ 档位仍取最松（`b.gear_open`）：功率限制只走电流通道。
        //    档位表是离散的（13.5A / 11A / 9A…），用它凑功率太粗糙，
        //    而电流是连续的，能精确控功率。
        let (pcap, limited) = power_cap_curr(sample, config, state, b);

        return Ok(Decision {
            should_write: true,
            gear: b.gear_open,
            curr_ua: if limited { pcap } else { b.curr_max },
            release: false,
            reason: if recovering {
                Reason::Relax
            } else if limited {
                Reason::PowerLimit
            } else {
                Reason::Normal
            },
            phase: Phase::Normal,
            power_cap_ua: if limited { Some(pcap) } else { None },
        });
    }

    // ---------- 延迟门禁（防误触发） ----------
    if !state.tightening && state.over_temp_s < config.delay_s {
        return Ok(Decision {
            should_write: false,
            gear: state.gear,
            curr_ua: state.curr_ua,
            release: false,
            reason: Reason::DelayPending,
            phase: state.phase,
            power_cap_ua: state.power_cap_ua,
        });
    }

    // ---------- 功率上限先算 ----------
    //
    // ⚠️ **顺序很重要**：它在下面有两个用途 ——
    //
    // | 用途 | 说明 |
    // |---|---|
    // | 与温度诉求**取更严** | 见下方注释 |
    // | **温度斜坡的起点** | `ramp` 律要知道"不收紧时能充多快"，那就是它 |
    //
    // 初版把它放在控制律**之后**，于是斜坡只能用 `b.curr_max` 当起点 ——
    // 功率上限设得比硬件上限低时，斜坡整段被上限盖住，温度设置看起来失效。
    // 详见 [`ramp_target`] 的文档。
    let (pcap, power_limited) = power_cap_curr(sample, config, state, b);

    // ---------- 按控制律计算目标电流 ----------
    let target_curr = match config.control_law {
        ControlLaw::Curve => curve_target(sample, temp, config, b),
        ControlLaw::Switch => tighten_curr_ua(sample, config, b),
        ControlLaw::Ramp => ramp_target(sample, temp, config, b, pcap),
    };

    // ---------- 与功率上限取更严 ----------
    //
    // 两者都是"上限"，因此取 min：
    //
    // | 场景 | 结果 |
    // |---|---|
    // | 功率限制更严（50W ⇒ 11A，温度只要求 ≤15A） | 11A ← 功率生效 |
    // | 温度限制更严（温度要求 ≤2.5A，功率允许 11A） | 2.5A ← 温度生效 |
    //
    // 温度优先是安全的，且"不超过 N W"这个约束**始终成立**。
    let final_curr = clamp_ctrl(target_curr.min(pcap), b);

    // ⚠️ 档位**保持放开**，温度收紧只走电流通道
    //
    // # 为什么不用档位参与温度收紧（2026-10-14 真机实测结论）
    //
    // 档位是**台阶**，电流是**无极**，两者精度差约 1100 倍：
    //
    // | 通道 | 可取值 | 相邻跳变 |
    // |---|---|---|
    // | 档位 | **16 个**（0~15） | 最高区 **2500 mA** 一跳 |
    // | 电流 | **18401 个**（0~18400 mA） | **1 mA** |
    //
    // 用台阶去表达连续的温度渐变，必然产生**跳变**；
    // 更要紧的是**档位 14/15 会切断快充**（实测：总线电压 16V → 8.9V 腰斩，
    // 功率 44W → 1.9W，分压比 4.05 → 2.26，三轮复现）。
    //
    // ⇒ 若档位随温度收紧，用户在 44℃ 以上设的"降到多少"会被**静默压掉**：
    //
    // | 温度 | 档位 | 档位层限流 | 用户设 2A 的实际结果 |
    // |---|---|---|---|
    // | 44℃ | 8 | 3.5 A | 2 A ✓ 生效 |
    // | **45℃** | **15** | **0.5 A** | **0.5 A ✗ 被卡** |
    //
    // 而"收紧后降到多少由用户定"是明确需求（2026-10-13）。
    //
    // # 硬保护**仍然**两层收紧
    //
    // 见本函数上方 `Reason::HardProtect` 分支：那里档位取 `b.gear_safe`
    // （最紧档），是**主动切断快充**的最后手段 —— 这一点实测有效，保留。
    //
    // 分工因此变得清晰：
    //
    // | 通道 | 角色 |
    // |---|---|
    // | 电流 | **唯一的连续控制量**（温控 / 功率上限） |
    // | 档位 | **开关**（硬保护时切断快充） |
    let _ = temp; // 档位不再依赖温度
    Ok(Decision {
        should_write: true,
        gear: b.gear_open,
        curr_ua: final_curr,
        release: false,
        reason: Reason::Tighten,
        phase: Phase::Tightening,
        power_cap_ua: if power_limited {
            Some(pcap)
        } else {
            state.power_cap_ua
        },
    })
}

/// 曲线控制律：取第一个满足 `temp <= t_max` 的分段
///
/// `sample` 只用于"曲线为空"这个兜底分支（那时退回用户的功率目标）。
fn curve_target(sample: &Sample, temp: f32, config: &Config, b: Bounds) -> i32 {
    for p in &config.curve {
        if temp <= p.t_max {
            return clamp_ctrl(p.curr, b);
        }
    }
    // 超出所有分段 → 最慢档
    //
    // ⚠️ `curve` 为空时退回用户的「降到多少」——`Config::validate` 会拒绝
    //    空曲线，所以这条分支在正常流程下到不了；留着是为了**不 panic**。
    config.curve.last().map_or_else(
        || tighten_curr_ua(sample, config, b),
        |p| clamp_ctrl(p.curr, b),
    )
}

/// 降速终点温度（℃，受**档案的硬保护温度**截断）
///
/// # 为什么要按档案截断
///
/// `tighten_temp + ramp_span` 可能算到硬保护点之外。例如本机
/// `hardware_max_c = 48℃`、`tighten_temp = 47℃`、`ramp_span = 2.0`
/// ⇒ 算出 49℃。降速区间越过 48℃ 没有意义 —— 到那里已经触发硬保护了。
///
/// ⚠️ 不能用 [`ABS_MAX_TEMP_C`] 常量代替：那是 60℃ 的物理极限，
/// 按它截断等于不截断。
fn ramp_end(config: &Config, b: Bounds) -> f32 {
    config.ramp_end_temp().min(b.hardware_max_c)
}

/// 把「收紧功率目标」（W）换算成电流上限（μA）
///
/// # 为什么需要换算
///
/// 用户界面上的「降到多少」是**功率**（W）—— 那是用户能理解的量
/// （充电器、快充协议都标瓦）。而驱动节点**只接受电流**。
/// 因此决策层负责这一步换算。
///
/// # 用前馈，不用闭环
///
/// ```text
/// I = P / U        U = 当前实测电池电压
/// ```
///
/// 这里刻意**不**做闭环校正（与 [`power_cap_curr`] 不同），原因：
///
/// | 项 | 说明 |
/// |---|---|
/// | 误差方向安全 | 电流降低后电池电压会略微**升高**（内阻压降减小）⇒ `P/U` 算出的 I 偏小 ⇒ 偏保守 |
/// | 无状态 | 闭环要往 `State` 里存一个"上一拍的值"，而温控收紧是个**跟随温度连续变化**的区间，存了反而抖 |
/// | 不干扰功率上限 | `State::power_cap_ua` 已被 [`power_cap_curr`] 占用；两套闭环共享一个字段会互相污染 |
///
/// # 边界
///
/// | 情况 | 处理 | 理由 |
/// |---|---|---|
/// | `w == 0` | 返回 `b.curr_floor` | **降到本机最低**（见下） |
/// | 电压读不到（≤0.5V） | 返回 `b.curr_max` | 无法换算时宁可**放开**，避免因读数缺失卡在低速 |
/// | 算出的电流超上限 | 钳到 `b.curr_max` | 功率目标高于本机能力时不该越界 |
/// | 算出的电流低于下限 | 钳到 `b.curr_floor` | 驱动不接受更小的值（见 [`CURR_FLOOR_ABS_UA`]） |
///
/// # 🔴 `w == 0` 从「写 0 电流」改成「写本机最小电流」（2026-11-21）
///
/// 旧实现的语义是「**停止充电**」：直接把电流目标设成 `0` 写进节点。
/// 真机实测证明这条路**在硬件层是反的**：
///
/// ```text
/// 用户把滑块拖到最左（0W，期望"别充了"）
///   ⇒ 模块写 wired_chg_curr = 0
///   ⇒ 驱动 0.2s 后回填 18400000（= 本机能力上限，18.4A）
///   ⇒ 电池电流 0.74A → 1.93A，功率反而涨到 30W+
/// ```
///
/// `0` 在这个节点上的真实语义是「**解除限制**」，与用户意图完全相反，
/// 也是「设了 0W 却降不下来、还波动到 30W」的第一根因。
///
/// 现在 `0` 的语义改为「**降到本机能做到的最低**」：
/// 用户在界面上仍然把滑块拖到最左，模块写的是本机实测/保守下限
/// （本机 ≈ 0.70A ⇒ 约 3W），而不是会让驱动反向满速的 `0`。
///
/// ⚠️ 想真正「停止充电」需要另一个节点（`smart_chg` 控制字），
///    不在本函数职责内 —— 这里只保证**不把控制量交给会反转语义的值**。
fn tighten_curr_ua(sample: &Sample, config: &Config, b: Bounds) -> i32 {
    // ⚠️ `0` = 降到本机最低（**不是**写 0 电流，见上）
    if config.tighten_power_w == 0 {
        return b.curr_floor;
    }

    let u_v = f64::from(sample.voltage_uv) / 1e6;
    if u_v <= 0.5 {
        // 电压不可信 → 不收紧（保守放行，而不是盲目压到最低）
        return b.curr_max;
    }

    let curr = (f64::from(config.tighten_power_w) / u_v) * 1e6;
    // `as i32` 前先钳到合法区间：f64 → i32 在越界时是**饱和**转换，
    // 但显式钳更清楚，也避免负数进入后续 `clamp_curr`
    //
    // ⚠️ 下界用 `curr_floor` 而不是 `0`：驱动对 0 的解释是"解除限制"。
    curr.clamp(f64::from(b.curr_floor), f64::from(b.curr_max)) as i32
}

/// 硬保护 / 虚拟守卫的电流
///
/// # 与 [`tighten_curr_ua`] 的区别
///
/// `tighten_curr_ua` 在电压不可信（≤0.5V）时返回 `b.curr_max` —— 那是
/// **普通收紧**的取舍："读数缺失时宁可不收紧，避免卡在低速"。
///
/// 但硬保护是**安全路径**：此时已经是"温度/机身温度超过硬件保护线"，
/// 再把电流放开到 `curr_max`（本机 22A/30A）方向完全反了。2026-10-31
/// 真机（Xiaomi 17T，1% / 3.12V）就是在这个状态下反复欠压重启的。
///
/// ⇒ 电压不可信时返回 [`SAFE_HARD_CURR_UA`]（700mA），仍能充、但不会拉垮电池。
fn hard_protect_curr(sample: &Sample, config: &Config, b: Bounds) -> i32 {
    if sample.voltage_uv <= 500_000 {
        return SAFE_HARD_CURR_UA.min(b.curr_max);
    }
    tighten_curr_ua(sample, config, b)
}

/// 线性插值控制律
///
/// `sample` 是必需的：终点值要把用户的**功率**目标换算成电流
/// （见 [`tighten_curr_ua`]）。
///
/// `ceiling` 是**不收紧时实际能充到的电流**（= 功率上限换算值，
/// 由 [`power_cap_curr`] 给出）。斜坡从它往下走。
///
/// # 🔴 斜坡起点为什么必须是 `ceiling` 而不是 `b.curr_max`
///
/// 初版这里写的是 `let hi = b.curr_max`，即**硬件**电流上限。真机暴露了缺陷：
///
/// 用户设「功率上限 30W」（≈7.3A）与「降到 10W」（≈2.4A），
/// 而本机 `b.curr_max` 是 30A（≈123W）—— 斜坡就从 30A 起算：
///
/// | 温度 | 温度要求 | 功率上限 | 最终 | 用户看到 |
/// |---|---|---|---|---|
/// | 37.0℃ | 30.00 A | 7.32 A | 7.32 A | **30 W** |
/// | 38.0℃ | 20.81 A | 7.32 A | 7.32 A | **30 W** ← 用户测的就是这里 |
/// | 39.0℃ | 11.63 A | 7.32 A | 7.32 A | **30 W** |
/// | 39.5℃ | 7.03 A | 7.32 A | 7.03 A | 28.8 W ← 才开始动 |
/// | 40.0℃ | 2.44 A | 7.32 A | 2.44 A | 10 W |
///
/// ⇒ **37~39.4℃ 这段（2.4℃，占整个过渡区间的 80%）温度设置在界面上
///    完全看不出效果** —— 因为斜坡要求的电流一直高于功率上限。
///
/// 用户在 38℃ 观察、发现"还是 30W"，得出的结论自然是"降速失效了"。
/// 事件日志却显示收紧**确实触发了**（`Normal → Tightening @ 37.4℃`）——
/// 失效的不是触发，是**幅度**：它被功率上限整段盖住了。
///
/// 起点改成 `min(硬件上限, 功率上限)` 后，同一配置变成：
///
/// | 温度 | 最终功率 |
/// |---|---|
/// | 37.0℃ | 30.0 W（= 用户设的上限，符合预期） |
/// | 38.0℃ | **23.3 W**（能看到在降） |
/// | 39.0℃ | **16.7 W** |
/// | 40.0℃ | 10.0 W（= 用户设的终点） |
///
/// 语义也更对：「从你现在充的速度开始，降到我要的目标」——
/// 而"现在充的速度"就是功率上限（或硬件上限，取更小的那个）。
fn ramp_target(sample: &Sample, temp: f32, config: &Config, b: Bounds, ceiling: i32) -> i32 {
    let start = config.tighten_temp;
    let end = ramp_end(config, b);

    let lo_curr = tighten_curr_ua(sample, config, b);

    // 起点 = 不收紧时实际能达到的电流；再夹到不小于终点，
    // 否则（功率上限低于「降到多少」时）斜坡会"越降越高" —— 语义反了。
    let hi_curr = b.curr_max.min(ceiling).max(lo_curr);

    if temp <= start {
        return clamp_ctrl(hi_curr, b);
    }
    if temp >= end || (end - start).abs() < f32::EPSILON {
        return clamp_ctrl(lo_curr, b);
    }
    let ratio = (temp - start) / (end - start);
    let hi = hi_curr as f32;
    let lo = lo_curr as f32;
    let v = hi - (hi - lo) * ratio;
    clamp_ctrl(v as i32, b)
}

// 🔴 2026-10-14 删除 `gear_for_temp()`
//
// 它把温度线性映射到档位（0~15）参与收紧。删除理由见 `decide_with` 的
// 收紧分支：档位是 16 个台阶、电流是 18401 个台阶，用台阶表达连续渐变
// 必然跳变；且档位 14/15 会**切断快充**，导致用户在高温区设的
// "降到多少"被静默压掉。
//
// ⚠️ 删除后若还需要"按温度收紧档位"，注意先解决上述问题 ——
//    真机实测数据见 `docs/03-契约-节点契约表.md` §2A。
