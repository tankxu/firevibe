//! HID 设备层按键重映射（走 `hidutil`）。
//!
//! 为什么需要它：合成的修饰键事件在**事件层和状态层都和真键盘一模一样**了 ——
//! 键码、左右设备位、非合并位、全局修饰位、按住时长全部对齐，只差一个
//! `0x20000000`「进程合成标记」和 `pid != 0`。实测有的第三方语音工具**只认硬件来源**，
//! 那两位去不掉，所以合成这条路对它是死的。
//!
//! 设备层映射绕过了这个问题：遥控器的键在 HID 层就被改成目标键，
//! 系统收到的是**真硬件事件**（pid=0、没有合成标记），和你按键盘完全无法区分。
//!
//! ⚠️ 这是**进程外的系统状态**，我们退出了它还在。留着的话遥控器那颗键
//! 会一直是修饰键，所以：
//!   - 启动时按配置重新下发（幂等，顺带覆盖上次异常退出的残留）
//!   - 退出时必须清掉
//!   - 关掉开关时立刻清掉
//! 重启 macOS 也会清掉（映射不持久）。

use anyhow::{anyhow, Context, Result};
use std::process::Command;

/// 遥控器的 USB 标识 —— 映射只对这台设备生效，不碰用户自己的键盘。
/// 可被配置覆盖（见 Config::device_ids），所以这里是运行时传进来的。
pub const VID_DEFAULT: u16 = crate::device::VID;
pub const PID_DEFAULT: u16 = crate::device::PID;
static IDS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(((VID_DEFAULT as u32) << 16) | PID_DEFAULT as u32);

