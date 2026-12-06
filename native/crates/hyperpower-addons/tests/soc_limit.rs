//! 充电上限功能的离线测试（**用假的节点树，不碰真机**）
//!
//! 覆盖三层：
//!
//! | 层 | 内容 |
//! |---|---|
//! | 纯逻辑 | 控制字编解码（对照真机实测出的对照表） |
//! | 行为 | 零写入 / 写回 / 回读校验 / 探测 |
//! | 容错 | 配置非法、节点不可用、熔断 |
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;

use hyperpower_addons::addon::{Addon, ProbeOutcome};
use hyperpower_addons::io::AddonIo;
use hyperpower_addons::runner::{AddonRunner, AddonSlot, TRIP_AFTER_FAILURES};
use hyperpower_addons::soc_limit::{logic, FullChargeState, SocLimit, SocLimitConfig};

// ============================================================
//  假的节点树
// ============================================================

const CTRL: &str = "/sys/class/xm_power/charger/smart_charge/smart_chg";
const READ: &str = "/sys/class/xm_power/charger/smart_charge/soc_limit";

/// 标准 Linux `power_supply` 框架的控制节点（2026-10-19 真机那一类）
///
/// ⚠️ 与小米的两个关键差异，正是本轮改动的全部理由：
/// | 差异 | 小米 | 标准 |
/// |---|---|---|
/// | 写入格式 | 控制字 `0x500011` | **纯百分比** `80` |
/// | 生效值在哪 | 同目录的 `soc_limit` | **控制节点自己** |
const STD_CTRL: &str = "/sys/class/power_supply/battery/charge_control_end_threshold";

/// MTK 厂商百分比节点（小米 17T / chagall，MT6899）
///
/// 与 [`STD_CTRL`] 同为 percent 方言，但**没有** `charge_control_en` 使能位，
/// 且写入是否被驱动接受未经真机确认（见 `SMART_CHG_CANDIDATES` 的注释）。
const MTK_SC_TUISOC: &str = "/sys/class/power_supply/usb/device/sc_tuisoc";

/// **使能节点**（高通标准框架）
///
/// ⚠️ 这个节点是 2026-10-19 真机（K70 Pro）查出来的关键：
///    它不为 `1` 时，写 [`STD_CTRL`] **表面成功、实际被吞**。
const STD_EN: &str = "/sys/class/qcom-battery/charge_control_en";

/// 系统显示电量（`capacity`）—— 用户看到的那个数
const CAPACITY: &str = "/sys/class/power_supply/battery/capacity";

/// 电量计口径 SOC（`fg1_rsoc`）
///
/// ⚠️ 2026-11-19 真机反馈修正：标准接口的 `charge_control_end_threshold`
///    按**系统电量**（`capacity`）截止，不按这个值；它只用于满充计数、
///    界面诊断，以及小米控制字方言下的显示同步。
const RSOC: &str = "/sys/class/qcom-battery/fg1_rsoc";

/// 系统电量覆盖节点（可写，用来把电池图标校正成驱动真实值）
const FAKE_SOC: &str = "/sys/class/qcom-battery/fake_soc";

/// 充电状态节点（满充完成判据之一）
const STATUS: &str = "/sys/class/power_supply/battery/status";

/// 定期满充的状态文件 id（与后端 `config::STATE_ID` 一致）
const STATE_ID: &str = hyperpower_addons::soc_limit::config::STATE_ID;

#[derive(Debug, Default)]
struct FakeIo {
    files: HashMap<String, String>,
    writable: Vec<String>,
    /// 模拟"写了但不生效"（例如被系统的默认值立刻覆盖）
    write_ignored: bool,
    /// 记录所有写入，用于断言"有没有写"
    write_log: Vec<(String, String)>,
    /// 是否插着充电器（`is_plugged()` 的返回值）
    ///
    /// 默认 `true` —— 绝大多数测试关心的是"有电时怎么写"，
    /// 只有专门测省电逻辑的用例才需要改成 `false`。
    plugged: bool,
    /// 附加功能持久化状态（id → JSON）—— 模拟宿主的状态文件
    ///
    /// 用内存表而不是临时文件：测试不碰真实文件系统（R4 的测试纪律），
    /// 也能直接注入"重启前保存的状态"来验证跨重启逻辑。
    states: HashMap<String, String>,
}

impl FakeIo {
    /// 一个正常的 HyperOS 节点树（smart_chg 可写，当前生效值 80）
    fn hyperos() -> Self {
        let mut files = HashMap::new();
        files.insert(CTRL.to_string(), "80".to_string());
        files.insert(READ.to_string(), "80".to_string());
        Self {
            files,
            writable: vec![CTRL.to_string()],
            write_ignored: false,
            write_log: Vec::new(),
            plugged: true,
            states: HashMap::new(),
        }
    }

    /// 标准 `power_supply` 框架的节点树（**没有** `soc_limit`，当前不限制）
    ///
    /// `charge_control_end_threshold` 的 `100` 表示"不限制"，
    /// 与小米驱动里 `soc_limit = 100` 的语义一致。
    fn standard_psys() -> Self {
        let mut files = HashMap::new();
        files.insert(STD_CTRL.to_string(), "100".to_string());
        Self {
            files,
            writable: vec![STD_CTRL.to_string()],
            write_ignored: false,
            write_log: Vec::new(),
            plugged: true,
            states: HashMap::new(),
        }
    }

    /// MTK 厂商百分比节点的节点树（小米 17T / chagall）
    ///
    /// 与 [`standard_psys`](Self::standard_psys) 的差异：节点在 `usb/device/` 下，
    /// **没有** `charge_control_en` 使能位（`node_enable` 探测不到）。
    fn mtk_sc_tuisoc() -> Self {
        let mut files = HashMap::new();
        files.insert(MTK_SC_TUISOC.to_string(), "100".to_string());
        Self {
            files,
            writable: vec![MTK_SC_TUISOC.to_string()],
            write_ignored: false,
            write_log: Vec::new(),
            plugged: true,
            states: HashMap::new(),
        }
    }

    /// **K70 Pro 的真实节点树**（2026-10-19 真机实测）
    ///
    /// 与 [`standard_psys`](Self::standard_psys) 的区别：多一个
    /// `charge_control_en` 使能节点，且**未开使能时写入会被驱动吞掉**。
    ///
    /// | `en` | 写 threshold=95 | 读回 |
    /// |---|---|---|
    /// | `0` | `write()` 返回**成功**（谎报） | **0** |
    /// | `1` | 成功 | **95** |
    fn k70pro() -> Self {
        let mut files = HashMap::new();
        files.insert(STD_CTRL.to_string(), "0".to_string());
        files.insert(STD_EN.to_string(), "0".to_string());
        Self {
            files,
            writable: vec![STD_CTRL.to_string(), STD_EN.to_string()],
            write_ignored: false,
            write_log: Vec::new(),
            plugged: true,
            states: HashMap::new(),
        }
    }

    /// 拔掉充电器
    fn unplugged(mut self) -> Self {
        self.plugged = false;
        self
    }

    /// K70 Pro + **暴露 rsoc**（用于验证 SOC 口径校正）
    ///
    /// ⚠️ 刻意做成独立的工厂而不改 [`Self::k70pro`]：一改就会让所有
    ///    既有测试的写入值跟着变，噪音太大。
    fn k70pro_with_rsoc(capacity: u8, rsoc: u8) -> Self {
        let mut io = Self::k70pro();
        io.files.insert(CAPACITY.to_string(), capacity.to_string());
        io.files.insert(RSOC.to_string(), rsoc.to_string());
        io
    }

    /// K70 Pro + rsoc + **可写的 fake_soc**（验证电量显示校正）
    fn k70pro_with_display(capacity: u8, rsoc: u8, fake_soc: &str) -> Self {
        let mut io = Self::k70pro_with_rsoc(capacity, rsoc);
        io.files.insert(FAKE_SOC.to_string(), fake_soc.to_string());
        io.writable.push(FAKE_SOC.to_string());
        io
    }

    /// K70 Pro + 跟随 SOC 所需的全部节点（capacity / rsoc / fake_soc / status）
    fn k70pro_follow(capacity: u8, rsoc: u8, status: &str) -> Self {
        let mut io = Self::k70pro_with_display(capacity, rsoc, "-22");
        io.files.insert(STATUS.to_string(), status.to_string());
        io
    }

    /// 小米控制字方言 + rsoc（验证同步只在支持的方言下工作）
    fn hyperos_with_rsoc(capacity: u8, rsoc: u8) -> Self {
        let mut io = Self::hyperos();
        io.files.insert(CAPACITY.to_string(), capacity.to_string());
        io.files.insert(RSOC.to_string(), rsoc.to_string());
        io
    }

    /// 小米控制字方言 + rsoc + 可写的 fake_soc
    fn hyperos_with_display(capacity: u8, rsoc: u8, fake_soc: &str) -> Self {
        let mut io = Self::hyperos_with_rsoc(capacity, rsoc);
        io.files.insert(FAKE_SOC.to_string(), fake_soc.to_string());
        io.writable.push(FAKE_SOC.to_string());
        io
    }

    fn writes(&self) -> usize {
        self.write_log.len()
    }
}

impl AddonIo for FakeIo {
    fn exists(&mut self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    fn writable(&mut self, path: &str) -> bool {
        self.writable.iter().any(|p| p == path)
    }

    fn is_plugged(&mut self) -> bool {
        self.plugged
    }

    fn load_state(&mut self, id: &str) -> Option<String> {
        self.states.get(id).cloned()
    }

    fn save_state(&mut self, id: &str, json: &str) -> Result<(), String> {
        self.states.insert(id.to_string(), json.to_string());
        Ok(())
    }

    fn read(&mut self, path: &str) -> Result<String, String> {
        // 复现真机行为：`fake_soc` 会把 `battery/capacity` 也覆盖成 SOC。
        // 跟随模式必须临时恢复原值才能读到驱动实际比较的原始容量。
        if path == CAPACITY {
            if let Some(fake) = self.files.get(FAKE_SOC) {
                if let Ok(v) = fake.trim().parse::<i32>() {
                    if v >= 0 {
                        return Ok(v.to_string());
                    }
                }
            }
        }
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| format!("节点不存在: {path}"))
    }

