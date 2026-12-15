//! firevibe —— Fire TV 遥控器控制台。
//! 单页：左侧软遥控器，右侧状态条 + 方案 + 自定义操作；右上角进设置。
//! 版式与配色一律以 `design/mockup.html` 为准。
mod assets;
mod cards;
mod editor;
mod hud;
mod i18n;
mod remote;
mod settings;
mod stats;
mod theme;
mod widget;

use firevibe_core::{
    config::{ActionType, Config, Lang},
    keys::Key,
    layout::Slot,
    runtime::{Event, Runtime},
    update::UpdateStatus,
    audio::{self, InputDevice},
    voice::{loopback_status, LoopbackStatus},
};
use gpui::{
    AnyElement,
    deferred, div, prelude::*, px, relative, size, App, Application, Bounds, Context, Entity,
    Menu, MenuItem, SharedString, Window, WindowBounds, WindowOptions,
};

// 退出动作 —— 菜单栏和 Cmd-Q 都触发它。macOS 上 close 被改成隐藏（见 open_window
// 里的 on_window_should_close），所以必须有个明确的退出入口，否则 app 退不掉。
gpui::actions!(firevibe, [Quit]);
use gpui_component::{input::InputState, Root};
use remote::COL_LEFT_W;

/// 顶部拖拽条高度。红绿灯浮在这条里，内容从它下面开始 ——
/// 不能把状态卡也塞进这条：窗口窄的时候居中容器的左边缘会撞上红绿灯。
const TOPBAR_H: f32 = 40.;

/// 排一个「等本进程退干净了，再把自己重新打开」的后台任务，然后由调用方 `cx.quit()`。
///
/// ⚠️ **必须等旧进程真的没了再 `open`**：`open` 碰到还在跑的实例只会激活它、不会重启
/// （CLAUDE.md 二、验证纪律里那条），那就变成「退出了但没起来」。这里用 `kill -0`
/// 轮询等它消失。
/// ⚠️ **走 `open` 而不是 exec 自己**：TCC 把权限归责到发起进程，必须让 LaunchServices
/// 以 app 的身份拉起来，否则新进程的授权主体就不是 FireVibe.app 了。
/// ⚠️ 开发时直接跑 `target/debug/firevibe-ui` 没有 bundle —— 那种情况不自动重启。
fn relaunch_after_quit() {
    let Ok(exe) = std::env::current_exe() else { return };
    // …/FireVibe.app/Contents/MacOS/firevibe -> …/FireVibe.app
    let Some(app) = exe.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) else {
        return;
    };
    let app = app.to_string_lossy().to_string();
    if !app.ends_with(".app") || app.contains('"') || app.contains('\\') {
        eprintln!("[firevibe] 不是从 .app 里跑的，跳过自动重启：{app}");
        return;
    }
    let pid = std::process::id();
    let _ = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "while kill -0 {pid} 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open \"{app}\""
        ))
        .spawn();
}

/// 虚拟声卡状态的轮询间隔。没就绪时勤快点（用户刚装完驱动要尽快看到状态变化），
/// 就绪之后放慢 —— 每 3 秒起一条线程全量枚举一遍 CoreAudio 设备纯属浪费，
/// 而且会让菜单栏的隐私指示器胶囊跟着重绘（看着像在一闪一闪）。
fn loopback_poll_every(ready: bool) -> Duration {
    if ready { Duration::from_secs(30) } else { Duration::from_secs(3) }
}
/// 内容整体最大宽度，超过就居中留白
const CONTENT_MAX_W: f32 = 1280.;
/// 卡片 hover 过渡时长
const HOVER_MS: Duration = Duration::from_millis(140);
/// 实体键按下后的余辉时长 —— 比 pump 的 70ms 长几倍，快按也一定看得见
const FLASH: Duration = Duration::from_millis(160);
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};
use theme::*;
use widget::*;

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Screen {
    Main,
    Settings,
    Stats,
}

/// 编辑弹窗的临时状态。保存时才写回配置。
/// 为什么要（重）起 HID 连接 —— 决定成功/失败各自怎么提示
/// 收到的终止信号（0 = 没有）。处理器只写它，收尾由 `firevibe-term` 线程做。
static TERM_SIG: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// 给信号收尾线程用的 Runtime 句柄（`FireVibe::new` 里设）。
static SIG_RT: std::sync::OnceLock<Arc<Runtime>> = std::sync::OnceLock::new();

/// 顶部应用菜单（只有「退出」）。切语言时也要重设，不然停在启动时的语言。
fn set_app_menus(l: i18n::L, cx: &mut App) {
    cx.set_menus(vec![Menu {
        name: "FireVibe".into(),
        items: vec![MenuItem::action(l.menu_quit(), Quit)],
    }]);
}

