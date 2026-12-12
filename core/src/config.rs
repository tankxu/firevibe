//! 配置：profile（多套按键方案）+ 语音 + 应用设置。
//!
//! 动作是**按图上位置（Slot）**绑的，不是按 HID usage。
//! 因为四个 App 快捷键的 usage 未知（需要学习），按位置绑才能先把默认动作配好，
//! 等 usage 学到了自动生效。Slot -> usage 的映射单独存在 `slots` 里。

use crate::keys::Key;
use crate::layout::{default_slots, Slot, SlotBinding};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 「方案切换代数」——每次切方案就 +1。切换可能发生在**三个线程**：HID 读线程
/// （按键触发）、主线程（tray 菜单）、UI（界面点击）。谁切了就 `bump`，
/// UI 的 pump 每帧比对这个数，变了就刷新 tray 标签/菜单 + 重下硬件层映射 + 重绘。
/// 用一个全局代数比拉事件通道简单，三个源头都能无脑 +1。
static PROFILE_GEN: AtomicU64 = AtomicU64::new(0);

pub fn bump_profile_gen() {
    PROFILE_GEN.fetch_add(1, Ordering::Relaxed);
}
pub fn profile_gen() -> u64 {
    PROFILE_GEN.load(Ordering::Relaxed)
}

// ---------------- 遥控器开麦模型 ----------------

/// 两派行为是反的，用错了一帧音频也收不到。
///
/// 判据很干净：**松开麦克风键之后音频还继不继续**。热麦克风压根不看按键，
/// PTT 松手立停。
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum MicModel {
    /// 还没探过
    #[default]
    Unknown,
    /// 主机发 `MIC_ON` 就一直吐流，跟物理按键无关（如 0x0421）
    Hot,
    /// 只在物理麦克风键按住期间出流，`MIC_ON` 无效（如 0x0425）
    Ptt,
}

impl MicModel {
    pub fn is_ptt(self) -> bool {
        matches!(self, MicModel::Ptt)
    }
}