    fn write(&mut self, path: &str, value: &str) -> Result<(), String> {
        if !self.writable.iter().any(|p| p == path) {
            return Err(format!("节点不可写: {path}"));
        }
        self.write_log.push((path.to_string(), value.to_string()));

        if self.write_ignored {
            return Ok(());
        }

        // ── 使能节点：纯 0/1，直接保存 ──
        //
        // ⚠️ 不处理它的话会掉进下面的 `parse_word`（它没有 `0x` 前缀
        //    ⇒ 返回 None ⇒ 静默 Ok 且不更新文件）—— 于是"写使能"看起来
        //    成功、实际没变，测试会测出假的"回读不符"。
        if path.ends_with("charge_control_en") {
            self.files
                .insert(path.to_string(), value.trim().to_string());
            return Ok(());
        }

        // ── 系统电量覆盖节点：纯数字，直接保存 ──
        //
        // ⚠️ 不单独处理的话会掉进下面的 `parse_word`（它要求 `0x` 前缀）
        //    ⇒ 返回 None ⇒ 静默 Ok 且**不更新文件** —— 于是"写成功"但
        //    读回还是旧值，测试测出假的失败。
        //
        // 注意原值是负数（`-22` = 不覆盖），所以这里**不能用 u8 解析**。
        if path.ends_with("fake_soc") {
            self.files
                .insert(path.to_string(), value.trim().to_string());
            return Ok(());
        }

        // ── MTK 厂商百分比节点（`sc_tuisoc`）：纯百分比，**没有使能位** ──
        //
        // ⚠️ 不能走下面的小米分支：`"80"` 没有 `0x` 前缀 ⇒ `parse_word`
        //    返回 None ⇒ 静默 Ok 且不更新文件 ⇒ 测试测出假的"回读不符"。
        if path.ends_with("sc_tuisoc") {
            if let Ok(v) = value.trim().parse::<u8>() {
                self.files.insert(path.to_string(), v.to_string());
            }
            return Ok(());
        }

        // ── 标准框架：写入的是**纯百分比**，节点自己就是生效值 ──
        //
        // ⚠️ 必须与小米分支分开：若照小米那套 `parse_word` 解析 `"80"`，
        //    会因为缺少 `0x` 前缀而直接返回 Ok 且**不更新任何文件** ——
        //    于是回读永远是旧值、每拍都报"回读不符"，而假驱动其实
        //    什么都没做。那样测出来的"失败"是假的。
        if path.ends_with("charge_control_end_threshold") {
            // 🔴 **复现 K70 Pro 的真机行为**：使能位不为 1 时写入被吞
            //
            // `write()` 仍返回 Ok（驱动谎言），但值不保存、读回不变。
            // 这正是模块曾经误判"回读不符 → 有程序在抢 → 熔断"的根因。
            let en_on = self
                .files
                .get(STD_EN)
                .map(|v| v.trim() != "0")
                .unwrap_or(true);
            if en_on {
                if let Ok(v) = value.trim().parse::<u8>() {
                    self.files.insert(path.to_string(), v.to_string());
                }
            }
            return Ok(());
        }

        // 模拟驱动语义：低 16 位必须含 0x11 使能位才应用
        let Some(word) = parse_word(value) else {
            return Ok(());
        };
        let dir = path.rsplit_once('/').map_or("", |(d, _)| d);
        let read_path = format!("{dir}/soc_limit");
        if word & logic::ENABLE_FLAGS == logic::ENABLE_FLAGS {
            let (soc, _flags) = logic::decode(word);
            self.files.insert(read_path, soc.to_string());
        } else {
            // 使能位缺失 → 不应用（驱动回落"无限制"）
            self.files.insert(read_path, "100".to_string());
        }
        Ok(())
    }
}

fn parse_word(s: &str) -> Option<u32> {
    let t = s.trim();
    let hex = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))?;
    u32::from_str_radix(hex, 16).ok()
}

fn enabled_config(soc: u8) -> SocLimitConfig {
    SocLimitConfig {
        enabled: true,
        soc,
        ..SocLimitConfig::default()
    }
}

/// 构造"已探测"的功能实例
fn probed(config: SocLimitConfig, io: &mut FakeIo) -> SocLimit {
    let mut a = SocLimit::new(config);
    let outcome = a.probe(io);
    assert!(outcome.is_supported(), "该假节点树应当被判定为支持");
    a
}

/// 「已启用充电上限 + 开启定期满充」的配置（10 个完整循环 / 7 天）
fn full_config(soc: u8) -> SocLimitConfig {
    SocLimitConfig {
        enabled: true,
        soc,
        full_enabled: true,
        full_after_cycles: 10,
        full_interval_days: 7,
        ..SocLimitConfig::default()
    }
}

/// 给假节点树补上定期满充要用的采样节点
fn with_soc_nodes(mut io: FakeIo, capacity: u8) -> FakeIo {
    io.files.insert(CAPACITY.to_string(), capacity.to_string());
    io.files.insert(STATUS.to_string(), "Charging".to_string());
    io
}

/// 注入一份「上次进程保存的状态」（模拟重启后读到的状态文件）
fn seed_state(io: &mut FakeIo, state: &FullChargeState) {
    let json = serde_json::to_string(state).expect("状态应可序列化");
    io.states.insert(STATE_ID.to_string(), json);
}

// ============================================================
//  ① 纯逻辑：控制字（对照真机实测表）
// ============================================================

#[test]
fn 控制字编码与hyperc实测表一致() {
    assert_eq!(logic::format_word(logic::encode(100)), "0x640011");
    assert_eq!(logic::format_word(logic::encode(90)), "0x5A0011");
    assert_eq!(logic::format_word(logic::encode(85)), "0x550011");
    assert_eq!(logic::format_word(logic::encode(80)), "0x500011");
    assert_eq!(logic::format_word(logic::encode(70)), "0x460011");
    assert_eq!(logic::format_word(logic::encode(60)), "0x3C0011");
}

#[test]
fn 使能位必须是0x11() {
    assert_eq!(logic::encode(80) & 0xFFFF, 0x11, "低 16 位必须含使能位");
    let (soc, flags) = logic::decode(logic::encode(87));
    assert_eq!(soc, 87);
    assert_eq!(flags, 0x11);
}

#[test]
fn 上限被钳到本机区间() {
    // 用本机检测出的区间（K90PM 实测 60~100）
    assert_eq!(logic::clamp_soc(10, 60, 100), 60);
    assert_eq!(logic::clamp_soc(60, 60, 100), 60);
    assert_eq!(logic::clamp_soc(100, 60, 100), 100);
    assert_eq!(logic::clamp_soc(200, 60, 100), 100);
}

#[test]
fn 上限按不同机型的区间钳位() {
    // ⚠️ 这是"不硬编码 60~100"的核心验证：
    //    某机型检测出 50~90，就必须按 50~90 钳，而不是 60~100。
    assert_eq!(logic::clamp_soc(55, 50, 90), 55, "50~90 机型允许 55%");
    assert_eq!(logic::clamp_soc(40, 50, 90), 50, "低于下限被抬到 50");
    assert_eq!(logic::clamp_soc(95, 50, 90), 90, "高于上限被压到 90");
}

#[test]
fn 荒谬区间退回兜底() {
    // 反向区间（min > max）不应导致"钳到不可能的值"
    let v = logic::clamp_soc(80, 90, 50);
    assert!(
        (60..=100).contains(&v),
        "区间反了应退回兜底 60~100，实得 {v}"
    );
    // 超出物理范围的区间接物理护栏
    assert_eq!(
        logic::clamp_soc(80, 0, 200),
        80,
        "80 在任何合法区间内都应保持"
    );
}

#[test]
fn 兜底钳位与物理常量一致() {
    // 兜底下限 = 55（2026-10-19 真机 dmesg 实测：
    //   `Charge control end_threshold should be within [55 100]`）
    assert_eq!(logic::clamp_soc_default(10), 55);
    assert_eq!(logic::clamp_soc_default(80), 80);
    assert_eq!(logic::clamp_soc_default(200), 100);
}

#[test]
fn 生效值解析() {
    assert_eq!(logic::parse_active("80\n"), Some(80));
    assert_eq!(logic::parse_active(" 90 "), Some(90));
    assert_eq!(
        logic::parse_active("0"),
        Some(0),
        "0 是驱动特殊态，仍可解析"
    );
    assert_eq!(logic::parse_active("abc"), None);
    assert_eq!(logic::parse_active(""), None);
    assert_eq!(logic::parse_active("-1"), None);
}

#[test]
fn 是否需要写回() {
    assert!(!logic::needs_rewrite(80, Some(80)), "已一致 → 不写");
    assert!(logic::needs_rewrite(80, Some(90)), "被改过 → 写回");
    assert!(logic::needs_rewrite(80, Some(0)), "特殊态 → 写回");
    assert!(logic::needs_rewrite(80, None), "读不到 → 尝试写回");
}

// ============================================================
//  ② 行为：未启用必须"零写入"
// ============================================================

#[test]
fn 未启用时一个字都不写() {
    let mut io = FakeIo::hyperos();
    // 把当前生效值改成 90，制造"与目标不一致"的情形
    io.files.insert(READ.to_string(), "90".to_string());

    let mut addon = probed(SocLimitConfig::default(), &mut io); // 默认 enabled=false
    let outcome = addon.tick(&mut io, 0);

    assert!(!outcome.wrote, "未启用时不得写节点");
    assert!(outcome.is_ok());
    assert_eq!(io.writes(), 0, "写入日志必须为空");
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("90"),
        "现有值不得被改动"
    );
}

#[test]
fn 控制字方言release保留仍生效的限制() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(80), &mut io);
    addon.tick(&mut io, 0);
    io.write_log.clear();

    let outcome = addon.release(&mut io);
    assert!(outcome.is_ok());
    assert!(!outcome.wrote);
    assert_eq!(
        io.writes(),
        0,
        "worker shutdown 不应撤销仍启用的 Xiaomi 上限"
    );
    assert_eq!(io.files.get(READ).map(String::as_str), Some("80"));
}

// ============================================================
//  ②.2 🔴 关闭功能必须撤销**我们自己写进驱动**的上限
// ============================================================
//
// # 2026-12-06 真机事故
//
// 用户关闭充电上限后，驱动 `soc_limit` 仍读 90：实测 `current_now=3 mA`、
// 功率 `0.02 W` —— 充到 90% 就停，界面却显示"未启用"。
// 根因是小米 `smart_chg` 的控制字是**持久**的驱动状态，而"关闭功能"是零写入。
//
// 修复：撤销，但只撤销**仍属于本模块的**那个上限。

#[test]
fn 关闭功能撤销小米方写过上限() {
    let mut io = FakeIo::hyperos(); // smart_chg=80 / soc_limit=80
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("90"),
        "前提：启用时真的把 90 写进了驱动"
    );

    let mut off = enabled_config(90);
    off.enabled = false;
    addon.set_config(off);

    let outcome = addon.tick(&mut io, 1);
    assert!(outcome.wrote, "撤销是一次真实写入");
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("100"),
        "关闭功能后上限必须回到 100%，否则用户仍充不满"
    );

    // 只撤销一次：标记清空后不再重复写
    let before = io.writes();
    addon.tick(&mut io, 2);
    assert_eq!(io.writes(), before, "撤销过一次就不该再写节点");
}

#[test]
fn 关闭功能不覆盖别家的上限() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(io.files.get(READ).map(String::as_str), Some("90"));

    // 系统自带的智能断充把节点改成 80（默认值）⇒ 限制已不由我们负责
    io.files.insert(READ.to_string(), "80".to_string());

    let mut off = enabled_config(90);
    off.enabled = false;
    addon.set_config(off);

    let before = io.writes();
    let outcome = addon.tick(&mut io, 1);
    assert!(!outcome.wrote);
    assert_eq!(io.writes(), before, "已被接管 ⇒ 一个字都不写");
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("80"),
        "不得覆盖系统自己的上限"
    );
}

#[test]
fn 重启后关闭功能仍能撤销() {
    // 模拟：启用时写过 90，随后 worker 重启（内存标记清零），用户先关了功能
    let mut io = FakeIo::hyperos();
    io.files.insert(READ.to_string(), "90".to_string());
    seed_state(
        &mut io,
        &FullChargeState {
            applied_soc: Some(90),
            ..FullChargeState::default()
        },
    );

    let mut off = enabled_config(90);
    off.enabled = false;
    let mut addon = probed(off, &mut io); // 新进程：`last_written` 是 None
    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "状态文件里的标记必须能撑起这次撤销");
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("100"),
        "重启不能让用户的 90% 上限变成永久限制"
    );
}

#[test]
fn 标准方言关闭按所有权撤销阈值并归还本模块使能位() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("90"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(addon.full_state().applied_soc, Some(90));
    assert!(addon.full_state().owns_enable);

    let mut off = enabled_config(90);
    off.enabled = false;
    addon.set_config(off);

    io.write_log.clear();
    let outcome = addon.tick(&mut io, 1);
    assert!(outcome.is_ok(), "标准百分比撤销应验证通过：{outcome:?}");
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("100"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("0"));
    assert_eq!(addon.full_state().applied_soc, None);
    assert!(!addon.full_state().owns_enable);
    assert_eq!(
        io.write_log,
        vec![
            (STD_CTRL.to_string(), "100".to_string()),
            (STD_EN.to_string(), "0".to_string()),
        ],
        "必须先在 en=1 时恢复阈值，再关闭本模块打开的 en"
    );
}