/// 收后台线程经 channel 回来的结果。`Err(Disconnected)`（线程 panic 了）时把 receiver 丢掉
/// 并打一行日志 —— 只认 `Ok` 的话 receiver 永远停在 `Some`，之后再也不会重新发起
/// （`voice_rx` 那次修的就是这类闩锁，这里把同样的处理推广到所有通道）。
fn poll_rx<T>(slot: &mut Option<std::sync::mpsc::Receiver<T>>, what: &str) -> Option<T> {
    let rx = slot.as_ref()?;
    match rx.try_recv() {
        Ok(v) => {
            *slot = None;
            Some(v)
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            eprintln!("[ui] {what}的后台线程异常退出，丢弃本次结果");
            *slot = None;
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum StartWhy {
    /// 后台每 2 秒自动重试
    Auto,
    /// 用户点了「连接」
    Manual,
    /// 刚选了新遥控器
    Pair,
    /// 错误栏里点了「重试」
    Retry,
    /// 设置里点了麦克风类型「自动」—— 只是想重探，失败不该变成常驻错误条
    Reprobe,
}

pub struct EditState {
    pub slot: Slot,
    pub long: bool,
    pub kind: ActionType,
    pub key: String,
    pub mods: Vec<String>,
    /// 「外部语音 app」的触发模式：true = 按住期间保持按下
    pub hold: bool,
    /// 「外部语音 app」短按时用双击而不是单击。豆包默认就是「双击开、单击关」，
    /// 单击它压根不进收音状态 —— 这是目标 app 的约定，只能由用户按实际情况选。
    pub dbl: bool,
    /// 文本参数（打开应用 / AppleScript / 命令 / 输入文字；HTTP 时是 URL）
    pub input: Entity<InputState>,
    /// HTTP：方法是不是 POST（否则 GET）
    pub post: bool,
    /// HTTP：POST 请求体
    pub body_in: Entity<InputState>,
    /// HTTP：重试次数
    pub retries_in: Entity<InputState>,
    /// HTTP：超时毫秒
    pub timeout_in: Entity<InputState>,
    /// 热键录制用的焦点句柄。要收键盘事件，元素必须 track_focus 且被聚焦。
    pub focus: gpui::FocusHandle,
    /// 正在等你按组合键
    pub recording: bool,
    /// 红外：这条码是干嘛的（存进 `IrCode.label`）。
    /// 光看一串时长数字过两天就忘了是哪台设备的哪个键 —— 卡片摘要和校验框都显示它。
    pub ir_name: Entity<InputState>,
    /// 红外：内置码库的搜索框
    pub ir_q: Entity<InputState>,
    /// 红外：搜索结果里选中的设备（库里的下标），选了才列按键
    pub ir_pick: Option<usize>,
    /// 录制期间的 tap 会话。走 tap 而不是窗口事件 —— 要录的组合键
    /// 可能已经被别的软件注册成全局热键，那样窗口这边永远收不到。
    /// drop 即停止（键盘恢复正常）。
    pub grab: Option<firevibe_core::hotkey::Capture>,
}

pub struct FireVibe {
    /// 实体键按下后的「余辉」：键 -> 按下时刻。
    ///
    /// 为什么需要：快按一下只有**一个 70ms 的 pump tick** 看得到 `pressed`，
    /// 而 `cx.notify()` 只是标记「该重画」，**真正绘制在之后** —— 那时下一轮
    /// pump 早把 `pressed` 清空了，于是画出来的那一帧没有高亮，闪都不闪。
    /// （表现就是「按快了不亮、按久一点才亮」。）
    /// 所以按下时点一盏灯，`FLASH` 这段时间内一直算亮。
    pub flash: Vec<(firevibe_core::keys::Key, Instant)>,
    /// 上一次重绘时界面的指纹 / 时刻（见 `paint_key`）
    last_paint_key: u64,
    last_paint: Instant,
    pub rt: Arc<Runtime>,
    rx: Receiver<Event>,
    pub screen: Screen,
    /// 编辑弹窗
    pub dialog: Option<EditState>,
    /// 排错钩子用：下一帧要模拟选中的设备
    /// 后台起 HID 连接的结果通道（附带「为什么起」，决定成功/失败怎么提示）
    pub start_rx: Option<(StartWhy, std::sync::mpsc::Receiver<Result<(), String>>)>,
    /// 展开了「…」菜单的卡片
    pub menu_open: Option<Slot>,
    /// 鼠标停在哪张卡上（决定测试/编辑按钮是否露出）
    pub hover_card: Option<Slot>,
    /// 正在淡出的那张卡（hover 移走后还要放完动画）
    pub hover_from: Option<Slot>,
    /// 上次 hover 变化的时刻，过渡进度由它算
    pub hover_at: Instant,
    /// 鼠标正按住图上哪个按键
    pub mouse_down: Option<Slot>,
    pub profile_open: bool,
    /// 「添加按键」的位置选择面板
    pub adding: bool,
    /// 实体按下的键，图上跟着亮
    pub pressed: HashSet<Key>,
    /// 软点击的短暂按下效果
    pub soft: Option<(Slot, Instant)>,
    /// 语音链路是否已就绪 / 正在建
    voice_ready: bool,
    voice_rx: Option<Receiver<Result<(), String>>>,
    /// 输出流健康监测：上次看到的 out_frames + 那一刻。送流时 out_frames 停着不动
    /// 超过阈值 = 流停摆（豆包收不到而我们电平还在动），触发重建。
    out_frames_last: u64,
    out_frames_at: Instant,
    /// 上次因流不健康自动重建的时刻，加冷却防抖动
    voice_rebuild_at: Instant,
    /// 系统默认输入设备 + 可选列表（后台线程刷新，CoreAudio 会跑 run loop）
    pub audio_cur: Option<InputDevice>,
    pub audio_list: Vec<InputDevice>,
    audio_rx: Option<Receiver<(Option<InputDevice>, Vec<InputDevice>)>>,
    audio_at: Instant,
    /// 系统输入下拉是否展开
    pub input_open: bool,
    /// 设置页里的语音识别语言下拉是否展开；语言列表来自 Speech.framework，
    /// 与 FireVibe 自己的中/英文界面语言完全独立。
    pub stt_locale_open: bool,
    pub stt_locales: Vec<firevibe_core::stt::SpeechLocale>,
    /// 装虚拟声卡前的说明弹窗。系统那个授权框只写「osascript wants to
    /// make changes」，署名还是个陌生进程 —— 直接弹给人输密码是不合格的，
    /// 先把要做什么讲清楚。
    /// 电量读取已经起过了吗（后台线程，定时跑 bundle 里的 battprobe）
    batt_started: bool,
    /// 方案改名弹窗：装着输入框，None = 没在改
    pub renaming: Option<Entity<InputState>>,
    pub install_confirm: bool,
    /// 「配对新遥控器」弹窗开着
    pub pairing: bool,
    /// 扫到的 HID 设备列表（后台线程填）；None=还在扫
    pair_devices: Option<Vec<firevibe_core::device::HidDev>>,
    pair_rx: Option<std::sync::mpsc::Receiver<Vec<firevibe_core::device::HidDev>>>,
    /// 「测试输入」面板是否打开
    pub voice_test: bool,
    /// 面板里正在按住测试（送流到虚拟声卡）
    pub testing: bool,
    /// 面板里正在按住听写
    pub dictating: bool,
    /// 最近一次听写结果，面板里显示
    pub last_stt: Option<String>,
    /// 按住测试开始时的帧数，用来算这次收了多少帧
    test_frames0: u64,
    /// 菜单刚被「点外面」关掉的时刻。触发器在这之后很短时间内忽略点击，
    /// 否则捕获阶段先关、冒泡阶段触发器又把它打开，等于关不掉。
    dismiss_at: Instant,
    pub loopback: LoopbackStatus,
    loopback_rx: Option<Receiver<LoopbackStatus>>,
    loopback_at: Instant,
    /// HID 是否已经尝试启动过（挪出构造期，见 new 的注释）
    started: bool,
    /// 上次尝试开 HID 的时刻，用来控制自动重连节奏
    hid_try_at: Instant,
    /// 上次断开时刻，用来打印「离线多久」观察休眠/唤醒
    last_disc_at: Option<Instant>,
    /// 这台设备**这次会话里成功连过一次**没有。非 PTT 首连之前保持重试
    /// （防开机时遥控器正睡着连不上），连上过就不再自动追（让它睡、不吵它）。
    hid_ever_up: bool,
    /// 上次连上的时刻。闲置计时从「最后一次按键」和「连上」里较晚的那个算起 ——
    /// 连上了却一次没按（开机就摆着不动）也得能睡。
    last_conn_at: Option<Instant>,
    /// 主动断链期间抑制自动重连：断链要等 helper 最多 20 秒，这期间别让重连
    /// 把刚放手的设备又抓回来。
    sleep_hold_until: Option<Instant>,
    /// 主窗口离开最前面的时刻；闲时断链的倒计时起点之一（在最前面时为 None）
    bg_since: Option<Instant>,
    /// 连续几次自动重连没成功。用来退避：遥控器可能整晚不在，1.5 秒一次地枚举
    /// 既是白烧 CPU，也是在反复走 hidapi 的枚举路径（那条路上趴过一个 PAC 崩溃，
    /// 见 device::hid_api）。连上就清零。
    retry_fails: u32,
    /// 用户点了「断开」—— 抑制自动重连，直到他再点「连接」/「重试」/配对。
    /// 没有这个标志的话，断开按钮形同虚设：300ms～5s 内自动重连又把它抓回来。
    manual_off: bool,
    /// `Event::Connected` 上一次因 `touch_device` 落盘的时刻。仿品几秒就断一次、
    /// 按键即重连，每次都 fsync+rename 一遍配置纯属磨盘；10 分钟一次足够。
    touch_saved_at: Option<Instant>,
    /// 听写时屏幕底部那条悬浮电平窗
    hud: Option<gpui::WindowHandle<hud::Hud>>,
    pub update: UpdateStatus,
    update_rx: Option<Receiver<UpdateStatus>>,
    /// 原生文件面板异步返回的配置导入/导出路径。同步 runModal 会启动嵌套
    /// AppKit 事件循环并让 GPUI 退出，所以结果统一在 pump 里消费。
    pub config_import_rx: Option<Receiver<Option<std::path::PathBuf>>>,
    pub config_export_rx: Option<Receiver<Option<std::path::PathBuf>>>,
    /// 一次性提示
    pub toast: Option<(String, Instant)>,
    /// 当前方案的红外配置和遥控器里写着的表不一致（顶栏亮「写入红外」）。
    /// 值是缓存 —— 每秒在 pump 里重算一次，改动作后立刻重算。
    pub ir_pending: bool,
    pub ir_pending_at: Instant,
    /// 上次见到的方案切换代数：pump 里比对，变了就刷 tray/映射/界面。
    profile_gen_seen: u64,
    pub product: String,
    /// 当前连上那台设备的 HID 序列号。电量曲线按它分设备存 ——
    /// 同型号的两支遥控器 vid/pid 一样，只有序列号能分开。
    pub serial: String,
    /// 统计页：是否展开「已隐藏的设备」那一栏
    pub show_hidden_batt: bool,
    pub err: Option<String>,
    /// 自检用：`FIREVIBE_BOOT=settings` 或 `FIREVIBE_BOOT=dialog:app1:long`
    /// 直接把界面拉到某一屏，方便截图核对设计稿。首帧消费掉。
    boot: Option<String>,
    /// 启动后自动查一次更新（只查一次）
    boot_update_checked: bool,
    /// 用户主动触发的错误（点 Connect 失败）——后台自动重连不清它，用户手动关才清
    err_sticky: bool,
    /// 首次引导弹窗（权限/声卡）
    onboarding: bool,
    /// 「授权给上了就自己重启」用的三个状态，见 poll_perm_granted()
    perm_seen_denied: bool,
    perm_err_seen: bool,
    perm_relaunch_at: Option<Instant>,
}

impl FireVibe {
    fn new(cx: &mut Context<Self>) -> Self {
        let cfg = Config::load();
        let stt_locales = firevibe_core::stt::supported_locales();
        let (rt, rx) = Runtime::new(cfg);
        let rt = Arc::new(rt);
        let _ = SIG_RT.set(rt.clone()); // 信号收尾线程用它跑完整的 stop()
        // 自测钩子：FIREVIBE_REC_TEST=<延迟秒>,<时长秒> —— 到点自己录一段再停
        if let Ok(v) = std::env::var("FIREVIBE_REC_TEST") {
            let mut it = v.split(',').filter_map(|x| x.trim().parse::<f32>().ok());
            let delay = it.next().unwrap_or(6.0);
            let dur = it.next().unwrap_or(4.0);
            let rt2 = rt.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs_f32(delay));
                match firevibe_core::recorder::Rec::start(firevibe_core::voice::OPUS_RATE) {
                    Ok(r) => {
                        *rt2.recording.lock() = Some(r);
                        rt2.status.mic_on.store(true, Ordering::Relaxed);
                        eprintln!("[rectest] 开始录音");
                    }
                    Err(e) => {
                        eprintln!("[rectest] 起不来: {e}");
                        return;
                    }
                }
                // FIREVIBE_REC_WAV：把一个 16k/单声道 WAV 当成遥控器音频灌进去，
                // 这样「录音 → 写盘 → 文件名/时长」整条链路不用真按遥控器就能验
                if let Ok(wav) = std::env::var("FIREVIBE_REC_WAV") {
                    match std::fs::read(&wav) {
                        Ok(b) if b.len() > 44 => {
                            let pcm: Vec<i16> = b[44..]
                                .chunks_exact(2)
                                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            if let Some(r) = rt2.recording.lock().as_mut() {
                                r.push(&pcm);
                            }
                            eprintln!(
                                "[rectest] 灌入 {} 采样（{:.2}s）",
                                pcm.len(),
                                pcm.len() as f32 / 16000.0
                            );
                        }
                        Ok(_) => eprintln!("[rectest] WAV 太小"),
                        Err(e) => eprintln!("[rectest] 读 WAV 失败 {e}"),
                    }
                }
                for i in 0..(dur as u32).max(1) {
                    std::thread::sleep(Duration::from_secs(1));
                    eprintln!("[rectest] 第 {}s，准备取锁", i + 1);
                    eprintln!(
                        "[rectest] {}s 音频帧={} 已写={:.2}s",
                        i + 1,
                        rt2.status.audio_frames.load(Ordering::Relaxed),
                        rt2.recording.lock().as_ref().map(|r| r.seconds()).unwrap_or(-1.0)
                    );
                }
                rt2.status.mic_on.store(false, Ordering::Relaxed);
                // 注意别在持锁时调 finish —— 先 take 出来再单独收尾
                let taken = rt2.recording.lock().take();
                if let Some(r) = taken {
                    match r.finish() {
                        Ok((p, s)) => eprintln!("[rectest] 存好 {} （{s:.2}s）", p.display()),
                        Err(e) => eprintln!("[rectest] 收尾失败 {e}"),
                    }
                }
            });
        }
        // 自测钩子：FIREVIBE_TYPE_TEST=<秒>,<文字> —— 到点从本进程打一段字，
        // 用来把「注入」和「识别」分开定位
        if let Ok(v) = std::env::var("FIREVIBE_TYPE_TEST") {
            let (d, t) = v.split_once(',').unwrap_or(("6", "测试一二三"));
            let delay: f32 = d.trim().parse().unwrap_or(6.0);
            let text = t.to_string();
            let rt2 = rt.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs_f32(delay));
                eprintln!("[typetest] 辅助功能={} 打 {:?}", rt2.inj.available(), text);
                eprintln!("[typetest] 结果 {:?}", rt2.inj.type_text(&text));
            });
        }
        // 自测钩子：FIREVIBE_DICT_TEST=<延迟秒>,<时长秒>
        // 到点自己开一次听写再关掉，这样不用点界面（点了 FireVibe 就成前台，
        // 前台一变就测不出「打字到底进了哪个 app」）。
        if let Some(v) = std::env::var("FIREVIBE_DICT_TEST").ok() {
            let mut it = v.split(',').filter_map(|x| x.trim().parse::<f32>().ok());
            let delay = it.next().unwrap_or(8.0);
            let dur = it.next().unwrap_or(3.0);
            let rt2 = rt.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs_f32(delay));
                eprintln!("[dicttest] 开始听写 → {}", rt2.set_dictating(true));
                // FIREVIBE_DICT_WAV：把一个 16k/单声道 WAV 当成遥控器的音频灌进去，
                // 这样识别→打字→落到哪个 app 整条链路都能自测，不用真按遥控器
                if let Ok(wav) = std::env::var("FIREVIBE_DICT_WAV") {
                    match std::fs::read(&wav) {
                        Ok(b) if b.len() > 44 => {
                            let pcm: Vec<i16> = b[44..]
                                .chunks_exact(2)
                                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                .collect();
                            if let Some(r) = rt2.dictating.lock().as_mut() {
                                r.push(&pcm);
                            }
                            eprintln!("[dicttest] 灌入 {} 采样（{:.1}s）", pcm.len(), pcm.len() as f32 / 16000.0);
                        }
                        Ok(_) => eprintln!("[dicttest] WAV 太小"),
                        Err(e) => eprintln!("[dicttest] 读 WAV 失败 {e}"),
                    }
                }
                std::thread::sleep(Duration::from_secs_f32(dur));
                eprintln!("[dicttest] 结束听写 → {}", rt2.set_dictating(false));
            });
        }
        // 必须先 await 再 update —— 构造期间 app 的 RefCell 正被借用
        // 必须先 await 再 update —— 构造期间 app 的 RefCell 正被借用。
        // 平时 70ms 够了（只是轮询状态）；有过渡在跑时切到 16ms，
        // 不然动画只有 14fps，一格一格的。
        cx.spawn(async move |this, cx| {
            let mut fast = false;
            loop {
                // 缩在状态栏时把节奏放慢、而且**不重绘** —— 没人看的一帧不用画。
                //
                // 实测：`cx.notify()` 每 70ms 一次 = 常年 14fps 全量重绘整棵元素树，
                // app 空闲也吃 12~20% CPU，**窗口隐藏了照样画**（采样里全是 gpui 的
                // 布局/绘制递归）。而这个 app 的常态就是缩在状态栏跑一整天。
                //
                // `pump()` 照常跑（HID 重连、电量、配置这些不能停），只是不画。
                // 悬浮电平条是独立窗口、有自己的 16ms 定时器，不受影响。
                let hidden = firevibe_core::tray::is_hidden();
                let ms = if fast {
                    16
                } else if hidden {
                    300
                } else {
                    70
                };
                cx.background_executor().timer(Duration::from_millis(ms)).await;
                match this.update(cx, |v, cx| {
                    v.pump();
                    v.poll_perm_granted(cx);
                    // 开/关悬浮窗必须在绘制过程之外做，
                    // 在 render() 里调 open_window 会重入 GPUI 的绘制、直接把进程带走
                    v.sync_hud(cx);
                    // 只在「界面真的变了 / 有动画在跑 / 距上次重绘超过 500ms」时重绘。
                    // 500ms 是兜底：paint_key 万一漏了某个状态，那部分退化成 2fps，
                    // 不至于卡住不动。
                    let key = v.paint_key();
                    let anim = v.animating();
                    let due = v.last_paint.elapsed() > Duration::from_millis(500);
                    let paint = anim || key != v.last_paint_key || due;
                    if !v.pressed.is_empty() && std::env::var_os("FIREVIBE_TRACE_UI").is_some() {
                        eprintln!("[ui] 有键按着 anim={anim} 指纹变={} 到期={due} 重绘={paint}",
                            key != v.last_paint_key);
                    }
                    if paint {
                        v.last_paint_key = key;
                        v.last_paint = Instant::now();
                        cx.notify();
                    }
                    anim
                }) {
                    Ok(f) => fast = f,
                    Err(_) => break,
                }
            }
        })
        .detach();
        let show_onb = !rt.cfg.read().settings.onboarded;
        Self {
            flash: Vec::new(),
            last_paint_key: 0,
            last_paint: Instant::now(),
            rt,
            rx,
            screen: Screen::Main,
            dialog: None,
            start_rx: None,
            menu_open: None,
            hover_card: None,
            hover_from: None,
            hover_at: Instant::now(),
            mouse_down: None,
            profile_open: false,
            adding: false,
            pressed: HashSet::new(),
            soft: None,
            voice_ready: false,
            out_frames_last: 0,
            out_frames_at: Instant::now(),
            voice_rebuild_at: Instant::now() - Duration::from_secs(10),
            voice_rx: None,
            audio_cur: None,
            audio_list: Vec::new(),
            audio_rx: None,
            audio_at: Instant::now() - Duration::from_secs(10),
            input_open: false,
            stt_locale_open: false,
            stt_locales,
            batt_started: false,
            renaming: None,
            install_confirm: false,
            pairing: false,
            pair_devices: None,
            pair_rx: None,
            voice_test: false,
            testing: false,
            dictating: false,
            last_stt: None,
            test_frames0: 0,
            dismiss_at: Instant::now() - Duration::from_secs(10),
            loopback: LoopbackStatus::Unknown,
            loopback_rx: None,
            // 减 10 秒：让首帧之后立刻查一次，而不是等 3 秒
            loopback_at: Instant::now() - Duration::from_secs(10),
            started: false,
            hid_try_at: Instant::now() - Duration::from_secs(10),
            last_disc_at: None,
            hid_ever_up: false,
            last_conn_at: None,
            sleep_hold_until: None,
            bg_since: None,
            retry_fails: 0,
            manual_off: false,
            touch_saved_at: None,
            hud: None,
            update: UpdateStatus::Idle,
            update_rx: None,
            config_import_rx: None,
            config_export_rx: None,
            toast: None,
            ir_pending: false,
            ir_pending_at: Instant::now() - Duration::from_secs(60),
            profile_gen_seen: firevibe_core::config::profile_gen(),
            product: String::new(),
            serial: String::new(),
            show_hidden_batt: false,
            err: None,
            boot: std::env::var("FIREVIBE_BOOT").ok(),
            boot_update_checked: false,
            err_sticky: false,
            onboarding: show_onb,
            perm_seen_denied: false,
            perm_err_seen: false,
            perm_relaunch_at: None,
        }
    }

    /// 首帧处理 FIREVIBE_BOOT
    fn consume_boot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(b) = self.boot.take() else { return };
        let mut it = b.split(':');
        match it.next() {
            Some("settings") => self.screen = Screen::Settings,
            Some("stats") => self.screen = Screen::Stats,
            Some("onboarding") => self.onboarding = true,
            Some("dialog") => {
                let slot = it.next().unwrap_or("app1");
                let long = it.next() == Some("long");
                let s = Slot::ALL.into_iter().find(|x| x.id() == slot).unwrap_or(Slot::App1);
                self.open_editor(s, long, window, cx);
            }
            Some("add") => self.adding = true,
            // 悬停 / 菜单 / 方案下拉这几个状态只在交互中出现，
            // 自检时没法合成鼠标事件，就直接把状态摆出来截图核对
            Some("hover") => {
                let id = it.next().unwrap_or("app1");
                self.hover_card = Slot::ALL.into_iter().find(|x| x.id() == id);
            }
            Some("menu") => {
                let id = it.next().unwrap_or("app2");
                let s = Slot::ALL.into_iter().find(|x| x.id() == id);
                self.hover_card = s;
                self.menu_open = s;
            }
            // 自检：用 say 合成一段语音直接送去识别。裸测试进程没有 Info.plist
            // 拿不到语音识别权限，只能在打好包的 app 里验。
            Some("sttest") => {
                let rt = self.rt.clone();
                std::thread::spawn(move || {
                    if !firevibe_core::stt::authorized() {
                        let _ = firevibe_core::stt::request_auth();
                    }
                    let wav = std::env::temp_dir().join("firevibe-say-test.wav");
                    let ok = std::process::Command::new("say")
                        .args(["-v", "Tingting", "--data-format=LEI16@16000", "-o"])
                        .arg(&wav)
                        .arg("今天天气很好")
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    let msg = if !ok {
                        "say 合成失败".to_string()
                    } else {
                        match firevibe_core::stt::transcribe_file(&wav, "zh-CN", true) {
                            Ok(t) => format!("自检：说「今天天气很好」→ 识别「{t}」"),
                            Err(e) => format!("自检失败: {e}"),
                        }
                    };
                    eprintln!("[sttest] {msg}");
                    let _ = rt.log(msg);
                });
            }
            Some("profile") => self.profile_open = true,
            Some("input") => self.input_open = true,
            Some("vtest") => {
                self.voice_test = true;
                self.test_frames0 = self.rt.status.audio_frames.load(Ordering::Relaxed);
            }
            _ => {}
        }
    }

    pub fn lang(&self) -> Lang {
        self.rt.cfg.read().settings.lang
    }
    pub fn l(&self) -> i18n::L {
        i18n::L(self.lang())
    }

    pub fn just_dismissed_pub(&self) -> bool {
        self.just_dismissed()
    }
    pub fn dismiss_menus_pub(&mut self) {
        self.dismiss_menus()
    }

    /// 听写时开屏幕底部那条悬浮电平窗，停了就关。
    /// 放在 render 里而不是 pump —— 开窗需要 `&mut App`，pump 里拿不到。
    fn sync_hud(&mut self, cx: &mut Context<Self>) {
        // 听写在收音，或者麦克风开着喂第三方输入法 —— 两种都该有电平反馈
        let on = self.rt.cfg.read().settings.show_level_hud
            && (self.rt.dictating.lock().is_some()
                || self.rt.status.mic_on.load(Ordering::Relaxed));
        match (on, self.hud.is_some()) {
            (true, false) => self.hud = hud::open(self.rt.clone(), cx),
            (false, true) => {
                if let Some(h) = self.hud.take() {
                    hud::close(&h, cx);
                }
            }
            _ => {}
        }
    }

    /// 菜单类触发器要不要忽略这次点击（刚被点外关掉的那一瞬）
    fn just_dismissed(&self) -> bool {
        self.dismiss_at.elapsed() < Duration::from_millis(180)
    }

    /// 关掉所有下拉/菜单，并记下时刻
    fn dismiss_menus(&mut self) {
        self.profile_open = false;
        self.menu_open = None;
        self.input_open = false;
        self.stt_locale_open = false;
        self.dismiss_at = Instant::now();
    }

    pub fn toast(&mut self, s: impl Into<String>) {
        self.toast = Some((s.into(), Instant::now()));
    }

    /// 重算「红外有改动未写入」。改动作后 / 探明型号后立刻调；
    /// pump 每秒也兜一次（写入完成后 hash 变了要让提示灭掉）。
    pub fn refresh_ir_pending(&mut self) {
        self.ir_pending = self.rt.ir_table_pending();
        self.ir_pending_at = Instant::now();
    }

    /// 还有动画在跑吗 —— 决定下一帧的间隔
    /// 界面「看起来」的样子的指纹。只有它变了才值得重画。
    ///
    /// 为什么需要：`pump` 每 70ms 无条件 `cx.notify()`，等于常年 14fps 全量重绘
    /// 整棵元素树 —— app 完全空闲也吃 12% CPU（`sample` 里主线程全是 gpui 的
    /// 布局/绘制递归）。而它的常态是缩在状态栏跑一整天。
    ///
    /// ⚠️ 这里**不必列全**：漏掉的状态由调用处 500ms 的兜底重绘接住，
    /// 最差是那部分以 2fps 更新，不会卡死不动。按下高亮这种对延迟敏感的
    /// 一定要列进来。
    fn paint_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.connected().hash(&mut h);
        (self.screen as u8).hash(&mut h);
        self.dialog.is_some().hash(&mut h);
        self.err.is_some().hash(&mut h);
        self.toast.is_some().hash(&mut h);
        self.adding.hash(&mut h);
        self.pairing.hash(&mut h);
        self.menu_open.hash(&mut h);
        self.input_open.hash(&mut h);
        self.hover_card.hash(&mut h);
        self.voice_ready.hash(&mut h);
        self.loopback.is_ready().hash(&mut h);
        self.rt.status.mic_on.load(Ordering::Relaxed).hash(&mut h);
        // 顶栏「写入红外」：出现 / 变成写入中 / 消失 都要触发重画
        self.ir_pending.hash(&mut h);
        self.rt.ir_sync_in_flight().hash(&mut h);
        // 按下高亮：延迟最敏感，一定要进指纹
        let mut ks: Vec<_> = self.pressed.iter().map(|k| (k.page, k.usage)).collect();
        ks.sort_unstable();
        ks.hash(&mut h);
        let mut fs: Vec<_> = self.flash.iter().map(|(k, _)| (k.page, k.usage)).collect();
        fs.sort_unstable();
        fs.hash(&mut h);
        h.finish()
    }

    /// 某个键现在该不该亮：正按着，或者刚按过还在余辉里
    pub fn key_lit(&self, k: &firevibe_core::keys::Key) -> bool {
        self.pressed.contains(k) || self.flash.iter().any(|(x, _)| x == k)
    }

    pub fn animating(&self) -> bool {
        // 有键按着就一直算「在动」。指纹能抓到按下/松开那两个**瞬间**，但
        // 「按住期间」的高亮要靠持续重绘 —— 只靠指纹的话，按下那一帧画完就不再画，
        // 而 render() 是在 notify **之后**才读 `self.pressed` 的，
        // 中间可能已经被下一轮 pump 清空 → 高亮闪都不闪一下。
        // （表现就是「窗口打开后第一次按键不亮、第二次才亮」。）
        !self.pressed.is_empty()
            || !self.flash.is_empty()
            || self.rt.dictating.lock().is_some()
            || self.voice_test
            || self.soft.is_some()
            || ((self.hover_card.is_some() || self.hover_from.is_some())
                && self.hover_at.elapsed() < HOVER_MS + Duration::from_millis(30))
    }

    /// 卡片 hover 过渡进度：1 = 完全 hover 态
    pub fn card_t(&self, slot: Slot) -> f32 {
        let p = ease_out(self.hover_at.elapsed().as_secs_f32() / HOVER_MS.as_secs_f32());
        if self.hover_card == Some(slot) {
            p
        } else if self.hover_from == Some(slot) {
            1. - p
        } else {
            0.
        }
    }

    /// hover 目标变了：记下上一张，重置计时
    pub fn set_hover(&mut self, slot: Option<Slot>) {
        if self.hover_card == slot {
            return;
        }
        self.hover_from = self.hover_card;
        self.hover_card = slot;
        self.hover_at = Instant::now();
    }

    /// 授权刚给上 → **自己重启**，不要让用户手动「完全退出再重开」。
    ///
    /// 为什么非重启不可：`AXIsProcessTrusted()` 是**实时**的，用户在系统设置里一勾，
    /// 当前进程立刻就能读到 true（首次引导那个对勾就靠它）；但 **HID 那条通路的 TCC
    /// 判定是在进程打开设备时定下的**，被拒过的进程再怎么重试还是拒。这就是 README
    /// 里那句「勾完要完全退出再重开」的由来 —— 既然 app 自己看得见授权到手了，
    /// 这一步就该它自己做，而不是甩给用户。
    ///
    /// ⚠️ **触发条件必须是「本进程亲眼见过被拒 → 现在有了」这个跃迁**，
    /// 不能写成「现在有授权却还在报缺权限就重启」：万一哪天报错另有原因，
    /// 那个条件每次启动都成立 → **无限重启循环**。加上 `perm_err_seen`（确实因为
    /// 权限报过错）和一次性的 `perm_relaunch_at`，三重保险。
    fn poll_perm_granted(&mut self, cx: &mut Context<Self>) {
        // 已经排上队：等提示条让用户看清再退，别一声不响地闪
        if let Some(t) = self.perm_relaunch_at {
            if t.elapsed() > Duration::from_millis(900) {
                self.perm_relaunch_at = None;
                relaunch_after_quit();
                cx.quit();
            }
            return;
        }
        if self
            .err
            .as_deref()
            .is_some_and(|m| m.starts_with("HID_NOT_PERMITTED"))
        {
            self.perm_err_seen = true;
        }
        if !self.rt.inj.available() {
            self.perm_seen_denied = true;
            return;
        }
        if !(self.perm_seen_denied && self.perm_err_seen) {
            return;
        }
        eprintln!("[firevibe] 授权已到手 —— 自动重启应用（HID 的 TCC 判定只认新进程）");
        self.perm_relaunch_at = Some(Instant::now());
        self.err = None;
        self.err_sticky = false;
        let m = self.l().toast_perm_relaunch();
        self.toast(m);
    }

    /// 授权被撤（用户在系统设置里把开关关掉）→ **立刻把事件 tap 拆掉**。
    ///
    /// ⚠️ 这不是「我们的功能失效」那种程度的问题，是**整机输入卡死**：
    /// CGEventTap 挂在 WindowServer 会话链的**队首**（要 PLACE_HEAD 才能吞事件），
    /// 授权没了之后本进程服务不了它，WindowServer 等不到回复 —— 点击和键盘全被吞，
    /// 只有光标还能动（光标是 WindowServer 自己画的），看着就像触控板坏了。
    /// 用户真撞上过：关掉授权那一刻输入就没了，只能强杀 app 才恢复。
    ///
    /// 不需要记「之前有没有授权」：`stop_tap()` 拿不到 tap 时返回 false，天然只做一次。
    fn poll_perm_lost(&mut self) {
        if self.rt.inj.available() {
            return;
        }
        if self.rt.stop_tap() {
            eprintln!("[firevibe] 授权被撤 —— 已立刻拆掉事件 tap（留着会把整机输入吞掉）");
            self.err = Some("HID_NOT_PERMITTED".into());
            // sticky：后台重连不许把它清掉。授权回来时 poll_perm_granted 会自动重启，
            // 那条路正好要靠这个错误存在过（perm_err_seen）。
            self.err_sticky = true;
        }
    }

    fn pump(&mut self) {
        self.poll_perm_lost();
        self.poll_runtime_start();
        self.poll_idle_sleep();
        self.poll_hotkey_grab();
        self.poll_battery();
        self.poll_config_file_io();
        // 启动后自动查一次更新（GitHub Releases），不用等用户去设置里点
        if !self.boot_update_checked {
            self.boot_update_checked = true;
            self.check_update();
        }
        // 淡出放完就把它摘掉，免得一直被当成「在动」
        if self.hover_from.is_some() && self.hover_at.elapsed() > HOVER_MS {
            self.hover_from = None;
        }
        if let Some((_, t)) = self.soft {
            if t.elapsed() > Duration::from_millis(160) {
                self.soft = None;
            }
        }
        if let Some((_, t)) = self.toast {
            if t.elapsed() > Duration::from_millis(2200) {
                self.toast = None;
            }
        }
        // 「写入红外」提示的兜底刷新：写入完成（hash 更新）发生在后台线程，
        // 没有事件通知，这里每秒重算一次让提示自己灭掉
        if self.ir_pending_at.elapsed() > Duration::from_secs(1) {
            self.refresh_ir_pending();
        }
        // 方案切换（按键触发的 SwitchProfile、或 tray 菜单点选）走全局代数信号：
        // dispatch/run_action_at 和 tray 改完 active 后 bump 代数，这里比对到变化就
        // 刷新硬件层映射（新方案的语音键要重新接管）、刷 tray、重画、冒个提示。
        let g = firevibe_core::config::profile_gen();
        if g != self.profile_gen_seen {
            self.profile_gen_seen = g;
            let _ = self.rt.sync_hid_remap();
            firevibe_core::tray::set_profiles();
            let name = self.rt.cfg.read().profile_name().to_string();
            let m = self.l().toast_profile_switched(&name);
            self.toast(m);
        }
        // HID 打开也会跑 run loop，同样不能放构造期。
        // 「设备没连上」是正常状态不是错误 —— 不弹错误条，靠状态卡高亮表示，
        // 后台自己重试，遥控器一醒就自动连上。
        //
        // ⚠️ 间隔必须**远小于遥控器的在线窗口**。这台仿品按一下只醒 3 秒左右，
        // 原来 2 秒一次经常整个窗口都错过 —— 表现是按麦克风键弹 Spotlight
        // （hidremap 还没下发）、或者干脆没反应。
        //
        // 之前不敢调快是以为重连很贵，实测根本不是：
        // `HidApi::new()` ≈ 5ms、`open()` ≈ 1.7ms（设备不在时也是这个量级）。
        // 300ms 一次 = 每秒约 20ms，可以忽略；而抓住 3 秒窗口就变得很稳。
        // 已有 `start_rx` 的并发保护，不会叠着起。
        //
        // 断开时打点时间戳，方便观察「休眠→唤醒」到底多快。
        let is_ptt = self.rt.cfg.read().settings.mic_model.is_ptt();
        //
        // ❗ 2026-09-10/11 实测，`23c4bdc`「非 PTT 连上过就不再自动重连、让它睡」
        // 那个改动**前提和后果都错了**，已撤回：
        //
        // · 前提错：原厂遥控器压根不会自己断链，链路是 macOS 维持的 —— 把 FireVibe
        //   整个退掉、六分钟后它照样 Connected。所以「不追它」一点电也省不下来。
        // · 后果严重：链路**真断了**的时候（在系统设置里点「断开连接」是真能断的，
        //   两个探针同步归零、不碰遥控器就一直断着；偶发掉线同理），这条重试是
        //   **唯一**的恢复路径。不追 = 遥控器按键唤醒、macOS 都把它连回来了，
        //   FireVibe 那边还是「未连接」，只能手动点「连接」或重启 app。用户实际
        //   撞上了这个。
        //
        // 代价实测可以忽略：`HidApi::new()` ≈ 5ms、`open()` ≈ 1.7ms（设备不在时
        // 也是这个量级）。所以谁都追，只是节奏分两档。
        let want_retry = true;
        // 仿品(PTT)按一下只醒 ~3 秒，非 300ms 快连抓不住那个窗口；原厂醒了不会
        // 自己再睡，1.5 秒足够，顺手省掉大半的枚举开销（这条是常年在跑的）。
        // 首连之前一律快连：开机时遥控器可能正睡着，早一点抓到早一点可用。
        // PTT 不退避：它按一下只醒 ~3 秒，慢一拍就整个窗口错过。
        // 非 PTT 退避到 5 秒封顶 —— 它醒了不会自己再睡，晚几秒接上无所谓。
        let gap = if is_ptt || !self.hid_ever_up {
            300
        } else {
            (1500u64 << self.retry_fails.min(2)).min(5000)
        };
        let holding = self.sleep_hold_until.is_some_and(|t| Instant::now() < t);
        let auto_retry = !holding
            && !self.manual_off
            && !self.connected()
            && self.hid_try_at.elapsed() > Duration::from_millis(gap);
        if !self.started || (want_retry && auto_retry) {
            let first = !self.started;
            self.started = true;
            self.hid_try_at = Instant::now();
            self.start_runtime(StartWhy::Auto);
            if first {
                // 启动时把关键权限状态打到 stderr，排障时一眼能看到
                eprintln!(
                    "[firevibe] 按键注入(辅助功能)={} 输入监控={} 语音识别={}",
                    self.rt.inj.available(),
                    firevibe_core::device::input_monitoring(),
                    firevibe_core::stt::auth_status()
                );
                // 上次异常退出可能把系统输入留在虚拟声卡上，开机先补救一下
                self.rt.recover_input();
                // 电量跟踪器要在主线程建
                if !self.batt_started {
                    self.batt_started = true;
                    // 半小时一轮，而且**只在该读的时候读**（见 spawn_tracker 的
                    // 说明）：每一轮都是一次完整的 GATT 连接，原来 5 分钟一轮、
                    // 连没连都读，一天 288 次连接活动全砸在电池上。
                    //
                    // 闸门：连着、且（这次启动还没读到过 ‖ 两小时内按过键）。
                    // 「还没读到过」那条是为了开机先拿一个值填界面；之后长期
                    // 没人碰遥控器就不读了 —— 电量变化慢，读它只是白耗电。
                    // 界面在这期间显示的是配置里存的上一次读数，不会空着。
                    let grt = self.rt.clone();
                    firevibe_core::battery::spawn_tracker(
                        1800,
                        Box::new(move || {
                            if !grt.status.connected.load(Ordering::Relaxed) {
                                return false;
                            }
                            firevibe_core::battery::last().is_none()
                                || grt
                                    .last_hid_key
                                    .lock()
                                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2 * 3600))
                        }),
                    );
                }
                // 按配置重下 HID 层映射：设了就下（幂等，顺带盖掉上次残留），没设就清
                if let Some(m) = self.rt.sync_hid_remap() {
                    eprintln!("[firevibe] {m}");
                }
                // 把共享配置交给 tray：菜单要读方案名/active，点方案要改 active。
                // 随即刷一次（图标右侧方案名 + 菜单方案列表）。
                firevibe_core::tray::attach_cfg(self.rt.cfg.clone());
                self.profile_gen_seen = firevibe_core::config::profile_gen();
                // 诊断钩子：FIREVIBE_IR_WRITE=<名字>:<hex文件> 时原样写一张表进遥控器
                self.rt.maybe_debug_ir_write();
                // 事件 tap：吞掉遥控器按键在系统那边的默认行为（麦克风键弹 Spotlight）
                if let Err(e) = self.rt.start_tap() {
                    let m = self.l().toast_block_failed(&e.to_string());
                    self.toast(m);
                }
            }
        }
        // 输出流健康监测：cpal 报错(dead) 或 送流时输出回调停摆 → 拆掉 sink 让下面重建。
        // 症状:豆包电平死了、而我们的电平还在动(push_pcm 照填缓冲、没人往声卡吐)。
        if self.voice_rx.is_none() {
            if let Some(sink) = self.rt.voice_sink() {
                let of = sink.out_frames();
                if of != self.out_frames_last {
                    self.out_frames_last = of;
                    self.out_frames_at = Instant::now();
                }
                // ⚠️ 判据用 sink 自己的 `passing`，**不要**用 `mic_on || dictating`：
                // 听写走的是另一条路（直接吃遥控器 PCM 做识别，不往声卡送），
                // 而它也会把 `mic_on` 置位 —— 拿 mic_on 当判据，听写期间会被误判成停摆。
                // ⚠️ 输出流是**按需**开的（见 voice.rs 里那段长注释）：不送流时它是关的，
                // out_frames 本来就不动。所以不送流期间要把计时一直往前推 —— 否则刚开口
                // 那一瞬 elapsed 已经是几分钟，立刻被判「停摆」，链路当场被拆了重建。
                let passing = sink.passing();
                if !passing {
                    self.out_frames_at = Instant::now();
                }
                // dead:立刻重建。停摆:在送流却 800ms 没出帧才算(空闲时回调本就慢)。
                let stalled = passing && self.out_frames_at.elapsed() > Duration::from_millis(800);
                if (sink.dead() || stalled)
                    && self.voice_rebuild_at.elapsed() > Duration::from_secs(3)
                {
                    self.voice_rebuild_at = Instant::now();
                    eprintln!(
                        "[firevibe] 输出流{}—— 重建语音链路",
                        if sink.dead() { "报错" } else { "停摆(豆包收不到而电平还在动)" }
                    );
                    self.rt.stop_voice();
                    self.voice_ready = false;
                    self.out_frames_last = 0;
                    self.out_frames_at = Instant::now();
                    // 逼 loopback 状态尽快重查,下面的重建分支就能进
                    self.loopback_at = Instant::now() - Duration::from_secs(4);
                }
            }
        }
        // 语音链路：虚拟声卡就绪后把 sink 建起来。**必须后台线程** ——
        // cpal 打开设备会跑 run loop，在 update 里同步做会触发那个 RefCell panic。
        // 注意只建链路不开麦，开麦是按需的（热麦克风会让蓝灯一直闪还费电）。
        if let Some(rx) = &self.voice_rx {
            // ⚠️ `Disconnected` 必须一起处理，不能只认 `Ok`：建 sink 的线程一旦
            // panic，sender 直接被丢掉，之后 try_recv 永远是 Disconnected ——
            // 只认 Ok 的话 `voice_rx` 就永久卡在 Some，下面的重建分支再也进不去，
            // 语音从此彻底哑掉。症状极难认：快捷键照发（那段在 sink 判断之外，
            // 第三方工具照常弹出来），但音频不进虚拟声卡、电平条不出、输入也不切。
            // try_recv 只能调一次 —— 调两次的话第一次拿到的 Ok 会被丢掉
            let got = rx.try_recv();
            if matches!(got, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                eprintln!("[firevibe] 建语音链路的线程没回话（多半 panic 了），下一轮重来");
                self.voice_rx = None;
            } else if let Ok(r) = got {
                self.voice_rx = None;
                match r {
                    Ok(()) => {
                        self.voice_ready = true;
                        eprintln!("[firevibe] 语音链路已建立（sink={}）", self.rt.has_voice());
                    }
                    Err(e) => {
                        // 只弹 toast 的话，用户走开一眼就错过了，而症状
                        // （第三方工具有条但没声音）完全看不出是这儿断的
                        eprintln!("[firevibe] 语音链路建立失败: {e}");
                        let m = self.l().toast_voice_start_failed(&e.to_string());
                        self.toast(m);
                    }
                }
            }
        } else if !self.rt.has_voice() && self.loopback.is_ready() {
            // 判据是**运行时真的有没有 sink**，不是「建过没有」。
            // 每次重连尝试都会 `rt.stop()` → `stop_voice()` 把 sink 销毁，
            // 用一次性标志位就再也不会重建（见 Runtime::has_voice 的注释）。
            let rt = self.rt.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.voice_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(rt.ensure_voice().map_err(|e| format!("{e:#}")));
            });
        }
        // 配对弹窗的设备扫描结果
        if let Some(devs) = poll_rx(&mut self.pair_rx, "配对扫描") {
            self.pair_devices = Some(devs);
        }
        // 虚拟声卡状态：cpal 枚举 CoreAudio 是同步阻塞且会跑 run loop 的，
        // 丢后台线程，结果走 channel 回来
        if self.loopback_rx.is_some() {
            if let Some(st) = poll_rx(&mut self.loopback_rx, "虚拟声卡状态") {
                if st.is_ready() != self.loopback.is_ready() {
                    eprintln!("[firevibe] 虚拟声卡状态 -> {st:?}");
                }
                self.loopback = st;
                self.loopback_at = Instant::now();
            } else if self.loopback_rx.is_none() {
                // 后台线程异常退出：别让它永远停在「查询中」，下一轮重新查
                self.loopback_at = Instant::now();
            }
        } else if self.loopback_at.elapsed() > loopback_poll_every(self.loopback.is_ready()) {
            let dev = self.rt.cfg.read().voice.device.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            self.loopback_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(loopback_status(&dev));
            });
        }
        // 实体按下状态
        let was = std::mem::replace(&mut self.pressed, self.rt.pressed.lock().clone());
        // 新按下的键点灯；过期的摘掉
        for k in self.pressed.iter() {
            if !was.contains(k) {
                self.flash.retain(|(x, _)| x != k);
                self.flash.push((*k, Instant::now()));
            }
        }
        self.flash.retain(|(_, t)| t.elapsed() < FLASH);
        // `FIREVIBE_TRACE_UI=1` 时把「按下集合」的每次变化打出来。
        // 加它是因为查「按键不高亮」时完全没有可观测性 —— 只能靠猜。
        if (was != self.pressed) && std::env::var_os("FIREVIBE_TRACE_UI").is_some() {
            eprintln!(
                "[ui] pressed {:?} -> {:?}",
                was.iter().map(|k| (k.page, k.usage)).collect::<Vec<_>>(),
                self.pressed.iter().map(|k| (k.page, k.usage)).collect::<Vec<_>>()
            );
        }
        // 更新检查结果
        if self.update_rx.is_some() {
            if let Some(st) = poll_rx(&mut self.update_rx, "更新检查") {
                self.update = st;
            } else if self.update_rx.is_none() && matches!(self.update, UpdateStatus::Checking) {
                self.update = UpdateStatus::Idle; // 线程挂了：别永远「检查中」
            }
        }
        // 音频设备同样丢后台线程 —— CoreAudio 调用会跑 run loop
        if self.audio_rx.is_some() {
            if let Some((cur, list)) = poll_rx(&mut self.audio_rx, "音频设备列表") {
                self.audio_cur = cur;
                self.audio_list = list;
            }
            if self.audio_rx.is_none() {
                self.audio_at = Instant::now();
            }
        } else if self.audio_at.elapsed() > Duration::from_secs(2) {
            let (tx, rx) = std::sync::mpsc::channel();
            self.audio_rx = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send((audio::default_input(), audio::input_devices()));
            });
        }
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                // 之前这个分支压根没有，按遥控器时界面一个字都不显示 ——
                // 包括「没有语音识别权限」这种关键报错，全被丢掉了
                Event::Key { down, result, .. } => {
                    if down && !result.is_empty() {
                        self.toast(result);
                    }
                }
                Event::Connected { product, serial } => {
                    // 电量按连上的这台设备的名字读 —— 换了遥控器要跟着换目标，
                    // 否则一直读不到、界面显示上一台的陈旧电量
                    firevibe_core::battery::set_target(&product);
                    // 连上就刷一次「最后见到」：还没读到电量的设备也要能正确排序。
                    // 内存里每次都更新；落盘 10 分钟一次（仿品几秒断一次、按键即重连，
                    // 每次 fsync+rename 一遍配置纯属磨盘；按键统计那条路 10 秒内也会带上）。
                    {
                        let mut g = self.rt.cfg.write();
                        g.stats.touch_device(&serial, &product);
                        let due = self
                            .touch_saved_at
                            .map_or(true, |t| t.elapsed() > Duration::from_secs(600));
                        if due {
                            let _ = g.save();
                            self.touch_saved_at = Some(Instant::now());
                        }
                    }
                    self.serial = serial;
                    self.product = product;
                    self.hid_ever_up = true;
                    self.last_conn_at = Some(Instant::now());
                    // 观察「休眠→唤醒」用：打出上次断开到现在过了多久
                    if let Some(t) = self.last_disc_at.take() {
                        eprintln!("[firevibe] 遥控器连上（离线 {:.1}s）", t.elapsed().as_secs_f32());
                    }
                }
                // 断开不是错误，是这台遥控器的常态 —— macOS 拒绝它要的
                // peripheral latency（>30 一律拒，bluetoothd 写死的策略），
                // 它要不到打盹许可，约 8 秒没按键就主动断链省电（实测按住
                // 不放能续命、主机发什么都不算数）。Fire TV 会批准 latency，
                // 所以在电视上它「看起来」永远在线。断了 300ms 内会自动抓回、
                // 按键即醒即用 —— 弹红色错误条只会让人以为坏了。
                Event::Disconnected(e) => {
                    self.last_disc_at = Some(Instant::now());
                    eprintln!("[firevibe] 遥控器断开（多半是它自己休眠）：{e}");
                }
                Event::MicModelProbed => {
                    // 刚探明开麦模型 —— 现在才知道是不是仿品，
                    // 顶栏「写入红外」的提示这时才判得出来，刷新一下
                    self.refresh_ir_pending();
                }
                Event::Log(s) => {
                    if let Some(t) = s.strip_prefix("听写（").and_then(|r| r.split_once("）：")) {
                        self.last_stt = Some(t.1.to_string());
                        let pre = self.l().toast_dictation_prefix();
                        self.toast(format!("{pre}{}", t.1));
                    } else if s.starts_with("没识别出内容") || s.starts_with("听写失败") {
                        self.last_stt = Some(s.clone());
                        self.toast(s.clone());
                    } else if s.starts_with("已学到") {
                        self.toast(s);
                    } else if s.contains("红外") || s.contains("遥控器睡着") {
                        // 红外写入的进度/结果（成功、睡着了、写失败）都用 toast 报，
                        // 别落进下面的 err 常驻错误条 —— 写失败不是连接坏了。
                        // 顺手刷新提示：写成功 hash 变了，「写入红外」该灭了。
                        self.refresh_ir_pending();
                        self.toast(s);
                    } else if s.starts_with("HTTP") {
                        // HTTP **动作**失败（比如按键配的请求超时）是动作结果，不是连接坏了。
                        // 之前进了 err 常驻条、还套着「遥控器打不开」的标题 —— 张冠李戴。
                        // 用 toast 一闪而过就行。
                        self.toast(s);
                    } else if !s.trim().is_empty() {
                        // 其余的 Log 全是**动作结果 / 状态通知**（打字失败、命令退出码、
                        // 打开应用失败、开麦模型判定、找不到 irblast……），不是连接坏了。
                        // 以前含「失败」的进常驻错误条还顶着「遥控器打不开」的标题，
                        // 不含的则被静默吞掉 —— 两边都错。统一 toast 一闪而过。
                        self.toast(s);
                    }
                }
                _ => {}
            }
        }
    }

    /// 点了图上的按键：跑它配的操作，并做一次按下动效
    pub fn tap(&mut self, slot: Slot, cx: &mut Context<Self>) {
        self.soft = Some((slot, Instant::now()));
        let r = self.rt.trigger_slot(slot, false);
        if !r.is_empty() {
            self.toast(r);
        }
        cx.notify();
    }

    pub fn connected(&self) -> bool {
        self.rt.status.connected.load(Ordering::Relaxed)
    }

    pub fn battery(&self) -> i32 {
        self.rt.status.battery.load(Ordering::Relaxed)
    }

    /// 语言切换后把**进程里所有**按语言生成的文案刷一遍：顶部菜单、菜单栏状态项。
    /// 界面本体每帧按 `settings.lang` 重画，不用管。
    pub fn apply_lang(&self, cx: &mut App) {
        let l = self.l();
        set_app_menus(l, cx);
        firevibe_core::tray::set_labels(l.tray_show(), l.tray_quit(), l.tray_profiles());
    }

    pub fn save(&self) {
        let _ = self.rt.cfg.read().save();
        // 硬件层映射是从动作配置推导出来的，动作一改就得跟着重下 / 清掉
        let _ = self.rt.sync_hid_remap();
        // 方案名/顺序/active/是否配了切换 都可能变 —— 同步 tray 图标旁的方案名和菜单。
        firevibe_core::tray::set_profiles();
    }

    pub fn check_update(&mut self) {
        if matches!(self.update, UpdateStatus::Checking) {
            return;
        }
        let ep = self.rt.cfg.read().settings.update_endpoint.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.update = UpdateStatus::Checking;
        self.update_rx = Some(rx);
        std::thread::spawn(move || {
            let st = firevibe_core::update::check(if ep.is_empty() { None } else { Some(&ep) });
            let _ = tx.send(st);
        });
    }

    // ── 顶栏：品牌在左，设置在右 ──
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            // 列间距是 22，设计稿里 .top 的 margin-bottom 是 24，补这 2px
            .mb(px(2.))
            .child(
                // 拖拽区：标题 + 右侧空白（flex_1 撑满到齿轮前）。按下即用
                // performWindowDragWithEvent 原生拖窗；齿轮是单独兄弟节点，不在这里，
                // 所以点齿轮不会误触发拖拽，输入框那些也完全不受影响。
                div()
                    .id("hdr-drag")
                    .flex_1()
                    .flex()
                    .flex_col()
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, _| {
                        firevibe_core::tray::start_window_drag();
                    })
                    .child(
                        div()
                            .text_size(px(19.))
                            .font_weight(w(640.))
                            .text_color(c(INK))
                            .child("FireVibe"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(c(INK3))
                            .child(SharedString::from(l.app_sub())),
                    ),
            )
            .when(self.rt.ir_sync_in_flight(), |d| {
                // 正在写：只报状态，不可点（在途锁挡得住重复点击，但别引诱用户点）
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .px(px(11.))
                        .py(px(6.))
                        .rounded(px(R_SM))
                        .border_1()
                        .border_color(c(LINE_STRONG))
                        .text_color(c(INK3))
                        .text_size(px(12.))
                        .child(icon("loader-circle", 13.))
                        .child(SharedString::from(l.ir_writing())),
                )
            })
            .when(!self.rt.ir_sync_in_flight() && self.ir_pending, |d| {
                // 红外配置改了还没写进遥控器 —— 亮个手动写入的入口。
                // 不自动写：写一次十几秒、GATT 会话还容易和正常使用撞车，
                // 什么时候写由用户决定（这时最好先按一下遥控器让它醒着）。
                d.child(
                    mini2_ico("ir-write", "zap", l.ir_write_btn()).on_click(cx.listener(
                        |this, _, _, cx| {
                            if let Some(m) = this.rt.sync_ir_table() {
                                this.toast(m);
                            }
                            cx.notify();
                        },
                    )),
                )
            })
            .child(icon_btn("gear", "settings").on_click(cx.listener(|this, _, _, cx| {
                this.screen = Screen::Settings;
                cx.notify();
            })))
    }

    /// 右栏最上面那块：状态卡 +（出错时）警示条
    fn status_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cards = self.status_cards(cx);
        // 配了「语音转文字」但没授权 —— 这个必须在界面上说出来。
        // 之前只在按下遥控器时返回一句被丢掉的错误字符串，等于完全不可见。
        let needs_stt = self
            .rt
            .cfg
            .read()
            .profile()
            .actions
            .iter()
            .any(|a| {
                !a.disabled
                    && (a.short.kind == ActionType::VoiceDictate
                        || a.long.kind == ActionType::VoiceDictate)
            });
        let stt_missing = needs_stt && !firevibe_core::stt::authorized();

        if stt_missing {
            let st = firevibe_core::stt::auth_status();
            let l = self.l();
            return div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(cards)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .w_full()
                        .px(px(12.))
                        .py(px(9.))
                        .rounded(px(R))
                        .border_1()
                        .border_color(c(WARN_LINE))
                        .bg(c(WARN_BG))
                        .child(div().text_color(c(WARN)).flex_none().child(icon("mic", 15.)))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(w(560.))
                                        .text_color(c(INK))
                                        .child(l.stt_unavailable()),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(c(WARN))
                                        .mt(px(1.))
                                        .child(SharedString::from(l.stt_ask_hint(st))),
                                ),
                        )
                        .child(
                            mini2("stt-ask", l.request_perm()).h(px(32.)).on_click(cx.listener(
                                |this, _, _, cx| {
                                    std::thread::spawn(|| {
                                        let _ = firevibe_core::stt::request_auth();
                                    });
                                    this.toast(this.l().toast_requested());
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .when_some(self.err.clone(), |d, e| d.child(self.err_bar(e, cx)))
                .into_any_element();
        }

        let ptt = self.ptt_hint_bar(cx);
        match (&self.err, ptt) {
            (None, None) => cards.into_any_element(),
            (e, p) => div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(cards)
                .when_some(e.clone(), |d, e| d.child(self.err_bar(e, cx)))
                .when_some(p, |d, p| d.child(p))
                .into_any_element(),
        }
    }

    // ── 状态卡：按内容宽度排列，空间不足时自然换行 ──
    fn status_cards(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        let on = self.connected();
        let batt = self.battery();
        // 录音状态一次取完，别在 builder 链里反复上锁（见下面 when_some 处的说明）
        let rec_state = {
            let g = self.rt.recording.lock();
            g.as_ref().map(|r| (r.elapsed(), r.level()))
        };

        // 配对 + 电量
        let mut pair = div()
            .flex()
            .items_center()
            .flex_none()
            .bg(c(SURFACE))
            .border_1()
            .border_color(c(LINE))
            .gap(px(12.))
            .rounded(px(R))
            .px(px(14.))
            .py(px(9.))
            .shadow(sh1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(12.5))
                    .child(
                        // 外圈浅色 + 内圈纯色的嵌套结构。
                        // 别用 border（往内收，7px 的点会只剩 1px 本色），
                        // 也别用 shadow spread（实测会盖住本体）。
                        div()
                            .size(px(16.))
                            .rounded(px(8.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(if on { c(OK_SOFT) } else { gpui::transparent_black().into() })
                            .child(
                                div()
                                    .size(px(8.))
                                    .rounded(px(4.))
                                    .bg(if on { c(OK) } else { c(WARN) }),
                            ),
                    )
                    .child(
                        div()
                            .font_weight(w(560.))
                            .text_color(if on { c(INK) } else { c(WARN) })
                            .child(SharedString::from(if on {
                                l.paired()
                            } else {
                                l.unpaired()
                            })),
                    )
                    .child(div().ml(px(8.)).child(
                        ghost_btn("conn", if on { l.disconnect() } else { l.connect() }).on_click(
                            cx.listener(|this, _, _, cx| {
                                if this.connected() {
                                    // 只停 HID 读线程：别走完整 stop()，那会清硬件层映射、拆语音链路，
                                    // 等下一次「连接」又得全部重建。设置 manual_off 让自动重连停手。
                                    this.rt.stop_light();
                                    this.manual_off = true;
                                    let m = this.l().toast_manual_disconnected();
                                    this.toast(m);
                                } else {
                                    this.start_runtime(StartWhy::Manual);
                                }
                                cx.notify();
                            }),
                        ),
                    ))
                    ,
            );
        // 电量读不到、而且是卡在蓝牙授权上，就给一句能点的提示 ——
        // 那个授权框只要还挂着没答复，蓝牙这条路就一直不通（见 core/src/battery.rs）
        if batt <= 0 && firevibe_core::battery::needs_bluetooth_permission() {
            pair = pair.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .pl(px(10.))
                    .border_l_1()
                    .border_color(c(LINE))
                    .text_size(px(12.5))
                    .child(
                        div()
                            .text_color(c(INK2))
                            .child(SharedString::from(l.battery_needs_bt())),
                    )
                    .child(mini2("open-bt", l.grant_access()).h(px(26.)).on_click(cx.listener(
                        |_, _, _, _| {
                            let _ = std::process::Command::new("open")
                                .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Bluetooth")
                                .spawn();
                        },
                    ))),
            );
        }
        if batt > 0 {
            pair = pair.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .pl(px(10.))
                    .border_l_1()
                    .border_color(c(LINE))
                    .text_size(px(12.5))
                    .child(battery_gauge(batt))
                    .child(
                        div()
                            .font_weight(w(590.))
                            .text_color(c(INK))
                            .child(SharedString::from(format!("{batt}%"))),
                    ),
            );
        }

        // 只保留一棵稳定的元素树。窗口缩放时由 flex-wrap 自然换行，避免跨断点
        // 替换整棵状态栏元素；每张卡片都 flex-none，宽度只由自身内容决定。
        let primary = div()
            .flex()
            .flex_wrap()
            .items_center()
            // 三张卡在默认英文窗口里刚好临界；8px 留出像素取整余量，输入卡便能
            // 留在首行并由 ml_auto 贴住最右侧。
            .gap(px(8.))
            .w_full()
            .child(pair)
            .child(self.loopback_card(cx))
            // 同行时由这个零基宽占位项吸收剩余空间，把输入卡推到最右；空间不足
            // 时只有输入卡换到下一行，它成为该行第一个元素，因此自然左对齐。
            .child(div().flex_1().min_w(px(0.)))
            .child(self.input_switch(cx));

        // ⚠️ 先把值取出来再建元素。写成
        // `.when(self.rt.recording.lock().is_some(), |d| d.child(self.recording_card()))`
        // 会死锁：判据里那个临时 guard 活到整条语句结束，闭包里又在同一线程
        // 上锁一次，而 parking_lot::Mutex 不可重入 —— UI 线程永久持锁，
        // 连 HID 线程都被拖死。录音状态另起一行，也不会继续挤压主状态行。
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(primary)
            .when_some(rec_state, |d, (secs, lvl)| {
                d.child(Self::recording_card(secs, lvl, l))
            })
    }

    /// 录音中的状态卡。**只在本应用窗口里显示** —— 不弹任何系统界面。
    fn recording_card(secs: f32, lvl: f32, l: i18n::L) -> gpui::AnyElement {
        let mm = (secs as u32) / 60;
        let ss = (secs as u32) % 60;
        // 6 格小电平，跟着说话跳
        let lit = (lvl * 24.0).min(6.0) as usize;
        let mut meter = div().flex().items_end().gap(px(2.)).h(px(12.));
        for i in 0..6 {
            meter = meter.child(
                div()
                    .w(px(2.5))
                    .h(px(4. + i as f32 * 1.6))
                    .rounded(px(1.))
                    .bg(if i < lit { c(ERR) } else { c(LINE_STRONG) }),
            );
        }
        div()
            .flex()
            .items_center()
            .gap(px(9.))
            .flex_none()
            .rounded(px(R))
            .px(px(12.))
            .py(px(9.))
            .border_1()
            .border_color(c(ERR))
            .bg(c(SURFACE))
            .shadow(sh1())
            .child(div().size(px(8.)).rounded(px(4.)).flex_none().bg(c(ERR)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .line_height(relative(1.25))
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(w(580.))
                            .text_color(c(ERR))
                            .child(SharedString::from(l.recording_time(mm as u64, ss as u64))),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c(INK3))
                            .child(l.recording_stop_hint()),
                    ),
            )
            .child(meter)
            .into_any_element()
    }

    /// 系统默认输入设备切换。放在状态行最右端。
    ///
    /// 为什么需要它：靠输入法做语音识别（豆包 / 闪电说这类）时，输入法听的是
    /// **系统默认输入**，所以得把它切到 BlackHole；用完又得切回真麦克风，
    /// 否则会议、系统听写全都听不到人声。省得每次去系统设置里翻。
    fn input_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        let want = self.rt.cfg.read().voice.device.to_lowercase();
        let cur = self.audio_cur.clone();
        let name = cur.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| "—".into());
        // 当前默认输入就是虚拟声卡 → 系统正在听遥控器
        let on_loopback = name.to_lowercase().contains(&want);
        // ⚠️ 但停在虚拟声卡上、我们又**没有在送流**，那就不是「正在听遥控器」，
        // 是**所有应用都在收静音** —— 会议、听写、第三方语音输入全哑。
        //
        // 这个状态之前是完全静默的：芯片照样高亮、副标题还写着「系统输入」，
        // 看起来一切正常。而且它**自己好不了**：`recover_input` 在
        // `prev_input_id` 为空时直接返回，`gate_voice` 又因为「已经是虚拟声卡」
        // 提前返回、记不下还原目标 —— 一旦进去就永远出不来。
        // （我在反复打包时强杀进程，就把用户的机器搞成了这样。）
        //
        // 不自动切回去：把 FireVibe Mic 选成系统输入是个**正当用法**
        // （「当一支普通麦克风用」），分不清是我们扔在这儿的还是用户自己选的。
        // 所以只把话说清楚，切不切让用户点。
        let streaming = self.rt.status.mic_on.load(Ordering::Relaxed)
            || self.rt.dictating.lock().is_some();
        // FIREVIBE_FORCE_STUCK=1：强制显示「卡在虚拟声卡」态，用来自检这条提示的样子
        let stuck = (on_loopback && !streaming)
            || std::env::var_os("FIREVIBE_FORCE_STUCK").is_some();

        let head = div()
            .id("input-switch")
            .flex()
            .w_full()
            .items_center()
            .gap(px(7.))
            .rounded(px(R))
            .px(px(12.))
            .py(px(9.))
            .border_1()
            // stuck 态调软：柔和琥珀边 + 极浅底，别用刺眼的橙。是提醒不是报错。
            .bg(if stuck { c(WARN_BG) } else { c(SURFACE) })
            .border_color(if stuck {
                c(WARN_LINE)
            } else if on_loopback {
                c(ACCENT)
            } else {
                c(LINE)
            })
            .shadow(sh1())
            .cursor_pointer()
            .hover(|s| {
                s.border_color(if stuck {
                    c(WARN_LINE)
                } else if on_loopback {
                    c(ACCENT)
                } else {
                    c(LINE_STRONG)
                })
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.just_dismissed() {
                    this.input_open = !this.input_open;
                    cx.notify();
                }
            }))
            .child(
                div()
                    // stuck 时用中性灰，不用「正在听」的蓝，也不用刺眼橙
                    .text_color(if stuck {
                        c(INK3)
                    } else if on_loopback {
                        c(ACCENT)
                    } else {
                        c(INK2)
                    })
                    .flex_none()
                    .child(icon("mic", 15.)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .line_height(relative(1.25))
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(12.5))
                            .font_weight(w(580.))
                            .text_color(if on_loopback && !stuck { c(ACCENT_INK) } else { c(INK) })
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c(INK3))
                            .child(SharedString::from(if stuck {
                                l.input_stuck()
                            } else {
                                l.system_input()
                            })),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(c(INK3))
                    .child(icon("chevron-down", 14.)),
            );

        // 内容宽度，不参与剩余空间分配；外层右槽负责把它贴到最右。
        // 设备名过长时最多占 220px，完整名称仍可在下拉菜单里查看。
        let mut wrap = div()
            .relative()
            .flex_none()
            .min_w(px(0.))
            .max_w(px(220.))
            .child(head);
        if self.input_open {
            let cur_id = cur.as_ref().map(|d| d.id);
            let mut menu = div()
                .absolute()
                .top(px(56.))
                .right(px(0.))
                .min_w(px(230.))
                .bg(c(SURFACE))
                .border_1()
                .border_color(c(LINE_STRONG))
                .rounded(px(10.))
                .shadow(sh3())
                .p(px(5.))
                .flex()
                .flex_col();
            for (i, d) in self.audio_list.iter().enumerate() {
                let id = d.id;
                let is_cur = Some(id) == cur_id;
                let is_lb = d.name.to_lowercase().contains(&want);
                menu = menu.child(
                    div()
                        .id(("indev", i))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .text_color(if is_lb { c(ACCENT_INK) } else { c(INK) })
                        .child(
                            div()
                                .w(px(13.))
                                .flex_none()
                                .text_color(c(ACCENT))
                                .when(is_cur, |x| x.child(icon("check", 13.))),
                        )
                        .child(SharedString::from(d.name.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.input_open = false;
                            // 丢后台，别在 update 里调 CoreAudio（会跑 run loop）；
                            // 也别在这里等结果 —— 阻塞 UI 线程还可能触发那个 RefCell panic。
                            // 结果由 pump 的定期刷新自然反映出来。
                            std::thread::spawn(move || {
                                let _ = audio::set_default_input(id);
                            });
                            this.audio_at = Instant::now() - Duration::from_secs(10);
                            cx.notify();
                        })),
                );
            }
            wrap = wrap.child(deferred(menu.occlude().on_mouse_down_out(cx.listener(
                |this, _, _, cx| {
                    this.dismiss_menus();
                    cx.notify();
                },
            ))));
        }
        wrap
    }

    /// 连接/权限出问题时的警示条。权限类问题不会自己好，所以常驻而不是 toast。
    /// 打开「配对新遥控器」弹窗：后台线程扫 HID 设备（list_hid 会跑 run loop，
    /// 不能在主线程/绘制期调），扫完通过 channel 回来。
    fn open_pairing(&mut self, cx: &mut Context<Self>) {
        self.pairing = true;
        self.pair_devices = None;
        let (tx, rx) = std::sync::mpsc::channel();
        self.pair_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(firevibe_core::device::list_hid());
        });
        cx.notify();
    }

    /// 选定一个设备作为遥控器：写进配置的 device_vid/pid，重连。
    /// 在**后台线程**重启 HID 连接，结果回到 `pump` 里处理。
    ///
    /// ⚠️ **绝不能在 UI 线程上调 `rt.start()`**。它内部的 `HidApi::new()` 在 macOS 上
    /// 枚举设备时会转一遍 run loop；而这时 gpui 的 App 正被当前 listener/render 借着，
    /// run loop 里排队的异步任务（pump 的定时器、HUD 的电平刷新）醒来调 `cx.update()`
    /// 就是 RefCell 二次借用 —— 直接 abort，不是 panic 提示，是进程没了。
    /// 配对时一选设备就闪退就是这个。`list_hid` 早因同样原因被要求走后台线程，
    /// `start()` 当初漏了。
    /// 闲置久了主动断开遥控器的 BLE 链路，让它真睡（待机省电的唯一有效手段）。
    ///
    /// 机制见 `core/src/btlink.rs`：**睡着 ≠ 断开**，链路挂着它就得持续应答。
    /// 断开后实测一小时零广播、不被 macOS 拽回来，按一下键就醒。
    ///
    /// 几条守则（都踩过）：
    /// - **只在窗口缩起来时计时**：界面开着多半正在调按键，断掉会让「测试」白失败一次
    /// - **窗口在最前面时不计时**（`tray::is_in_front()`），离开最前面那一刻开始倒计时
    /// - **正在说话/送流时绝不断**
    /// - **PTT（仿品）不用管**：它自己 8 秒没按键就断链省电
    /// - 断链要等 helper 最多 20 秒，**绝不能在 UI 线程调**
    /// - 断开后**必须保持自动重连**（`want_retry` 恒为 true）——否则用户按键唤醒、
    ///   macOS 都把它连回来了，FireVibe 那边还是「未连接」，只能手动点
    fn poll_idle_sleep(&mut self) {
        let mins = self.rt.cfg.read().settings.idle_sleep_min;
        // ⚠️ 这里**不再看 `mic_model`**。当初加 `is_ptt` 跳过，理由是「仿品 8 秒就自己断链、
        // 不用我们管」—— 但那是拿「开麦方式」去代理「会不会自己断链」，两件不相干的事。
        // 后果：原厂遥控器一旦被探测误判成 Ptt，这个功能就**整个静默关掉**，
        // 界面上还照样显示着「30 分钟」。用户实测撞上（几小时不动，链路一直在）。
        // 现在由 `idle_sleep_min`（0 = 不休眠）单独决定；对真会自己断链的遥控器也无害 ——
        // 下面 `!self.connected()` 已经挡住了，真断了 `btlink::disconnect` 也只回 `Already`。
        if mins == 0 || !self.connected() {
            return;
        }
        // 用户定的规则：窗口**不在最前面**就开始倒计时，回到最前面就停表（而不是
        // 「点过红叉」才算）。倒计时起点取「离开最前面 / 最后一次按键 / 连上」里最晚的那个。
        if firevibe_core::tray::is_in_front() {
            self.bg_since = None;
            return;
        }
        let bg_since = *self.bg_since.get_or_insert_with(Instant::now);
        if self.rt.status.mic_on.load(Ordering::Relaxed) {
            return;
        }
        if self.sleep_hold_until.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let last_key = *self.rt.last_hid_key.lock();
        let idle = [last_key, self.last_conn_at, Some(bg_since)]
            .into_iter()
            .flatten()
            .max()
            .map(|t| t.elapsed())
            .unwrap_or_default();
        // 排障用：FIREVIBE_IDLE_SEC=<秒> 把阈值改成秒，不然验一次要等半小时
        let thresh = match std::env::var("FIREVIBE_IDLE_SEC").ok().and_then(|v| v.parse::<u64>().ok()) {
            Some(sec) => Duration::from_secs(sec),
            None => Duration::from_secs(mins.saturating_mul(60)),
        };
        if idle < thresh {
            return;
        }
        self.sleep_hold_until = Some(Instant::now() + Duration::from_secs(25));
        let rt = self.rt.clone();
        let name = firevibe_core::battery::target_name();
        eprintln!("[firevibe] 闲置 {:.0} 分钟：断开链路让遥控器睡（按任意键即醒）", idle.as_secs_f32() / 60.0);
        std::thread::spawn(move || {
            // 先放开 HID 句柄再断链 —— 反过来也能断，只是读线程会先吐一条读错误
            rt.stop_light();
            match firevibe_core::btlink::disconnect(&name) {
                Ok(firevibe_core::btlink::Outcome::Closed) => {
                    eprintln!("[firevibe] ✅ 链路已断开，遥控器进入休眠")
                }
                Ok(firevibe_core::btlink::Outcome::Already) => {
                    eprintln!("[firevibe] 链路本来就不在，没动它")
                }
                Err(e) => eprintln!("[firevibe] 断链失败：{e}"),
            }
        });
    }

    // pub：设置页点「自动」要靠它当场重探一次开麦模型
    pub fn start_runtime(&mut self, why: StartWhy) {
        // 任何不是后台自动重连的入口（点连接 / 重试 / 配对 / 重探）都表示用户想连 ——
        // 解除「手动断开」的抑制
        if !matches!(why, StartWhy::Auto) {
            self.manual_off = false;
        }
        if self.start_rx.is_some() {
            return; // 已经有一次在路上，别叠
        }
        let rt = self.rt.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.start_rx = Some((why, rx));
        std::thread::spawn(move || {
            // 只停 HID 读线程 —— 别用完整的 stop()，那会顺手清掉硬件层映射
            // 并拆掉语音链路，而重连每 300ms 就来一次（见 Runtime::stop_light）
            rt.stop_light();
            let _ = tx.send(rt.start().map_err(|e| format!("{e:#}")));
        });
    }

    /// 收后台起连接的结果。每种入口的提示方式不一样，所以带着 `why` 回来。
    fn poll_runtime_start(&mut self) {
        let Some((why, rx)) = &self.start_rx else { return };
        let why = *why;
        // ⚠️ 不能只认 Ok：后台 `rt.start()` 线程若 panic，通道会 Disconnected，
        // 只认 Ok 的话 `start_rx` 永远停在 Some、之后再也不会重连（和 voice_rx 那次是同一类闩锁）。
        let res = match rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                eprintln!("[ui] 起连接的后台线程异常退出，当作一次失败重试");
                Err("HID_ERROR 起连接的线程异常退出".into())
            }
        };
        self.start_rx = None;
        match res {
            Ok(_) => {
                // 硬件层映射已挪进 rt.start()（连接一建立就同步下发，
                // 抢在唤醒按键漏进系统之前），这里不再重复跑 hidutil。
                // 红外表**不再自动写**（写一次十几秒、GATT 会话还容易和使用撞车）。
                // 有改动时顶栏会亮「写入红外」，由用户手动点。这里只刷新一下提示。
                self.refresh_ir_pending();
                self.retry_fails = 0;
                match why {
                StartWhy::Auto | StartWhy::Manual => {
                    self.err = None;
                    self.err_sticky = false;
                }
                StartWhy::Reprobe => {
                    self.err = None;
                    self.err_sticky = false;
                    let m = self.l().toast_reprobe_started();
                    self.toast(m);
                }
                StartWhy::Pair => {
                    self.err = None;
                    self.err_sticky = false;
                    let m = self.l().pair_ok();
                    self.toast(m);
                }
                StartWhy::Retry => {
                    self.err = None;
                    self.err_sticky = false;
                    let m = self.l().toast_connected();
                    self.toast(m);
                }
                }
            }
            Err(m) => match why {
                // 后台自动重连：不覆盖用户主动点出来的错，没连上就安静等
                StartWhy::Auto => {
                    self.retry_fails = self.retry_fails.saturating_add(1);
                    if !self.err_sticky {
                        self.err = if m.starts_with("HID_NOT_FOUND") { None } else { Some(m) };
                    }
                }
                StartWhy::Manual | StartWhy::Retry => {
                    self.err = Some(m);
                    self.err_sticky = true;
                }
                // 只是点了个单选项：遥控器睡着就 toast 一句，别弹常驻错误条
                StartWhy::Reprobe => {
                    if m.starts_with("HID_NOT_FOUND") {
                        let t = self.l().toast_reprobe_later();
                        self.toast(t);
                    } else if !self.err_sticky {
                        self.err = Some(m);
                    }
                }
                StartWhy::Pair => {
                    if !m.starts_with("HID_NOT_FOUND") {
                        self.err = Some(m);
                    }
                    let t = self.l().pair_saved();
                    self.toast(t);
                }
            },
        }
    }

    fn pick_device(&mut self, vid: u16, pid: u16, cx: &mut Context<Self>) {
        {
            let mut c = self.rt.cfg.write();
            c.settings.device_vid = Some(format!("0x{vid:04x}"));
            c.settings.device_pid = Some(format!("0x{pid:04x}"));
            // 换了设备，旧的开麦模型作废 —— 置回 Unknown，runtime 起来会重探一次
            c.settings.mic_model = firevibe_core::config::MicModel::Unknown;
            // 红外表指纹也作废：它记的是「上一台遥控器里写着什么」，
            // 带到新设备上会让自动同步误以为「表已经是最新的」而永远不写
            //（或者反过来，把一张按旧设备判断的表往新设备上写）。
            c.settings.ir_table_hash = String::new();
            let _ = c.save();
        }
        firevibe_core::hidremap::set_ids(vid, pid);
        // 换了设备，旧电量作废 —— 不清的话界面会一直显示上一个遥控器的电量
        {
            let mut c = self.rt.cfg.write();
            c.settings.last_battery = None;
            let _ = c.save();
        }
        self.rt.status.battery.store(0, Ordering::Relaxed);
        firevibe_core::battery::forget();
        self.pairing = false;
        self.pair_devices = None;
        self.pair_rx = None;
        self.err = None;
        self.err_sticky = false;
        // 新遥控器按「首连」节奏追（300ms）：mic_model 刚清成 Unknown，不走 PTT 的快连，
        // 不复位的话会沿用上一台的 1.5→5s 退避 —— 仿品按一下只醒 ~3 秒，很可能一直抓不住
        self.hid_ever_up = false;
        self.retry_fails = 0;
        // 停掉旧连接再按新 ID 连 —— 必须走后台线程，见 start_runtime 上的说明
        self.start_runtime(StartWhy::Pair);
        cx.notify();
    }

    /// 「配对新遥控器」弹窗
    fn pair_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        let (cur_vid, cur_pid) = self.rt.cfg.read().device_ids();

        let mut body = div().flex().flex_col().gap(px(6.));
        match &self.pair_devices {
            None => {
                body = body.child(
                    div()
                        .py(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(8.))
                        .text_color(c(INK3))
                        .text_size(px(12.5))
                        .child(icon("loader-circle", 15.))
                        .child(SharedString::from(l.pair_scanning())),
                );
            }
            Some(devs) if devs.is_empty() => {
                body = body.child(
                    div().py(px(18.)).text_center().text_size(px(12.5)).text_color(c(INK2))
                        .child(SharedString::from(l.pair_none())),
                );
            }
            Some(devs) => {
                for d in devs {
                    let (vid, pid) = (d.vid, d.pid);
                    let is_cur = vid == cur_vid && pid == cur_pid;
                    // Fire TV 系 VID 0x0171 或名字带 remote 的高亮为「像遥控器」
                    let likely = vid == 0x0171 || d.label().to_lowercase().contains("remote");
                    let label = d.label();
                    let vendor = if d.vendor.is_empty() { String::new() } else { d.vendor.clone() };
                    let ids = d.ids();
                    body = body.child(
                        div()
                            .id(SharedString::from(format!("pd-{vid:04x}-{pid:04x}")))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(12.))
                            .py(px(10.))
                            .rounded(px(9.))
                            .border_1()
                            .border_color(if is_cur { c(ACCENT) } else { c(LINE) })
                            .bg(if is_cur { c(ACCENT_SOFT) } else { c(SURFACE) })
                            .hover(|s| s.bg(c(LINE_SOFT)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| this.pick_device(vid, pid, cx)))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(
                                        div().flex().items_center().gap(px(6.))
                                            .child(div().text_size(px(13.)).font_weight(w(560.)).text_color(c(INK)).child(SharedString::from(label)))
                                            .when(likely, |d| d.child(
                                                div().text_size(px(10.5)).text_color(c(ACCENT_INK)).child(SharedString::from(l.pair_likely()))
                                            )),
                                    )
                                    .child(div().text_size(px(11.)).text_color(c(INK3)).child(SharedString::from(
                                        if vendor.is_empty() { ids.clone() } else { format!("{ids}  ·  {vendor}") }
                                    ))),
                            )
                            .when(is_cur, |d| d.child(
                                div().flex_none().text_size(px(11.)).text_color(c(ACCENT_INK)).child(SharedString::from(l.pair_current()))
                            )),
                    );
                }
            }
        }

        crate::cards::overlay().child(
            div()
                .id("pair")
                .w(px(460.))
                .max_h(px(560.))
                .bg(c(SURFACE))
                .border_1()
                .border_color(c(LINE))
                .rounded(px(14.))
                .shadow(sh3())
                .px(px(20.))
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(div().text_size(px(15.5)).font_weight(w(640.)).child(SharedString::from(l.pair_title())))
                .child(div().text_size(px(12.)).text_color(c(INK2)).line_height(relative(1.55)).child(SharedString::from(l.pair_hint())))
                .child(
                    div()
                        .id("pair-list")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .child(body),
                )
                .child(
                    div().flex().justify_between().items_center()
                        .child(
                            mini2("pair-rescan", l.pair_rescan()).on_click(cx.listener(|this, _, _, cx| this.open_pairing(cx))),
                        )
                        .child(
                            mini2("pair-close", l.cancel()).on_click(cx.listener(|this, _, _, cx| {
                                this.pairing = false;
                                this.pair_devices = None;
                                this.pair_rx = None;
                                cx.notify();
                            })),
                        ),
                ),
        )
    }

    /// PTT 遥控器 + 麦克风键绑成「点一下」时的提醒条（带一键改）。
    ///
    /// 不偷改用户配置 —— 只提示 + 给个按钮。判型见 runtime 启动时的探测。
    fn ptt_hint_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let c0 = self.rt.cfg.read();
        if !c0.settings.mic_model.is_ptt() {
            return None;
        }
        // PTT 上语音必须配在**长按**里（按住语义）。短按槽里的语音动作是摆设。
        // 两种情况不用提醒：长按里已经配好了；或者麦克风键压根没配语音。
        use firevibe_core::config::ActionType as AT;
        let voice = |k: AT| {
            matches!(
                k,
                AT::VoicePtt | AT::VoiceToggle | AT::VoiceDictate | AT::VoiceHotkey
            )
        };
        let mut long_ok = false;
        let mut short_voice = false;
        for a in &c0.profile().actions {
            if a.slot != firevibe_core::layout::Slot::Mic || a.disabled {
                continue;
            }
            if voice(a.long.kind) {
                long_ok = true;
            }
            if voice(a.short.kind) {
                short_voice = true;
            }
        }
        let ok = long_ok || !short_voice;
        drop(c0);
        if ok {
            return None;
        }
        let l = self.l();
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .w_full()
                .px(px(12.))
                .py(px(9.))
                .rounded(px(R))
                .border_1()
                .border_color(c(WARN_LINE))
                .bg(c(WARN_BG))
                .child(div().text_color(c(WARN)).flex_none().child(icon("mic", 15.)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .text_color(c(INK))
                        .child(SharedString::from(l.ptt_hint())),
                )
                .child(
                    mini2("ptt-fix", l.ptt_fix()).h(px(32.)).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.make_mic_hold();
                            let m = this.l().ptt_fixed();
                            this.toast(m);
                            cx.notify();
                        },
                    )),
                )
                .into_any_element(),
        )
    }

    /// 把麦克风键的语音动作从短按槽挪到长按槽，并设成按住语义。
    ///
    /// PTT 遥控器上短按槽里的语音动作是摆设 —— 点一下松手，遥控器一帧都不出。
    /// 长按 = 按住，语义也更直白。开头那点延迟由 runtime 补掉：麦克风键短按槽为空时
    /// 长按动作按下即触发，不等阈值（见 runtime 的长按状态机）。
    fn make_mic_hold(&mut self) {
        use firevibe_core::config::ActionType as AT;
        {
            let mut c = self.rt.cfg.write();
            let idx = c.active;
            if let Some(p) = c.profiles.get_mut(idx) {
                for a in p.actions.iter_mut() {
                    if a.slot != firevibe_core::layout::Slot::Mic {
                        continue;
                    }
                    let voice = |k: AT| {
                        matches!(
                            k,
                            AT::VoicePtt | AT::VoiceToggle | AT::VoiceDictate | AT::VoiceHotkey
                        )
                    };
                    if voice(a.short.kind) && !voice(a.long.kind) {
                        a.long = a.short.clone();
                        a.short = Default::default();
                        // 「开始/停止说话」是点一下翻转，挂长按上没意义 —— 换成按住说话
                        if a.long.kind == AT::VoiceToggle {
                            a.long.kind = AT::VoicePtt;
                        }
                    }
                    if voice(a.long.kind) && a.long.kind != AT::VoicePtt {
                        a.long.arg = "hold".into();
                    }
                }
            }
            let _ = c.save();
        }
        // 绑定变了，硬件层映射跟着重下
        let _ = self.rt.sync_hid_remap();
    }

    fn err_bar(&self, msg: String, cx: &mut Context<Self>) -> impl IntoElement {
        // 按 core 给的 ASCII 前缀分类。别再用中文子串判断 ——
        // 之前错误消息里永远带「输入监控」，任何打不开设备都被误报成权限问题。
        let perm = msg.starts_with("HID_NOT_PERMITTED");
        let not_found = msg.starts_with("HID_NOT_FOUND");
        let l = self.l();
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .w_full()
            .px(px(12.))
            .py(px(9.))
            .rounded(px(R))
            .border_1()
            .border_color(c(WARN_LINE))
            .bg(c(WARN_BG))
            .child(div().text_color(c(WARN)).flex_none().child(icon("triangle-alert", 15.)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(w(560.))
                            .text_color(c(INK))
                            .child(SharedString::from(if perm {
                                l.hid_no_perm()
                            } else if not_found {
                                l.hid_not_connected().to_string()
                            } else {
                                l.hid_open_failed().to_string()
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(c(WARN))
                            .mt(px(1.))
                            .child(SharedString::from(if perm {
                                l.hid_perm_hint().to_string()
                            } else if not_found {
                                l.hid_not_found_hint().to_string()
                            } else {
                                msg.clone()
                            })),
                    ),
            )
            .child(
                // 两颗按钮同高（32）同一条轴，别一个 30 一个 28 错位
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .flex_none()
                    .when(not_found, |d| {
                        d.child(mini2("hid-retry", l.retry()).h(px(32.)).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.err = None;
                                this.start_runtime(StartWhy::Retry);
                                cx.notify();
                            },
                        )))
                        .child(mini2("hid-repair", l.re_pair()).h(px(32.)).on_click(cx.listener(
                            |this, _, _, cx| this.open_pairing(cx),
                        )))
                    })
                    .when(perm, |d| {
                        d.child(
                            mini2("open-tcc", l.open_settings()).h(px(32.)).on_click(cx.listener(
                                |_, _, _, _| {
                                    // ⚠️ 这里必须是**辅助功能**，不是输入监控 ——
                                    // 判据是 `inj.available()` = `AXIsProcessTrusted()`，
                                    // 查的就是辅助功能。以前跳 Privacy_ListenEvent，是
                                    // 「读 HID 要开输入监控」那版旧结论的残留：文案让用户去
                                    // 辅助功能，按钮却把他送进输入监控，勾了也不解决问题。
                                    let _ = std::process::Command::new("open")
                                        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                                        .spawn();
                                },
                            )),
                        )
                        // 「勾了但不生效」的解法：清掉旧授权记录，让系统重新问一次。
                        // 根因是 ad-hoc 签名的 designated requirement 绑死 cdhash，
                        // 重建就失配；现在用证书签了，理论上不该再出现，留着兜底。
                        .child(
                            mini2("reset-tcc", l.reset_auth()).h(px(32.)).on_click(cx.listener(
                                |this, _, _, cx| {
                                    // 同上：要重置的是辅助功能那条记录。
                                    // 顺手把 ListenEvent 也清一遍 —— 早期版本引导用户加过
                                    // 输入监控，那条残留记录留着没用，成败都不影响结果。
                                    let out = std::process::Command::new("tccutil")
                                        .args(["reset", "Accessibility", "com.tankxu.firevibe"])
                                        .output();
                                    let _ = std::process::Command::new("tccutil")
                                        .args(["reset", "ListenEvent", "com.tankxu.firevibe"])
                                        .output();
                                    match out {
                                        Ok(o) if o.status.success() => {
                                            this.toast(this.l().toast_reset_done())
                                        }
                                        _ => this.toast(this.l().toast_reset_failed()),
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(icon_btn_px("err-x", "close", 32., 15., 8.).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.err = None;
                            this.err_sticky = false;
                            cx.notify();
                        },
                    ))),
            )
    }

    /// BlackHole 卡：就绪 = 白卡打勾，未装 = 黄卡带安装按钮
    fn loopback_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        let ready = self.loopback.is_ready();
        let unknown = self.loopback.is_unknown();
        let name = self.rt.cfg.read().voice.device.clone();
        let name = if name.eq_ignore_ascii_case("blackhole") { "BlackHole 2ch".to_string() } else { name };

        let mut card = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(7.))
            .rounded(px(R))
            .px(px(12.))
            .py(px(9.))
            .border_1()
            .shadow(sh1());
        card = if ready || unknown {
            card.bg(c(SURFACE)).border_color(c(LINE))
        } else {
            card.bg(c(WARN_BG)).border_color(c(WARN_LINE))
        };

        card.child(
            div()
                .flex_none()
                .text_color(if ready || unknown { c(INK2) } else { c(WARN) })
                .child(icon(
                    if unknown {
                        "loader-circle"
                    } else if ready {
                        "circle-check"
                    } else {
                        "triangle-alert"
                    },
                    15.,
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .line_height(relative(1.25))
                .child(
                    div()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .font_weight(w(580.))
                        .text_color(c(INK))
                        .child(SharedString::from(name)),
                )
                .child(
                    div()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_size(px(11.))
                        .text_color(if ready || unknown { c(INK3) } else { c(WARN) })
                        .child(SharedString::from(if unknown {
                            l.loopback_checking()
                        } else if ready {
                            l.loopback_ready()
                        } else {
                            l.loopback_missing()
                        })),
                ),
        )
        .when(ready, |d| {
            d.child(div().ml(px(6.)).flex_none().child(
                ghost_btn("voice-test", l.test()).on_click(cx.listener(|this, _, _, cx| {
                    this.voice_test = true;
                    this.test_frames0 = this.rt.status.audio_frames.load(Ordering::Relaxed);
                    cx.notify();
                })),
            ))
        })
        .when(!ready && !unknown, |d| {
            // 自己带着驱动就直接装（弹系统原生管理员授权框，密码不经过我们）；
            // 没带（没编过）才退回让用户装 BlackHole。
            let have = firevibe_core::audiodriver::bundled().is_some();
            d.child(div().ml(px(6.)).flex_none().child(
                install_btn("install-drv", l.install()).on_click(
                    cx.listener(move |this, _, _, cx| {
                        if !have {
                            let _ = std::process::Command::new("open")
                                .arg("https://existential.audio/blackhole/")
                                .spawn();
                            this.toast(this.l().toast_dl_opened());
                            cx.notify();
                            return;
                        }
                        // 先讲清楚要做什么，再走系统授权
                        this.install_confirm = true;
                        cx.notify();
                    }),
                ),
            ))
        })
    }

    // ── 方案选择 ──
    fn profile_block(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.l();
        let cfg = self.rt.cfg.read();
        let name = cfg.profile().name.clone();
        let n_keys = cfg.profile().actions.len();
        let n_prof = cfg.profiles.len();
        let names: Vec<String> = cfg.profiles.iter().map(|p| p.name.clone()).collect();
        let active = cfg.active;
        drop(cfg);

        let mut block = div()
            .flex()
            .flex_col()
            .relative()
            // 父级 items_start：方案名和下拉箭头只占内容宽度，不铺满整列
            .items_start()
            .child(section_lab(l.profile()).mb(px(1.)))
            .child(
                div()
                    .id("profile-pick")
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .px(px(4.))
                    .pt(px(0.))
                    .pb(px(0.))
                    .ml(px(-4.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(HOVER)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if !this.just_dismissed() {
                            this.profile_open = !this.profile_open;
                            cx.notify();
                        }
                    }))
                    .child(
                        div()
                            .text_size(px(23.))
                            .font_weight(w(640.))
                            .text_color(c(INK))
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .mt(px(4.))
                            .text_color(c(INK3))
                            .child(icon("chevron-down", 16.)),
                    ),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(c(INK3))
                    .mt(px(-1.))
                    .child(SharedString::from(l.profile_meta(n_keys, n_prof))),
            );

        if self.profile_open {
            // 定位是相对整块（block）算的：分组标题 17.25+5 + 方案名行 39.5
            // ≈ 62，再留 4px 间隙
            let mut menu = div()
                .absolute()
                .top(px(66.))
                .left(px(0.))
                .min_w(px(180.))
                .bg(c(SURFACE))
                .border_1()
                .border_color(c(LINE_STRONG))
                .rounded(px(10.))
                .shadow(sh3())
                .p(px(5.))
                .flex()
                .flex_col();
            // 倒序显示：新建的在最上面，最早的那套（空白「默认」）沉到最下面。
            // 数组顺序仍然是创建顺序 —— active 存的是数组下标，别动它。
            for (i, n) in names.into_iter().enumerate().rev() {
                menu = menu.child(
                    div()
                        .id(("prof", i))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .text_color(c(INK))
                        .child(
                            div()
                                .w(px(13.))
                                .text_color(c(ACCENT))
                                .when(i == active, |d| d.child(icon("check", 13.))),
                        )
                        .child(SharedString::from(n))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rt.cfg.write().active = i;
                            this.save(); // save() 顺带刷 HID 映射 + tray 方案名
                            this.profile_open = false;
                            cx.notify();
                        })),
                );
            }
            menu = menu
                .child(hline().my(px(4.)).mx(px(2.)))
                .child(
                    div()
                        .id("prof-rename")
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .text_color(c(INK))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .child(div().text_color(c(INK3)).child(icon("pencil", 13.)))
                        .child(SharedString::from(l.rename()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            let cur = this.rt.cfg.read().profile().name.clone();
                            let input = crate::cards::new_line_input(&cur, window, cx);
                            // 回车直接保存。用组件的 PressEnter 而不是自己听 keydown ——
                            // 中文输入法组字时的 Return 被 macOS 的输入上下文吃掉用来上字，
                            // 压根不会走到按键绑定，所以不会误保存。
                            cx.subscribe(&input, |this, _, ev, cx| {
                                if matches!(ev, gpui_component::input::InputEvent::PressEnter { .. }) {
                                    this.commit_rename(cx);
                                }
                            })
                            .detach();
                            gpui::Focusable::focus_handle(&input, cx).focus(window);
                            this.renaming = Some(input);
                            this.profile_open = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("prof-new")
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .text_color(c(INK))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .child(div().text_color(c(INK3)).child(icon("plus", 13.)))
                        .child(SharedString::from(l.new_profile()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let l = this.l();
                            let mut g = this.rt.cfg.write();
                            // 删过方案后 len+1 可能和现有的撞名，找第一个不重复的编号
                            let name = (g.profiles.len() + 1..)
                                .map(|n| l.new_profile_name(n))
                                .find(|n| !g.profiles.iter().any(|p| &p.name == n))
                                .unwrap();
                            g.add_profile(name); // add_profile 已把 active 指到新项
                            drop(g);
                            this.save();
                            this.profile_open = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("prof-dup")
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .text_color(c(INK))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .child(div().text_color(c(INK3)).child(icon("copy", 13.)))
                        .child(SharedString::from(l.dup_profile()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let l = this.l();
                            let name = {
                                let mut g = this.rt.cfg.write();
                                let i = g.active;
                                let base = l.dup_profile_name(g.profile_name());
                                let name = g.unique_profile_name(&base);
                                g.duplicate_profile(i, name.clone());
                                name
                            };
                            this.save();
                            this.toast(l.toast_profile_duplicated(&name));
                            this.profile_open = false;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("prof-del")
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(9.))
                        .py(px(7.))
                        .rounded(px(7.))
                        .text_size(px(12.5))
                        .text_color(c(INK))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(MENU_HOVER)))
                        .child(div().text_color(c(INK3)).child(icon("delete", 13.)))
                        .child(SharedString::from(l.delete_profile()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let l = this.l();
                            let (removed, name) = {
                                let mut g = this.rt.cfg.write();
                                let i = g.active;
                                let name = g.profile_name().to_string();
                                (g.remove_profile(i), name)
                            };
                            if removed {
                                this.save(); // 顺带重下硬件映射 + 刷 tray
                                firevibe_core::config::bump_profile_gen();
                                this.toast(l.toast_profile_deleted(&name));
                            } else {
                                this.toast(l.toast_last_profile());
                            }
                            this.profile_open = false;
                            cx.notify();
                        })),
                );
            // 同理，方案下拉要压在下面的「自定义操作」标题和卡片之上
            block = block.child(deferred(menu.occlude().on_mouse_down_out(cx.listener(
                |this, _, _, cx| {
                    this.dismiss_menus();
                    cx.notify();
                },
            ))));
        }
        block
    }
}

/// 电量小电池：外框 + 按百分比填充 + 右侧正极
fn battery_gauge(pct: i32) -> impl IntoElement {
    // 外壳 20 宽，边框和内边距各 1.6 —— gpui 是 border-box，
    // 所以能填的只有 20 - 1.6*2 - 1.6*2 = 13.6。
    // 以前按 15.6 算，96% 就撑出 15px 溢出被裁掉，看着和 100% 一模一样。
    const SHELL: f32 = 20.0;
    const EDGE: f32 = 1.6; // 边框宽 = 内边距
    const INNER: f32 = SHELL - EDGE * 4.0;
    let fill = (pct.clamp(0, 100) as f32 / 100.) * INNER;
    let col = if pct <= 15 { ERR } else if pct <= 30 { WARN } else { INK2 };
    div()
        .flex()
        .items_center()
        .gap(px(1.5))
        .child(
            div()
                .w(px(SHELL))
                .h(px(11.))
                .rounded(px(3.))
                .border(px(EDGE))
                .border_color(c(col))
                .p(px(EDGE))
                .child(
                    div()
                        .w(px(fill.max(1.)))
                        .h_full()
                        .rounded(px(1.4))
                        .bg(c(col)),
                ),
        )
        .child(div().w(px(2.2)).h(px(4.5)).rounded(px(1.1)).bg(c(col)))
}

impl FireVibe {
    /// 结束按住测试。多处调用（按钮松手 / 拖出去松手 / 关面板），做成幂等。
    fn stop_testing(&mut self, cx: &mut Context<Self>) {
        if self.testing {
            self.rt.set_talking(false);
            self.testing = false;
            cx.notify();
        }
        if self.dictating {
            let r = self.rt.set_dictating(false);
            self.dictating = false;
            if !r.is_empty() {
                self.toast(r);
            }
            cx.notify();
        }
    }



    /// 电量：HID 那条 `0x03` 报文要等设备主动上报，界面能空很久；
    /// 主动 GetReport 又被 BLE HOGP 拒（0xE00002F0）。所以走 CoreBluetooth
    /// 读标准电池服务 —— 实测能读到，见 core/src/battery.rs 的说明。
    fn poll_battery(&mut self) {
        if let Some(v) = firevibe_core::battery::last() {
            let was = self.rt.status.battery.swap(v, Ordering::Relaxed);
            if was != v {
                let mut g = self.rt.cfg.write();
                if g.settings.last_battery != Some(v) {
                    g.settings.last_battery = Some(v);
                }
                // 电量曲线：只在变化时追加一个点（这个分支本来就只在变化时进）
                let (sn, name) = (self.serial.clone(), self.product.clone());
                g.stats.log_battery(&sn, &name, v);
                let _ = g.save();
                drop(g);
                eprintln!("[batt] 蓝牙读到 {v}%");
            }
        }
    }

    /// 录快捷键：从 tap 会话里取结果。
    ///
    /// 走 tap 是因为被别的软件占用的组合键根本到不了窗口。tap 在录制期间还会
    /// 把那次按键吞掉，否则录「已占用的组合」会顺带把那个软件唤起来。
    fn poll_hotkey_grab(&mut self) {
        let Some(d) = &mut self.dialog else { return };
        let Some(g) = &d.grab else { return };
        if let Some(got) = g.take() {
            if got.key == "escape" {
                d.recording = false;
                d.grab = None;
                return;
            }
            d.key = got.key;
            d.mods = got.mods;
            d.recording = false;
            d.grab = None;
        } else if g.timed_out() {
            // 超时收摊 —— 别让 tap 一直吞用户的按键
            d.recording = false;
            d.grab = None;
        }
    }

    /// 提交方案改名。按钮和回车共用同一条路径。
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let name = self
            .renaming
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();
        if name.is_empty() {
            self.toast(self.l().toast_name_empty());
            return;
        }
        let ok = {
            let mut g = self.rt.cfg.write();
            let i = g.active;
            g.rename_profile(i, &name)
        };
        if !ok {
            self.toast(self.l().toast_profile_name_taken());
            return;
        }
        self.save();
        firevibe_core::config::bump_profile_gen();
        self.renaming = None;
        cx.notify();
    }

    /// 方案改名
    fn rename_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(input) = self.renaming.clone() else {
            return div().into_any_element();
        };
        let l = self.l();
        crate::cards::overlay()
            .child(
                div()
                    .id("rn")
                    .w(px(360.))
                    .bg(c(SURFACE))
                    .border_1()
                    .border_color(c(LINE))
                    .rounded(px(14.))
                    .shadow(sh3())
                    .px(px(20.))
                    .py(px(18.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(w(640.))
                            .child(l.rename_title()),
                    )
                    .child(gpui_component::input::Input::new(&input))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(mini2("rn-no", l.cancel()).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.renaming = None;
                                    cx.notify();
                                },
                            )))
                            .child(primary_btn("rn-ok", l.save()).on_click(cx.listener(
                                |this, _, _, cx| this.commit_rename(cx),
                            ))),
                    ),
            )
            .into_any_element()
    }

    /// 装虚拟声卡前的说明。系统授权框只有一句「osascript wants to make changes」，
    /// 什么都不解释就要密码是不合格的，先说清这是什么、为什么要装。
    /// 首次引导：配对 → 权限 → 装声卡，一次讲清，带路径和一键跳转。
    fn onboarding_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let card_ready = self.loopback.is_ready();
        let paired = self.connected();
        let l = self.l();

        // 一步 = 彩色图标块 + 标题/说明 + 右侧（完成徽章 或 操作按钮）
        fn step(
            ic: &'static str,
            badge: (u32, u32, u32),
            title: &str,
            desc: &str,
            // 需要逐步照做的（配对那步），空数组就只显示 desc
            steps: &[&'static str],
            ready_label: &'static str,
            done: bool,
            action: Option<gpui::AnyElement>,
            last: bool,
        ) -> gpui::AnyElement {
            let right: gpui::AnyElement = if done {
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .flex_none()
                    .text_color(c(OK))
                    .text_size(px(11.5))
                    .font_weight(w(560.))
                    .child(icon("circle-check", 14.))
                    .child(SharedString::from(ready_label))
                    .into_any_element()
            } else if let Some(a) = action {
                a
            } else {
                div().into_any_element()
            };
            div()
                .flex()
                .items_center()
                .gap(px(13.))
                .px(px(16.))
                .py(px(14.))
                .when(!last, |d| d.border_b_1().border_color(c(LINE_SOFT)))
                .child(
                    div()
                        .size(px(34.))
                        .flex_none()
                        .rounded(px(9.))
                        .bg(grad(160., badge.0, badge.1))
                        .text_color(c(badge.2))
                        .shadow(sh1())
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(ic, 17.)),
                )
                .child(
                    div()
                        .max_w(px(340.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .line_height(relative(1.5))
                        .child(div().text_size(px(13.5)).font_weight(w(600.)).text_color(c(INK)).child(SharedString::from(title.to_string())))
                        .child(div().text_size(px(12.)).text_color(c(INK2)).child(SharedString::from(desc.to_string())))
                        .when(!steps.is_empty(), |d| {
                            d.child(div().mt(px(3.)).flex().flex_col().gap(px(3.)).children(
                                steps.iter().enumerate().map(|(i, line)| {
                                    div()
                                        .flex()
                                        .items_start()
                                        .gap(px(7.))
                                        .child(
                                            div()
                                                .flex_none()
                                                .size(px(15.))
                                                .rounded(px(7.5))
                                                .bg(c(LINE))
                                                .text_size(px(9.5))
                                                .font_weight(w(700.))
                                                .text_color(c(INK2))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(SharedString::from((i + 1).to_string())),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(c(INK2))
                                                .child(SharedString::from(line.to_string())),
                                        )
                                }),
                            ))
                        }),
                )
                // 弹性空白把右侧动作推到最右，文案不至于贴着按钮
                .child(div().flex_1().min_w(px(24.)))
                .child(div().flex_none().child(right))
                .into_any_element()
        }

        let open_url = |id: &'static str, label: &'static str, url: &'static str, cx: &mut Context<Self>| {
            mini2(id, label).on_click(cx.listener(move |_, _, _, _| {
                let _ = std::process::Command::new("open").arg(url).spawn();
            })).into_any_element()
        };

        crate::cards::overlay().child(
            div()
                .id("onb")
                .w(px(600.))
                .bg(c(SURFACE))
                .border_1()
                .border_color(c(LINE))
                .rounded(px(16.))
                .shadow(sh3())
                .flex()
                .flex_col()
                // 头部
                .child(
                    div()
                        .px(px(22.))
                        .pt(px(22.))
                        .pb(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(div().text_size(px(18.)).font_weight(w(680.)).text_color(c(INK)).child(l.onb_title()))
                        .child(div().text_size(px(12.5)).text_color(c(INK2)).line_height(relative(1.5)).child(l.onb_subtitle())),
                )
                // 步骤列表（带边框分组）
                .child(
                    div()
                        .mx(px(22.))
                        .rounded(px(12.))
                        .border_1()
                        .border_color(c(LINE))
                        .bg(c(CODE_BG))
                        .overflow_hidden()
                        .child(step(
                            "tv", BADGE_DEFAULT,
                            l.onb_pair(),
                            l.onb_pair_desc(),
                            &l.onb_pair_steps(),
                            l.onb_ready(),
                            paired,
                            Some(open_url("onb-bt", l.onb_open_bt(), "x-apple.systempreferences:com.apple.preference.security?Privacy_Bluetooth", cx)),
                            false,
                        ))
                        // ⚠️ 这里引导的是**辅助功能**，不是「输入监控」。
                        // 辅助功能是更高一级的权限，拿到之后 `IOHIDCheckAccess(ListenEvent)`
                        // 就返回「已授权」——所以读 HID 报文也靠它，用户的输入监控列表里
                        // 根本不需要有 FireVibe（实测：列表里没有它，app 照常工作）。
                        // 而合成按键（映射按键、给第三方语音工具发快捷键）本来就只有它能做。
                        // 完成状态用 `inj.available()`（AXIsProcessTrusted）真实反映 ——
                        // 以前这里写死 false，勾上了也永远不打勾。
                        .child(step(
                            "keyboard", BADGE_DEFAULT,
                            &l.onb_im(),
                            &l.onb_im_desc(),
                            &[],
                            l.onb_ready(),
                            self.rt.inj.available(),
                            Some(open_url("onb-im", l.onb_open_settings(), "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility", cx)),
                            false,
                        ))
                        .child(step(
                            "mic", BADGE_DEFAULT,
                            l.onb_card(),
                            l.onb_card_desc(),
                            &[],
                            l.onb_ready(),
                            card_ready,
                            Some(
                                primary_btn("onb-inst", l.install()).on_click(cx.listener(|this, _, _, cx| {
                                    match firevibe_core::audiodriver::install() {
                                        Ok(()) => {
                                            this.rt.cfg.write().voice.device = firevibe_core::audiodriver::DEVICE_NAME.into();
                                            this.save();
                                            this.loopback = firevibe_core::voice::LoopbackStatus::Unknown;
                                            this.loopback_at = Instant::now() - Duration::from_secs(10);
                                            this.toast(this.l().toast_card_installed());
                                        }
                                        Err(e) => { let m = this.l().toast_install_failed(&e.to_string()); this.toast(m); }
                                    }
                                    cx.notify();
                                })).into_any_element(),
                            ),
                            false,
                        ))
                        .child(step(
                            "battery-full", BADGE_DEFAULT,
                            l.onb_bt(),
                            l.onb_bt_desc(),
                            &[],
                            l.onb_ready(),
                            false,
                            None,
                            true,
                        )),
                )
                // 底部
                .child(
                    div()
                        .px(px(22.))
                        .py(px(16.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_size(px(11.5)).text_color(c(INK3)).child(l.onb_footer()))
                        .child(primary_btn("onb-done", l.onb_start()).on_click(cx.listener(|this, _, _, cx| {
                            this.onboarding = false;
                            this.rt.cfg.write().settings.onboarded = true;
                            this.save();
                            cx.notify();
                        }))),
                ),
        )
    }

    fn install_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dev = firevibe_core::audiodriver::DEVICE_NAME;
        let l = self.l();
        crate::cards::overlay().child(
            div()
                .id("inst")
                .w(px(440.))
                .bg(c(SURFACE))
                .border_1()
                .border_color(c(LINE))
                .rounded(px(14.))
                .shadow(sh3())
                .px(px(20.))
                .py(px(18.))
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .text_size(px(15.5))
                        .font_weight(w(640.))
                        .child(SharedString::from(l.install_title(dev))),
                )
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(c(INK2))
                        .line_height(relative(1.6))
                        .child(l.install_body()),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(mini2("inst-no", l.cancel()).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.install_confirm = false;
                                cx.notify();
                            },
                        )))
                        .child(primary_btn("inst-go", l.install_continue()).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.install_confirm = false;
                                match firevibe_core::audiodriver::install() {
                                    Ok(()) => {
                                        this.rt.cfg.write().voice.device =
                                            firevibe_core::audiodriver::DEVICE_NAME.into();
                                        this.save();
                                        this.loopback =
                                            firevibe_core::voice::LoopbackStatus::Unknown;
                                        this.loopback_at =
                                            Instant::now() - Duration::from_secs(10);
                                        this.toast(this.l().toast_installed_hint(firevibe_core::audiodriver::DEVICE_NAME));
                                    }
                                    Err(e) => { let m = this.l().toast_install_failed(&e.to_string()); this.toast(m); }
                                }
                                cx.notify();
                            },
                        ))),
                ),
        )
    }

    fn voice_test_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lvl = self.rt.level();
        let frames = self.rt.status.audio_frames.load(Ordering::Relaxed) - self.test_frames0;
        let mic_on = self.rt.status.mic_on.load(Ordering::Relaxed);
        let l = self.l();
        let cur_in = self
            .audio_cur
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "—".into());
        let want = self.rt.cfg.read().voice.device.to_lowercase();
        let on_loopback = cur_in.to_lowercase().contains(&want);
        let ready = self.loopback.is_ready();
        let dicting = self.rt.dictating.lock().is_some();

        // 电平条：24 格
        // lvl 是 0..1 的电平表刻度（core::voice::meter_norm），24 格直接铺
        let bars = (lvl * 24.0).round().min(24.0) as usize;
        let mut meter = div().flex().gap(px(3.)).h(px(28.)).items_end();
        for i in 0..24 {
            let lit = i < bars;
            let h = 8. + (i as f32 / 23.) * 20.;
            meter = meter.child(
                div()
                    .w(px(9.))
                    .h(px(h))
                    .rounded(px(2.))
                    .bg(if !lit {
                        c(LINE)
                    } else if i > 19 {
                        c(ERR)
                    } else if i > 15 {
                        c(WARN)
                    } else {
                        c(OK)
                    }),
            );
        }

        crate::cards::overlay()
            .child(
                div()
                    .id("vt")
                    .w(px(460.))
                    .bg(c(SURFACE))
                    .border_1()
                    .border_color(c(LINE))
                    .rounded(px(14.))
                    .shadow(sh3())
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(12.))
                            .px(px(18.))
                            .pt(px(16.))
                            .pb(px(14.))
                            .child(
                                div()
                                    .flex_1()
                                    .child(
                                        div()
                                            .text_size(px(15.))
                                            .font_weight(w(620.))
                                            .child(l.vt_title()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(c(INK3))
                                            .mt(px(3.))
                                            .child(l.vt_hint()),
                                    ),
                            )
                            .child(icon_btn_sm("vt-x", "close").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.stop_testing(cx); // 按住送流和按住听写都收掉
                                    this.voice_test = false;
                                    cx.notify();
                                },
                            ))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(14.))
                            .px(px(18.))
                            .pb(px(18.))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.))
                                    .child(field_lab(l.vt_level()))
                                    .child(meter)
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(c(INK3))
                                            .child(SharedString::from(l.vt_level_line(lvl, frames, mic_on))),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(field_lab(l.vt_default_input()))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .font_weight(w(560.))
                                            .text_color(if on_loopback { c(ACCENT_INK) } else { c(INK) })
                                            .child(SharedString::from(cur_in)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(if on_loopback { c(INK3) } else { c(WARN) })
                                            .child(if on_loopback {
                                                l.vt_caption_on()
                                            } else {
                                                l.vt_caption_off()
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("vt-hold")
                                    .h(px(46.))
                                    .rounded(px(10.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(7.))
                                    .cursor_pointer()
                                    .when(!ready, |d| d.opacity(0.5))
                                    .bg(if self.testing { c(ACCENT) } else { c(ACCENT_SOFT) })
                                    .text_color(if self.testing { c(SURFACE) } else { c(ACCENT_INK) })
                                    .font_weight(w(600.))
                                    .child(icon("mic", 16.))
                                    .child(SharedString::from(if self.testing {
                                        l.vt_recording()
                                    } else {
                                        l.vt_hold_talk()
                                    }))
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            if !this.loopback.is_ready() {
                                                this.toast(this.l().toast_card_not_ready());
                                                return;
                                            }
                                            this.test_frames0 = this
                                                .rt
                                                .status
                                                .audio_frames
                                                .load(Ordering::Relaxed);
                                            if this.rt.set_talking(true) {
                                                this.testing = true;
                                            } else {
                                                this.toast(this.l().toast_link_not_ready());
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    // 松手必须挂在按钮自己身上 —— 面板遮罩带 occlude()，
                                    // root 上的 on_mouse_up 收不到；再加一个 _out
                                    // 兜住「按住后拖出按钮才松手」。
                                    .on_mouse_up(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.stop_testing(cx);
                                        }),
                                    )
                                    .on_mouse_up_out(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.stop_testing(cx);
                                        }),
                                    ),
                            )
                            // 听写走的是另一条路：不过虚拟声卡，直接把遥控器的 PCM
                            // 攒下来交给系统识别。放这里是为了不配遥控器也能验证。
                            .child(
                                div()
                                    .id("vt-dict")
                                    .h(px(46.))
                                    .rounded(px(10.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(7.))
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(c(LINE))
                                    .bg(if dicting { c(OK) } else { c(SURFACE) })
                                    .text_color(if dicting { c(SURFACE) } else { c(INK) })
                                    .font_weight(w(600.))
                                    .child(icon("case-sensitive", 16.))
                                    .child(SharedString::from(if dicting {
                                        l.vt_dictating()
                                    } else {
                                        l.vt_hold_dictate()
                                    }))
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            let r = this.rt.set_dictating(true);
                                            if r != "开始听写" {
                                                this.toast(r);
                                            }
                                            cx.notify();
                                        }),
                                    )
                                    .on_mouse_up(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            let _ = this.rt.set_dictating(false);
                                            cx.notify();
                                        }),
                                    )
                                    .on_mouse_up_out(
                                        gpui::MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            let _ = this.rt.set_dictating(false);
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .when_some(self.last_stt.clone(), |d, t| {
                                d.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(4.))
                                        .child(field_lab(l.vt_result()))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(c(INK))
                                                .child(SharedString::from(t)),
                                        ),
                                )
                            }),
                    ),
            )
    }
}