// ---------------- 动作 ----------------

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    /// 什么都不做（屏蔽这个键）
    #[default]
    None,
    /// 合成一次键盘按键（可带修饰键）
    Key,
    /// 输入一段文字
    Text,
    /// 打开应用（bundle id / 应用名 / 路径）
    OpenApp,
    /// 执行 AppleScript（仅 macOS）
    AppleScript,
    /// 执行 shell 命令
    Shell,
    /// 发一个 HTTP 请求（GET/POST，可配重试和超时）
    Http,
    /// 按住把遥控器麦克风送进虚拟声卡（松手停）
    VoicePtt,
    /// 点一下开始送流，再点一下停止
    VoiceToggle,
    /// 自带语音识别：说话转文字打进当前焦点，不依赖任何第三方工具，
    /// 也不碰系统输入设备。`arg` 存模式，跟着短按/长按走：
    /// `"hold"` = 按住说话（长按），`"tap"` = 点一下开始、再点一下结束（短按）
    VoiceDictate,
    /// 发一个快捷键去触发第三方语音输入工具，由它负责识别并把文字打进当前焦点。
    /// `arg` 存模式，跟着短按/长按走：`"tap"` = 敲一下（短按），
    /// `"hold"` = 按住期间一直按着（长按）
    VoiceHotkey,
    /// 录音到「下载」：**按住**录、松手保存。录的是遥控器麦克风
    Record,
    /// 让遥控器打一发红外。`arg` 存红外码 JSON（见 `crate::ir::IrCode`）。
    /// 走 BLE GATT 的 KeyMap 服务，不是 HID —— 遥控器自带发射管，我们只是告诉它发什么。
    IrBlast,
    /// 切换方案（像自制键盘按键切 layer）。`arg`：空 / `"next"` = 循环到下一个；
    /// 否则是目标方案名（按名字找，找不到就不动）。
    SwitchProfile,
}
impl ActionType {
    pub const ALL: [ActionType; 14] = [
        ActionType::None,
        ActionType::Key,
        ActionType::Text,
        ActionType::OpenApp,
        ActionType::AppleScript,
        ActionType::Shell,
        ActionType::Http,
        ActionType::VoiceToggle,
        ActionType::VoicePtt,
        ActionType::VoiceHotkey,
        ActionType::VoiceDictate,
        ActionType::Record,
        ActionType::IrBlast,
        ActionType::SwitchProfile,
    ];
    pub fn label(self) -> &'static str {
        match self {
            ActionType::None => "无",
            ActionType::Key => "映射按键",
            ActionType::Text => "输入文字",
            ActionType::OpenApp => "打开应用",
            ActionType::AppleScript => "AppleScript",
            ActionType::Shell => "执行命令",
            ActionType::Http => "HTTP 请求",
            ActionType::VoicePtt => "按住说话",
            ActionType::VoiceToggle => "开始 / 停止说话",
            ActionType::VoiceHotkey => "第三方语音输入",
            ActionType::VoiceDictate => "语音转文字",
            ActionType::Record => "录音",
            ActionType::IrBlast => "红外遥控",
            ActionType::SwitchProfile => "切换方案",
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
ActionType::None => "按下时什么都不做",
ActionType::Key => "合成一次键盘按键，可带 cmd/shift/alt/ctrl",
ActionType::Text => "把一段文字输入到当前焦点",
ActionType::OpenApp => "按 bundle id、应用名或路径打开",
ActionType::AppleScript => "跑一段 AppleScript，能驱动几乎所有 mac 应用",
ActionType::Shell => "交给 /bin/sh 执行",
ActionType::Http => "按下时发一个 HTTP 请求（GET/POST），可配重试次数和超时",
ActionType::VoicePtt => "按住时把麦克风送进虚拟声卡，松手停止",
ActionType::VoiceToggle => "点一下开始送流，再点一下停止",
ActionType::VoiceDictate => "用系统自带的离线语音识别把你说的话转成文字，打进当前焦点。不依赖第三方工具，也不动系统输入设备",
ActionType::Record => "按住录音、松手保存到「下载」。录的是遥控器麦克风 —— 遥控器只在麦克风键按住时才出声，所以这个动作配在麦克风键的长按上才有用。录音状态只在本应用窗口里显示",
ActionType::IrBlast => "按下时让遥控器打一发红外 —— 它自带发射管。红外码粘在下面",
ActionType::VoiceHotkey => {"发一个快捷键去唤起第三方语音输入工具，由它识别并把文字打进当前焦点。短按 = 敲一下，长按 = 按住不放"
}
ActionType::SwitchProfile => "按下切换到另一套按键方案（像自制键盘切 layer）。可选「下一个 / 上一个」循环，或指定某套方案。配了它，菜单栏图标右侧会显示当前方案名。",
}
    }
    /// 这个动作需要一个文本参数吗（UI 用来决定是否显示输入框）
    pub fn needs_arg(self) -> bool {
        matches!(
            self,
            ActionType::Text
                | ActionType::OpenApp
                | ActionType::AppleScript
                | ActionType::Shell
                | ActionType::IrBlast
        )
    }
}
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: ActionType,
    /// Key 动作：按键名（如 "up" "return"）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mods: Vec<String>,
    /// Text / OpenApp / AppleScript / Shell 的参数；Http 时是 URL
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub arg: String,
    /// Http：请求方法 "GET" / "POST"（空=GET）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    /// Http：POST 请求体
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
    /// Http：失败重试次数（0=不重试）
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub retries: u32,
    /// Http：超时毫秒（0=默认 2000）
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub timeout_ms: u32,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
impl Action {
    pub fn none() -> Self {
        Self::default()
    }
    pub fn key(k: &str) -> Self {
        Self {
            kind: ActionType::Key,
            key: k.into(),
            ..Default::default()
        }
    }
    pub fn open_app(target: &str) -> Self {
        Self {
            kind: ActionType::OpenApp,
            arg: target.into(),
            ..Default::default()
        }
    }
    pub fn voice_ptt() -> Self {
        Self {
            kind: ActionType::VoicePtt,
            ..Default::default()
        }
    }
    pub fn voice_toggle() -> Self {
        Self {
            kind: ActionType::VoiceToggle,
            ..Default::default()
        }
    }
    /// 外部语音 app 的快捷键。`hold=true` 表示按住期间一直按着。
    pub fn record() -> Self {
        Self {
            kind: ActionType::Record,
            ..Self::none()
        }
    }
    pub fn voice_hotkey(key: &str, mods: Vec<String>, hold: bool) -> Self {
        Self {
            kind: ActionType::VoiceHotkey,
            key: key.into(),
            mods,
            arg: if hold { "hold".into() } else { "tap".into() },
            ..Default::default()
        }
    }
    /// UI 上显示的一行摘要
    pub fn describe(&self) -> String {
        match self.kind {
            ActionType::None => "未设置".into(),
            ActionType::Key => {
                let m: String = self.mods.iter().map(|m| format!("{m}+")).collect();
                if self.key.is_empty() {
                    "映射按键（未选）".into()
                } else {
                    format!("{m}{}", self.key)
                }
            }
            ActionType::Text => format!("输入「{}」", ellipsis(&self.arg, 18)),
            ActionType::OpenApp => format!("打开 {}", pretty_app(&self.arg)),
            ActionType::AppleScript => format!("AppleScript · {}", ellipsis(&self.arg, 24)),
            ActionType::Shell => format!("命令 · {}", ellipsis(&self.arg, 24)),
            ActionType::Http => {
                let m = if self.method.is_empty() { "GET" } else { &self.method };
                format!("HTTP {m} · {}", ellipsis(&self.arg, 22))
            }
            ActionType::VoicePtt => "按住说话".into(),
            ActionType::VoiceToggle => "开始 / 停止说话".into(),
            ActionType::VoiceDictate => "语音转文字".into(),
            ActionType::Record => "按住录音".into(),
            // 配好了就显示码的摘要（名字 · 频率 · 段数 · 时长），没配好就说清哪儿不对
            ActionType::IrBlast => match crate::ir::IrCode::parse(&self.arg) {
                Ok(c) => format!("红外遥控 · {}", c.summary()),
                Err(e) => format!("红外遥控（{}）", ellipsis(&e, 20)),
            },
            ActionType::VoiceHotkey => {
                let m: String = self.mods.iter().map(|m| format!("{m}+")).collect();
                let k = if self.key.is_empty() {
                    "未选".into()
                } else {
                    format!("{m}{}", self.key)
                };
                let mode = if self.arg == "hold" {
                    "按住"
                } else {
                    "敲一下"
                };
                format!("第三方语音输入 · {k}（{mode}）")
            }
            ActionType::SwitchProfile => {
                if self.arg.is_empty() || self.arg == "next" {
                    "切换方案 · 下一个".into()
                } else {
                    format!("切换到方案 · {}", self.arg)
                }
            }
        }
    }
}
fn ellipsis(s: &str, n: usize) -> String {
    let c: Vec<char> = s.chars().collect();
    if c.len() <= n {
        s.to_string()
    } else {
        format!("{}…", c[..n].iter().collect::<String>())
    }
}
/// bundle id 显示成人看得懂的名字
fn pretty_app(t: &str) -> String {
    match t {
        "com.apple.siri.launcher" | "com.apple.Siri" => "Siri".into(),
        "com.anthropic.claudefordesktop" => "Claude".into(),
        "com.openai.codex" | "com.openai.chat" => "ChatGPT".into(),
        "com.google.Chrome" => "Chrome".into(),
        "com.tankxu.firevibe" => "firevibe".into(),
        other => other.rsplit('.').next().unwrap_or(other).to_string(),
    }
}
// ---------------- Profile ----------------
/// 一个位置上的配置：短按 / 长按各一个动作，可整体禁用
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct SlotAction {
    pub slot: Slot,
    /// 短按：松手时触发
    #[serde(default)]
    pub short: Action,
    /// 长按：按住超过阈值立即触发，并抑制本次短按
    #[serde(default)]
    pub long: Action,
    /// 禁用后这个键完全不响应（也不走自动直通）
    #[serde(default)]
    pub disabled: bool,
}
impl SlotAction {
    pub fn new(slot: Slot, short: Action) -> Self {
        Self {
            slot,
            short,
            long: Action::none(),
            disabled: false,
        }
    }
    pub fn with_long(mut self, long: Action) -> Self {
        self.long = long;
        self
    }
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Profile {
    pub name: String,
    #[serde(default)]
    pub actions: Vec<SlotAction>,
}
impl Profile {
    pub fn get(&self, s: Slot) -> Option<&SlotAction> {
        self.actions.iter().find(|a| a.slot == s)
    }
    pub fn get_mut(&mut self, s: Slot) -> Option<&mut SlotAction> {
        self.actions.iter_mut().find(|a| a.slot == s)
    }
    /// 取某个位置在指定触发方式下的动作
    pub fn action(&self, s: Slot, long: bool) -> Option<Action> {
        let sa = self.get(s)?;
        if sa.disabled {
            return None;
        }
        let a = if long { &sa.long } else { &sa.short };
        (a.kind != ActionType::None).then(|| a.clone())
    }
    /// 这个位置配了长按吗（决定要不要起长按定时器）
    pub fn has_long(&self, s: Slot) -> bool {
        self.get(s)
            .map(|sa| !sa.disabled && sa.long.kind != ActionType::None)
            .unwrap_or(false)
    }
    /// 长按动作该不该「按下即触发」，而不是等阈值。
    ///
    /// 条件：这个槽配了长按、但**短按是空的**。没有短按要区分，等阈值就纯是延迟；
    /// 对 PTT 遥控器的麦克风键尤其要命 —— 长按 = 按住说话，等 400ms 才开闸，
    /// 开头那截话就丢进虚拟声卡外面了。
    pub fn long_fires_on_press(&self, s: Slot) -> bool {
        self.get(s)
            .map(|sa| {
                !sa.disabled
                    && sa.long.kind != ActionType::None
                    && sa.short.kind == ActionType::None
            })
            .unwrap_or(false)
    }
    pub fn is_disabled(&self, s: Slot) -> bool {
        self.get(s).map(|sa| sa.disabled).unwrap_or(false)
    }
    pub fn set_short(&mut self, s: Slot, a: Action) {
        self.ensure(s).short = a;
    }
    pub fn set_long(&mut self, s: Slot, a: Action) {
        self.ensure(s).long = a;
    }
    pub fn set_disabled(&mut self, s: Slot, v: bool) {
        self.ensure(s).disabled = v;
    }
    fn ensure(&mut self, s: Slot) -> &mut SlotAction {
        if self.get(s).is_none() {
            self.actions.push(SlotAction {
                slot: s,
                ..Default::default()
            });
        }
        self.get_mut(s).unwrap()
    }
    pub fn remove(&mut self, s: Slot) {
        self.actions.retain(|x| x.slot != s);
    }
}
/// 出厂默认这套。TV 键与四个 App 键先摆上，等 usage 学到就能用。
/// 真·默认：一个动作都没有，遥控器完全交还给系统，我们不接管任何键。
/// 想从零开始配的人用这套。
fn blank_profile() -> Profile {
    Profile {
        name: "默认".into(),
        actions: Vec::new(),
    }
}

/// 预配好的那套 —— 开箱能用，所以新装时它是选中的那个。
fn vibe_profile() -> Profile {
    Profile {
        name: "Vibe".into(),
        actions: vec![
            // 麦克风：喂第三方语音输入工具。选纯修饰键是有意的 ——
            // 会走 HID 设备层映射（见 hidremap），那类工具只认硬件来源的按键。
            // 右⌥ 只是个起点，用户得改成自己工具里设的那个热键。
            //
            // 配在**长按**、而且是 `hold` 语义：这支遥控器有一派是「按住才出声」
            // （见 MicModel），短按点一下就松手，遥控器那边一帧音频都不会出。
            // 长按 = 按住，语义也更直白。短按留空，配合 `long_fires_on_press()`
            // 做到「按下即触发」，不然开头那截话会丢在虚拟声卡外面。
            SlotAction::new(Slot::Mic, Action::none()).with_long(Action::voice_hotkey(
                "rightoption",
                Vec::new(),
                true,
            )),
            // 主页 / TV 在 Mac 上没有天然对应动作，摆进列表等配
            SlotAction::new(Slot::Home, Action::none()),
            // 菜单 → 删除键（⌫）
            SlotAction::new(Slot::Menu, Action::key("backspace")),
            SlotAction::new(Slot::Tv, Action::none()),
            SlotAction::new(
                Slot::App1,
                Action::open_app("com.anthropic.claudefordesktop"),
            ),
            SlotAction::new(Slot::App2, Action::open_app("com.openai.codex")),
            SlotAction::new(Slot::App3, Action::open_app("com.google.Chrome")),
            SlotAction::new(Slot::App4, Action::open_app("com.tankxu.firevibe")),
        ],
    }
}
// ---------------- 语音 ----------------
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum VoiceMode {
    Gate,
    Always,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct VoiceConfig {
    pub mode: VoiceMode,
    pub device: String,
    pub gain: f32,
}
impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            mode: VoiceMode::Gate,
            // 自建的那块（driver/build.sh 编的）自称 USB 传输类型 ——
            // 豆包、闪电说会把「虚拟」设备从麦克风候选里滤掉，BlackHole 就是这么被漏掉的。
            // 装了就用它，没装回退 BlackHole（迁移逻辑在 Config::load 里）。
            device: preferred_voice_device(),
            // 遥控器麦克风电平偏小，1.0 不放大时豆包这类工具容易漏识别（尤其小声）。
            // 2.5× 对语音安全 —— 正常说话远不到满刻度，偶有响亮爆音略微削顶也不影响识别。
            gain: 2.5,
        }
    }
}
/// 语音要用的声卡：**永远是我们自己那块 FireVibe Mic**。
///
/// ⚠️ 不回退到真 BlackHole。真 BlackHole 的传输类型是「Virtual」，豆包/闪电说这类
/// 工具正好把 Virtual 设备从麦克风候选里滤掉 —— 喂进真 BlackHole 它们根本看不到，
/// 等于没装。我们这块是 BlackHole 改一行「自称 USB」编出来的，就是为了绕过这个过滤。
/// 所以没装 FireVibe Mic 时应显示「未安装」、引导装我们这块，而不是把已有的 BlackHole
/// 当成就绪（那会让人以为能用、实则豆包里选不到）。
pub fn preferred_voice_device() -> String {
    crate::audiodriver::DEVICE_NAME.into()
}