#[test]
fn 标准方言release恢复上限并关闭本模块打开的en() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    io.write_log.clear();

    let outcome = addon.release(&mut io);
    assert!(outcome.is_ok(), "release清理失败：{outcome:?}");
    assert!(outcome.wrote);
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("100"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("0"));
    assert_eq!(addon.full_state().applied_soc, None);
    assert!(!addon.full_state().owns_enable);
}

#[test]
fn 标准方言release首次调用也加载持久所有权() {
    let mut io = FakeIo::k70pro();
    io.files.insert(STD_CTRL.to_string(), "90".to_string());
    io.files.insert(STD_EN.to_string(), "1".to_string());
    seed_state(
        &mut io,
        &FullChargeState {
            applied_soc: Some(90),
            owns_enable: true,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(enabled_config(90), &mut io);

    let outcome = addon.release(&mut io);
    assert!(
        outcome.is_ok(),
        "从磁盘读回的所有权应能执行清理：{outcome:?}"
    );
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("100"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("0"));
    assert_eq!(addon.full_state().applied_soc, None);
    assert!(!addon.full_state().owns_enable);
}

#[test]
fn 标准方言release保留系统原有en且不覆盖外部阈值() {
    let mut io = FakeIo::k70pro();
    io.files.insert(STD_EN.to_string(), "1".to_string());
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert!(!addon.full_state().owns_enable);
    io.files.insert(STD_CTRL.to_string(), "80".to_string());
    io.write_log.clear();

    let outcome = addon.release(&mut io);
    assert!(outcome.is_ok());
    assert!(!outcome.wrote);
    assert!(io.write_log.is_empty(), "不得改写系统接管的阈值/en");
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("80"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(addon.full_state().applied_soc, None);
    assert!(!addon.full_state().owns_enable);
}

#[test]
fn 旧状态缺少en所有权字段时默认不取得系统使能位() {
    let state: FullChargeState =
        serde_json::from_str(r#"{"applied_soc":90}"#).expect("旧状态 schema 应兼容缺失的新字段");
    assert_eq!(state.applied_soc, Some(90));
    assert!(!state.owns_enable);
}

#[test]
fn 标准方言en读取失败时release保留所有权且不动阈值() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    io.files.remove(STD_EN);
    io.write_log.clear();

    let outcome = addon.release(&mut io);
    assert!(outcome.error.is_some());
    assert_eq!(addon.full_state().applied_soc, Some(90));
    assert!(addon.full_state().owns_enable);
    assert!(io.write_log.is_empty(), "en未知时不得写百分比节点");
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("90"));
}

#[test]
fn sc_tuisoc的release按所有权恢复到100() {
    let mut io = FakeIo::mtk_sc_tuisoc();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(io.files.get(MTK_SC_TUISOC).map(String::as_str), Some("90"));
    io.write_log.clear();

    let outcome = addon.release(&mut io);
    assert!(outcome.is_ok());
    assert!(outcome.wrote);
    assert_eq!(io.files.get(MTK_SC_TUISOC).map(String::as_str), Some("100"));
    assert_eq!(addon.full_state().applied_soc, None);
}

#[test]
fn 关闭时回读失败或写入未生效会保留撤销标记() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(addon.full_state().applied_soc, Some(90));

    let mut off = enabled_config(90);
    off.enabled = false;
    addon.set_config(off);

    // 未知读值不能被当成“系统已接管”，否则重试标记会丢失。
    io.files.remove(READ);
    io.write_log.clear();
    addon.tick(&mut io, 1);
    assert_eq!(addon.full_state().applied_soc, Some(90));
    assert!(io.write_log.iter().all(|(path, _)| path != CTRL));

    // 即使 write() 返回成功，读回仍是原限制也必须保留标记并重试。
    io.files.insert(READ.to_string(), "90".to_string());
    io.write_ignored = true;
    io.write_log.clear();
    let outcome = addon.tick(&mut io, 2);
    assert!(outcome.wrote, "撤销写尝试应体现在 tick outcome 中");
    assert_eq!(io.files.get(READ).map(String::as_str), Some("90"));
    assert_eq!(addon.full_state().applied_soc, Some(90));
    assert!(io
        .write_log
        .iter()
        .any(|(path, value)| path == CTRL && value == "0x640011"));
}

// ============================================================
//  ②.5 省电：未充电时跳过巡检
// ============================================================

/// 🔴 **回归守卫**：未达设定电量时，写入值就是**用户设定的值**
///
/// # 背景（2026-10-20，K70 Pro）
///
/// 本机的 `charge_control_end_threshold` 按驱动内部的 `rsoc` 比较，
/// 而系统电量显示的是 `capacity`，两者差 **6~20% 且不是常数**。
///
/// ⇒ 改成闭环：模块盯 `capacity`，到点才压低阈值（见下一个测试）。
///   没到点时**原样写设定值**，不做任何折算。
#[test]
fn 未达设定时写入用户设定值() {
    // 系统显示 60%，设定 83% ⇒ 还没到
    let mut io = FakeIo::k70pro_with_rsoc(60, 58);

    let mut addon = probed(enabled_config(83), &mut io);
    addon.tick(&mut io, 0);

    let wrote_vals: Vec<&str> = io
        .write_log
        .iter()
        .filter(|(p, _)| p == STD_CTRL)
        .map(|(_, v)| v.as_str())
        .collect();

    assert_eq!(
        wrote_vals,
        vec!["83"],
        "没到设定值时写入用户设定值，不能按 capacity/rsoc 偏差折算"
    );
}

/// 没有 `rsoc` / `fake_soc` 节点时，行为完全一样（本来就只用设定值）
#[test]
fn 没有容量节点时行为相同() {
    let mut io = FakeIo::k70pro();

    let mut addon = probed(enabled_config(83), &mut io);
    addon.tick(&mut io, 0);

    let wrote_vals: Vec<&str> = io
        .write_log
        .iter()
        .filter(|(p, _)| p == STD_CTRL)
        .map(|(_, v)| v.as_str())
        .collect();

    assert_eq!(wrote_vals, vec!["83"], "没有容量节点时也写设定值");
}

/// 🔴 **回归守卫**：`soc_active` 显示的是**用户设定值**
///
/// # 真机反馈（2026-10-20）
///
/// 「设定的充电上限与生效中的怎么不一样」
///
/// 之前两次不一致都是把**节点内部值**暴露成了"生效值"。
/// 现在写入值恒等于设定值（`fake_soc` 已把两边校正到同一口径），
/// 所以显示值与目标天然相等。
#[test]
fn 生效值显示用户设定的值() {
    let mut io = FakeIo::k70pro_with_rsoc(99, 79);

    let mut addon = probed(enabled_config(85), &mut io);
    addon.tick(&mut io, 0);

    // 直写：节点里就是 85
    let node_val = io
        .write_log
        .iter()
        .find(|(p, _)| p == STD_CTRL)
        .map(|(_, v)| v.clone());
    assert_eq!(
        node_val.as_deref(),
        Some("85"),
        "节点里写的必须就是用户设定的 85"
    );

    let s = addon.status();
    assert_eq!(
        s.detail["soc_active"], 85,
        "界面显示的生效值必须是用户设定的 85"
    );
    assert_eq!(s.detail["soc_target"], 85);
    assert_eq!(s.detail["soc_in_effect"], true);
}

/// 关闭功能时不显示"生效中的上限"（诚实显示「—」）
#[test]
fn 关闭功能时不显示生效值() {
    let mut io = FakeIo::k70pro_with_rsoc(80, 78);
    let mut cfg = enabled_config(80);
    cfg.enabled = false;

    let mut addon = probed(cfg, &mut io);
    addon.tick(&mut io, 0);

    let s = addon.status();
    assert_eq!(
        s.detail["soc_active"],
        serde_json::Value::Null,
        "功能关着时没有生效值可言"
    );
    assert_eq!(s.detail["soc_in_effect"], false);
}

/// 🔴 **回归守卫**：小米控制字方言下把系统电量显示校正成驱动真实电量
///
/// # 用户要求（2026-10-20）
///
/// 「充电上限设置成 95，写入驱动 95，**系统显示 95**；
///   系统显示不准，按驱动读取的电量调整」
///
/// ⚠️ 2026-11-19 真机反馈修正：这个同步**只对小米控制字方言成立**。
///    标准 `power_supply` 的 `charge_control_end_threshold` 按系统电量
///    截止，同步会造成「设 90、显示 85 就停」——见后面的标准接口用例。
#[test]
fn 把系统显示校正成驱动真实电量() {
    // 图标显示 95（虚高），驱动真实 82
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");

    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("82"),
        "fake_soc 应写成驱动真实电量 82，让图标与驱动同口径"
    );
}

/// 禁用功能时**必须恢复** `fake_soc` 原值
///
/// 不恢复的后果：电池图标会一直显示模块最后写入的假电量，
/// 与实际严重脱节。
#[test]
fn 禁用时恢复系统电量显示() {
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");

    // 先启用跑一拍（写入 fake_soc = 82）
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(io.files.get(FAKE_SOC).map(String::as_str), Some("82"));

    // 再禁用（配置改掉后重载）
    let mut off = enabled_config(90);
    off.enabled = false;
    addon.set_config(off);
    addon.tick(&mut io, 1);

    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("-22"),
        "禁用后必须恢复原值 -22，否则图标会一直显示假电量"
    );
}

/// `rsoc` 没变时不重复写 `fake_soc`（省掉无谓的 sysfs 写）
#[test]
fn rsoc未变时不重复写fake_soc() {
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");

    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    let first = io.write_log.iter().filter(|(p, _)| p == FAKE_SOC).count();
    assert_eq!(first, 1, "第一拍应写一次");

    // 再跑三拍，rsoc 不变
    for i in 1..4 {
        addon.tick(&mut io, 100 + i);
    }
    let total = io.write_log.iter().filter(|(p, _)| p == FAKE_SOC).count();
    assert_eq!(total, 1, "rsoc 没变就不该重复写，实得 {total} 次");
}

/// 没有 `fake_soc` 节点时不写任何东西（不影响既有行为）
#[test]
fn 没有fake_soc节点时不写() {
    let mut io = FakeIo::hyperos_with_rsoc(95, 82);

    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(
        io.write_log.iter().filter(|(p, _)| p == FAKE_SOC).count(),
        0,
        "没有该节点时不该尝试写"
    );
}

// ============================================================
//  ②.6 电量显示同步（`limit.sync_display`，2026-11-18）
// ============================================================

/// 关闭同步后**不写** `fake_soc`（保持系统自己的算法）
#[test]
fn 关闭同步时不写fake_soc() {
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");

    let mut cfg = enabled_config(90);
    cfg.sync_display = false;
    let mut addon = probed(cfg, &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(
        io.write_log.iter().filter(|(p, _)| p == FAKE_SOC).count(),
        0,
        "同步关着时一次都不该写"
    );
    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("-22"),
        "原值不得被改动"
    );
}

/// 运行中关闭同步 ⇒ **恢复** `fake_soc` 原值
///
/// # 为什么不能只是"不写"
///
/// 停止写入后，图标会停在**最后一次同步的结果**上 —— 那个值会随
/// 电量变化而越来越不准（`fake_soc` 是覆盖值，驱动不再更新它）。
/// ⇒ 必须显式写回原值（本机原值是负数，表示"不覆盖"）。
#[test]
fn 关闭同步时恢复系统电量显示() {
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");

    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("82"),
        "先同步一次，作为恢复的对照"
    );

    let mut cfg = enabled_config(90);
    cfg.sync_display = false;
    addon.set_config(cfg);
    addon.tick(&mut io, 1);

    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("-22"),
        "关闭同步后必须恢复原值，不能停在过期的 82"
    );
}