impl Render for FireVibe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.consume_boot(window, cx);
        // 顶栏与左侧遥控栏都固定不滑，只有右侧那列滚 —— 遥控栏自己也带滚动，
        // 但只在窗口矮到装不下它时才起作用。
        let body: gpui::AnyElement = match self.screen {
            Screen::Stats => div()
                .id("stats-scroll")
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .px(px(32.))
                .pb(px(48.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(720.))
                        .flex_none()
                        .child(self.stats_page(cx)),
                )
                .into_any_element(),
            Screen::Settings => div()
                .id("set-scroll")
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .items_center()
                .px(px(32.))
                .pb(px(48.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(620.))
                        .flex_none()
                        .child(self.settings_page(cx)),
                )
                .into_any_element(),
            Screen::Main => div()
                .flex_1()
                .w_full()
                .min_h(px(0.))
                .flex()
                .justify_center()
                .px(px(32.))
                .child(
                    div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_W))
                        .flex()
                        .flex_col()
                        .min_h(px(0.))
                        // 顶栏固定
                        .child(self.header(cx))
                        .child(
                            div()
                                .flex_1()
                                .min_h(px(0.))
                                .flex()
                                .gap(px(32.))
                                // 左：遥控器。固定不动，装不下才自己滑一点
                                .child(
                                    div()
                                        .id("left-col")
                                        .w(px(COL_LEFT_W))
                                        .flex_none()
                                        .min_h(px(0.))
                                        .overflow_y_scroll()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(12.))
                                        .pt(px(34.))
                                        .pb(px(24.))
                                        .child(self.remote(cx))
                                        .child(
                                            div()
                                                .w(px(220.))
                                                .flex_none()
                                                .text_size(px(11.))
                                                .text_color(c(INK3))
                                                .text_center()
                                                .line_height(relative(1.55))
                                                .child(SharedString::from(self.l().remote_hint())),
                                        )
                                        .child(
                                            mini2_ico("go-stats", "chart-pie", self.l().stats_title())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.screen = Screen::Stats;
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                // 右：状态 / 方案 / 操作，这一列才滚
                                .child(
                                    div()
                                        .id("right-col")
                                        .flex_1()
                                        .min_w(px(0.))
                                        .min_h(px(0.))
                                        .overflow_y_scroll()
                                        .flex()
                                        .flex_col()
                                        .gap(px(22.))
                                        .pb(px(48.))
                                        .child(self.status_row(cx))
                                        .child(self.profile_block(cx))
                                        .child(self.action_section(cx)),
                                ),
                        ),
                )
                .into_any_element(),
        };

        let mut root = div()
            .id("root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            // 在窗口任意位置松手都要解除按下态 —— 否则按住拖出按钮再松开就卡住了
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    let mut dirty = this.mouse_down.take().is_some();
                    if this.testing || this.dictating {
                        this.stop_testing(cx);
                        dirty = true;
                    }
                    if dirty {
                        cx.notify();
                    }
                }),
            )
            .bg(c(BG))
            .text_color(c(INK))
            .text_size(px(14.))
            // gpui 默认行高是 φ(1.618)，设计稿是 CSS 的 1.5 —— 不改会一路累积
            // 垂直漂移（实测右栏比设计稿低 24px）
            .line_height(relative(1.5))
            // 顶部这条只管拖窗：红绿灯浮在这里。放在滚动区外面，往下滚也还能拖。
            .child(
                div()
                    .id("titlebar")
                    .w_full()
                    .h(px(TOPBAR_H))
                    .flex_none()
                    .window_control_area(gpui::WindowControlArea::Drag),
            )
            .child(body);

        if self.onboarding {
            root = root.child(self.onboarding_panel(cx));
        }
        if self.renaming.is_some() {
            root = root.child(self.rename_panel(cx));
        }
        if self.install_confirm {
            root = root.child(self.install_panel(cx));
        }
        if self.pairing {
            root = root.child(self.pair_panel(cx));
        }
        if self.voice_test {
            root = root.child(self.voice_test_panel(cx));
        }
        if self.dialog.is_some() {
            root = root.child(self.edit_dialog(cx));
        }
        if self.adding {
            root = root.child(self.add_panel(cx));
        }
        if let Some((msg, _)) = &self.toast {
            root = root.child(
                div()
                    .absolute()
                    .bottom(px(22.))
                    .left(px(0.))
                    .right(px(0.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .max_w(px(520.))
                            .px(px(14.))
                            .py(px(9.))
                            .rounded(px(10.))
                            .bg(c(INK))
                            .text_color(c(SURFACE))
                            .text_size(px(12.5))
                            .shadow(sh3())
                            .child(SharedString::from(msg.clone())),
                    ),
            );
        }
        root
    }
}