// ---------------- 应用设置 ----------------
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Lang {
    #[default]
    Zh,
    En,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Settings {
    #[serde(default)]
    pub launch_at_login: bool,
    #[serde(default)]
    pub lang: Lang,
    /// 长按判定阈值，毫秒
    #[serde(default = "default_long_ms")]
    pub long_press_ms: u64,
    /// 更新清单地址；空 = 不检查更新
    #[serde(default)]
    pub update_endpoint: String,
    /// 我们处理过的按键，顺手吞掉系统那边的默认行为。
    /// 典型场景：麦克风键的 usage 是 Consumer 0x0221 (AC Search)，
    /// macOS 自己会弹 Spotlight —— 我们打不开独占 HID（要 root），
    /// 只能在事件层拦。需要「辅助功能」权限。
    #[serde(default = "default_true")]
    pub suppress_os_keys: bool,
    /// 学到的「遥控器按键在系统那边对应的事件键码」，之后无条件吞掉。
    /// 自动学习：tap 把最近的非字符事件记下来，HID 线程处理到键时回看 200ms
    /// 把它们认下来 —— 因为系统那条通路可能比我们更快，纯时间窗口拦不住。
    #[serde(default)]
    pub suppress_codes: Vec<i64>,
    /// 【已废弃】原想用 `kCGKeyboardEventKeyboardType` 把屏蔽精确到遥控器，
    /// 但实测那个字段每个事件都不一样，不是稳定的设备 id，学到的全是噪音。
    /// 留着只为兼容老配置，代码里不再读它。
    #[serde(default)]
    pub suppress_kb_types: Vec<i64>,
    /// 说话时自动把系统默认输入切到虚拟声卡，说完切回原来的设备。
    /// 为的是伺候靠系统默认输入做识别的输入法（豆包这类）。
    ///
    /// **默认开**：靠输入法/第三方工具做识别时这是必需的 —— 它们只听系统
    /// 默认输入，没有设备选择器（豆包就是这样）。只在说话期间切走，
    /// 停了 400ms 后还原。实测切换本身 3~13ms。
    ///
    /// 代价：切走期间你的真麦克风对所有 app 失效。进程被硬杀会留在虚拟声卡上，
    /// 下次启动会自动还原（见 `prev_input_id`）。
    #[serde(default = "default_true")]
    pub auto_switch_input: bool,
    /// 语音识别的语言（BCP-47，比如 zh-CN / en-US）
    #[serde(default = "default_stt_locale")]
    pub stt_locale: String,
    /// 识别完自动按一下回车 —— 在 agent 里就是直接把话发出去
    #[serde(default)]
    pub stt_auto_enter: bool,
    /// 切走之前的设备 id。持久化是为了「进程被硬杀」也能在下次启动时还原。
    #[serde(default)]
    pub prev_input_id: Option<u32>,
    /// 最后一次读到的电量。遥控器只是偶尔上报，不存下来的话
    /// 每次重启 app 电量就空着，得等下一次上报才回来。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_battery: Option<i32>,
    /// 说话时在屏幕底部显示那条悬浮电平条
    #[serde(default = "default_true")]
    pub show_level_hud: bool,
    /// 是否已过首次引导（权限/声卡）。false = 下次启动弹引导弹窗。
    #[serde(default)]
    pub onboarded: bool,
    /// 遥控器的 USB 标识覆盖（十六进制字符串，比如 "0x0171"）。
    ///
    /// 为什么留这个口子：平替遥控器要在 Fire TV 上开机即用，就得实现 Amazon 那套
    /// 私有语音报文，所以**协议**很可能是一样的；但 VID/PID 恰恰是电视不查的东西，
    /// 厂商完全可能填自己的。协议对得上、只是标识不同的话，填在这里就能用，
    /// 不用改代码重编。用 `firevibe-cli --hid-list` 查你的设备是多少。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_vid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_pid: Option<String>,

    /// 当前遥控器的开麦模型。连上后自动探一次就存下来，换设备时清掉重探。
    #[serde(default)]
    pub mic_model: MicModel,

    /// 上一次成功写进仿品遥控器的那张红外键位表的指纹。
    ///
    /// 有这个才敢在「连上遥控器」时自动补写：一样就不写。不然每次唤醒都要
    /// 花十几秒重写同一张表。
    ///
    /// ⚠️ 更重要的是**它为空时绝不自动写**。用户没配过红外就去写一张空表，
    /// 等于把电视「设备控制」烧进去的音量/静音红外平白抹掉 —— 装个 app
    /// 把人家遥控器搞残，没有比这更糟的。清空只在用户自己删掉动作时发生。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ir_table_hash: String,

    /// 闲置多少分钟后主动断开遥控器的 BLE 链路、让它真睡。0 = 不断（一直连着）。
    ///
    /// 为什么需要：遥控器**睡着 ≠ 断开** —— 链路只要还挂着，它作为从设备就得按
    /// connection interval 持续应答，而它要的打盹许可被 bluetoothd 拒（latency 49 > 30），
    /// 这才是待机掉电的来源。断开之后它是真睡：实测一小时零广播、不被 macOS 拽回来，
    /// 按一下键就醒。详见 `btlink.rs`。
    ///
    /// 代价：**唤醒它的那一下按键会丢**（那一下用来让它重新广播、让 macOS 重连）。
    /// 所以默认给得宽松，真正在用的时候碰不到；放一晚上就能省下一整夜的待机电流。
    #[serde(default = "default_idle_sleep_min")]
    pub idle_sleep_min: u64,
}
fn default_true() -> bool {
    true
}

fn default_stt_locale() -> String {
    "zh-CN".into()
}
fn default_long_ms() -> u64 {
    350
}
fn default_idle_sleep_min() -> u64 {
    30
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            launch_at_login: false,
            lang: Lang::default(),
            long_press_ms: 350,
            update_endpoint: String::new(),
            suppress_os_keys: true,
            suppress_codes: Vec::new(),
            suppress_kb_types: Vec::new(),
            auto_switch_input: true,
            stt_locale: default_stt_locale(),
            stt_auto_enter: false,
            prev_input_id: None,
            last_battery: None,
            show_level_hud: true,
            onboarded: false,
            device_vid: None,
            device_pid: None,
            mic_model: MicModel::Unknown,
            idle_sleep_min: 30,
            ir_table_hash: String::new(),
        }
    }
}
// ---------------- 顶层配置 ----------------
/// 配置结构版本。加一次就会触发一次迁移。
/// 1 = 21 个 HID usage 全部实测完成，旧文件里的猜测值必须刷掉
pub const SCHEMA: u32 = 5;
/// 使用统计（持久化在配置里）。动作真执行时累加，按天记活跃。
/// 一台遥控器的电量历史。统计页按设备各画一条曲线。
///
/// ⚠️ **只在电量变化时追加**，不是定时采样 —— 电量本来就变得很慢（GATT 半小时
/// 才读一次，而且要「连着且近期用过」才读），定时采样会存一堆重复值。
/// 所以点与点之间的时间间隔是不均匀的，画图时按**时间**定位横坐标，别按下标均分。
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct BatteryLog {
    /// 界面上显示的名字（产品名；取不到就退回 vid/pid）
    #[serde(default)]
    pub name: String,
    /// 最后一次见到这台设备 `YYYY-MM-DD HH:MM`。排序和「长期没用」都看它
    #[serde(default)]
    pub last_seen: String,
    /// 采样点 `(YYYY-MM-DD HH:MM, 电量)`，按时间升序
    #[serde(default)]
    pub points: Vec<(String, i32)>,
    /// 用户手动收起的设备（换掉的旧遥控器之类），不在主列表里占地方
    #[serde(default)]
    pub hidden: bool,
}