/// 状态里如实报告同步开关 / 是否具备条件 / 是否正在改写
///
/// 界面据此决定开关是否可点：`sync_available=false` 时置灰并说明原因，
/// 不能让用户点了没反应。
#[test]
fn 状态里报告同步能力() {
    // 有 `fg1_rsoc` + 可写 `fake_soc` ⇒ 具备条件，跑过一拍后处于改写中
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);

    let s = addon.status();
    assert_eq!(s.detail["sync_display"], true, "默认开启");
    assert_eq!(s.detail["sync_available"], true);
    assert_eq!(s.detail["sync_engaged"], true, "写过 fake_soc ⇒ 正在改写");
    assert_eq!(s.detail["node_rsoc"], RSOC);
    assert_eq!(s.detail["node_fake_soc"], FAKE_SOC);

    // 没有 `fake_soc` 的机型：可用性必须如实报 `false`（界面置灰开关）
    let mut io2 = FakeIo::hyperos_with_rsoc(95, 82);
    let mut addon2 = probed(enabled_config(90), &mut io2);
    addon2.tick(&mut io2, 0);

    let s2 = addon2.status();
    assert_eq!(s2.detail["sync_available"], false);
    assert_eq!(s2.detail["sync_engaged"], false);
    assert_eq!(
        s2.detail["node_fake_soc"],
        serde_json::Value::Null,
        "没探测到时应当是 null 而不是空串"
    );

    // 标准接口：节点齐全，但方言不支持 ⇒ 必须如实报 false + 原因
    let mut io3 = FakeIo::k70pro_with_display(95, 82, "-22");
    let mut addon3 = probed(enabled_config(90), &mut io3);
    addon3.tick(&mut io3, 0);

    let s3 = addon3.status();
    assert_eq!(s3.detail["sync_supported"], false);
    assert_eq!(s3.detail["sync_available"], false);
    assert_eq!(s3.detail["sync_engaged"], false, "标准接口一个字都不写");
    assert!(
        s3.detail["sync_reason"]
            .as_str()
            .is_some_and(|r| r.contains("标准充电接口")),
        "必须给出人话原因，实得：{}",
        s3.detail["sync_reason"]
    );
}

/// 同步开着但**写不进去** ⇒ 状态必须如实报错（不许静默）
///
/// 真机上这种失败几乎都是 SELinux 没放行（`sepolicy.rule` 改完没重启）
/// 或节点被别的程序占着。界面看不到这个标记时，用户只知道"开关开了没用"。
#[test]
fn 同步写入失败被如实上报() {
    let mut io = FakeIo::hyperos_with_display(95, 82, "-22");
    let mut addon = probed(enabled_config(90), &mut io);

    // 模拟探测之后节点失去可写权限（SELinux / 被占用）
    io.writable.retain(|p| p != FAKE_SOC);
    addon.tick(&mut io, 0);

    let s = addon.status();
    assert_eq!(
        s.detail["sync_error"], true,
        "写不进去必须报 sync_error，否则界面无法解释「开了没效果」"
    );
    assert_eq!(s.detail["sync_engaged"], false, "没写成 ⇒ 未处于改写中");

    // 权限恢复后再跑一拍：错误必须自动清掉（不能一直挂着）
    io.writable.push(FAKE_SOC.to_string());
    addon.tick(&mut io, 1);

    let s2 = addon.status();
    assert_eq!(s2.detail["sync_error"], false, "写成功后错误应清除");
    assert_eq!(s2.detail["sync_engaged"], true);
}

// ============================================================
//  ②.7 标准接口：按系统电量截止（2026-11-19 真机反馈）
// ============================================================

/// 标准接口**不写** `fake_soc`：驱动按系统电量截止，同步会骗人
///
/// 2026-11-19 真机反馈：设 90、同步开，图标被改成 rsoc 85 ⇒
/// 看起来「85 就停」；设 100 时系统电量已 100 ⇒ 直接不充。
#[test]
fn 标准接口不写fake_soc() {
    let mut io = FakeIo::k70pro_with_display(95, 82, "-22");

    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(
        io.write_log.iter().filter(|(p, _)| p == FAKE_SOC).count(),
        0,
        "标准接口按系统电量截止，绝不能改写图标"
    );
    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("-22"),
        "原值不得被改动"
    );

    let s = addon.status();
    assert_eq!(s.detail["sync_supported"], false);
    assert_eq!(s.detail["sync_available"], false);
    assert!(
        s.detail["sync_reason"]
            .as_str()
            .is_some_and(|r| r.contains("标准充电接口")),
        "必须给出人话原因，实得：{}",
        s.detail["sync_reason"]
    );
}

/// 标准接口目标 100% = 不限：不写 100，也不开使能位
#[test]
fn 标准接口目标一百视为不限() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(100), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(!outcome.wrote, "目标 100% 不应写任何节点");
    assert_eq!(io.writes(), 0, "一次写入都不该发生：{:?}", io.write_log);
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("0"),
        "阈值节点应保持原样（0 = 驱动未启用）"
    );

    let s = addon.status();
    assert_eq!(s.detail["soc_unlimited"], true);
    assert_eq!(s.detail["soc_in_effect"], false, "不限没有「生效中的上限」");
    assert_eq!(s.detail["soc_active"], serde_json::Value::Null);
}

/// 标准接口从 90 改到 100：必须把使能位释放掉，否则还是不充
#[test]
fn 标准接口目标一百释放使能位() {
    let mut io = FakeIo::k70pro();

    // 先设 90 跑一拍：写 en=1 + threshold=90
    let mut addon = probed(enabled_config(90), &mut io);
    addon.tick(&mut io, 0);
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("90"));

    // 改成 100：先按所有权写回 threshold=100，再关本模块打开的 en。
    addon.set_config(enabled_config(100));
    addon.tick(&mut io, 1);

    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("0"),
        "目标 100% 必须归还本模块打开的使能位"
    );
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("100"),
        "必须在 en=1 时先清除仍归本模块所有的阈值"
    );

    let s = addon.status();
    assert_eq!(s.detail["soc_unlimited"], true);
    assert_eq!(s.detail["soc_in_effect"], false);
}

/// 小米控制字方言的目标 100% 仍然写控制字（不是"不限"）
#[test]
fn 小米控制字目标一百仍然写控制字() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(100), &mut io);

    addon.tick(&mut io, 0);

    let last = io
        .write_log
        .iter()
        .find(|(p, _)| p == CTRL)
        .map(|(_, v)| v.clone());
    assert_eq!(last.as_deref(), Some("0x640011"));
    assert_eq!(io.files.get(READ).map(String::as_str), Some("100"));
    assert_eq!(addon.status().detail["soc_unlimited"], false);
}

// ============================================================
//  ②.8 跟随 SOC（`limit.follow_soc`，2026-11-20）
// ============================================================

/// 标准接口按 `capacity - rsoc` 平移阈值，并同步图标
#[test]
fn 跟随soc按偏差平移阈值() {
    // capacity 97 / rsoc 92 ⇒ offset 5；目标 95 ⇒ 阈值 100
    let mut io = FakeIo::k70pro_follow(97, 92, "Charging");
    let mut cfg = enabled_config(95);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    addon.tick(&mut io, 0);

    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("100"),
        "阈值应为 95 + (97-92) = 100"
    );
    assert_eq!(
        io.files.get(FAKE_SOC).map(String::as_str),
        Some("92"),
        "跟随模式必须把图标同步成 rsoc"
    );

    let s = addon.status();
    assert_eq!(s.detail["follow_soc"], true);
    assert_eq!(s.detail["follow_soc_supported"], true);
    assert_eq!(s.detail["follow_offset"], 5);
    assert_eq!(s.detail["soc_threshold"], 100);
    assert_eq!(s.detail["soc_active"], 95);
    assert_eq!(s.detail["soc_in_effect"], true);
    assert_eq!(s.detail["sync_supported"], true);
}

/// 跟随模式必须读**原始** capacity：`fake_soc` 会把 capacity 也覆盖成 SOC
#[test]
fn 跟随soc读取原始容量而不是fake_soc() {
    let mut io = FakeIo::k70pro_follow(97, 92, "Charging");
    let mut cfg = enabled_config(95);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    addon.tick(&mut io, 0);

    // 同步已写 fake_soc=92；若直接读 capacity 会得到 92，偏差变 0。
    // 正确实现会临时恢复原值读 97，再写回 92。
    let s = addon.status();
    assert_eq!(s.detail["follow_offset"], 5, "偏差应为 97-92=5，而不是 0");
    assert_eq!(s.detail["soc_threshold"], 100, "95 + 5 = 100");
    assert_eq!(io.files.get(FAKE_SOC).map(String::as_str), Some("92"));
}

/// 已到目标：写入平移阈值，驱动在 capacity 到阈值时停
#[test]
fn 跟随soc到目标后写入平移阈值() {
    // capacity 98 / rsoc 95 ⇒ offset 3；目标 95 ⇒ 阈值 98
    let mut io = FakeIo::k70pro_follow(98, 95, "Charging");
    let mut cfg = enabled_config(95);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    addon.tick(&mut io, 0);

    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("98"));
    assert_eq!(io.files.get(FAKE_SOC).map(String::as_str), Some("95"));
    assert_eq!(addon.status().detail["soc_in_effect"], true);
}

/// 停充后 rsoc 回落到「目标 - 回差」以下 ⇒ 先释放 en，再恢复
#[test]
fn 跟随soc低于回差时释放使能位再恢复() {
    let mut io = FakeIo::k70pro_follow(95, 87, "Full");
    // 模拟上一拍已开 en、阈值 92（90 + 2）
    io.files.insert(STD_EN.to_string(), "1".to_string());
    io.files.insert(STD_CTRL.to_string(), "92".to_string());

    let mut cfg = enabled_config(90);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    // 第一拍：rsoc 87 < 90-2，且已停 ⇒ 释放 en
    addon.tick(&mut io, 0);
    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("0"),
        "低于回差且已停时必须释放 en 才能恢复充电"
    );
    assert_eq!(
        addon.status().detail["soc_in_effect"],
        true,
        "恢复等待期也算生效"
    );

    // 第二拍：驱动已开始充 ⇒ en=1 + 新阈值 98（90 + (95-87)）
    io.files.insert(STATUS.to_string(), "Charging".to_string());
    addon.tick(&mut io, 1);
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("98"));
}

/// 0 回差：停在 89、目标 90 时下一拍应恢复补充
#[test]
fn 跟随soc停充后低于目标即恢复() {
    let mut io = FakeIo::k70pro_follow(97, 89, "Full");
    io.files.insert(STD_EN.to_string(), "1".to_string());
    io.files.insert(STD_CTRL.to_string(), "97".to_string());

    let mut cfg = enabled_config(90);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    addon.tick(&mut io, 0);
    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("0"),
        "rsoc 89 < 目标 90 ⇒ 应释放 en 补充，不能卡在 89"
    );
}

/// 系统电量已满、rsoc 仍低于目标 ⇒ 物理不可达，释放 en 并报状态
#[test]
fn 跟随soc系统满电不可达() {
    let mut io = FakeIo::k70pro_follow(100, 85, "Full");
    io.files.insert(STD_EN.to_string(), "1".to_string());
    io.files.insert(STD_CTRL.to_string(), "100".to_string());

    let mut cfg = enabled_config(90);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("0"),
        "目标物理不可达时应释放 en，不再空转"
    );
    let s = addon.status();
    assert_eq!(s.detail["soc_unreachable"], true);
    assert_eq!(s.detail["soc_threshold"], 100);
    assert_eq!(s.detail["soc_in_effect"], false);
}

/// 跟随模式的目标 100% 不接管系统原有 en，图标照常同步
#[test]
fn 跟随soc目标一百不改系统原有使能位() {
    let mut io = FakeIo::k70pro_follow(97, 92, "Charging");
    io.files.insert(STD_EN.to_string(), "1".to_string());
    io.files.insert(STD_CTRL.to_string(), "90".to_string());

    let mut cfg = enabled_config(100);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("90"));
    assert_eq!(io.files.get(FAKE_SOC).map(String::as_str), Some("92"));
    let s = addon.status();
    assert_eq!(s.detail["soc_unlimited"], true);
    assert_eq!(s.detail["soc_in_effect"], false);
}