/// 设置映射要匹配的设备。启动时按配置调一次。
pub fn set_ids(vid: u16, pid: u16) {
    IDS.store(
        ((vid as u32) << 16) | pid as u32,
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn ids() -> (u16, u16) {
    let v = IDS.load(std::sync::atomic::Ordering::Relaxed);
    ((v >> 16) as u16, (v & 0xffff) as u16)
}

/// 麦克风键在 HID 里的来源 usage：Consumer page 0x0C，usage 0x0221 (AC Search)
const SRC_MIC: u64 = 0x0C00_00_0221;

/// 映射改成全局的之后不再用它下发（见 run 的注释），留着给以后
/// 可能的按设备诊断用
#[allow(dead_code)]
fn matching() -> String {
    let (vid, pid) = ids();
    format!("{{\"ProductID\":0x{pid:04x},\"VendorID\":0x{vid:04x}}}")
}

/// 键名 → HID Keyboard page (0x07) 的 usage。只放修饰键 ——
/// 映射成普通键没意义（我们自己读 HID 就能干），修饰键才是合成搞不定的那类。
pub fn usage_of(key: &str) -> Option<u64> {
    let u: u64 = match key.to_ascii_lowercase().as_str() {
        "leftcontrol" => 0xE0,
        "leftshift" => 0xE1,
        "leftoption" | "leftalt" => 0xE2,
        "leftcmd" | "leftcommand" => 0xE3,
        "rightcontrol" => 0xE4,
        "rightshift" => 0xE5,
        "rightoption" | "rightalt" => 0xE6,
        "rightcmd" | "rightcommand" => 0xE7,
        _ => return None,
    };
    Some(0x0700_0000_00 | u)
}

/// 能映射成哪些键（给界面用）
pub const TARGETS: &[&str] = &[
    "rightoption",
    "rightcmd",
    "rightcontrol",
    "rightshift",
    "leftoption",
    "leftcmd",
    "leftcontrol",
    "leftshift",
];

fn run(set: &str) -> Result<String> {
    // ⚠️ **全局映射，不带 --matching**。按设备匹配的映射只对「下发那一刻在线」
    // 的设备生效，断开重连就没了 —— 而这台遥控器闲置 8 秒必睡，每次说话的
    // 第一下都是「唤醒键」：它到达系统时我们还没来得及重新下发映射，于是
    // 以原始键码（AC Search）漏出去，Spotlight 弹出、第三方语音工具拿不到
    // 硬件修饰键，用户只能按两下。全局映射常驻在 HID 事件系统里、对**之后
    // 接入**的设备同样生效，唤醒那一下按键在到达的瞬间就被转成硬件来源的
    // 目标键。误伤面：源是 Consumer AC Search（0x0221），普通键盘不发这个
    // usage，实际只有遥控器命中。
    //
    // ⚠️ 全局 `UserKeyMapping` 是**一整个数组**，用户自己用 hidutil 设的映射
    // （Caps→Esc 那类）也在里面。所以写之前必须先读回来、只改我们那一条
    // （见 apply / clear），整体覆盖会把人家的映射抹掉 —— 以前就是这么干的。
    let out = Command::new("/usr/bin/hidutil")
        .args(["property", "--set", set])
        .output()
        .context("跑 hidutil 失败")?;
    if !out.status.success() {
        return Err(anyhow!(
            "hidutil 返回 {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

/// 一条 `UserKeyMapping` 条目
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mapping {
    src: u64,
    dst: u64,
}

const KEY_SRC: &str = "HIDKeyboardModifierMappingSrc";
const KEY_DST: &str = "HIDKeyboardModifierMappingDst";

/// 解析 `hidutil property --get UserKeyMapping` 的输出。两种格式都认：
/// NSArray 的描述格式（十进制）
/// ```text
/// (
///         {
///         HIDKeyboardModifierMappingDst = 30064771302;
///         HIDKeyboardModifierMappingSrc = 51539608097;
///     }
/// )
/// ```
/// 和 JSON（`[{"HIDKeyboardModifierMappingSrc":0xC00000221,...}]`）。
/// 空输出 / `(null)` / `()` / `[]` = 没有映射 → `Some(vec![])`；
/// 看不懂 → `None`（调用方退回整体覆盖并打日志）。
fn parse_mappings(out: &str) -> Option<Vec<Mapping>> {
    let t = out.trim();
    if t.is_empty() || t == "(null)" || t == "()" || t == "[]" || t == "(\n)" {
        return Some(Vec::new());
    }
    // 把每一对 `{ ... }` 切出来（只有一层嵌套，不会有花括号套花括号）
    let mut v = Vec::new();
    let mut rest = t;
    let mut saw_block = false;
    while let Some(a) = rest.find('{') {
        let after = &rest[a + 1..];
        let b = after.find('}')?;
        let block = &after[..b];
        saw_block = true;
        let src = field_num(block, KEY_SRC);
        let dst = field_num(block, KEY_DST);
        match (src, dst) {
            (Some(s), Some(d)) => v.push(Mapping { src: s, dst: d }),
            (None, None) => {} // 不带这两个键的条目，跳过（理论上没有）
            _ => return None,  // 只有一半，格式和预期不一样，别瞎猜
        }
        rest = &after[b + 1..];
    }
    if !saw_block {
        // 非空、又一个条目都没切出来，比如 hidutil 报了错文本
        return None;
    }
    Some(v)
}

/// 在一个条目文本里找 `key = 数字` / `"key": 数字`，十进制和 0x 十六进制都认
fn field_num(block: &str, key: &str) -> Option<u64> {
    let i = block.find(key)?;
    let after = &block[i + key.len()..];
    let after = after.trim_start_matches(|c: char| c == '"' || c.is_whitespace());
    let after = after.trim_start_matches(|c: char| c == '=' || c == ':' || c.is_whitespace());
    let tok: String = after
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let tok = tok.trim();
    if let Some(h) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        tok.parse::<u64>().ok()
    }
}

/// 整个数组编成 hidutil `--set` 要的 JSON
fn to_set_json(maps: &[Mapping]) -> String {
    let items: Vec<String> = maps
        .iter()
        .map(|m| format!("{{\"{KEY_SRC}\":0x{:X},\"{KEY_DST}\":0x{:X}}}", m.src, m.dst))
        .collect();
    format!("{{\"UserKeyMapping\":[{}]}}", items.join(","))
}

/// 把我们那条（源 = 麦克风键）换成 `dst`；`dst` 为 None 就是删掉它。其它条目原样保留。
fn merge(current: &[Mapping], dst: Option<u64>) -> Vec<Mapping> {
    let mut v: Vec<Mapping> = current.iter().copied().filter(|m| m.src != SRC_MIC).collect();
    if let Some(d) = dst {
        v.push(Mapping { src: SRC_MIC, dst: d });
    }
    v
}

/// 读回当前的全局映射。`None` = 读不到或看不懂
fn current_mappings() -> Option<Vec<Mapping>> {
    let out = Command::new("/usr/bin/hidutil")
        .args(["property", "--get", "UserKeyMapping"])
        .output()
        .ok()?;
    parse_mappings(&String::from_utf8_lossy(&out.stdout))
}

/// 把麦克风键映射成 `key`。只动我们自己那一条，用户已有的全局映射保留。
pub fn apply(key: &str) -> Result<()> {
    let dst = usage_of(key).ok_or_else(|| anyhow!("{key:?} 不能作为映射目标（只支持修饰键）"))?;
    let set = match current_mappings() {
        Some(cur) => to_set_json(&merge(&cur, Some(dst))),
        None => {
            eprintln!("[hidremap] 读不懂现有 UserKeyMapping，退回整体覆盖");
            to_set_json(&[Mapping { src: SRC_MIC, dst }])
        }
    };
    let out = run(&set)?;
    // 全局 set 的回显就是新映射本身；确认一下没有静默失败
    if !out.contains(KEY_DST) {
        return Err(anyhow!("hidutil 没有回报映射"));
    }
    Ok(())
}

/// 清掉**我们的**映射。退出路径上会调好几次，做成幂等且不报错；
/// 用户自己设的其它映射不碰。
pub fn clear() {
    match current_mappings() {
        Some(cur) => {
            let merged = merge(&cur, None);
            if merged.len() == cur.len() {
                return; // 本来就没有我们那条，什么都不用写
            }
            let _ = run(&to_set_json(&merged));
        }
        None => {
            // 看不懂就只能整体清 —— 残留的映射会让麦克风键一直是修饰键，比误清更糟
            eprintln!("[hidremap] 读不懂现有 UserKeyMapping，整体清空");
            let _ = run("{\"UserKeyMapping\":[]}");
        }
    }
}

/// 现在设着**我们的**映射吗
pub fn is_set() -> bool {
    match current_mappings() {
        Some(cur) => cur.iter().any(|m| m.src == SRC_MIC),
        None => Command::new("/usr/bin/hidutil")
            .args(["property", "--get", "UserKeyMapping"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).contains(KEY_DST))
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS_OUT: &str = "(\n        {\n        HIDKeyboardModifierMappingDst = 30064771302;\n        HIDKeyboardModifierMappingSrc = 51539608097;\n    },\n        {\n        HIDKeyboardModifierMappingDst = 30064771113;\n        HIDKeyboardModifierMappingSrc = 30064771129;\n    }\n)\n";

    #[test]
    fn parses_nsarray_output() {
        let v = parse_mappings(NS_OUT).expect("能解");
        assert_eq!(v.len(), 2);
        // 51539608097 = 0xC00000221 = 我们的源；30064771302 = 0x7000000E6 右 Option
        assert_eq!(v[0], Mapping { src: SRC_MIC, dst: 0x7000000E6 });
        // 用户自己的 Caps(0x39)→Esc(0x29)
        assert_eq!(v[1], Mapping { src: 0x700000039, dst: 0x700000029 });
    }

    #[test]
    fn parses_json_and_empty() {
        let j = r#"{"UserKeyMapping":[{"HIDKeyboardModifierMappingSrc":0xC00000221,"HIDKeyboardModifierMappingDst":0x7000000E6}]}"#;
        let v = parse_mappings(j).unwrap();
        assert_eq!(v, vec![Mapping { src: SRC_MIC, dst: 0x7000000E6 }]);
        assert_eq!(parse_mappings("").unwrap(), Vec::<Mapping>::new());
        assert_eq!(parse_mappings("(null)\n").unwrap(), Vec::<Mapping>::new());
        assert_eq!(parse_mappings("(\n)\n").unwrap(), Vec::<Mapping>::new());
        assert!(parse_mappings("Error: no such property").is_none(), "看不懂要说看不懂");
        assert!(parse_mappings("( { HIDKeyboardModifierMappingSrc = 1; } )").is_none());
    }

    #[test]
    fn merge_only_touches_our_entry() {
        let cur = parse_mappings(NS_OUT).unwrap();
        // 换目标：别人的那条原样在，我们的换成右 Cmd
        let m = merge(&cur, Some(0x7000000E7));
        assert_eq!(m.len(), 2);
        assert!(m.contains(&Mapping { src: 0x700000039, dst: 0x700000029 }));
        assert!(m.contains(&Mapping { src: SRC_MIC, dst: 0x7000000E7 }));
        // 清：只剩别人的
        let c = merge(&cur, None);
        assert_eq!(c, vec![Mapping { src: 0x700000039, dst: 0x700000029 }]);
        // 本来没有我们的，加一条
        let a = merge(&c, Some(0x7000000E6));
        assert_eq!(a.len(), 2);
        // 编回 JSON 用 0x 十六进制
        let js = to_set_json(&c);
        assert_eq!(
            js,
            "{\"UserKeyMapping\":[{\"HIDKeyboardModifierMappingSrc\":0x700000039,\"HIDKeyboardModifierMappingDst\":0x700000029}]}"
        );
        assert!(parse_mappings(&js).unwrap() == c, "编出来的要能再解回去");
    }

    #[test]
    fn usages_are_right() {
        // HID Keyboard page 0x07 + 右 Option 的 usage 0xE6
        assert_eq!(usage_of("rightoption"), Some(0x7000000E6));
        assert_eq!(usage_of("leftcmd"), Some(0x7000000E3));
        assert_eq!(usage_of("a"), None, "普通键不该被接受");
        for k in TARGETS {
            assert!(usage_of(k).is_some(), "{k} 应该有 usage");
        }
    }

    #[test]
    /// 默认值和覆盖写在同一个测试里 —— IDS 是全局的，
    /// 拆成两个测试并行跑会互相踩。
    fn matching_dict_targets_the_remote() {
        let m = matching();
        assert!(
            m.contains("0x0421") && m.contains("0x0171"),
            "默认值不对: {m}"
        );

        set_ids(0x1234, 0x5678);
        let m = matching();
        assert!(
            m.contains("0x1234") && m.contains("0x5678"),
            "覆盖没生效: {m}"
        );

        set_ids(super::VID_DEFAULT, super::PID_DEFAULT);
        let m = matching();
        assert!(
            m.contains("0x0421") && m.contains("0x0171"),
            "还原失败: {m}"
        );
    }
}