/// 每台设备最多留多少个采样点。电量变化才记，400 点够画很久了；
/// 超了从最旧的丢，免得配置文件无限长（它每按一次键就要整份写盘一次）。
const BATTERY_POINTS_MAX: usize = 400;

#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Stats {
    /// 各键位触发次数：slot id -> 次数
    #[serde(default)]
    pub by_slot: std::collections::BTreeMap<String, u64>,
    /// 各动作类型触发次数：ActionType 的 debug 名 -> 次数
    #[serde(default)]
    pub by_action: std::collections::BTreeMap<String, u64>,
    /// 语音输入（PTT/Toggle/Dictate/Hotkey）触发次数
    #[serde(default)]
    pub voice_count: u64,
    /// 语音累计秒数（说话时长，尽力而为）
    #[serde(default)]
    pub voice_seconds: f64,
    /// 总触发次数
    #[serde(default)]
    pub total: u64,
    /// 各天是否活跃：YYYY-MM-DD -> 当天触发次数
    #[serde(default)]
    pub by_day: std::collections::BTreeMap<String, u64>,
    /// 每台遥控器的电量历史：**HID 序列号** -> 记录。
    /// 用序列号而不是 vid/pid —— 同型号的两支遥控器也要分开画。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub battery: std::collections::BTreeMap<String, BatteryLog>,
    /// 开始统计的日期 YYYY-MM-DD（第一次记录时写入）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub since: String,
}