#[test]
fn 跟随soc读取使能位或状态失败时不写上限节点() {
    let mut io = FakeIo::k70pro_follow(88, 85, "Charging");
    let mut cfg = enabled_config(90);
    cfg.follow_soc = true;
    let mut addon = probed(cfg.clone(), &mut io);
    io.files.remove(STD_EN);
    let en_error = addon.tick(&mut io, 0);
    assert!(en_error.error.is_some());
    assert!(!io.write_log.iter().any(|(path, _)| path == STD_CTRL));

    let mut io = FakeIo::k70pro_follow(88, 85, "Charging");
    let mut addon = probed(cfg, &mut io);
    io.files.remove(STATUS);
    io.write_log.clear();
    let status_error = addon.tick(&mut io, 0);
    assert!(status_error.error.is_some());
    assert!(
        !io.write_log
            .iter()
            .any(|(path, _)| path == STD_CTRL || path == STD_EN),
        "状态未知时不得写充电阈值/使能位"
    );
}

/// 跟随 SOC 所需节点不全 ⇒ 退回按系统电量，并说明缺什么
#[test]
fn 跟随soc缺节点时退回系统电量() {
    // 没有 fake_soc / status ⇒ 不能跟随
    let mut io = FakeIo::k70pro_with_rsoc(97, 92);
    let mut cfg = enabled_config(90);
    cfg.follow_soc = true;
    let mut addon = probed(cfg, &mut io);

    addon.tick(&mut io, 0);

    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("90"),
        "跟随不可用时退回按系统电量写目标"
    );
    let s = addon.status();
    assert_eq!(s.detail["follow_soc"], true);
    assert_eq!(s.detail["follow_soc_supported"], false);
    assert_eq!(s.detail["sync_supported"], false);
    assert!(
        s.detail["sync_reason"]
            .as_str()
            .is_some_and(|r| r.contains("缺少跟随 SOC")),
        "必须说明缺什么节点，实得：{}",
        s.detail["sync_reason"]
    );
}

#[test]
fn 未充电时不巡检也不写() {
    // 制造"与目标不一致"的情形 —— 若它巡检就一定会写
    let mut io = FakeIo::hyperos().unplugged();
    io.files.insert(READ.to_string(), "90".to_string());

    let mut addon = probed(enabled_config(80), &mut io);
    let outcome = addon.tick(&mut io, 0);

    assert!(
        !outcome.wrote,
        "未充电时不该写节点 —— 没插电时限制值是多少都无所谓"
    );
    assert!(outcome.is_ok(), "这不算失败，只是跳过");
    assert_eq!(io.writes(), 0, "一次写入都不该发生");
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("90"),
        "现有值不得被改动"
    );
}

/// 🔴 **回归守卫**：拔电时虽然不写，但**必须读出生效值**
///
/// # 这个 bug 真机踩过（2026-10-20，K70 Pro）
///
/// 原先拔电分支直接 `idle` 返回，`last_seen` 永远是 `None`：
///
/// | 字段 | 值 | 界面显示 |
/// |---|---|---|
/// | `soc_active` | `null` | 「—」 |
/// | `soc_in_effect` | `false` | **「未生效」** |
///
/// 而节点里的值其实是对的（`threshold=60`、`en=1`）。用户看到
/// 「未生效」就判定功能坏了 —— 那轮反馈的"充电上限无效"正是如此。
#[test]
fn 拔电时也要读出生效值供界面显示() {
    let mut io = FakeIo::hyperos().unplugged();
    // 节点里已经是用户设定的 80（与目标一致）
    io.files.insert(READ.to_string(), "80".to_string());

    let mut addon = probed(enabled_config(80), &mut io);
    let outcome = addon.tick(&mut io, 0);

    assert!(!outcome.wrote, "拔电时仍然不写");
    assert_eq!(
        addon.last_seen(),
        Some(80),
        "必须读出生效值，否则界面会一直显示「未生效」"
    );

    let s = addon.status();
    assert_eq!(s.detail["soc_active"], 80, "soc_active 应反映真实值");
    assert_eq!(
        s.detail["soc_in_effect"], true,
        "值正确时界面必须显示「已生效」"
    );
}

/// 拔电且节点值与目标不一致 ⇒ 仍然不写（只是如实显示未生效）
#[test]
fn 拔电时值不一致也不写() {
    let mut io = FakeIo::hyperos().unplugged();
    io.files.insert(READ.to_string(), "90".to_string());

    let mut addon = probed(enabled_config(80), &mut io);
    let outcome = addon.tick(&mut io, 0);

    assert!(!outcome.wrote, "拔电时不该写");
    assert_eq!(io.writes(), 0);
    assert_eq!(addon.last_seen(), Some(90), "读到 90 要如实报告");
    assert_eq!(
        addon.status().detail["soc_in_effect"],
        false,
        "不一致时显示未生效是对的"
    );
}

#[test]
fn 插电后又开始巡检并修正() {
    let mut io = FakeIo::hyperos().unplugged();
    io.files.insert(READ.to_string(), "90".to_string());

    let mut addon = probed(enabled_config(80), &mut io);

    // 未充电：跳过
    addon.tick(&mut io, 0);
    assert_eq!(io.writes(), 0, "未充电时应跳过");

    // 插上充电器：应当立即发现不一致并修回
    io.plugged = true;
    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "插电后应写回");
    assert_eq!(io.writes(), 1);
    assert_eq!(
        io.files.get(READ).map(String::as_str),
        Some("80"),
        "应把生效值修回目标 80"
    );
}

#[test]
fn 已充满仍算插着继续巡检() {
    // `Full` 是"插着但已充满"，必须继续巡检 ——
    // 否则用户在满电时改上限不会被同步
    let mut io = FakeIo::hyperos();
    io.files.insert(READ.to_string(), "90".to_string());
    assert!(io.plugged, "FakeIo 默认 plugged=true，模拟 Full/Charging");

    let mut addon = probed(enabled_config(80), &mut io);
    let outcome = addon.tick(&mut io, 0);
    assert!(outcome.wrote, "已充满（仍插着）时应照常巡检");
}

// ============================================================
//  ③ 行为：启用后的写回与校验
// ============================================================

#[test]
fn 已一致时不写() {
    let mut io = FakeIo::hyperos(); // 生效值已是 80
    let mut addon = probed(enabled_config(80), &mut io);

    let outcome = addon.tick(&mut io, 0);
    assert!(!outcome.wrote, "已一致 → 不该写");
    assert_eq!(io.writes(), 0);
}

#[test]
fn 不一致时写回并回读通过() {
    let mut io = FakeIo::hyperos(); // 生效值 80
    let mut addon = probed(enabled_config(85), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "不一致 → 应当写回");
    assert!(outcome.is_ok(), "回读应当通过：{:?}", outcome.error);
    assert_eq!(io.writes(), 1);
    assert_eq!(io.write_log[0].1, "0x550011", "写的是控制字，不是十进制值");
    assert_eq!(addon.last_seen(), Some(85));
    assert_eq!(io.files.get(READ).map(String::as_str), Some("85"));
}

#[test]
fn 写的是smart_chg而非soc_limit() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(70), &mut io);
    addon.tick(&mut io, 0);

    assert_eq!(io.write_log[0].0, CTRL, "必须写控制节点");
    assert!(
        !io.write_log.iter().any(|(p, _)| p == READ),
        "绝不能直接写 soc_limit（会被状态机覆盖）"
    );
}

#[test]
fn 回读不符时报告错误() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true; // 写了不生效
    let mut addon = probed(enabled_config(85), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "确实尝试写了");
    assert!(outcome.error.is_some(), "回读不符必须报错");
    assert_eq!(addon.write_count(), 1);
}

// ============================================================
//  ⑩ 写入方冲突识别（2026-10-16）
//
//  `smart_chg` 是全局节点 —— 任何写它的程序都在改同一个开关。
//  两个程序同时启用时会互相覆盖，表现为**连续多次**写下去就被改回。
// ============================================================

/// 单次回读不符**不能**断言冲突（否则会误报成"有别的程序在抢"）
///
/// 驱动可能延迟一拍才把控制字应用到 `soc_limit` 上 ——
/// 凭一次不符就让用户去卸载另一个模块，是错误的指引。
#[test]
fn 单次回读不符不提示冲突() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true;
    let mut addon = probed(enabled_config(85), &mut io);

    let outcome = addon.tick(&mut io, 0);
    let msg = outcome
        .error
        .as_ref()
        .map(|e| e.msg.clone())
        .unwrap_or_default();

    assert!(msg.contains("回读不符"), "应当报回读不符，实得：{msg}");
    assert!(
        !msg.contains("另一个程序"),
        "只失败一次不该断言有冲突，实得：{msg}"
    );
}

/// 连续两次写下去就被改回 ⇒ 提示疑似写入方冲突
///
/// 这正是"两个程序抢同一个节点"的表现：谁在后面谁生效，
/// 于是我们每拍都写、每拍都被改回去。
#[test]
fn 连续回读不符提示疑似冲突() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true;
    let mut addon = probed(enabled_config(85), &mut io);

    let _ = addon.tick(&mut io, 0); // 第 1 次：只说回读不符
    let second = addon.tick(&mut io, 15); // 第 2 次：应带上冲突提示

    let msg = second
        .error
        .as_ref()
        .map(|e| e.msg.clone())
        .unwrap_or_default();
    assert!(
        msg.contains("另一个程序"),
        "连续两次不符应当提示疑似冲突，实得：{msg}"
    );
    // ⚠️ 这条断言是**防回归守卫**：锁定"用户可见的文案里不得出现
    //    第三方模块名"。下面两个是历史品牌名 —— 它们只出现在断言里，
    //    产品代码与任何输出字段中都不得再有。
    assert!(
        !msg.contains("Hyper") && !msg.contains("hypersc"),
        "提示不应指名具体模块，实得：{msg}"
    );
}

/// 关掉提示开关后不再追加冲突提示（但错误本身照报）
#[test]
fn 关掉开关后不提示冲突() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true;
    let cfg = SocLimitConfig {
        warn_on_conflict: false,
        ..enabled_config(85)
    };
    let mut addon = probed(cfg, &mut io);

    let _ = addon.tick(&mut io, 0);
    let second = addon.tick(&mut io, 15);
    let msg = second
        .error
        .as_ref()
        .map(|e| e.msg.clone())
        .unwrap_or_default();

    assert!(msg.contains("回读不符"), "错误本身仍要报，实得：{msg}");
    assert!(!msg.contains("另一个程序"), "关掉后不该提示，实得：{msg}");
}

/// 一旦写入生效，冲突计数必须清零
///
/// 否则"很久以前连续失败过两次"会让后续每一次偶发不符都顶着冲突提示，
/// 用户会以为冲突一直存在。
#[test]
fn 写入成功后冲突计数清零() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true;
    let mut addon = probed(enabled_config(85), &mut io);

    let _ = addon.tick(&mut io, 0);
    let _ = addon.tick(&mut io, 15); // 计数到 2

    // 恢复正常：让写入真的生效
    io.write_ignored = false;
    let ok = addon.tick(&mut io, 30);
    assert!(ok.is_ok(), "这次应成功");

    // 再制造一次失败 —— 计数应已清零，因此**不**带冲突提示
    io.write_ignored = true;
    let after = addon.tick(&mut io, 45);
    let msg = after
        .error
        .as_ref()
        .map(|e| e.msg.clone())
        .unwrap_or_default();
    assert!(!msg.contains("另一个程序"), "计数应已清零，实得：{msg}");
}