fn main() {
    // ⚠️ 必须是第一件事：崩溃/强杀过之后，macOS 会在处理 open event 时弹
    // 「要恢复窗口吗」的模态框，把主线程卡死在 runModal 上（进程活着但什么都不干）。
    // 放晚一点就永远跑不到这行 —— 详见 tray::disable_window_restore 的说明。
    firevibe_core::tray::disable_window_restore();
    // ⚠️ 同样必须趁早：hidapi 的全局 manager 会绑死在「第一个调用它的线程」的
    // run loop 上，落到临时线程上的话，那个线程一结束 manager 就指向一个死 run loop，
    // 之后设备一出现就 PAC 崩溃。详见 device::warm_up_hid_api。
    firevibe_core::device::warm_up_hid_api();
    // 被信号杀掉时也要清掉 HID 设备层映射。
    //
    // `cx.on_app_quit` 只在 AppKit 走正常退出流程时跑；`kill`（SIGTERM）、
    // 终端里 Ctrl-C、注销时的 SIGHUP 都绕过它，映射就留在系统里 —— 遥控器那颗
    // 麦克风键会一直是右⌥：app 明明没开，按一下第三方语音工具照样被唤起，
    // 而没人往虚拟声卡里灌音频、也没人切默认输入，于是「能触发、但没有声音」。
    // SIGKILL 拦不住，但那三个能拦。
    //
    // ⚠️ 处理器里**只写一个原子量**：`hidremap::clear()` 要起子进程、分配内存、拿 stdio 锁，
    // 都不是 async-signal-safe 的 —— 信号恰好落在持有分配器锁时会死锁而不是退出。
    // 真正的收尾交给一条专门的线程：它看到标志就跑完整的 `Runtime::stop()`
    //（清映射、还原默认输入、关麦、拆 sink），再退出。
    #[cfg(unix)]
    unsafe {
        extern "C" fn on_term(sig: i32) {
            TERM_SIG.store(sig, std::sync::atomic::Ordering::SeqCst);
        }
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(sig, on_term as *const () as libc::sighandler_t);
        }
        std::thread::Builder::new()
            .name("firevibe-term".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_millis(50));
                let sig = TERM_SIG.load(std::sync::atomic::Ordering::SeqCst);
                if sig != 0 {
                    match SIG_RT.get() {
                        Some(rt) => rt.stop(),
                        None => firevibe_core::hidremap::clear(),
                    }
                    std::process::exit(128 + sig);
                }
            })
            .ok();
    }
    // 「开机启动」的 plist 里写死的是启用那一刻的 exe 路径：app 挪过位置 / 升级后登录时
    // 会静默起不来，而开关看着还是开的。启动时对一下，不一致就重写。
    if firevibe_core::autostart::refresh_if_stale() {
        eprintln!("[firevibe] 开机启动项指向的路径已过期，已重写");
    }
    let app = Application::new().with_assets(assets::Assets);
    // 从 Finder 再次打开应用时重新唤出窗口，并恢复普通应用的 Dock 图标。
    app.on_reopen(|cx| {
        firevibe_core::tray::show_from_tray();
        cx.activate(true);
    });
    app.run(|cx: &mut App| {
        gpui_component::init(cx);
        // HID 设备层映射是**进程外的系统状态** —— 我们退出了它还在，
        // 遥控器那颗键会一直是修饰键。退出时必须清掉。
        cx.on_app_quit(|_| {
            firevibe_core::hidremap::clear();
            async {}
        })
        .detach();

        // 应用菜单 + 退出 —— 之前顶部菜单栏空的、Cmd-Q 没绑，关窗又改成隐藏，
        // 结果 app 彻底退不掉。这里补一个 FireVibe 菜单，含「退出」并绑 Cmd-Q。
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.bind_keys([gpui::KeyBinding::new("cmd-q", Quit, None)]);
        let boot_lang = firevibe_core::config::Config::load().settings.lang;
        set_app_menus(i18n::L(boot_lang), cx);

        gpui_component::Theme::change(gpui_component::ThemeMode::Light, None, cx);
        // 输入框聚焦时的边框走 theme.ring，默认是近黑色，一圈粗黑边太重。
        // 换成我们的强调色，和别处的选中态一致。
        gpui_component::Theme::global_mut(cx).ring = c(ACCENT).into();

        // 补齐 macOS 那套 emacs 光标快捷键。gpui-component 只绑了 ctrl-a/ctrl-e
        //（行首行尾），而 **ctrl-f 被它绑成了代码编辑器的搜索**，所以按下去光标不动；
        // ctrl-b/n/p/d/k 压根没绑。系统里这些是 AppKit 提供的默认行为，
        // gpui 不会转交给它，只能自己补。后注册的绑定优先，所以能盖掉 Search。
        {
            use gpui::KeyBinding;
            use gpui_component::input::{
                Delete, DeleteToEndOfLine, MoveDown, MoveLeft, MoveRight, MoveUp,
            };
            const IN: Option<&str> = Some("Input");
            cx.bind_keys([
                KeyBinding::new("ctrl-f", MoveRight, IN),
                KeyBinding::new("ctrl-b", MoveLeft, IN),
                KeyBinding::new("ctrl-n", MoveDown, IN),
                KeyBinding::new("ctrl-p", MoveUp, IN),
                KeyBinding::new("ctrl-d", Delete, IN),
                KeyBinding::new("ctrl-k", DeleteToEndOfLine, IN),
            ]);
        }
        // 自检时可以用 FIREVIBE_WIN=1100x1400 把窗口撑高，一次截全长页面
        let (ww, wh) = std::env::var("FIREVIBE_WIN")
            .ok()
            .and_then(|v| {
                let (a, b) = v.split_once('x')?;
                Some((a.trim().parse::<f32>().ok()?, b.trim().parse::<f32>().ok()?))
            })
            .unwrap_or((1100., 820.));
        let bounds = Bounds::centered(None, size(px(ww), px(wh)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // 系统标题栏整条隐掉，内容直接顶到窗口边；红绿灯浮在我们自己
                // 画的那条顶栏上，并按顶栏高度垂直居中 —— 现在 macOS 应用的标配长相。
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("FireVibe".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(gpui::point(px(19.), px(TOPBAR_H / 2. - 6.))),
                }),
                window_min_size: Some(size(px(880.), px(560.))),
                ..Default::default()
            },
            |window, cx| {
                // 点红叉 = 隐藏到后台，**不**走 GPUI 默认关闭 —— 默认会 drop 掉最后一个
                // 窗口，触发主线程死循环（关窗后卡死、要 force quit 的根因）。返回 false
                // 阻止关闭，改为纯菜单栏模式：隐藏窗口和 Dock 图标，只保留 tray。
                // tray 的“显示窗口”会恢复窗口与 Dock；Cmd-Q 才真正退出
                //（退出会跑 on_app_quit 清掉 hidremap）。
                window.on_window_should_close(cx, |_window, _cx| {
                    firevibe_core::tray::hide_to_tray();
                    false
                });
                let view = cx.new(FireVibe::new);
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .unwrap();
        cx.activate(true);
        // 右上角菜单栏状态项（图标 + 显示/退出菜单）—— 关窗隐藏后也能从这里操作
        let tl = i18n::L(boot_lang);
        firevibe_core::tray::install(
            include_bytes!("../assets/tray/tray@2x.png"),
            tl.tray_show(),
            tl.tray_quit(),
            tl.tray_profiles(),
        );
        // 让窗口背景可拖（含整个 header）—— gpui 的 window_control_area/start_window_move
        // 在 mac 上是空实现，只能靠 NSWindow.movableByWindowBackground。
        firevibe_core::tray::make_windows_draggable();
    });
}