/// 本地时间格式化（`strftime`）。
///
/// 以前是 spawn 一个 `date` 子进程 —— 但 `Stats::record` 在 **HID 读线程里、持着
/// `cfg.write()`** 的时候调它，每按一次键 fork/exec 一回（几毫秒到几十毫秒），
/// 期间 UI 和别的线程所有 `cfg.read()` 都被卡住。`localtime_r` + `strftime`
/// 就是 `date` 自己在用的那两个调用，时区/夏令时的处理一样，还不用起进程。
fn local_fmt(fmt: &str) -> String {
    use std::ffi::CString;
    let Ok(cfmt) = CString::new(fmt) else { return String::new() };
    unsafe {
        let mut t: libc::time_t = 0;
        libc::time(&mut t);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        let mut buf = [0u8; 64];
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            cfmt.as_ptr(),
            &tm,
        );
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

/// 今天 `YYYY-MM-DD`（本地时区）
pub fn today() -> String {
    local_fmt("%Y-%m-%d")
}

/// 现在 `YYYY-MM-DD HH:MM`（本地时区）
pub fn now_min() -> String {
    local_fmt("%Y-%m-%d %H:%M")
}

impl Stats {
    /// 记一条电量采样。**只在电量真的变了的时候调** —— 调用方负责去重
    /// （`poll_battery` 本来就只在 `was != v` 时才落盘）。
    ///
    /// `serial` 空的时候直接不记：那说明不知道这读数是哪台设备的，
    /// 记进去会把两支遥控器的曲线混在一起。
    pub fn log_battery(&mut self, serial: &str, name: &str, level: i32) {
        if serial.trim().is_empty() || !(1..=100).contains(&level) {
            return;
        }
        let e = self.battery.entry(serial.to_string()).or_default();
        if !name.trim().is_empty() {
            e.name = name.to_string();
        }
        let t = now_min();
        e.last_seen = t.clone();
        // 同一分钟内重复读到就覆盖，不新增点
        match e.points.last_mut() {
            Some((lt, lv)) if *lt == t => *lv = level,
            _ => e.points.push((t, level)),
        }
        if e.points.len() > BATTERY_POINTS_MAX {
            let cut = e.points.len() - BATTERY_POINTS_MAX;
            e.points.drain(..cut);
        }
    }

    /// 只更新「最后见到」——连上设备时调，这样没读到电量的设备也能正确排序
    pub fn touch_device(&mut self, serial: &str, name: &str) {
        if serial.trim().is_empty() {
            return;
        }
        let e = self.battery.entry(serial.to_string()).or_default();
        if !name.trim().is_empty() {
            e.name = name.to_string();
        }
        e.last_seen = now_min();
    }

    /// 记一次动作触发：slot、动作类型是否语音、（可选）语音秒数。
    pub fn record(&mut self, slot_id: &str, action_dbg: &str, is_voice: bool, voice_secs: f64) {
        let d = today();
        if self.since.is_empty() {
            self.since = d.clone();
        }
        self.total += 1;
        *self.by_slot.entry(slot_id.to_string()).or_default() += 1;
        *self.by_action.entry(action_dbg.to_string()).or_default() += 1;
        if !d.is_empty() {
            *self.by_day.entry(d).or_default() += 1;
        }
        if is_voice {
            self.voice_count += 1;
            self.voice_seconds += voice_secs.max(0.0);
        }
    }
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Config {
    /// 见 [`SCHEMA`]
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub exclusive: bool,
    /// 图上位置 -> HID usage（可学习校正）
    #[serde(default = "default_slots")]
    pub slots: Vec<SlotBinding>,
    #[serde(default = "default_profiles")]
    pub profiles: Vec<Profile>,
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub stats: Stats,
}
fn default_profiles() -> Vec<Profile> {
    vec![blank_profile(), vibe_profile()]
}
impl Default for Config {
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            voice: VoiceConfig::default(),
            exclusive: false,
            slots: default_slots(),
            stats: Stats::default(),
            profiles: default_profiles(),
            // 新装默认选 Vibe（预配好的那套），不然开箱什么都不会动
            active: 1,
            settings: Settings::default(),
        }
    }
}
pub fn config_path() -> PathBuf {
    // 自检 / 调试时用 FIREVIBE_CONFIG 指到别处，别动用户真配置。
    // （合成点击测试会真的操作界面并落盘，踩过一次。）
    if let Ok(p) = std::env::var("FIREVIBE_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("firevibe")
        .join("config.json")
}

impl Config {
    /// 要打开的遥控器 USB 标识。配置里填了就用配置的，否则用实测那款的默认值。
    /// 容忍 "0x0171" / "0171" / "371"（十进制）几种写法。
    /// 这台是不是**原厂**遥控器（`0x0171/0x0421`）。
    ///
    /// 原厂支持「发命令直接开麦」，不是按住才出流 —— 这是硬件事实，不需要探测。
    /// ⚠️ 探测那条路在原厂上会误判成 PTT：`MIC_ON` 冷发（遥控器刚连上、没人碰过）
    /// 常常测不到流，于是一次误判定终身，还会连带关掉闲时自动断链。
    /// 所以原厂直接按型号给结论，探测只留给未知型号。
    /// ⚠️ 仿品会借用合法 PID —— 但仿品借的是 `0x0425`，和这条不冲突；
    /// 真撞上了用户可以在设置里手动指定，手动永远优先。
    pub fn is_factory_remote(&self) -> bool {
        self.device_ids() == (crate::device::VID, crate::device::PID)
    }

    pub fn device_ids(&self) -> (u16, u16) {
        fn parse(v: &Option<String>, fallback: u16) -> u16 {
            let Some(s) = v.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return fallback;
            };
            let s = s
                .strip_prefix("0x")
                .or_else(|| s.strip_prefix("0X"))
                .unwrap_or(s);
            u16::from_str_radix(s, 16).unwrap_or(fallback)
        }
        (
            parse(&self.settings.device_vid, crate::device::VID),
            parse(&self.settings.device_pid, crate::device::PID),
        )
    }

    /// 麦克风键要不要在 HID 设备层映射成修饰键，映射成哪个。
    ///
    /// 不做成独立设置项 —— 它就是「第三方语音输入」这个动作的**实现方式**：
    /// 合成的修饰键带着「进程合成标记」，只认硬件来源的工具收不到，
    /// 所以配了纯修饰键当热键时，直接在设备层把这颗键变成它。
    /// 同一件事只在一个地方配。
    pub fn mic_remap_key(&self) -> Option<String> {
        let p = self.profile();
        for a in &p.actions {
            if a.disabled || a.slot != crate::layout::Slot::Mic {
                continue;
            }
            for act in [&a.short, &a.long] {
                if act.kind == ActionType::VoiceHotkey
                    && act.mods.is_empty()
                    && crate::hidremap::usage_of(&act.key).is_some()
                {
                    return Some(act.key.clone());
                }
            }
        }
        None
    }

    pub fn load() -> Self {
        let path = config_path();
        let raw = std::fs::read_to_string(&path).ok();
        let parsed: Option<Config> = raw.as_deref().and_then(|s| serde_json::from_str(s).ok());
        // ⚠️ 文件在、但解析不了 —— **绝不能默默用默认配置**。
        // 后面 normalize 一旦判定要迁移就会 save()，等于把用户那份直接覆盖掉，
        // 一整套方案和累计统计当场消失、且不可恢复。
        // 先把原文件留一份带时间戳的，再吼一声。
        if parsed.is_none() {
            if let Some(bad) = raw.filter(|s| !s.trim().is_empty()) {
                let side = path.with_extension(format!("corrupt-{}", std::process::id()));
                let _ = std::fs::write(&side, bad);
                eprintln!(
                    "[config] 配置解析失败，已保留原文件到 {} —— 这次先用默认配置起来，\
                     别在界面上乱改，先把那份文件找回来",
                    side.display()
                );
            }
        }
        let (c, migrated) = Self::normalize(parsed.unwrap_or_default());
        if migrated {
            let _ = c.save();
        }
        c
    }

    /// 从任意 JSON 文件导入配置。解析失败会明确报错，不会像启动加载那样静默
    /// 回退到默认配置；旧 schema 会在内存里完成同样的迁移。
    pub fn load_from(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取配置失败：{}", path.display()))?;
        Self::from_json(&text)
            .with_context(|| format!("JSON 格式不正确：{}", path.display()))
    }

    /// 解析配置文本，供导入和测试共用。
    pub fn from_json(text: &str) -> Result<Self> {
        let parsed: Config = serde_json::from_str(text)?;
        Ok(Self::normalize(parsed).0)
    }

    /// 补默认值并迁移旧 schema。返回值表示是否发生了需要落盘的 schema 迁移。
    fn normalize(mut c: Config) -> (Config, bool) {
        let mut migrated = false;

        if c.voice.gain <= 0.0 {
            c.voice.gain = 1.0;
        }

        if c.profiles.is_empty() {
            c.profiles = default_profiles();
        }

        if c.active >= c.profiles.len() {
            c.active = 0;
        }

        // 迁移：schema 0 的文件里 slots 存的是当年推测的 usage

        // （TV 记成 0x0089、返回记成 Esc、四个 App 键根本没有），

        // 现在 21 个全部实测过了，整表刷新。

        if c.schema < SCHEMA {
            migrated = true;
            if c.schema < 1 {
                c.slots = default_slots();
            }
            // schema 2：老配置停在旧默认值 "BlackHole" 上。装了我们自己那块
            // （自称 USB、第三方语音工具才认得）就换过去；只动这个确切的旧默认值，
            // 用户自己改过的名字不碰。
            if c.schema < 2 && c.voice.device == "BlackHole" {
                c.voice.device = preferred_voice_device();
            }
            // schema 3：设备名从「Fire Vibe Mic」改成「FireVibe Mic」
            if c.schema < 3 && c.voice.device == "Fire Vibe Mic" {
                c.voice.device = crate::audiodriver::DEVICE_NAME.into();
            }
            // schema 4：原来那套叫「默认」，其实是预配过的 —— 改名 Vibe，
            // 再补一套真正什么都没配的「默认」。用户当时选的还是同一套，
            // 所以 active 跟着往后挪一位。
            if c.schema < 4 && !c.profiles.iter().any(|p| p.name == "Vibe") {
                if let Some(first) = c.profiles.first_mut() {
                    if first.name == "默认" || first.name == "Default" {
                        first.name = "Vibe".into();
                        c.profiles.insert(0, blank_profile());
                        c.active += 1;
                    }
                }
            }
            // schema 5：原厂遥控器（0x0171/0x0421）支持发命令开麦，不是 PTT。
            // 旧版的探测会在「冷发 MIC_ON」时测到 0 帧、把它判成 Ptt 并永久落盘 ——
            // 那不只让麦克风提示语说错话，还把**闲时自动断链**整个关掉了
            //（那条判据是 `is_ptt` 就跳过）。这里一次性纠正。
            if c.schema < 5 && c.settings.mic_model == MicModel::Ptt && c.is_factory_remote() {
                c.settings.mic_model = MicModel::Hot;
            }
            c.schema = SCHEMA;
        }
        // 兜底：任何停在旧默认值 "BlackHole" 的配置都指向我们自己那块 ——
        // 真 BlackHole 传输类型 Virtual，豆包滤得掉、喂不进（见 preferred_voice_device）。
        // 空名同理：UI 用 `contains(device)` 认虚拟声卡，空串对谁都 true，输入卡会常亮「卡住」。
        if c.voice.device == "BlackHole" || c.voice.device.trim().is_empty() {
            c.voice.device = crate::audiodriver::DEVICE_NAME.into();
        }
        (c, migrated)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config_path())
    }

    /// 导出到指定路径；也由 `save` 用来写实际配置文件。
    ///
    /// **必须原子写**：先写同目录的临时文件、落盘、再 `rename` 覆盖。
    /// `std::fs::write` 是「先截断再写」，写到一半进程被杀就留下半个文件 ——
    /// 而统计是**每按一次键就存一次**，这个窗口一天要撞上几百次。
    /// 配合 `load()` 那边解析失败就退回默认，用户的配置会被**永久**覆盖掉。
    /// （真出过：一整套方案 + 累计统计全没了，靠手动备份才救回来。）
    pub fn save_to(&self, p: &Path) -> Result<()> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        let body = serde_json::to_string_pretty(self)?;
        // 临时文件必须和目标**同一个目录** —— 跨文件系统 rename 不是原子的
        let tmp = p.with_extension(format!(
            "tmp{}",
            std::process::id()
        ));
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?; // 元数据也要落盘，否则断电后可能是个空文件
        }
        std::fs::rename(&tmp, p)?;
        Ok(())
    }

    // ---- profile ----

    pub fn profile(&self) -> &Profile {
        &self.profiles[self.active.min(self.profiles.len() - 1)]
    }

    pub fn profile_mut(&mut self) -> &mut Profile {
        let i = self.active.min(self.profiles.len() - 1);
        &mut self.profiles[i]
    }

    /// 当前方案名
    pub fn profile_name(&self) -> &str {
        &self.profile().name
    }

    /// 所有方案名，按顺序
    pub fn profile_names(&self) -> Vec<String> {
        self.profiles.iter().map(|p| p.name.clone()).collect()
    }

    /// 有没有**任何一个方案**配了「切换方案」动作 —— 决定 tray 要不要显示方案名。
    pub fn has_profile_switch(&self) -> bool {
        self.profiles.iter().any(|p| {
            p.actions.iter().any(|s| {
                [&s.short, &s.long]
                    .iter()
                    .any(|a| a.kind == ActionType::SwitchProfile)
            })
        })
    }

    /// 切换到某个方案。`arg`：空/"next" = 循环下一个；"prev" = 循环上一个；
    /// 否则按名字找。返回新的 active 下标（没变化返回 None）。
    pub fn switch_profile(&mut self, arg: &str) -> Option<usize> {
        if self.profiles.is_empty() {
            return None;
        }
        let n = self.profiles.len();
        let target = match arg {
            "" | "next" => (self.active + 1) % n,
            "prev" => (self.active + n - 1) % n,
            name => self.profiles.iter().position(|p| p.name == name)?,
        };
        if target == self.active {
            return None;
        }
        self.active = target;
        Some(target)
    }

    pub fn add_profile(&mut self, name: impl Into<String>) {
        self.profiles.push(Profile {
            name: name.into(),
            actions: Vec::new(),
        });
        self.active = self.profiles.len() - 1;
    }

    /// 删掉第 `i` 套方案。至少保留一套；返回是否真的删了。
    ///
    /// `active` 存的是**下标**：删掉它前面的一套，它要跟着减一才还指着同一套方案；
    /// 删掉的正是它自己时，落到前一套（没有前一套就是新的第 0 套）。以前只在越界时
    /// 夹一下，删 active 之前的方案会让当前方案悄悄变成另一套。
    pub fn remove_profile(&mut self, i: usize) -> bool {
        if self.profiles.len() <= 1 || i >= self.profiles.len() {
            return false;
        }
        self.profiles.remove(i);
        if i < self.active {
            self.active -= 1;
        } else if i == self.active {
            self.active = i.saturating_sub(1);
        }
        if self.active >= self.profiles.len() {
            self.active = self.profiles.len() - 1;
        }
        true
    }

    /// 复制第 `i` 套方案，插在它后面并选中。名字由调用方给（先用 `unique_profile_name`）。
    pub fn duplicate_profile(&mut self, i: usize, name: impl Into<String>) -> Option<usize> {
        let src = self.profiles.get(i)?.clone();
        let at = i + 1;
        self.profiles.insert(
            at,
            Profile {
                name: name.into(),
                actions: src.actions,
            },
        );
        self.active = at;
        Some(at)
    }

    /// 方案改名。会把各方案里 `SwitchProfile` 动作按**名字**引用它的地方一起改过来 ——
    /// 那个动作存的是目标方案名，不跟着改就静默失效。空名/重名直接拒绝（返回 false）。
    pub fn rename_profile(&mut self, i: usize, new_name: &str) -> bool {
        let new_name = new_name.trim();
        if new_name.is_empty() || i >= self.profiles.len() {
            return false;
        }
        if self
            .profiles
            .iter()
            .enumerate()
            .any(|(j, p)| j != i && p.name == new_name)
        {
            return false;
        }
        let old = std::mem::replace(&mut self.profiles[i].name, new_name.to_string());
        if old != new_name {
            for p in &mut self.profiles {
                for sa in &mut p.actions {
                    for a in [&mut sa.short, &mut sa.long] {
                        if a.kind == ActionType::SwitchProfile && a.arg == old {
                            a.arg = new_name.to_string();
                        }
                    }
                }
            }
        }
        true
    }

    /// 生成一个不和现有方案撞名的名字：`base`、`base 2`、`base 3`…
    pub fn unique_profile_name(&self, base: &str) -> String {
        let taken = |n: &str| self.profiles.iter().any(|p| p.name == n);
        if !taken(base) {
            return base.to_string();
        }
        (2..).map(|k| format!("{base} {k}")).find(|n| !taken(n)).unwrap()
    }

    // ---- slot <-> usage ----

    pub fn slot_key(&self, s: Slot) -> Option<Key> {
        self.slots.iter().find(|x| x.slot == s).map(|x| x.key)
    }

    /// HID usage 反查它在图上的位置

    pub fn key_slot(&self, k: Key) -> Option<Slot> {
        self.slots.iter().find(|x| x.key == k).map(|x| x.slot)
    }

    pub fn set_slot(&mut self, s: Slot, k: Key) {
        self.slots.retain(|x| x.slot != s && x.key != k);
        self.slots.push(SlotBinding { slot: s, key: k });
    }

    /// 某个 usage 在指定触发方式下该执行什么

    pub fn action_for(&self, k: Key, long: bool) -> Option<(Slot, Action)> {
        let s = self.key_slot(k)?;
        self.profile().action(s, long).map(|a| (s, a))
    }

    /// 长按阈值（毫秒）

    pub fn long_press_ms(&self) -> u64 {
        self.settings.long_press_ms.max(120)
    }
}