#[test]
fn 驱动特殊态零值时会被写回() {
    let mut io = FakeIo::hyperos();
    io.files.insert(READ.to_string(), "0".to_string()); // 驱动特殊态
    let mut addon = probed(enabled_config(80), &mut io);

    let outcome = addon.tick(&mut io, 0);
    assert!(outcome.wrote, "读到 0 应当视为需要写回");
    assert_eq!(io.files.get(READ).map(String::as_str), Some("80"));
}

#[test]
fn 值域外的配置被拒绝且不写节点() {
    let mut io = FakeIo::hyperos();
    let mut addon = probed(enabled_config(80), &mut io);
    addon.set_config(SocLimitConfig {
        enabled: true,
        soc: 30, // 越界
        ..SocLimitConfig::default()
    });

    let outcome = addon.tick(&mut io, 0);
    assert!(outcome.error.is_some(), "越界配置必须被拒绝（fail-closed）");
    assert_eq!(io.writes(), 0, "坏配置绝不拿去写节点");
}

// ============================================================
//  ④ 探测
// ============================================================

#[test]
fn 节点不存在时判定为不支持() {
    let mut io = FakeIo::default(); // 空节点树
    let mut addon = SocLimit::new(SocLimitConfig::default());
    let outcome = addon.probe(&mut io);

    assert!(!outcome.is_supported());
    assert!(matches!(outcome, ProbeOutcome::Unsupported { .. }));
    assert!(addon.node_ctrl().is_none());
}

// ============================================================
//  ⑨ 使用前提（用户要求 2026-10-16 新增）
//
//  「加上提示：此模块需打开电池健康保护功能」
// ============================================================

/// 功能必须**自报使用前提**，且界面与 CLI 拿的是同一份文案
///
/// # 为什么这是个必须锁死的契约
///
/// `smart_charge/*` 这组节点属于系统「电池保护」功能的实现 ——
/// 系统设置里的「智能断充」（默认 80%）改的就是同一个节点。
/// 开关关掉时驱动是否仍执行 SOC 限制**不可依赖**。
///
/// 这个前提如果只写在 README 里，用户看不到（多数人是直接刷模块）；
/// 只写在前端里，`limit show` 又看不到。因此必须在 `spec()` 里，
/// 由服务端展开给两边共用。
#[test]
fn 功能自报使用前提() {
    let addon = SocLimit::new(SocLimitConfig::default());
    let requires = addon.spec().requires.expect("充电上限必须有使用前提");

    // 必须点名那个系统开关 —— 只说"需打开某功能"等于没说
    assert!(
        requires.contains("电池健康保护") || requires.contains("电池保护"),
        "前提文案要点名系统开关，实得：{requires}"
    );
    // 必须给出**路径**，否则用户不知道去哪找
    assert!(
        requires.contains("省电与电池"),
        "前提文案要给出设置路径，实得：{requires}"
    );
}

/// `status().requires` 必须与 `spec().requires` **逐字一致**
///
/// 服务端展开一份、前端再硬编码一份的话，迟早有一天会对不上 ——
/// 而对不上时，用户看到的提示与 CLI 输出的提示互相矛盾。
#[test]
fn 状态里的前提与自我介绍一致() {
    let mut io = FakeIo::hyperos();
    let addon = probed(SocLimitConfig::default(), &mut io);

    let spec = addon.spec();
    let status = addon.status();

    assert_eq!(
        status.requires.as_deref(),
        spec.requires,
        "status().requires 必须与 spec().requires 同源"
    );
}

/// 系统界面不会同步 —— 必须主动说明
///
/// 系统「电池保护」设置页有自己的界面文案；本模块是纯 root + sysfs，
/// **没有 hook 层**，改不了那个界面。
///
/// 不说清楚的话：用户设了 90%、进系统设置一看仍写着 80%，
/// 会判断成"没生效" —— 而实际上限制**已经生效**。
/// 这是"看起来失败其实成功了"的典型，必须在界面上说透。
#[test]
fn 说明系统界面不会同步() {
    let mut io = FakeIo::hyperos();
    let addon = probed(SocLimitConfig::default(), &mut io);
    let note = addon.status().detail["note_ui_not_synced"]
        .as_str()
        .expect("必须提供「系统界面不会同步」的说明")
        .to_string();

    assert!(
        note.contains("不会") || note.contains("以本页"),
        "说明要点出「系统显示不会同步」，实得：{note}"
    );
}

/// 探测失败时**先让用户查系统开关**，而不是一句"机型不支持"
///
/// 两种原因（开关没开 / 机型不支持）表象完全相同，但处理成本差一个
/// 数量级：前者花 10 秒，后者无解。若只写"本机型不支持"，
/// 绝大多数用户会直接放弃 —— 而他们很可能只是少开了一个开关。
#[test]
fn 探测失败时优先提示检查系统开关() {
    let mut io = FakeIo::default(); // 空节点树
    let mut addon = SocLimit::new(SocLimitConfig::default());
    let outcome = addon.probe(&mut io);

    let msg = outcome.message();
    assert!(
        msg.contains("电池保护"),
        "失败原因里要先提示检查系统开关，实得：{msg}"
    );
    // 但也不能只提开关 —— 真不支持的机型也要能得出结论
    assert!(
        msg.contains("机型") || msg.contains("不支持"),
        "也要保留「机型可能不支持」的判断依据，实得：{msg}"
    );
}

/// `soc_in_effect` 如实反映"目标与驱动的生效值是否一致"
///
/// ⚠️ 判据必须是读 `soc_limit` 得到的值 —— `smart_chg` 的读值在
///    16/17/80 之间漂移，与写入值无稳定对应关系（真机实测确证）。
#[test]
fn 生效判据取自soc_limit读数() {
    let mut io = FakeIo::hyperos(); // 生效值当前是 80
    let addon = probed(enabled_config(80), &mut io);

    // 未经 tick，last_seen 还是 None ⇒ 不能谎报"已生效"
    let s = addon.status();
    assert_eq!(s.detail["soc_target"], 80);
    assert_eq!(s.detail["soc_in_effect"], false, "还没读到就不该说已生效");
}

#[test]
fn 命中候选路径并推出读取节点() {
    let mut io = FakeIo::hyperos();
    let mut addon = SocLimit::new(SocLimitConfig::default());
    addon.probe(&mut io);

    assert_eq!(addon.node_ctrl(), Some(CTRL));
    assert_eq!(
        addon.node_read(),
        Some(READ),
        "读取节点取同目录的 soc_limit"
    );
}

// ============================================================
//  ⑦ 标准 `power_supply` 框架（2026-10-19 新增支持）
//
//  这类机型**没有** `smart_chg`、**没有** `soc_limit`，只有上游内核的
//  `charge_control_end_threshold`（纯百分比）。三条差异都必须成立：
//
//  | # | 差异 | 弄错的后果 |
//  |---|---|---|
//  | 1 | 探测要能命中它 | 界面直接报"本机不支持" |
//  | 2 | 写入要用纯百分比 | 写 `0x500011` 进去，驱动当成非法值 |
//  | 3 | 生效值读控制节点自己 | 读不存在的 `soc_limit` ⇒ 每拍失败 |
// ============================================================

/// 标准框架的节点必须被探测到，且生效值就是控制节点自己
#[test]
fn 标准框架命中百分比节点() {
    let mut io = FakeIo::standard_psys();
    let mut addon = SocLimit::new(SocLimitConfig::default());
    let outcome = addon.probe(&mut io);

    assert!(
        outcome.is_supported(),
        "标准框架的 charge_control_end_threshold 应被认作支持：{}",
        outcome.message()
    );
    assert_eq!(addon.node_ctrl(), Some(STD_CTRL));
    assert_eq!(
        addon.node_read(),
        Some(STD_CTRL),
        "标准框架下控制节点自己就是生效值（没有同目录的 soc_limit 可读）"
    );
}

/// 写入必须是**纯百分比**，不能是小米的控制字
#[test]
fn 标准框架写入纯百分比() {
    let mut io = FakeIo::standard_psys();
    let mut addon = probed(enabled_config(80), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "当前 100%，目标 80% ⇒ 应当写");
    assert!(
        outcome.is_ok(),
        "回读应当通过（读的是控制节点自己）：{:?}",
        outcome.error
    );
    assert_eq!(io.write_log.len(), 1);
    assert_eq!(
        io.write_log[0].1, "80",
        "标准框架要写纯百分比，不能写小米的控制字"
    );
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("80"),
        "生效值应已变为 80"
    );
    assert_eq!(addon.last_seen(), Some(80));
}

/// 已一致 → 零写入（标准框架同样适用）
#[test]
fn 标准框架已一致时不写() {
    let mut io = FakeIo::standard_psys();
    io.files.insert(STD_CTRL.to_string(), "80".to_string());
    let mut addon = probed(enabled_config(80), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(!outcome.wrote, "已一致不该写");
    assert_eq!(io.writes(), 0);
}

// ============================================================
//  MTK 厂商百分比节点（`sc_tuisoc`，小米 17T / chagall）
//
//  与标准框架**方言相同**（Percent），差异只在节点名、没有使能位、文案：
//
//  | # | 要求 | 弄错的后果 |
//  |---|---|---|
//  | 1 | 探测要能命中 | 界面报"本机不支持" |
//  | 2 | 按纯百分比写 | 写控制字进去，驱动当成非法值 |
//  | 3 | 文案用厂商版 | MTK 用户被告知"与开关无关"（可能说反） |
// ============================================================

/// 命中 + 纯百分比写入 + 回读（percent 方言读控制节点自己）
#[test]
fn mtk_sc_tuisoc_按百分比写入并回读() {
    let mut io = FakeIo::mtk_sc_tuisoc();
    let mut addon = probed(enabled_config(80), &mut io);

    assert_eq!(addon.node_ctrl(), Some(MTK_SC_TUISOC));
    assert_eq!(
        addon.node_read(),
        Some(MTK_SC_TUISOC),
        "percent 方言下生效值就是控制节点自己"
    );

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.wrote, "当前 100%，目标 80% ⇒ 应当写");
    assert!(outcome.is_ok(), "回读应当通过：{:?}", outcome.error);
    assert_eq!(
        io.write_log,
        vec![(MTK_SC_TUISOC.to_string(), "80".to_string())],
        "必须写纯百分比，不能写小米控制字"
    );
    assert_eq!(io.files.get(MTK_SC_TUISOC).map(String::as_str), Some("80"));
}

/// 文案：厂商节点用自己的前提，且**不影响**标准机型的文案
#[test]
fn mtk_sc_tuisoc_用厂商文案且标准机型不变() {
    let mut io = FakeIo::mtk_sc_tuisoc();
    let addon = probed(SocLimitConfig::default(), &mut io);

    let requires = addon.spec().requires.expect("必须有前提文案");
    assert!(
        requires.contains("厂商") && requires.contains("sc_tuisoc"),
        "要点出这是厂商节点，实得：{requires}"
    );
    assert!(
        !requires.contains("与系统「电池保护」开关无关"),
        "不能替未经真机确认的厂商节点断言与开关无关，实得：{requires}"
    );

    // 防回归：标准 percent 机型的文案必须**一个字节都不变**
    let mut std_io = FakeIo::standard_psys();
    let mut std_addon = SocLimit::new(SocLimitConfig::default());
    std_addon.probe(&mut std_io);
    assert_eq!(
        std_addon.spec().requires,
        Some(hyperpower_addons::soc_limit::REQUIRES_STANDARD_PSY),
        "MTK 适配不得改动其他机型的用户可见文案"
    );
}