#[cfg(test)]
mod tests {
    use super::{Config, SCHEMA};

    #[test]
    fn imported_json_is_validated_instead_of_silently_defaulting() {
        assert!(Config::from_json("{ definitely not json }").is_err());
    }

    #[test]
    fn removing_a_profile_before_the_active_one_keeps_the_selection() {
        let mut c = Config::default();
        c.add_profile("A");
        c.add_profile("B"); // 默认, Vibe, A, B ; active = 3 (B)
        assert_eq!(c.profile_name(), "B");
        assert!(c.remove_profile(0));
        assert_eq!(c.profile_name(), "B", "删 active 前面的方案，当前方案不该变");
        assert_eq!(c.active, 2);
        assert!(c.remove_profile(c.active)); // 删自己 → 前一套
        assert_eq!(c.profile_name(), "A");
        assert!(c.remove_profile(0)); // 删第 0 套（active 自己）→ 新的第 0 套
        assert_eq!(c.profile_name(), "A");
        assert!(!c.remove_profile(0), "最后一套删不掉");
        assert_eq!(c.profiles.len(), 1);
    }

    #[test]
    fn duplicate_and_rename_keep_switch_profile_targets_in_sync() {
        use super::{Action, ActionType};
        use crate::layout::Slot;
        let mut c = Config::default();
        c.add_profile("Work");
        let mut sw = Action::none();
        sw.kind = ActionType::SwitchProfile;
        sw.arg = "Work".into();
        c.profiles[0].set_short(Slot::Home, sw);
        let name = c.unique_profile_name("Work");
        let at = c.duplicate_profile(2, name).unwrap();
        assert_eq!(c.profiles[at].name, "Work 2");
        assert_eq!(c.active, at);
        assert!(!c.rename_profile(at, "Work"), "重名要拒绝");
        assert!(!c.rename_profile(at, "   "), "空名要拒绝");
        assert!(c.rename_profile(2, "Office"));
        assert_eq!(c.profiles[0].get(Slot::Home).unwrap().short.arg, "Office");
        assert_eq!(super::today().len(), 10, "today(): {}", super::today());
        assert_eq!(super::now_min().len(), 16, "now_min(): {}", super::now_min());
    }

    #[test]
    fn imported_old_config_is_normalized_and_migrated() {
        let cfg = Config::from_json(r#"{"schema":0,"profiles":[],"active":99}"#).unwrap();
        assert_eq!(cfg.schema, SCHEMA);
        assert!(!cfg.profiles.is_empty());
        assert!(cfg.active < cfg.profiles.len());
        assert!(cfg.voice.gain > 0.0);
    }
}