/// 标准框架的前提文案**不得**让人去找「电池健康保护」开关
///
/// # 为什么这条要单独锁
///
/// `charge_control_end_threshold` 是上游内核的通用接口，**不受**系统
/// 「电池健康保护」开关控制。照抄小米那句会带来两种坏结果：
///
/// | 用户的机型 | 会发生什么 |
/// |---|---|
/// | 设置里**有**那个开关 | 白折腾一趟（本来就没关） |
/// | 设置里**没有**那个开关 | 以为缺了前提，白白放弃功能 |
#[test]
fn 标准框架的前提文案不点名电池健康保护() {
    let mut io = FakeIo::standard_psys();
    let mut addon = SocLimit::new(SocLimitConfig::default());
    addon.probe(&mut io);

    let requires = addon
        .spec()
        .requires
        .expect("充电上限必须有使用前提（哪怕是「无需设置」）");

    assert!(
        requires.contains("标准"),
        "要点出本机走的是标准接口，实得：{requires}"
    );
    assert!(
        !requires.contains("电池健康保护"),
        "标准框架不归「电池健康保护」开关管，不能叫用户去打开它，实得：{requires}"
    );
    // 小米方言仍要保留原来的提示（防回归：别把两边都改掉）
    let mut hyper_io = FakeIo::hyperos();
    let mut hyper = SocLimit::new(SocLimitConfig::default());
    hyper.probe(&mut hyper_io);
    let hyper_requires = hyper.spec().requires.expect("小米方言必须有使用前提");
    assert!(
        hyper_requires.contains("电池健康保护"),
        "小米方言仍要说清那个开关，实得：{hyper_requires}"
    );
}

// ============================================================
//  ⑧ 使能节点（2026-10-19 K70 Pro 真机踩坑，最贵的一个）
//
//  「充电上限完全不可用，界面报不支持」的**真正原因**：
//  `charge_control_en = 0` 时写 `charge_control_end_threshold` 返回
//  成功但值被吞 ⇒ 回读永远 0 ⇒ 连续三次判"有程序在抢"⇒ 熔断。
//
//  ⇒ 必须：写目标值**之前**先把使能位置 1。
// ============================================================

/// 探测时必须认出使能节点（否则 tick 里无从开它）
#[test]
fn 探测能识别使能节点() {
    let mut io = FakeIo::k70pro();
    let mut addon = SocLimit::new(SocLimitConfig::default());
    let outcome = addon.probe(&mut io);

    assert!(outcome.is_supported());
    assert!(
        outcome.message().contains("使能"),
        "探测结果应交代使能节点，实得：{}",
        outcome.message()
    );
}

/// **核心回归**：使能位为 0 时，写入必须先把使能位置 1，才能生效
///
/// # 不修这条会发生什么（真机实测）
///
/// ```text
/// 写 threshold=95  → write() 返回 Ok
/// 读回             → 0
/// 模块判断          → "回读不符" ×3
/// 结果             → 误报"有另一个程序在抢" + 熔断
/// 界面             → 充电上限不可用
/// ```
#[test]
fn 使能位为0时先开使能再写阈值() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(95), &mut io);

    let outcome = addon.tick(&mut io, 0);

    // ① 必须写成功，且回读通过（不该再报"回读不符"）
    assert!(
        outcome.is_ok(),
        "开了使能位之后写入应当生效：{:?}",
        outcome.error
    );
    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("1"),
        "必须把使能位打开"
    );
    assert_eq!(
        io.files.get(STD_CTRL).map(String::as_str),
        Some("95"),
        "阈值应真正写入（不再是 0）"
    );

    // ② 写入顺序：先使能、后阈值
    assert_eq!(
        io.write_log[0].0, STD_EN,
        "第一次写必须是使能节点（否则阈值会被吞掉）"
    );
    assert_eq!(io.write_log[1].0, STD_CTRL, "第二次写才是阈值");
    assert_eq!(addon.last_seen(), Some(95));
}

/// 已经开过使能 → 后续拍不重复写它（sysfs 写有 I2C 开销）
#[test]
fn 使能位只写一次() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(95), &mut io);

    addon.tick(&mut io, 0); // 开使能 + 写 95
    let after_first = io.writes();

    // 改成 90 → 再跑一拍
    addon.set_config(enabled_config(90));
    addon.tick(&mut io, 15);

    let en_writes = io.write_log.iter().filter(|(p, _)| p == STD_EN).count();
    assert_eq!(en_writes, 1, "使能节点只该写一次，实得 {en_writes} 次");
    assert_eq!(io.writes(), after_first + 1, "第二拍只写阈值");
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("90"));
}

/// 使能位本来就为 1 → 不写它（省一次 I2C）
#[test]
fn 使能位已为1时不再写() {
    let mut io = FakeIo::k70pro();
    io.files.insert(STD_EN.to_string(), "1".to_string());
    let mut addon = probed(enabled_config(95), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.is_ok());
    assert!(
        !io.write_log.iter().any(|(p, _)| p == STD_EN),
        "已经是 1 就不该再写：{:?}",
        io.write_log
    );
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("95"));
}

/// 关闭功能时必须把使能位**关回去**（否则"关了但没关"）
///
/// # 为什么这条重要
///
/// 小米那套 `release` 是零写入（不写就保持原状）。但标准框架的
/// `charge_control_en` 是**我们主动打开的** —— 不关它，用户关掉功能后
/// 驱动仍在执行我们上次写入的阈值。
#[test]
fn 关闭功能时把使能位关回去() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(95), &mut io);

    addon.tick(&mut io, 0); // 开使能
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("1"));

    addon.release(&mut io);
    assert_eq!(
        io.files.get(STD_EN).map(String::as_str),
        Some("0"),
        "关闭功能必须把使能位交还系统"
    );
}

/// 从未开过使能 → `release` 仍是零写入（不能凭空写一个 0）
#[test]
fn 未开过使能时释放不写() {
    let mut io = FakeIo::k70pro();
    let mut addon = probed(enabled_config(95), &mut io);

    // 不 tick，直接 release
    let outcome = addon.release(&mut io);

    assert!(!outcome.wrote, "没开过就不该写");
    assert_eq!(io.writes(), 0);
}

/// 没有使能节点的机型（`standard_psys`）行为不变
///
/// ⚠️ 防回归：别把"必须开使能"当成所有标准框架的硬要求 ——
///    有的机型**只有** threshold 节点，没有 en。
#[test]
fn 没有使能节点的机型照常工作() {
    let mut io = FakeIo::standard_psys();
    let mut addon = probed(enabled_config(80), &mut io);

    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.is_ok(), "无使能节点时也该正常：{:?}", outcome.error);
    assert_eq!(
        io.write_log.len(),
        1,
        "只写阈值，不该试图写不存在的使能节点"
    );
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("80"));
}

#[test]
fn 首条候选不可写时回退到第二条() {
    let alt = "/sys/class/charger/smart_charge/smart_chg";
    let mut io = FakeIo::default();
    io.files.insert(alt.to_string(), "80".to_string());
    io.writable.push(alt.to_string());

    let mut addon = SocLimit::new(SocLimitConfig::default());
    let outcome = addon.probe(&mut io);

    assert!(outcome.is_supported());
    assert_eq!(addon.node_ctrl(), Some(alt));
}

#[test]
fn 未探测就启用时报节点缺失而不是崩溃() {
    let mut io = FakeIo::hyperos();
    let mut addon = SocLimit::new(enabled_config(80)); // 未 probe
    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.error.is_some());
    assert_eq!(io.writes(), 0);
}

// ============================================================
//  ⑤ 调度与熔断
// ============================================================

#[test]
fn 调度器只跑到点的功能() {
    let mut io = FakeIo::hyperos();
    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    let ran = runner.tick_due(&mut io, 0);
    assert_eq!(ran.len(), 1, "首次应当跑");
    assert_eq!(io.writes(), 1);

    let ran2 = runner.tick_due(&mut io, 1);
    assert!(ran2.is_empty(), "没到点不该跑");
    assert_eq!(io.writes(), 1, "不该重复写");
}

#[test]
fn 连续失败后熔断且不再被调用() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true; // 永远写不生效 → 每拍都回读不符

    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    let mut now = 0;
    for _ in 0..TRIP_AFTER_FAILURES {
        runner.tick_due(&mut io, now);
        now += 20;
    }

    let slot = runner.slot("soc_limit").expect("插槽应存在");
    assert!(slot.is_tripped(), "连续失败应触发熔断");
    assert_eq!(slot.consecutive_failures(), TRIP_AFTER_FAILURES);

    let writes_before = io.writes();
    runner.tick_due(&mut io, now + 1_000);
    assert_eq!(io.writes(), writes_before, "熔断后不得再写");
}

#[test]
fn 成功一拍后失败计数清零() {
    let mut io = FakeIo::hyperos();
    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    runner.tick_due(&mut io, 0);
    let slot = runner.slot("soc_limit").expect("插槽应存在");
    assert!(!slot.is_tripped());
    assert_eq!(slot.consecutive_failures(), 0);
    assert_eq!(slot.writes(), 1);
}

#[test]
fn 熔断可手动解除() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true;
    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    let mut now = 0;
    for _ in 0..TRIP_AFTER_FAILURES {
        runner.tick_due(&mut io, now);
        now += 20;
    }
    let slot = runner.slot_mut("soc_limit").expect("插槽应存在");
    assert!(slot.recover(), "此前应在熔断状态");
    assert!(!slot.is_tripped());
}

#[test]
fn 本机不支持时不算失败也不熔断() {
    let mut io = FakeIo::default(); // 空节点树 → 不支持
    let addon = SocLimit::new(enabled_config(80));
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    let ran = runner.tick_due(&mut io, 0);
    assert!(ran.is_empty(), "不支持的功能不该跑");

    let slot = runner.slot("soc_limit").expect("插槽应存在");
    assert!(!slot.is_tripped(), "不支持 ≠ 失败");
    assert_eq!(slot.errors(), 0);
}

// ============================================================
//  ⑥ 调度及时性
//
//  用户点了「启用充电上限」后必须**尽快**生效，而不是等满一个旧周期
//  （未启用时是 60 秒）—— 否则体验上就是"按了没反应"。
//  真机实测发现过这个问题，因此固化为测试。
// ============================================================

#[test]
fn 配置变更后可立即重新调度() {
    let mut io = FakeIo::hyperos();
    io.files.insert(READ.to_string(), "80".to_string());

    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    // 先跑一拍，把 next_due 推到未来
    runner.tick_due(&mut io, 0);
    assert_eq!(io.writes(), 1);

    // 未到点 → 不该跑
    assert!(runner.tick_due(&mut io, 1).is_empty(), "未到点不该跑");

    // 重新调度后，**同一时刻**就应当可以再跑
    runner
        .slot_mut("soc_limit")
        .expect("插槽应存在")
        .reschedule_now();
    let ran = runner.tick_due(&mut io, 1);
    assert_eq!(ran.len(), 1, "重新调度后应立即到期");
}

#[test]
fn 解除熔断后立即安排下一拍() {
    let mut io = FakeIo::hyperos();
    io.write_ignored = true; // 永远写不生效 → 会熔断

    let addon = probed(enabled_config(85), &mut io);
    let mut runner = AddonRunner::new(vec![AddonSlot::new(Box::new(addon))]);
    runner.probe_all(&mut io);

    let mut now = 0;
    for _ in 0..TRIP_AFTER_FAILURES {
        runner.tick_due(&mut io, now);
        now += 20;
    }
    assert!(runner.slot("soc_limit").expect("插槽应存在").is_tripped());

    // 解除熔断 → 应立即到期（不必再等一个周期）
    let mut io2 = FakeIo::hyperos();
    let slot = runner.slot_mut("soc_limit").expect("插槽应存在");
    assert!(slot.recover());
    let ran = runner.tick_due(&mut io2, now);
    assert_eq!(ran.len(), 1, "解除熔断后应立即重试");
}

// ============================================================
//  ⑨ 关闭功能必须还原使能位（R12「关闭 ≠ 卸载」）
// ============================================================

/// **未启用时也要把 `charge_control_en` 关回 0**
///
/// # 防的事故（2026-11-01 K70 Pro 真机实测）
///
/// 旧实现里「关使能位」只写在 `release()` 中，而 `tick()` 的
/// `!enabled` 分支**直接 idle 返回、从不调 `release()`**：
///
/// | 操作 | `charge_control_en` |
/// |---|---|
/// | 启用上限并写入 85 | 1（我们开的） |
/// | `ctl limit off` | **仍是 1** ❌ |
/// | 卸载（`release_all` → `release`） | 0 ✓ |
///
/// `en=1` 时驱动会继续执行我们上次写的阈值 ⇒ 用户以为关了，
/// 实际充到 85 就停。违反 R12「关闭 ≠ 卸载」。
#[test]
fn 关闭功能时使能位必须写回零() {
    // 模拟上个 worker 曾写 85 并打开 en；状态文件记录两项所有权。
    let mut io = FakeIo::k70pro();
    io.files.insert(STD_CTRL.to_string(), "85".to_string());
    io.files.insert(STD_EN.to_string(), "1".to_string());
    seed_state(
        &mut io,
        &FullChargeState {
            applied_soc: Some(85),
            owns_enable: true,
            ..FullChargeState::default()
        },
    );

    let mut cfg = enabled_config(85);
    cfg.enabled = false;
    let mut addon = probed(cfg, &mut io);
    let outcome = addon.tick(&mut io, 0);

    assert!(outcome.is_ok(), "关闭清理失败：{outcome:?}");
    assert_eq!(io.files.get(STD_CTRL).map(String::as_str), Some("100"));
    assert_eq!(io.files.get(STD_EN).map(String::as_str), Some("0"));
    assert_eq!(addon.full_state().applied_soc, None);
    assert!(!addon.full_state().owns_enable);
    assert!(
        io.write_log.iter().any(|(p, v)| p == STD_EN && v == "0"),
        "应当验证并写回 en=0，写入记录：{:?}",
        io.write_log
    );
}

/// 使能位本来就是 0 时**不重复写**（避免无谓的 I2C 开销）
#[test]
fn 使能位已是零时不重复写() {
    let mut io = FakeIo::k70pro(); // en 初始为 "0"
    let mut cfg = enabled_config(85);
    cfg.enabled = false;

    let mut addon = probed(cfg, &mut io);
    let _ = addon.tick(&mut io, 0);

    assert!(
        !io.write_log.iter().any(|(p, _)| p == STD_EN),
        "en 已经是 0 就不该再写，写入记录：{:?}",
        io.write_log
    );
}

/// **使能位为 0 时必须强制重写**（不能被"阈值已一致"短路）
///
/// # 防的事故（2026-11-01 K70 Pro 真机）
///
/// `charge_control_en = 0` 时驱动不执行阈值，但仍把上次的值留在
/// `charge_control_end_threshold` 里。于是「阈值 == 目标」⇒
/// `needs_rewrite = false` ⇒ 直接 idle ⇒ **使能位永远没人去开** ⇒
/// 限制实际失效，电量继续涨过上限。
///
/// 真机表现：设 85，电量涨到 86、87 仍不停；手动 `en=1` 后立刻
/// `current_now = -79 mA`（停充）。
#[test]
fn 使能位为零时即使阈值一致也要重写并开启() {
    // 阈值节点「看起来已经是 85」，但使能位是 0
    let mut io = FakeIo::k70pro();
    io.files.insert(STD_CTRL.to_string(), "85".to_string());
    io.files.insert(STD_EN.to_string(), "0".to_string());

    let mut addon = probed(enabled_config(85), &mut io);
    let _ = addon.tick(&mut io, 0);

    let en = io.files.get(STD_EN).map(|s| s.as_str()).unwrap_or("?");
    assert_eq!(
        en, "1",
        "阈值虽然一致，但 en=0 ⇒ 必须重新开启使能位（实际 {en}）"
    );
}

// ============================================================
//  ⑨ 定期满充（电池校准）
// ============================================================
//
// 用户需求（2026-11-15）：
//   1. 可设置「充电 10 次后满充一次」
//   2. 可设置「一个星期满充一次」
//   3. **10 次必须是 10 个完整循环** —— 不能插一次电源就计一次
//
// 下面第 1 组测试专门守第 3 条：插拔 10 次只算 2 个循环，绝不触发满充。

/// 完整循环按**充入电量**累计：插拔 10 次（每次 60→80）只算 2 个循环
#[test]
fn 完整循环按充入电量累计而不是插拔次数() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 60);
    let mut addon = probed(full_config(80), &mut io);
    let mut now = 1_000_000;

    // 插拔 10 次，每次只充入 20%（60% → 80%）
    for _ in 0..10 {
        // 拔电用掉电（60%）→ 插上充到上限（80%）→ 再拔掉
        io.files.insert(CAPACITY.to_string(), "60".to_string());
        io.plugged = true;
        let _ = addon.tick(&mut io, now);
        now += 15;

        io.files.insert(CAPACITY.to_string(), "80".to_string());
        let _ = addon.tick(&mut io, now);
        now += 15;

        io.plugged = false;
        let _ = addon.tick(&mut io, now);
        now += 15;
    }

    let st = addon.full_state();
    assert_eq!(
        st.charged_pct, 200,
        "10 次插拔 × 每次充入 20% = 2 个完整循环（实际 {}%）",
        st.charged_pct
    );
    assert_eq!(st.cycles_done(), 2);
    assert!(
        !st.pending,
        "2 个循环远不到 10 个 —— 插拔次数不能当成循环次数"
    );
    assert!(
        !io.write_log.iter().any(|(_, v)| v == "0x640011"),
        "条件未满足时绝不能写 100%"
    );
}

/// 满 10 个完整循环 ⇒ 触发满充，上限临时放开到 100%
#[test]
fn 满十个完整循环后触发满充并写入百分百() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 999,
            last_soc: Some(79),
            enabled_since_s: 1_000_000,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(full_config(80), &mut io);

    // 79 → 80：+1% ⇒ 累计 1000% ⇒ 第 10 个完整循环
    io.files.insert(CAPACITY.to_string(), "80".to_string());
    let out = addon.tick(&mut io, 2_000_000);
    assert!(out.is_ok(), "触发满充不应报错：{out:?}");

    let st = addon.full_state();
    assert_eq!(st.charged_pct, 1000);
    assert!(st.pending, "满 10 个完整循环必须进入满充");

    // 写入的应当是 100% 的控制字（0x640011），而不是 80% 的 0x500011
    assert!(
        io.write_log
            .iter()
            .any(|(p, v)| p == CTRL && v == "0x640011"),
        "满充必须把上限临时放开到 100%，写入记录：{:?}",
        io.write_log
    );
}

/// 充满后：退出满充、清零循环、把上限写回用户设定值
#[test]
fn 充满后恢复用户上限并清零循环() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 99);
    // 满充已经生效：驱动里阈值是 100
    io.files.insert(READ.to_string(), "100".to_string());
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 1000,
            pending: true,
            last_soc: Some(99),
            enabled_since_s: 1_000_000,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(full_config(80), &mut io);

    // 读到 100% ⇒ 满充完成
    io.files.insert(CAPACITY.to_string(), "100".to_string());
    io.files.insert(STATUS.to_string(), "Full".to_string());
    let out = addon.tick(&mut io, 2_000_000);
    assert!(out.is_ok(), "完成满充不应报错：{out:?}");

    let st = addon.full_state();
    assert!(!st.pending, "充满后必须退出满充");
    assert_eq!(st.charged_pct, 0, "满充后循环计数清零");
    assert_eq!(st.last_full_epoch_s, 2_000_000, "必须记下满充完成时间");
    assert_eq!(
        addon.status().detail["soc_effective_target"],
        80,
        "充满后本拍应恢复用户设定值"
    );
    // 本拍把上限写回 80（实际生效值从 100 变回 80）
    assert!(
        io.write_log
            .iter()
            .any(|(p, v)| p == CTRL && v == "0x500011"),
        "满充完成后必须把上限写回 80%，写入记录：{:?}",
        io.write_log
    );
}

/// 满 7 天（循环数远未到）同样触发满充
#[test]
fn 满七天后触发满充() {
    let now = 2_000_000;
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 0,
            last_soc: Some(79),
            last_full_epoch_s: now - 7 * 86_400,
            enabled_since_s: now - 10 * 86_400,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(full_config(80), &mut io);
    let _ = addon.tick(&mut io, now);

    assert!(
        addon.full_state().pending,
        "距上次满充已满 7 天，必须触发满充"
    );
    assert!(
        io.write_log
            .iter()
            .any(|(p, v)| p == CTRL && v == "0x640011"),
        "周满充必须写 100%，写入记录：{:?}",
        io.write_log
    );
}

/// 循环数和天数**都没到**时保持限制（不能提前满充）
#[test]
fn 未到循环数也未到天数时保持限制() {
    let now = 2_000_000;
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 500,
            last_soc: Some(79),
            last_full_epoch_s: now - 3 * 86_400,
            enabled_since_s: now - 10 * 86_400,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(full_config(80), &mut io);
    let _ = addon.tick(&mut io, now);

    assert!(
        !addon.full_state().pending,
        "5 个循环 / 3 天都不满足条件，不能触发"
    );
    assert!(!io.write_log.iter().any(|(_, v)| v == "0x640011"));
}

/// 未启用「定期满充」时，即使循环数巨大也绝不写 100%
#[test]
fn 未启用定期满充时绝不写百分百() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 5_000,
            last_full_epoch_s: 1,
            ..FullChargeState::default()
        },
    );
    let mut cfg = enabled_config(80);
    cfg.full_enabled = false;
    let mut addon = probed(cfg, &mut io);
    let _ = addon.tick(&mut io, 2_000_000);

    assert!(!addon.full_state().pending);
    assert!(
        !io.write_log.iter().any(|(_, v)| v == "0x640011"),
        "未启用该功能时行为必须与旧版一致（绝不写 100%）"
    );
}

/// 目标本来就是 100%（不限制）时不需要"满充"
#[test]
fn 目标为百分百时不触发满充() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    seed_state(
        &mut io,
        &FullChargeState {
            charged_pct: 5_000,
            last_full_epoch_s: 1,
            ..FullChargeState::default()
        },
    );
    let mut addon = probed(full_config(100), &mut io);
    let _ = addon.tick(&mut io, 2_000_000);
    assert!(
        !addon.full_state().pending,
        "用户本来就不限上限，无需临时放开"
    );
}

/// 状态文件损坏 ⇒ 从头计数，绝不崩溃、绝不影响充电上限
#[test]
fn 状态文件损坏时从头计数且不崩溃() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 79);
    io.states
        .insert(STATE_ID.to_string(), "{不是 JSON".to_string());
    let mut addon = probed(full_config(80), &mut io);
    let out = addon.tick(&mut io, 1_000_000);

    assert!(out.is_ok(), "坏状态不能变成功能错误");
    assert_eq!(addon.full_state().charged_pct, 0);
    assert!(!addon.full_state().pending);
}

/// 充入进度跨进程重启保持（状态文件恢复）
#[test]
fn 充入进度跨重启保持() {
    let mut io = with_soc_nodes(FakeIo::hyperos(), 60);
    let mut addon = probed(full_config(80), &mut io);

    let _ = addon.tick(&mut io, 1_000_000); // 记录基准 60%
    io.files.insert(CAPACITY.to_string(), "80".to_string());
    // 时间推进到节流点之后 ⇒ 状态落盘
    let _ = addon.tick(&mut io, 1_000_100);
    assert_eq!(addon.full_state().charged_pct, 20);

    // 模拟 worker 重启：新建实例（状态文件仍在）
    let mut restarted = probed(full_config(80), &mut io);
    let _ = restarted.tick(&mut io, 1_000_200);
    assert_eq!(
        restarted.full_state().charged_pct,
        20,
        "重启后必须从状态文件恢复已充入的电量"
    );
}
