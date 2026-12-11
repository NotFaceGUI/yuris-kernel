//! `yu-host-desktop` · 原生桌面宿主(Windows 先行)。
//!
//! # 定位
//!
//! 窗口 = winit 0.30;游戏帧仍由 `yu_engine::Engine`(wgpu 30 / soft)产出;
//! 本 crate 只做「窗口 + surface 上屏 + 输入转发 + egui 调试面板 + cpal
//! 音频输出」(`sound_device` 实现 `yu_engine::engine::AudioOut` 端口)。
//! 渲染语义、VM、音频状态机都不在这里。
//!
//! 入口在 `yu-cli --mode desktop`(2026-10-25 架构 v2:H3,独立
//! `yu-desktop` exe 已退役);本 crate 只剩 lib。
//!
//! # 上屏路径
//!
//! 当前版本复用 `Engine::tick_realtime()` 的 RGBA 读回帧,上传到一张
//! `Rgba8Unorm` 纹理后全屏 blit 到窗口 surface。GPU 设备与 engine 的
//! `WgpuRenderer` **共用同一个 instance/device/queue**(见 `Engine::wgpu_renderer`),
//! 因此不存在第二个 GPU 设备。
//!
//! 下一阶段会把最后的显示缩放 pass 直接写 surface(去掉 CPU readback),
//! 本 crate 的 `Presenter` 就是那个接入点。
//!
//! # 输入
//!
//! winit 事件 → `Engine::set_input` / `set_cursor`;键名与
//! `crates/yu-rt/data/button-code-abi.tsv` 一致(`KEY_ENTER` / `KEY_BS` / `MOUSE_L` …)。
//! egui 消费事件或需要键盘/指针时,不再转发给引擎。
//!
//! # 调试 UI
//!
//! F1 开关 egui 面板;`--debug-ui` 启动即开。面板只读 `Engine` 的公开报告,
//! 不改变引擎状态(除 Restart 按钮)。

#![allow(clippy::result_large_err)]

pub mod diagnostics;
pub mod panic_guard;
pub mod registry;
pub mod script;
pub mod sound_device;
pub mod stepper;
pub mod ui;

pub use sound_device::SoundSink;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use egui_wgpu::ScreenDescriptor;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalSize};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{CursorIcon, Fullscreen, Window, WindowId};

use yu_render_core::Surface;
use yu_engine::engine::Engine;
use yu_engine::identity::IconImage;
use yu_platform_input::{
    cursor_shape, cursor_visible, key_button, mouse_activity_reactive, wheel_button, CursorClock,
    CursorShape, MouseActivity, PointerButton,
};

use crate::diagnostics::DiagnosticsHost;
use crate::panic_guard::{CloseAction, Phase};
use crate::script::{ScriptAction, ScriptRunner};

// 宿主日志:与 `yu_log::console` 统一格式合流(Q1 复审,主人 2026-10-25
// 指出的「未对齐格式」即本处)。宏看不到 self,经进程级**注入槽**取
// `run()` 安装的 ConsoleHandle;未安装(极早期/嵌入/测试)退化为纯
// `[host] …` stderr 行——凡宿主行必带频道。A3 注:这是宿主运维层元数据
// 槽(同 `console::STARTED`/`build_info` 一类),内核语义不读取。
static HOST_CONSOLE: OnceLock<yu_log::console::ConsoleHandle> = OnceLock::new();

/// 宿主启动时安装统一控制台(`run()` 最先调用;重复安装是温和 no-op)。
pub fn install_host_console(handle: yu_log::console::ConsoleHandle) {
    let _ = HOST_CONSOLE.set(handle);
}

fn host_emit(level: yu_log::console::HostLevel, message: String) {
    match HOST_CONSOLE.get() {
        Some(console) => console.emit_host(level, "host", &message),
        None => yu_engine::output::error(format!("[host] {message}")),
    }
}

/// 生命周期/进度行(Info,绿)。
macro_rules! host_line {
    ($($arg:tt)*) => { host_emit(yu_log::console::HostLevel::Info, format!($($arg)*)) };
}
/// 注意/警告行(Warn,黄)。
macro_rules! host_error {
    ($($arg:tt)*) => { host_emit(yu_log::console::HostLevel::Warn, format!($($arg)*)) };
}
/// 致命/冻结行(Error,红):fail()、panic 冻结等不可继续场景。
macro_rules! host_fatal {
    ($($arg:tt)*) => { host_emit(yu_log::console::HostLevel::Error, format!($($arg)*)) };
}
/// 最低档行(Verbose,暗灰):**只在 `--log-level verbose` 显示**。
/// 周期性能采样这类「正常但值得留痕」的进度事实走这里 —— 默认输出
/// 不该每 60 帧刷一行帧耗时。
macro_rules! host_verbose {
    ($($arg:tt)*) => { host_emit(yu_log::console::HostLevel::Verbose, format!($($arg)*)) };
}

/// 退出摘要的 severity 排序(越小越先):先看要动作的,再看跟踪。
fn severity_rank(severity: yu_log::Severity) -> u8 {
    match severity {
        yu_log::Severity::Fatal => 0,
        yu_log::Severity::Unimplemented => 1,
        yu_log::Severity::Recoverable => 2,
        yu_log::Severity::Info => 3,
        yu_log::Severity::Verbose => 4,
    }
}

/// Windows 定时器粒度(实测:P1 固定节拍已改为 `next_frame += 1/fps`,
/// 但 600 帧仍只有 ~41fps;`--fps 1000` 同样 ~42fps ⇒ 不是 work+睡眠
/// 串行,而是 `ControlFlow::WaitUntil` 的等待被系统 15.6ms 粒度放大)。
/// 游戏/图形宿主按惯例升到 1ms;离开作用域恢复进程原设置。
#[cfg(windows)]
mod timer_resolution {
    use super::TIMER_PERIOD_MS;

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(period: u32) -> u32;
        fn timeEndPeriod(period: u32) -> u32;
    }

    pub struct Guard {
        active: bool,
    }

    pub fn raise() -> Guard {
        // SAFETY: winmm 的成对调用;period=1 是文档化取值。
        let active = unsafe { timeBeginPeriod(TIMER_PERIOD_MS) } == 0;
        Guard { active }
    }

    pub fn active(guard: &Guard) -> bool {
        guard.active
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            if self.active {
                // SAFETY: 与 raise() 的 timeBeginPeriod(TIMER_PERIOD_MS) 配对。
                unsafe {
                    timeEndPeriod(TIMER_PERIOD_MS);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod timer_resolution {
    pub struct Guard;

    pub fn raise() -> Guard {
        Guard
    }

    pub fn active(_guard: &Guard) -> bool {
        false
    }
}

/// Windows 定时器粒度(ms)。实测默认 15.6ms 把 60Hz 压到 ~41fps;
/// 见 `timer_resolution` 的注释与 `docs/perf-report.md`。
#[cfg_attr(not(windows), allow(dead_code))]
const TIMER_PERIOD_MS: u32 = 1;
/// `WaitUntil` 的提前唤醒量(微秒)。实测 Windows 唤醒比截止时间晚
/// ~0.3ms;提前 0.8ms 让工作落在截止时间上(58.8→59.1fps)。
const WAIT_LEAD_US: u64 = 800;
/// 逐帧统计保留上限(约 55 分钟@60fps)。
const FRAME_STATS_CAP: usize = 200_000;
/// FPS 统计窗口(墙钟):最近 1 秒内**实际呈现**的宿主帧数。
const FPS_WINDOW: Duration = Duration::from_secs(1);
/// 帧时间戳保留时长(窗口的 2 倍,给窗口过滤留余量)。
const FPS_STAMP_KEEP: Duration = Duration::from_secs(2);
/// 未结算输入事件上限(异常情况下也不无界增长)。
const PENDING_INPUT_CAP: usize = 4096;
/// 输入延迟样本上限(超出丢弃前一半)。
const INPUT_LATENCY_CAP: usize = 8192;

/// 一帧节奏样本(`--frame-stats` / 退出摘要)。
/// winit `KeyCode` → 物理键名(与 `format!("{code:?}")` 的输出逐字一致)。
///
/// 直接 match 消除每次键盘事件的格式化分配(#73)。`KeyCode` 是
/// `#[non_exhaustive]`,未来新增变体回落到 `Debug`,协议不变。
fn key_code_name(code: KeyCode) -> std::borrow::Cow<'static, str> {
    let name = match code {
        KeyCode::Backquote => "Backquote",
        KeyCode::Backslash => "Backslash",
        KeyCode::BracketLeft => "BracketLeft",
        KeyCode::BracketRight => "BracketRight",
        KeyCode::Comma => "Comma",
        KeyCode::Digit0 => "Digit0",
        KeyCode::Digit1 => "Digit1",
        KeyCode::Digit2 => "Digit2",
        KeyCode::Digit3 => "Digit3",
        KeyCode::Digit4 => "Digit4",
        KeyCode::Digit5 => "Digit5",
        KeyCode::Digit6 => "Digit6",
        KeyCode::Digit7 => "Digit7",
        KeyCode::Digit8 => "Digit8",
        KeyCode::Digit9 => "Digit9",
        KeyCode::Equal => "Equal",
        KeyCode::IntlBackslash => "IntlBackslash",
        KeyCode::IntlRo => "IntlRo",
        KeyCode::IntlYen => "IntlYen",
        KeyCode::KeyA => "KeyA",
        KeyCode::KeyB => "KeyB",
        KeyCode::KeyC => "KeyC",
        KeyCode::KeyD => "KeyD",
        KeyCode::KeyE => "KeyE",
        KeyCode::KeyF => "KeyF",
        KeyCode::KeyG => "KeyG",
        KeyCode::KeyH => "KeyH",
        KeyCode::KeyI => "KeyI",
        KeyCode::KeyJ => "KeyJ",
        KeyCode::KeyK => "KeyK",
        KeyCode::KeyL => "KeyL",
        KeyCode::KeyM => "KeyM",
        KeyCode::KeyN => "KeyN",
        KeyCode::KeyO => "KeyO",
        KeyCode::KeyP => "KeyP",
        KeyCode::KeyQ => "KeyQ",
        KeyCode::KeyR => "KeyR",
        KeyCode::KeyS => "KeyS",
        KeyCode::KeyT => "KeyT",
        KeyCode::KeyU => "KeyU",
        KeyCode::KeyV => "KeyV",
        KeyCode::KeyW => "KeyW",
        KeyCode::KeyX => "KeyX",
        KeyCode::KeyY => "KeyY",
        KeyCode::KeyZ => "KeyZ",
        KeyCode::Minus => "Minus",
        KeyCode::Period => "Period",
        KeyCode::Quote => "Quote",
        KeyCode::Semicolon => "Semicolon",
        KeyCode::Slash => "Slash",
        KeyCode::AltLeft => "AltLeft",
        KeyCode::AltRight => "AltRight",
        KeyCode::Backspace => "Backspace",
        KeyCode::CapsLock => "CapsLock",
        KeyCode::ContextMenu => "ContextMenu",
        KeyCode::ControlLeft => "ControlLeft",
        KeyCode::ControlRight => "ControlRight",
        KeyCode::Enter => "Enter",
        KeyCode::SuperLeft => "SuperLeft",
        KeyCode::SuperRight => "SuperRight",
        KeyCode::ShiftLeft => "ShiftLeft",
        KeyCode::ShiftRight => "ShiftRight",
        KeyCode::Space => "Space",
        KeyCode::Tab => "Tab",
        KeyCode::Convert => "Convert",
        KeyCode::KanaMode => "KanaMode",
        KeyCode::Lang1 => "Lang1",
        KeyCode::Lang2 => "Lang2",
        KeyCode::Lang3 => "Lang3",
        KeyCode::Lang4 => "Lang4",
        KeyCode::Lang5 => "Lang5",
        KeyCode::NonConvert => "NonConvert",
        KeyCode::Delete => "Delete",
        KeyCode::End => "End",
        KeyCode::Help => "Help",
        KeyCode::Home => "Home",
        KeyCode::Insert => "Insert",
        KeyCode::PageDown => "PageDown",
        KeyCode::PageUp => "PageUp",
        KeyCode::ArrowDown => "ArrowDown",
        KeyCode::ArrowLeft => "ArrowLeft",
        KeyCode::ArrowRight => "ArrowRight",
        KeyCode::ArrowUp => "ArrowUp",
        KeyCode::NumLock => "NumLock",
        KeyCode::Numpad0 => "Numpad0",
        KeyCode::Numpad1 => "Numpad1",
        KeyCode::Numpad2 => "Numpad2",
        KeyCode::Numpad3 => "Numpad3",
        KeyCode::Numpad4 => "Numpad4",
        KeyCode::Numpad5 => "Numpad5",
        KeyCode::Numpad6 => "Numpad6",
        KeyCode::Numpad7 => "Numpad7",
        KeyCode::Numpad8 => "Numpad8",
        KeyCode::Numpad9 => "Numpad9",
        KeyCode::NumpadAdd => "NumpadAdd",
        KeyCode::NumpadBackspace => "NumpadBackspace",
        KeyCode::NumpadClear => "NumpadClear",
        KeyCode::NumpadClearEntry => "NumpadClearEntry",
        KeyCode::NumpadComma => "NumpadComma",
        KeyCode::NumpadDecimal => "NumpadDecimal",
        KeyCode::NumpadDivide => "NumpadDivide",
        KeyCode::NumpadEnter => "NumpadEnter",
        KeyCode::NumpadEqual => "NumpadEqual",
        KeyCode::NumpadHash => "NumpadHash",
        KeyCode::NumpadMemoryAdd => "NumpadMemoryAdd",
        KeyCode::NumpadMemoryClear => "NumpadMemoryClear",
        KeyCode::NumpadMemoryRecall => "NumpadMemoryRecall",
        KeyCode::NumpadMemoryStore => "NumpadMemoryStore",
        KeyCode::NumpadMemorySubtract => "NumpadMemorySubtract",
        KeyCode::NumpadMultiply => "NumpadMultiply",
        KeyCode::NumpadParenLeft => "NumpadParenLeft",
        KeyCode::NumpadParenRight => "NumpadParenRight",
        KeyCode::NumpadStar => "NumpadStar",
        KeyCode::NumpadSubtract => "NumpadSubtract",
        KeyCode::Escape => "Escape",
        KeyCode::Fn => "Fn",
        KeyCode::FnLock => "FnLock",
        KeyCode::PrintScreen => "PrintScreen",
        KeyCode::ScrollLock => "ScrollLock",
        KeyCode::Pause => "Pause",
        KeyCode::BrowserBack => "BrowserBack",
        KeyCode::BrowserFavorites => "BrowserFavorites",
        KeyCode::BrowserForward => "BrowserForward",
        KeyCode::BrowserHome => "BrowserHome",
        KeyCode::BrowserRefresh => "BrowserRefresh",
        KeyCode::BrowserSearch => "BrowserSearch",
        KeyCode::BrowserStop => "BrowserStop",
        KeyCode::Eject => "Eject",
        KeyCode::LaunchApp1 => "LaunchApp1",
        KeyCode::LaunchApp2 => "LaunchApp2",
        KeyCode::LaunchMail => "LaunchMail",
        KeyCode::MediaPlayPause => "MediaPlayPause",
        KeyCode::MediaSelect => "MediaSelect",
        KeyCode::MediaStop => "MediaStop",
        KeyCode::MediaTrackNext => "MediaTrackNext",
        KeyCode::MediaTrackPrevious => "MediaTrackPrevious",
        KeyCode::Power => "Power",
        KeyCode::Sleep => "Sleep",
        KeyCode::AudioVolumeDown => "AudioVolumeDown",
        KeyCode::AudioVolumeMute => "AudioVolumeMute",
        KeyCode::AudioVolumeUp => "AudioVolumeUp",
        KeyCode::WakeUp => "WakeUp",
        KeyCode::Meta => "Meta",
        KeyCode::Hyper => "Hyper",
        KeyCode::Turbo => "Turbo",
        KeyCode::Abort => "Abort",
        KeyCode::Resume => "Resume",
        KeyCode::Suspend => "Suspend",
        KeyCode::Again => "Again",
        KeyCode::Copy => "Copy",
        KeyCode::Cut => "Cut",
        KeyCode::Find => "Find",
        KeyCode::Open => "Open",
        KeyCode::Paste => "Paste",
        KeyCode::Props => "Props",
        KeyCode::Select => "Select",
        KeyCode::Undo => "Undo",
        KeyCode::Hiragana => "Hiragana",
        KeyCode::Katakana => "Katakana",
        KeyCode::F1 => "F1",
        KeyCode::F2 => "F2",
        KeyCode::F3 => "F3",
        KeyCode::F4 => "F4",
        KeyCode::F5 => "F5",
        KeyCode::F6 => "F6",
        KeyCode::F7 => "F7",
        KeyCode::F8 => "F8",
        KeyCode::F9 => "F9",
        KeyCode::F10 => "F10",
        KeyCode::F11 => "F11",
        KeyCode::F12 => "F12",
        KeyCode::F13 => "F13",
        KeyCode::F14 => "F14",
        KeyCode::F15 => "F15",
        KeyCode::F16 => "F16",
        KeyCode::F17 => "F17",
        KeyCode::F18 => "F18",
        KeyCode::F19 => "F19",
        KeyCode::F20 => "F20",
        KeyCode::F21 => "F21",
        KeyCode::F22 => "F22",
        KeyCode::F23 => "F23",
        KeyCode::F24 => "F24",
        KeyCode::F25 => "F25",
        KeyCode::F26 => "F26",
        KeyCode::F27 => "F27",
        KeyCode::F28 => "F28",
        KeyCode::F29 => "F29",
        KeyCode::F30 => "F30",
        KeyCode::F31 => "F31",
        KeyCode::F32 => "F32",
        KeyCode::F33 => "F33",
        KeyCode::F34 => "F34",
        KeyCode::F35 => "F35",
        _ => return std::borrow::Cow::Owned(format!("{code:?}")),
    };
    std::borrow::Cow::Borrowed(name)
}

struct FrameRow {
    host_frame: u64,
    engine_frame: u64,
    interval_ms: f64,
    work_ms: f64,
    tick_ms: f64,
    render_ms: f64,
    draw_ms: f64,
    /// 渲染子阶段(`None` = soft 后端不提供)。
    phases: Option<yu_render_core::RenderPhases>,
    /// 本帧脚本可见的逻辑时钟毫秒(`@_OS_TIME(1)` 口径)。
    clock_ms: u32,
    /// 本帧被显式 `--max-step-ms` 丢弃的墙钟毫秒(默认 0)。
    lag_ms: u32,
    /// 本帧声音解码:tick 线程/总计(ms)、整段装载、流式帧、欠载、定位。
    sound_decode_ms: f64,
    sound_stream_ms: f64,
    sound_decodes: u32,
    sound_stream_frames: u32,
    sound_underruns: u32,
    sound_seeks: u32,
    sound_slow_seeks: u32,
}

/// 宿主参数(由 `yu-desktop` CLI 填充)。
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// 窗口标题。
    pub title: String,
    /// 窗口图标(RGBA8);`None` = 系统缺省图标。
    ///
    /// 由引擎启动期从工程根 exe 的 `RT_GROUP_ICON` 抽出
    /// (`Engine::identity().icon`),宿主只负责换成 winit 的 `WindowIcon`。
    pub icon: Option<IconImage>,
    /// 初始窗口尺寸;`None` = 引擎视口。
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// 逻辑帧率(用于调度;引擎自己的 fps 也要一致)。
    pub fps: u32,
    /// 跑满 N 帧后自动退出;`None` = 不退出。
    pub frames: Option<u64>,
    /// 退出时把最后一帧写成 PNG。
    pub shot: Option<PathBuf>,
    pub fullscreen: bool,
    /// 最近邻放大(像素风)。
    pub pixel: bool,
    /// 启动即显示 egui 调试面板。
    pub debug_ui: bool,
    /// 复现脚本:按逻辑帧注入输入/窗口操作(见 `script` 模块)。
    pub script: Option<PathBuf>,
    /// 自检:在指定宿主帧**故意 panic**,验证 panic 防线(不进产品路径)。
    pub panic_selftest: Option<u64>,
    /// 逐帧节奏采样 CSV(宿主帧/间隔/工作/引擎 tick/render/draw)。
    pub frame_stats: Option<PathBuf>,
    /// 在这些宿主帧打印 VM 逐命令耗时 top-10(`take_command_profile`)。
    pub profile_frames: BTreeSet<u64>,
    /// 长帧取证日志:工作耗时 ≥ [`HostOptions::spike_ms`] 的帧写一行
    /// (阶段耗时 + 本帧命令构成 + 渲染报告计数;逐帧命令增量本身零分配)。
    pub spike_log: Option<PathBuf>,
    /// 长帧阈值(毫秒,`work_ms` 口径;默认 20ms ≈ 60fps 下丢一帧)。
    pub spike_ms: f64,
    /// 逐命令耗时采样(诊断):每帧清零;tick 超过 `spike_ms` 时打印 top-8。
    /// 常开会给每条命令加两次 `Instant`(~50ns/条),只用于定位。
    pub profile_commands: bool,
    /// 每任务每次泵的命令上限(脚本突发兜底;`None` = 官方同构无限泵)。
    /// 开启会让长脚本跨帧续跑(DIV-HOST-002),默认关闭。
    pub pump_cap: Option<usize>,
    /// 调试用:实时逻辑时钟的单步上限(毫秒)。`None` = 不截断(默认,
    /// 与官方墙钟语义一致;超出时间不会被丢弃)。仅用于复现旧症状。
    pub max_step_ms: Option<u32>,
    /// 调试用:固定步长回放(`Engine::tick()` 的 1/fps 逻辑时钟)。
    ///
    /// 默认走墙钟(`tick_realtime`),输入脚本的进度取决于机器速度,同一
    /// 帧号在不同运行里可能落在不同剧情点;固定步长用于性能/像素对拍,
    /// 牺牲「动画跟墙钟」语义,只换可复现性。
    pub fixed_step: bool,
    /// 统一控制台(Q1 R2):宿主 observe 的诊断同步出控制台行(与 egui
    /// 面板同源、两路消费);`None` = 保持旧只进面板行为(测试/嵌入)。
    pub console: Option<yu_log::console::ConsoleHandle>,
    /// 「推进 N 帧」的默认 N(`--step-frames`;面板里改完即生效)。
    pub step_frames: u32,
    /// 步进器取证输出目录(`--capture-dir`);`None` = `target/tmp/debug-ui/s<unix>`。
    pub capture_dir: Option<PathBuf>,
    /// 启动即暂停(`--paused`;配合步进器/脚本定帧排查)。
    pub start_paused: bool,
    /// 启动后用**固定步长**推进到该逻辑帧就停住(`--step-to`)。
    ///
    /// 这是 `--paused` 的自动化版本:不必手按 F6 就能到「第 348 帧」这种
    /// 现场;每一帧都按 [`HostOptions::step_frames`] 口径落盘。到达后保持
    /// 暂停,由主人继续手推或按 F5 恢复实时。
    pub step_to: Option<u64>,
    /// 启动即开始录制(`--record`)。
    ///
    /// 录制只把帧放进内存环形缓冲,不写盘;按 F9/「抓取」才回溯落盘。
    /// **不与录制自动暂停叠加**:命令行显式要录制,意思是「先跑起来,
    /// 看到问题再抓」,所以启动时不停住(面板上按 F8 才走「录即暂停」)。
    pub record: bool,
    /// 长会话资源趋势(每 60 帧一行;`--res-probe`)。
    pub res_probe: bool,
    /// 立绘层表面退化判异(只在异常时打印;`--spl-probe`)。
    pub spl_probe: bool,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            title: "YU-RIS".to_string(),
            icon: None,
            width: None,
            height: None,
            fps: 60,
            frames: None,
            shot: None,
            fullscreen: false,
            pixel: false,
            debug_ui: false,
            script: None,
            panic_selftest: None,
            frame_stats: None,
            profile_frames: BTreeSet::new(),
            spike_log: None,
            spike_ms: 20.0,
            profile_commands: false,
            pump_cap: None,
            max_step_ms: None,
            fixed_step: false,
            console: None,
            step_frames: stepper::DEFAULT_STEP_FRAMES,
            capture_dir: None,
            start_paused: false,
            step_to: None,
            record: false,
            res_probe: false,
            spl_probe: false,
        }
    }
}


/// 启动桌面窗口。返回时窗口已关闭;`Err` 表示启动/运行失败。
///
/// panic 防线在 `run()` 里安装(进程级 hook),早于任何窗口/GPU 调用:
/// 这样 wgpu/winit 初始化期的 panic 也走同一条日志路径。
pub fn run(engine: Engine, opts: HostOptions) -> Result<(), String> {
    // 统一控制台先行:此后一切 host 行(宏)都走统一格式+JSONL。
    if let Some(console) = &opts.console {
        install_host_console(console.clone());
    }
    panic_guard::install();
    // 定时器粒度必须在事件循环启动前抬高(见 `timer_resolution`)。
    let timer = timer_resolution::raise();
    host_line!(
        "yu-desktop: timer resolution 1ms {}",
        if timer_resolution::active(&timer) {
            "enabled"
        } else {
            "unavailable (system default)"
        }
    );
    let mut app = App::new(engine, opts)?;
    let event_loop = EventLoop::new().map_err(|e| format!("创建事件循环失败: {e}"))?;
    event_loop.set_control_flow(ControlFlow::WaitUntil(Instant::now()));
    event_loop
        .run_app(&mut app)
        .map_err(|e| format!("事件循环失败: {e}"))?;
    app.finish();
    match app.fatal {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------- presenter

struct Presenter {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    format: wgpu::TextureFormat,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    size: (u32, u32),
    adapter: String,
    /// GPU 直呈现键 `(引擎屏幕代际, 宽, 高)`;`None` = 走 `upload` 的拷贝路径。
    direct: Option<(u64, u32, u32)>,
}

impl Presenter {
    fn new(
        window: Arc<Window>,
        pixel: bool,
        gpu: &yu_backend_wgpu::GpuContext,
    ) -> Result<Self, String> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        // 复用 engine 的 GPU 上下文:窗口纹理和引擎纹理必须同一个 device。
        let surface = gpu
            .instance
            .create_surface(window)
            .map_err(|e| format!("创建窗口 surface 失败: {e}"))?;
        let caps = surface.get_capabilities(&gpu.adapter);
        if caps.formats.is_empty() {
            return Err(format!(
                "引擎适配器 {} 不支持该窗口 surface",
                gpu.adapter_info.name
            ));
        }
        let adapter_name = gpu.adapter_info.name.clone();
        let device = gpu.device.clone();
        let queue = gpu.queue.clone();
        // 优先非 sRGB:引擎按存储值混合,不能隐式线性化。
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);
        if format.is_srgb() {
            host_error!(
                "yu-desktop: 警告: surface 只有 sRGB 格式({format:?}),颜色会经过一次 sRGB 编码"
            );
        }
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps.alpha_modes[0],
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("yu-host-desktop present"),
            source: wgpu::ShaderSource::Wgsl(include_str!("present.wgsl").into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("yu-host-desktop present bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("yu-host-desktop present layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("yu-host-desktop present pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("yu-host-desktop present sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: if pixel {
                wgpu::FilterMode::Nearest
            } else {
                wgpu::FilterMode::Linear
            },
            min_filter: if pixel {
                wgpu::FilterMode::Nearest
            } else {
                wgpu::FilterMode::Linear
            },
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let (texture, view, bind_group) =
            create_target(&device, &bind_group_layout, &sampler, 1, 1, [0, 0, 0, 255]);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            format,
            pipeline,
            bind_group_layout,
            sampler,
            texture,
            view,
            bind_group,
            size: (1, 1),
            adapter: adapter_name,
            direct: None,
        })
    }

    /// GPU 直呈现:直接采样引擎屏幕纹理(同一 device,免读回+重上传)。
    ///
    /// `(id, 宽, 高)` 未变时不重建视图/bind group。队列提交顺序保证
    /// 「上一提交的采样 < 下一提交的写入」,跨提交采样安全。
    fn bind_screen(&mut self, texture: &wgpu::Texture, id: u64, width: u32, height: u32) {
        if self.direct == Some((id, width, height)) && self.size == (width, height) {
            return;
        }
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("yu-host-desktop present bind group"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });
        self.view = view;
        self.bind_group = bind_group;
        self.size = (width, height);
        self.direct = Some((id, width, height));
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn upload(&mut self, surface: &Surface) {
        if surface.width == 0 || surface.height == 0 {
            return;
        }
        let was_direct = self.direct.take().is_some();
        if was_direct || self.size != (surface.width, surface.height) {
            let (texture, view, bind_group) = create_target(
                &self.device,
                &self.bind_group_layout,
                &self.sampler,
                surface.width,
                surface.height,
                [0, 0, 0, 255],
            );
            self.texture = texture;
            self.view = view;
            self.bind_group = bind_group;
            self.size = (surface.width, surface.height);
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &surface.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(surface.width * 4),
                rows_per_image: Some(surface.height),
            },
            wgpu::Extent3d {
                width: surface.width,
                height: surface.height,
                depth_or_array_layers: 1,
            },
        );
    }

    fn acquire(&mut self) -> Result<wgpu::SurfaceTexture, String> {
        match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => Ok(frame),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                match self.surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(frame)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => Ok(frame),
                    other => Err(format!("获取 surface 纹理失败: {other:?}")),
                }
            }
            other => Err(format!("获取 surface 纹理失败: {other:?}")),
        }
    }
}

fn create_target(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    width: u32,
    height: u32,
    clear: [u8; 4],
) -> (wgpu::Texture, wgpu::TextureView, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("yu-host-desktop game frame"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("yu-host-desktop present bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    let _ = clear;
    (texture, view, bind_group)
}

// ---------------------------------------------------------------- app

/// 窗口 → 内容矩形等比的**唯一**映射(渲染与输入共用)。
///
/// `scale` 是窗口像素/逻辑像素;`(ox, oy)` 是黑边偏移。渲染的
/// `set_viewport` 与输入的 `logical_from_client` 都从这里取参数,保证
/// 两者严格互逆 —— 之前两处各写一份公式,`round()` 与浮点路径不同,
/// hover 会与画面对不上。
struct FitRect {
    scale: f64,
    ox: f64,
    oy: f64,
    width: f64,
    height: f64,
}

fn fit_rect(win_w: u32, win_h: u32, game_w: u32, game_h: u32) -> FitRect {
    if win_w == 0 || win_h == 0 || game_w == 0 || game_h == 0 {
        return FitRect {
            scale: 1.0,
            ox: 0.0,
            oy: 0.0,
            width: f64::from(win_w),
            height: f64::from(win_h),
        };
    }
    let scale = (f64::from(win_w) / f64::from(game_w)).min(f64::from(win_h) / f64::from(game_h));
    let width = f64::from(game_w) * scale;
    let height = f64::from(game_h) * scale;
    FitRect {
        scale,
        ox: (f64::from(win_w) - width) * 0.5,
        oy: (f64::from(win_h) - height) * 0.5,
        width,
        height,
    }
}

/// 计算游戏画面在窗口内的内容矩形(等比缩放 + 居中黑边)。
fn content_rect(win_w: u32, win_h: u32, game_w: u32, game_h: u32) -> (f32, f32, f32, f32) {
    let fit = fit_rect(win_w, win_h, game_w, game_h);
    (
        fit.ox as f32,
        fit.oy as f32,
        fit.width.max(1.0) as f32,
        fit.height.max(1.0) as f32,
    )
}

/// 调试面板字体。
///
/// egui 0.37 的 `default_fonts` 不是默认特性(之前连 ASCII 都是方块);
/// 这里再叠一份系统 CJK 字体,让日文/中文标题也能显示。
fn install_debug_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        "C:/Windows/Fonts/Deng.ttf",
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/NotoSansSC-VF.ttf",
        "C:/Windows/Fonts/msgothic.ttc",
    ] {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let name = "cjk".to_string();
        fonts
            .font_data
            .insert(name.clone(), egui::FontData::from_owned(bytes).into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.clone());
        }
        host_line!("yu-desktop: debug UI font: {path}");
        break;
    }
    ctx.set_fonts(fonts);
}

struct App {
    engine: Engine,
    opts: HostOptions,
    viewport: (u32, u32),
    window: Option<Arc<Window>>,
    presenter: Option<Presenter>,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    egui_renderer: Option<egui_wgpu::Renderer>,
    last_surface: Option<Arc<Surface>>,
    next_frame: Instant,
    started: Instant,
    frames: u64,
    show_debug: bool,
    stopping: bool,
    fatal: Option<String>,
    cursor: (i64, i64),
    held: std::collections::BTreeSet<String>,
    /// 已收到几次关闭请求(第二次强制退出,避免脚本不处理时窗口关不掉)。
    close_requests: u32,
    cursor_visible: Option<bool>,
    cursor_icon: Option<CursorIcon>,
    /// 最近一次“会唤醒光标”的鼠标输入(毫秒,相对 `started`)。
    last_mouse_activity_ms: u64,
    /// 最近一次键盘按下(毫秒,相对 `started`)。
    last_keyboard_activity_ms: u64,
    /// 诊断账本(挂号表 / skipped / 输入计数 / 卡住判定)。
    diagnostics: DiagnosticsHost,
    /// 统一控制台(Q1;重启重建账本后要重新注入,所以 App 也持有一份)。
    console: Option<yu_log::console::ConsoleHandle>,
    /// 被防线接住的 panic;`Some` = 引擎冻结,只出横幅。
    freeze: Option<panic_guard::Freeze>,
    /// 场景脚本(复现用;`None` = 正常交互)。
    script: Option<ScriptRunner>,
    /// 卡住横幅开关(面板可关)。
    show_attention: bool,
    /// 脚本给出的帧数上限(`--frames` 缺省时使用)。
    script_frames: Option<u32>,
    /// 上一宿主帧开始时刻(start-to-start 间隔的锚点)。
    last_frame_start: Instant,
    /// 逐帧节奏样本(退出时汇总/写 CSV;`--frame-stats`)。
    frame_rows: Vec<FrameRow>,
    /// 已发生但尚未被 tick 消费的真实输入事件(时间戳、类别、事件时逻辑帧)。
    pending_inputs: Vec<(Instant, &'static str, u64)>,
    /// “输入时间戳 → 含该输入的帧完成绘制”的延迟样本
    /// `(毫秒, 生效跨越的逻辑帧数, 类别)`。
    input_latencies: Vec<(f64, u64, &'static str)>,
    /// 需要打印 VM 命令耗时的宿主帧(`--profile-frames`)。
    profile_frames: BTreeSet<u64>,
    /// 长帧取证写者(`--spike-log`;逐帧取命令增量,只有 ≥ 阈值的帧落盘)。
    spike_writer: Option<std::io::BufWriter<std::fs::File>>,
    /// 已落盘的长帧条数(退出摘要)。
    spike_rows: u64,
    /// 逐命令耗时采样(诊断;`--profile-commands`)。
    profile_commands: bool,
    /// INPUT 型 DIALOG 的编辑缓冲(对话框存续期跨帧;回答后移除)。
    dialog_inputs: std::collections::BTreeMap<u64, String>,
    /// 已打过「呈现」日志的 DIALOG id(每个 id 只记一次)。
    presented_dialogs: std::collections::BTreeSet<u64>,
    /// 渲染耗时曲线样本(`--debug-ui` 的独立窗口;每宿主帧一个)。
    render_samples: std::collections::VecDeque<f32>,
    /// FPS 曲线样本(与 `render_samples` 同容量、同窗口,独立风格绘制)。
    fps_samples: std::collections::VecDeque<f32>,
    /// 宿主帧**呈现完成**的墙钟时间戳(FPS 独立统计;不依赖引擎读数)。
    frame_stamps: std::collections::VecDeque<Instant>,
    /// 帧步进推进器(暂停/推进 N 帧/录制/抓取)。
    stepper: stepper::Stepper,
    /// `--step-to`:还要推进到的逻辑帧(`None` = 没有待办)。
    step_to: Option<u64>,
    /// 诊断:`YU_DUMP_LAYERS_AT=<frame>` 到该逻辑帧时导出一次 SPL 层 PNG。
    dump_layers_at: Option<u64>,
    /// 诊断:`YU_DUMP_LAYERS_EVERY=<frames>` 实时运行时按帧周期导出 SPL 层
    /// + `display.json`(不暂停、不干预交互)。
    dump_layers_every: Option<u64>,
    /// 上一次周期导出的逻辑帧(去重)。
    last_dump_frame: u64,
    /// 上一帧立绘层的表面尺寸(`YURIS_SPL_PROBE` 判异基线)。
    spl_last_sizes: Vec<(String, u32, u32)>,
    /// 每层的退化累计次数(每 60 帧最多报一次,保留频率信息)。
    spl_shrunk_seen: std::collections::HashMap<String, u32>,
}

impl App {
    fn new(mut engine: Engine, mut opts: HostOptions) -> Result<Self, String> {
        let egui_ctx = egui::Context::default();
        install_debug_fonts(&egui_ctx);
        // 逻辑时钟**不在这里设上限**:引擎默认已不截断(墙钟即逻辑时钟,
        // 与官方 `@_OS_TIME(1)` 语义一致)。桌面也不再把上限压到帧预算。
        //
        // 历史:这里曾把它压到两帧(`frame_ms*2` = 32ms),原意是「长帧后
        // 不要一次性跑完一整段脚本批次」。但脚本补间按真墙钟推进
        // (`es_Sprite.yst`: `@mTADD = @OS_TIME - @S.TOLD` →
        // `@S.TNOW += @mTADD`,`@OS_TIME = @_OS_TIME(1)`),把上限压低等于
        // **把超出的时间直接丢弃、不顺延**:实测 3258 帧里 1260 帧(38.7%)
        // 被截断,累计丢 6.58 秒 ⇒ 所有位移/缩放动画系统性慢于真实时间,
        // 长卡顿(最长 366ms)后进度条几乎不动、下一个正常帧再猛追,观感
        // 就是「卡住然后突然跳过去」。官方引擎不做这种截断,现在内核也
        // 默认不截断;需要复现旧症状时才显式 `set_max_step_ms` 打开。
        if let Some(ms) = opts.max_step_ms {
            engine.set_max_step_ms(ms);
            host_error!(
                "yu-desktop: clock step cap {ms}ms — DEBUG ONLY \
                 (drops wall-clock time; animations run slower than real time)"
            );
        }
        if let Some(cap) = opts.pump_cap {
            engine.set_pump_cap(Some(cap.max(1)));
            host_error!(
                "yu-desktop: pump cap {cap} commands/task/frame — EXPERIMENTAL \
                 (DIV-HOST-002: can break frame-atomic scripts; settings corpus \
                 hits rt.label Fatal)"
            );
        }
        let viewport = engine.viewport();
        let show_debug = opts.debug_ui;
        let script = match opts.script.as_deref() {
            Some(path) => Some(ScriptRunner::from_file(path)?),
            None => None,
        };
        let script_frames = script.as_ref().and_then(|runner| runner.frames);
        let profile_frames = opts.profile_frames.clone();
        let opts_profile_commands = opts.profile_commands;
        if !profile_frames.is_empty() || opts_profile_commands {
            engine.set_command_profile(true);
        }
        // 长帧取证:显式路径打不开 = 硬失败(用户点名的现场,不许静默)。
        let spike_writer = match opts.spike_log.clone() {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        std::fs::create_dir_all(parent).map_err(|error| {
                            format!("创建长帧日志目录 {:?} 失败: {error}", parent)
                        })?;
                    }
                }
                let file = std::fs::File::create(&path)
                    .map_err(|error| format!("创建长帧日志 {:?} 失败: {error}", path))?;
                host_line!(
                    "yu-desktop: spike log → {} (threshold {:.1}ms work)",
                    path.display(),
                    opts.spike_ms
                );
                Some(std::io::BufWriter::new(file))
            }
            None => None,
        };
        if let Some(runner) = &script {
            host_line!(
                "yu-desktop: script `{}` loaded ({} actions, frames={:?})",
                runner.name,
                runner.remaining(),
                runner.frames
            );
        }
        // 统一控制台(Q1 R2):账本与 App 各持一份句柄(重启重建账本后重注)。
        let console = opts.console.take();
        let mut diagnostics = DiagnosticsHost::default();
        diagnostics.set_console(console.clone());
        let mut step = stepper::Stepper::new();
        step.set_step_frames(opts.step_frames);
        if let Some(dir) = opts.capture_dir.clone() {
            step.set_dir(dir);
        }
        let step_to = opts.step_to;
        if opts.start_paused || step_to.is_some() {
            step.set_paused(true);
        }
        if opts.record {
            step.start_recording_live();
        }
        if let Some(target) = step_to {
            host_line!(
                "yu-desktop: --step-to {target}: 固定步长推进到逻辑帧 {target} 后暂停(每帧取证)"
            );
        }
        Ok(Self {
            engine,
            opts,
            viewport: (viewport.width, viewport.height),
            window: None,
            presenter: None,            egui_ctx,
            egui_state: None,
            egui_renderer: None,
            last_surface: None,
            next_frame: Instant::now(),
            started: Instant::now(),
            frames: 0,
            show_debug,
            stopping: false,
            fatal: None,
            cursor: (0, 0),
            held: Default::default(),
            close_requests: 0,
            cursor_visible: None,
            cursor_icon: None,
            last_mouse_activity_ms: 0,
            last_keyboard_activity_ms: 0,
            diagnostics,
            console,
            freeze: None,
            script,
            show_attention: true,
            script_frames,
            last_frame_start: Instant::now(),
            frame_rows: Vec::new(),
            pending_inputs: Vec::new(),
            input_latencies: Vec::new(),
            profile_frames,
            spike_writer,
            spike_rows: 0,
            profile_commands: opts_profile_commands,
            dialog_inputs: Default::default(),
            presented_dialogs: Default::default(),
            render_samples: std::collections::VecDeque::with_capacity(ui::RENDER_GRAPH_SAMPLES),
            fps_samples: std::collections::VecDeque::with_capacity(ui::RENDER_GRAPH_SAMPLES),
            frame_stamps: std::collections::VecDeque::with_capacity(240),
            stepper: step,
            step_to,
            dump_layers_at: std::env::var("YU_DUMP_LAYERS_AT")
                .ok()
                .and_then(|v| v.parse().ok()),
            dump_layers_every: std::env::var("YU_DUMP_LAYERS_EVERY")
                .ok()
                .and_then(|v| v.parse().ok()),
            last_dump_frame: u64::MAX,
            spl_last_sizes: Vec::new(),
            spl_shrunk_seen: std::collections::HashMap::new(),
        })
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, message: String) {
        host_fatal!("yu-desktop: {message}");
        self.fatal = Some(message);
        self.stopping = true;
        event_loop.exit();
    }

    /// 执行上一帧 UI/快捷键提出的「抓取」请求(环形缓冲 → 磁盘)。
    ///
    /// 放在帧边界而不是 UI 闭包里:一次可能写几十帧 PNG/JSONL,不该卡在
    /// egui 的绘制路径中间。失败显式报错(不静默吞)。
    fn pump_capture(&mut self) {
        // 诊断:到达指定逻辑帧时自动导出一次当前帧 SPL 层。
        if let Some(target) = self.dump_layers_at {
            if self.engine.frame() >= target {
                self.stepper.request_dump_layers();
                self.dump_layers_at = None;
            }
        }
        // 诊断:实时交互时按帧周期静默导出 SPL 层 + display.json(不暂停)。
        if let Some(every) = self.dump_layers_every {
            let frame = self.engine.frame();
            if every > 0 && frame >= 200 && frame % every == 0 && frame != self.last_dump_frame
            {
                let dir = self.stepper.dir().join(format!("f{frame:06}"));
                // 周期导出取全部已物化层(SPL 显示层 + CGCASH 源层 + SPLBUF
                // 缓冲层),黑屏定位需要看到「谁有像素、谁只是占位 1×1」。
                match self.engine.dump_layers(&dir, "") {
                    Ok(0) => {}
                    Ok(count) => host_line!(
                        "yu-desktop: 周期图层导出 f={frame} {count} 个 → {}",
                        dir.display()
                    ),
                    Err(error) => host_error!("yu-desktop: 周期图层导出失败: {error}"),
                }
                if let Some(text) = self.engine.display_json() {
                    let _ = std::fs::create_dir_all(&dir);
                    if let Err(error) = std::fs::write(dir.join("display.json"), text) {
                        host_error!("yu-desktop: 写 display.json 失败: {error}");
                    }
                }
                self.last_dump_frame = frame;
            }
        }
        // 「导出图层」:把当前帧的立绘分层写成 PNG,便于肉眼定位脏块。
        if self.stepper.take_dump_layers_request() {
            let dir = self.stepper.dir().to_path_buf();
            match self.engine.dump_layers(&dir, "SPL") {
                Ok(0) => host_line!("yu-desktop: 导出图层: 当前帧没有已物化的 SPL 层"),
                Ok(count) => host_line!(
                    "yu-desktop: 导出图层 {count} 个 → {}",
                    dir.join("layers").display()
                ),
                Err(error) => host_error!("yu-desktop: 导出图层失败: {error}"),
            }
        }
        if !self.stepper.take_capture_request() {
            return;
        }
        match self.stepper.dump_ring() {
            Ok(0) => host_line!("yu-desktop: stepper 抓取: 环形缓冲为空,未写文件"),
            Ok(count) => host_line!(
                "yu-desktop: stepper 抓取 {count} 帧 → {}",
                self.stepper.dir().display()
            ),
            Err(error) => host_error!("yu-desktop: stepper 抓取失败: {error}"),
        }
    }

    fn window_size(&self) -> (u32, u32) {
        self.window
            .as_ref()
            .map(|w| {
                let size = w.inner_size();
                (size.width.max(1), size.height.max(1))
            })
            .unwrap_or(self.viewport)
    }

    fn sync_cursor(&mut self) {
        self.engine.set_cursor(self.cursor.0, self.cursor.1);
    }

    fn set_button(&mut self, name: &str, pressed: bool) {
        if pressed {
            self.held.insert(name.to_string());
        } else {
            self.held.remove(name);
        }
        self.diagnostics
            .note_input(name, pressed, self.engine.frame());
        self.engine.set_input(name, pressed);
    }

    fn pulse_button(&mut self, name: &str) {
        self.diagnostics.note_wheel(self.engine.frame());
        self.engine.pulse_input(name);
    }

    fn release_all(&mut self) {
        self.engine.release_all_inputs();
        self.held.clear();
    }

    /// 冻结:记录现场、写日志、保留最后一帧。
    ///
    /// 已经在冻结状态时只累加计数(例如冻结期间 draw 又崩),不覆盖首条
    /// 现场 —— 第一条 panic 才是根因。
    fn enter_freeze(&mut self, record: panic_guard::PanicRecord) {
        if self.freeze.is_some() {
            if let Some(freeze) = self.freeze.as_mut() {
                freeze.draw_panics = freeze.draw_panics.saturating_add(1);
            }
            log::error!(
                target: "yu-desktop",
                "second panic while frozen: phase={} msg={} at {}",
                record.phase.as_str(),
                record.message,
                record.location
            );
            return;
        }
        host_fatal!(
            "yu-desktop: PANIC 捕获 phase={} frame={} engine_frame={} msg={} at {}",
            record.phase.as_str(),
            record.host_frame,
            record.engine_frame,
            record.message,
            record.location
        );
        if !record.backtrace.is_empty() {
            for line in record.backtrace.lines().take(8) {
                log::error!(target: "yu-desktop", "backtrace {}", line);
            }
        }
        self.freeze = Some(panic_guard::Freeze::new(record));
        // 冻结期间引擎不再消费输入;挂起的延迟样本作废,避免解冻后
        // 出现几十秒的假延迟。
        self.pending_inputs.clear();
    }

    /// 应用到期的场景脚本动作(逻辑帧对齐)。
    fn apply_script(&mut self, event_loop: &ActiveEventLoop) {
        let engine_frame = self.engine.frame();
        let due = match self.script.as_mut() {
            Some(runner) => runner.due(engine_frame),
            None => return,
        };
        for item in due {
            match item.action {
                ScriptAction::Press { button, x, y } => {
                    log::info!(
                        target: "yu-desktop",
                        "script frame={} press {button} at ({x},{y})",
                        item.frame
                    );
                    self.cursor = (x, y);
                    self.engine.set_cursor(x, y);
                    self.note_mouse_activity(MouseActivity::Click);
                    self.set_button(&button, true);
                    self.note_input_event("script");
                }
                ScriptAction::Release { button } => {
                    log::info!(
                        target: "yu-desktop",
                        "script frame={} release {button}",
                        item.frame
                    );
                    self.set_button(&button, false);
                    self.note_input_event("script");
                }
                ScriptAction::Pulse { button } => {
                    log::info!(
                        target: "yu-desktop",
                        "script frame={} pulse {button}",
                        item.frame
                    );
                    self.note_mouse_activity(MouseActivity::Wheel);
                    self.pulse_button(&button);
                    self.note_input_event("script");
                }
                ScriptAction::Resize { width, height } => {
                    host_line!(
                        "yu-desktop: script frame={} resize {width}x{height}",
                        item.frame
                    );
                    if let Some(window) = &self.window {
                        let _ = window.request_inner_size(LogicalSize::new(
                            f64::from(width),
                            f64::from(height),
                        ));
                    }
                }
                ScriptAction::Minimize => {
                    host_line!("yu-desktop: script frame={} minimize", item.frame);
                    if let Some(window) = &self.window {
                        window.set_minimized(true);
                    }
                }
                ScriptAction::Restore => {
                    host_line!("yu-desktop: script frame={} restore", item.frame);
                    if let Some(window) = &self.window {
                        window.set_minimized(false);
                        window.focus_window();
                    }
                }
                ScriptAction::FocusLost => {
                    // 宿主路径注入:winit 的 `Focused(false)` 也走这里。
                    host_line!(
                        "yu-desktop: script frame={} focus_lost (release_all)",
                        item.frame
                    );
                    self.release_all();
                }
                ScriptAction::Close => {
                    self.close_requests += 1;
                    let decision = panic_guard::close_decision(
                        self.engine.lifecycle().is_terminal(),
                        self.close_requests,
                    );
                    match decision {
                        CloseAction::Exit => {
                            host_line!(
                                "yu-desktop: script frame={} close #{} → exit",
                                item.frame,
                                self.close_requests
                            );
                            self.stopping = true;
                            event_loop.exit();
                        }
                        CloseAction::SignalEngine => {
                            host_line!(
                                "yu-desktop: script frame={} close #{} → @_WINDOW_EXEC_CLOSE=1",
                                item.frame,
                                self.close_requests
                            );
                            self.engine.request_window_close();
                        }
                    }
                }
            }
        }
    }

    /// 窗口客户区像素 → 逻辑坐标(`fit_rect` 的逆映射)。
    ///
    /// **不 clamp**:引擎里 `@_MOUSE_X/Y` 在黑边上就是负值/越界值,脚本
    /// 自己用 `@_MOUSE_X>=0 && <GSX2` 判断“是否在画布内”
    /// (ERIS `es.BT.MOUSECHECK` / `es_Text`)。夹到边缘会把黑边上的 hover
    /// 误判成画面边缘。
    fn logical_from_client(&self, x: f64, y: f64) -> (i64, i64) {
        let (w, h) = self.window_size();
        let (vw, vh) = self.viewport;
        let fit = fit_rect(w, h, vw, vh);
        (
            ((x - fit.ox) / fit.scale) as i64,
            ((y - fit.oy) / fit.scale) as i64,
        )
    }

    fn update_cursor_from_position(&mut self, x: f64, y: f64) {
        let next = self.logical_from_client(x, y);
        if next != self.cursor {
            self.cursor = next;
            self.sync_cursor();
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// 记录“会唤醒光标”的鼠标输入(`MOUSE[MOVE/CLICK/WHEEL]` 是门控)。
    fn note_mouse_activity(&mut self, activity: MouseActivity) {
        let Some(settings) = self.engine.input_settings() else {
            self.last_mouse_activity_ms = self.now_ms();
            return;
        };
        if mouse_activity_reactive(settings, activity) {
            self.last_mouse_activity_ms = self.now_ms();
        }
    }

    /// 把脚本 `MOUSE[MODE/TIME/CURSOR]` 映射到窗口光标。
    ///
    /// 可见性策略在 `yu-platform-input`(与平台无关),这里只做 winit 适配。
    fn update_cursor_presentation(&mut self) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(settings) = self.engine.input_settings() else {
            return;
        };
        let visible = cursor_visible(
            settings,
            CursorClock {
                now_ms: self.now_ms(),
                last_keyboard_ms: self.last_keyboard_activity_ms,
                last_mouse_ms: self.last_mouse_activity_ms,
            },
        );
        if self.cursor_visible != Some(visible) {
            window.set_cursor_visible(visible);
            self.cursor_visible = Some(visible);
        }
        let icon = winit_cursor_icon(cursor_shape(settings.cursor));
        if self.cursor_icon != Some(icon) {
            window.set_cursor(icon);
            self.cursor_icon = Some(icon);
        }
    }

    fn draw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let (width, height) = self.window_size();
        if width == 0 || height == 0 {
            return;
        }
        // 最小化时窗口是 1x1/不可见:继续出 egui 帧会撞 surface 尺寸与
        // scissor 不一致的 wgpu 校验错误(S6 的原始崩溃)。
        if window.is_minimized().unwrap_or(false) {
            return;
        }
        // 还原后 `Resized` 可能还没进事件队列(脚本在同一帧 restore):
        // 画之前把 surface 配置同步到当前窗口尺寸,acquire 到的纹理才与
        // egui 的 scissor 一致。
        if let Some(presenter) = self.presenter.as_mut() {
            presenter.resize(width, height);
        }
        let (device, queue) = match self.presenter.as_ref() {
            Some(presenter) => (presenter.device.clone(), presenter.queue.clone()),
            None => return,
        };

        let frozen = self
            .freeze
            .as_ref()
            .map(|freeze| (freeze.title(), freeze.body()));
        let attention = self.attention_hint();
        // DIALOG 模态(S5/H-P1-04):待回答对话框存在时 egui 必须每帧跑,
        // 呈现窗口并接受点击;官方 MessageBox 是同步模态,挂起的任务在
        // 内核侧等 `answer_dialog`。
        let dialog_views = self.dialog_views();
        let has_dialogs = !dialog_views.is_empty();
        if has_dialogs {
            let ids: Vec<u64> = dialog_views.iter().map(|view| view.id).collect();
            let mut newly_presented = false;
            for id in &ids {
                if self.presented_dialogs.insert(*id) {
                    newly_presented = true;
                    if let Some(view) = dialog_views.iter().find(|view| view.id == *id) {
                        host_line!(
                            "yu-desktop: DIALOG#{} 呈现 buttons={} icon={} caption={:?} text={:?}",
                            view.id,
                            view.buttons.as_str(),
                            view.icon.as_str(),
                            view.caption,
                            view.text
                        );
                    }
                }
            }
            if newly_presented {
                // 官方模态会吞掉打开对话框的那次点击;不释放会把按下沿
                // 带进模态后面的场景。
                self.release_all();
            }
        }
        let show_debug = self.show_debug || self.freeze.is_some();
        // egui 惰性:面板隐藏、无冻结、无卡住横幅、无对话框时,整条 egui
        // 管线 (run_pass / tessellate / update_buffers / egui render pass)都不跑,
        // 只做游戏帧 blit。输入事件仍要排空:egui_winit 的缓冲在隐藏期间
        // 若不取会无界增长,重新显示时还会一次回放陈旧的点击。
        let wants_egui = has_dialogs || frozen.is_some() || show_debug || attention.is_some();
        let mut actions = ui::UiActions::default();
        let mut banner_quit = false;
        let mut paint_jobs = Vec::new();
        let mut sets = Vec::new();
        let mut free_ids = Vec::new();
        let mut screen = ScreenDescriptor {
            size_in_pixels: [width, height],
            pixels_per_point: 1.0,
        };

        if wants_egui {
            let raw_input = match self.egui_state.as_mut() {
                Some(state) => state.take_egui_input(&window),
                None => egui::RawInput::default(),
            };
            let ctx = self.egui_ctx.clone();
            let mut full_output = ctx.run_pass(raw_input, |ctx| {
                if let Some((title, body)) = &frozen {
                    banner_quit = ui::panic_banner(ctx, title, body);
                } else if let Some(hint) = &attention {
                    ui::attention_banner(ctx, hint);
                }
                // 对话框消失（回答成功 / 会话重建）后丢弃对应编辑缓冲，
                // 避免长会话里按 id 无限累积。
                let pending_ids: std::collections::BTreeSet<u64> =
                    dialog_views.iter().map(|dialog| dialog.id).collect();
                self.dialog_inputs
                    .retain(|id, _| pending_ids.contains(id));
                if has_dialogs {
                    for answer in ui::dialog_modal(ctx, &dialog_views, &mut self.dialog_inputs) {
                        self.apply_dialog_answer(answer);
                    }
                }
                if show_debug {
                    let panel = self.build_ui(ctx);
                    actions.restart |= panel.restart;
                    actions.hide |= panel.hide;
                    actions.quit |= panel.quit;
                    if panel.show_attention.is_some() {
                        actions.show_attention = panel.show_attention;
                    }
                }
            });
            if actions.hide {
                self.show_debug = false;
            }
            if let Some(show) = actions.show_attention {
                self.show_attention = show;
            }
            if actions.restart {
                match self.engine.restart() {
                    Ok(()) => {
                        // 重启 = 新运行代际:清空账本与冻结(现场已写日志)。
                        self.diagnostics = DiagnosticsHost::default();
                        self.diagnostics.set_console(self.console.clone());
                        self.render_samples.clear();
                        self.fps_samples.clear();
                        if let Some(freeze) = self.freeze.take() {
                            host_line!(
                                "yu-desktop: restart 已恢复冻结运行(原 panic: {})",
                                freeze.record.message
                            );
                        }
                        self.release_all();
                        self.pending_inputs.clear();
                        self.last_surface = None;
                    }
                    Err(error) => host_error!("yu-desktop: restart 失败: {error}"),
                }
            }
            if let Some(state) = self.egui_state.as_mut() {
                state.handle_platform_output(&window, full_output.platform_output);
            }
            paint_jobs = ctx.tessellate(full_output.shapes, full_output.pixels_per_point);
            // egui 0.37 的 TexturesDelta 有 Drop 守卫:消费后必须清空。
            let mut textures_delta = std::mem::take(&mut full_output.textures_delta);
            sets = textures_delta.set.drain().collect();
            free_ids = textures_delta.free.drain().collect();
            textures_delta.clear();
            screen = ScreenDescriptor {
                size_in_pixels: [width, height],
                pixels_per_point: full_output.pixels_per_point,
            };
        } else if let Some(state) = self.egui_state.as_mut() {
            // 只排空、不构造帧(见上)。
            let _ = state.take_egui_input(&window);
        }

        // 游戏帧进 swapchain:流式模式直采引擎屏幕纹理(同一 device,
        // 免「读回 CPU → 再整帧上传」的两次整帧拷贝);否则退回上传。
        // borrow 收敛在块内,之后的 render pass / egui 只借用互不重叠的字段。
        let screen_direct = self
            .engine
            .screen_handle()
            .and_then(|_| self.engine.screen_texture());
        let game = self.last_surface.take();
        let acquired = {
            let Some(presenter) = self.presenter.as_mut() else {
                self.last_surface = game;
                return;
            };
            match &screen_direct {
                Some((id, width, height, texture)) => {
                    presenter.bind_screen(texture, *id, *width, *height);
                }
                None => {
                    if let Some(game) = &game {
                        presenter.upload(game);
                    }
                }
            }
            presenter.acquire()
        };
        let frame = match acquired {
            Ok(frame) => frame,
            Err(error) => {
                self.last_surface = game;
                self.fail(event_loop, error);
                return;
            }
        };

        let Some(presenter) = self.presenter.as_mut() else {
            self.last_surface = game;
            return;
        };
        let Some(egui_renderer) = self.egui_renderer.as_mut() else {
            self.last_surface = game;
            return;
        };
        for (id, deltas) in &sets {
            for delta in deltas {
                egui_renderer.update_texture(&device, &queue, *id, delta);
            }
        }

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("yu-host-desktop frame"),
        });
        let command_buffers = if wants_egui {
            egui_renderer.update_buffers(&device, &queue, &mut encoder, &paint_jobs, &screen)
        } else {
            Vec::new()
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let (game_w, game_h) = screen_direct
            .as_ref()
            .map(|(_, width, height, _)| (*width, *height))
            .or_else(|| {
                game.as_ref()
                    .map(|game| (game.width, game.height))
            })
            .unwrap_or((self.viewport.0, self.viewport.1));
        let (vx, vy, vw, vh) = content_rect(width, height, game_w, game_h);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("yu-host-desktop game present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            // 保持源画面比例:整窗 clear 成黑,只在内容矩形里画游戏帧。
            pass.set_viewport(vx, vy, vw, vh, 0.0, 1.0);
            pass.set_pipeline(&presenter.pipeline);
            pass.set_bind_group(0, &presenter.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        if wants_egui && !paint_jobs.is_empty() {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("yu-host-desktop egui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                })
                .forget_lifetime();
            egui_renderer.render(&mut pass, &paint_jobs, &screen);
        }
        let mut submit = command_buffers;
        submit.push(encoder.finish());
        presenter.queue.submit(submit);
        presenter.queue.present(frame);
        self.last_surface = game;

        for id in &free_ids {
            egui_renderer.free_texture(id);
        }
        // 只有**真正呈现**的帧才计入 FPS(冻结但不重绘的循环不算出帧)。
        self.note_frame_presented();
        if let Some(freeze) = self.freeze.as_mut() {
            freeze.drawn_frames = freeze.drawn_frames.saturating_add(1);
        }
        if banner_quit || actions.quit {
            host_line!("yu-desktop: quit requested from UI");
            self.stopping = true;
            event_loop.exit();
        }
    }

    /// 记录一次真实呈现并修剪过老的时间戳(FPS 滑动窗口)。
    fn note_frame_presented(&mut self) {
        let now = Instant::now();
        self.frame_stamps.push_back(now);
        let cutoff = now - FPS_STAMP_KEEP;
        while self
            .frame_stamps
            .front()
            .is_some_and(|stamp| *stamp < cutoff)
        {
            self.frame_stamps.pop_front();
        }
    }

    /// 真实帧率:最近 1 秒墙钟内**实际呈现**的宿主帧数。
    ///
    /// 独立于引擎 tick/render 读数,也不由最近帧间隔反算:卡顿期间窗口里
    /// 没有样本,恢复后的第一帧就显示 0,随后按实际出帧数逐帧回升。
    /// (主循环被卡住时面板本身也无法重绘,停住的是最后绘制的读数;
    /// 一旦恢复重绘,窗口过滤会立即把停滞的时长反映出来。)
    fn fps_now(&self) -> f32 {
        let cutoff = Instant::now() - FPS_WINDOW;
        self.frame_stamps.iter().filter(|stamp| **stamp >= cutoff).count() as f32
    }

    /// 构造 F1 面板快照并交给 `ui::debug_window`。
    ///
    /// 所有 `Engine` 读数在这里复制成值;`Diagnostics` 以引用传入(它每帧
    /// 已在 `diagnostics.observe` 里聚合好,不在这里复制大表)。
    fn build_ui(&mut self, ctx: &egui::Context) -> ui::UiActions {
        let report = self.engine.last_report().clone();
        let viewport = self.engine.viewport();
        let (win_w, win_h) = self.window_size();
        let held = if self.held.is_empty() {
            "-".to_string()
        } else {
            self.held.iter().cloned().collect::<Vec<_>>().join(", ")
        };
        let gpu = self
            .presenter
            .as_ref()
            .map(|p| p.adapter.clone())
            .unwrap_or_else(|| "-".to_string());
        let (mouse_mode, mouse_time_ms) = self
            .engine
            .input_settings()
            .map(|settings| {
                (
                    Some(settings.mouse_mode as i64),
                    Some(settings.mouse_time_ms),
                )
            })
            .unwrap_or((None, None));
        let cursor_visible = self.cursor_visible;
        let diagnostics = self.diagnostics.snapshot();
        let mut stepper_ui = self.stepper.ui();
        stepper_ui.engine_frame = report.frame;
        stepper_ui.clock_ms = report.clock_ms;
        let snapshot = ui::UiSnapshot {
            backend: self.engine.backend().to_string(),
            frame: report.frame,
            viewport: (viewport.width, viewport.height),
            window: (win_w, win_h),
            tick_ms: report.tick_ms,
            render_ms: report.render_ms,
            tick_avg: self.engine.tick_avg_ms(),
            render_avg: self.engine.render_avg_ms(),
            ops: report.ops,
            drawn: report.executed,
            skipped: report.skipped,
            passes: report.passes,
            layers: report.layers,
            visible: report.visible,
            drawable: report.drawable,
            textures_cached: self.engine.textures_cached(),
            textures_decoded: self.engine.textures_decoded(),
            events_drained: self.engine.events_drained(),
            events_dropped: self.engine.events_dropped(),
            sound_layers: self.engine.sound_layers(),
            cursor: self.cursor,
            held,
            gpu,
            main_finished: self.engine.main_finished(),
            diagnostics,
            mouse_mode,
            mouse_time_ms,
            cursor_visible,
            show_attention: self.show_attention,
            log_lines: self
                .console
                .as_ref()
                .map(|c| c.recent_snapshot())
                .unwrap_or_default(),
            stepper: stepper_ui,
        };
        let actions = ui::debug_window(ctx, &snapshot);
        ui::render_graph_window(
            ctx,
            &self.render_samples,
            self.fps_now(),
            &self.fps_samples,
        );
        // 步进器面板:读数来自 `snapshot.stepper`,动作/编辑值在闭包外回写。
        let mut stepper_ui = snapshot.stepper;
        let stepper_actions = ui::stepper_window(ctx, &mut stepper_ui);
        self.stepper.apply_ui(&stepper_ui, stepper_actions);
        if actions.clear_log {
            if let Some(console) = &self.console {
                console.clear_recent();
            }
        }
        actions
    }

    /// 卡住横幅的触发条件(不是 panic;引擎仍在跑,只是不推进)。
    fn attention_hint(&self) -> Option<String> {
        if !self.show_attention || self.freeze.is_some() {
            return None;
        }
        // 步进器暂停是**主人要求的停住**,不是卡住:琥珀横幅会误报。
        if self.stepper.halted() {
            return None;
        }
        // DIALOG 模态本身就在解释「为什么不动」;琥珀横幅会盖在模态上,
        // 等待回答期间不报卡住。
        if self.dialog_pending() {
            return None;
        }
        let snapshot = self.diagnostics.snapshot();
        let stuck = &snapshot.stuck;
        // 画面像素静止不进横幅:静态等待界面(标题/读档/文本等点击)可以
        // 无限期不变,窗口聚焦点击也会被记进输入计数器,“点了没命中”
        // 的推断误报(2026-10-31 主人令剔除)。像素停帧仍作为原始读数
        // 留在 F1 面板,不当报警。
        let notable = stuck.last_fatal.is_some()
            || stuck.logic_stall_frames >= 60
            || (!stuck.drawable && stuck.logic_stall_frames > 5);
        if notable {
            Some(stuck.hint())
        } else {
            None
        }
    }

    /// 是否有待回答的 DIALOG(模态期:egui 呈现 + 抑制游戏输入)。
    fn dialog_pending(&self) -> bool {
        !self.engine.pending_dialogs().is_empty()
    }

    /// 把内核的 CP932 对话框请求转成统一宿主 UI 视图(H-P1-04)。
    fn dialog_views(&self) -> Vec<yu_engine::host_ui::HostDialog> {
        self.engine.host_dialogs()
    }

    /// 把用户的回答交回内核(CP932 编码与 `LET/LETSTR` 写回由引擎完成)。
    fn apply_dialog_answer(&mut self, answer: yu_engine::host_ui::HostDialogAnswer) {
        match self.engine.answer_host_dialog(&answer) {
            Ok(()) => {
                // 只有回答成功才丢弃编辑缓冲；编码失败/越界时对话框仍在，
                // 下一帧必须保留用户已编辑的文本。
                self.dialog_inputs.remove(&answer.id);
                host_line!(
                    "yu-desktop: DIALOG#{} answered button={} (task resumes next frame)",
                    answer.id,
                    answer.button
                );
            }
            Err(diag) => host_error!(
                "yu-desktop: DIALOG#{} 回答被拒(含入力文本 CP932 编码失败): {diag}",
                answer.id
            ),
        }
    }

    /// 宿主帧数上限:`--frames` 优先,其次脚本的 `frames`。
    fn frames_limit(&self) -> Option<u64> {
        match self.opts.frames {
            Some(limit) if limit > 0 => Some(limit),
            _ => self.script_frames.map(u64::from),
        }
    }

    /// 长帧自动取证(`--spike-log`)。
    ///
    /// 每帧都取一次「本帧各命令执行次数」(线性扫一遍数百项,零字符串
    /// 分配),只有 `work_ms ≥ spike_ms` 的帧才解析命令名并落盘 —— 因此
    /// `cmds=` 严格是**这一帧**的构成,而不是「自上次长帧以来」的累计。
    /// 行内同时带引擎 `FrameReport`(层/pass/op/跳过)与后端
    /// `RenderReport`(文本/缺资产/离屏 pass),回答「这一帧在干什么」。
    fn observe_spike(
        &mut self,
        interval_ms: f64,
        work_ms: f64,
        tick_ms: f64,
        render_ms: f64,
        draw_ms: f64,
    ) {
        if self.spike_writer.is_none() {
            return;
        }
        let mut deltas = self.engine.take_command_hit_deltas();
        if work_ms < self.opts.spike_ms {
            return;
        }
        deltas.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total_ops: u64 = deltas.iter().map(|(_, hits)| *hits).sum();
        let cmds: Vec<String> = deltas
            .iter()
            .take(8)
            .map(|(opcode, hits)| format!("{}={hits}", self.engine.command_name(*opcode)))
            .collect();
        let report = self.engine.last_report().clone();
        let render = self.engine.render_report().cloned();
        let capture_ms = self.engine.capture_ms();
        let frame_build_ms = self.engine.frame_build_ms();
        let mut line = format!(
            "[spike] host={} engine={} interval={interval_ms:.1}ms work={work_ms:.1}ms \
             tick={tick_ms:.1}ms render={render_ms:.1}ms draw={draw_ms:.1}ms \
             capture={capture_ms:.1}ms frame_build={frame_build_ms:.1}ms preload={:.1}ms/{} preload_err={} \
             sdecode={:.1}ms sstream={:.1}ms sdecodes={} sframes={} sunder={} sseeks={} sslow={} \
             clock={}ms lag={}ms \
             ops={total_ops} layers={} active={} visible={} passes={} drawn={} skipped={}",
            self.frames,
            report.frame,
            self.engine.preload_ms(),
            self.engine.preload_counts().0,
            self.engine.preload_counts().1,
            report.sound_decode_ms,
            report.sound_stream_ms,
            report.sound_decodes,
            report.sound_stream_frames,
            report.sound_underruns,
            report.sound_seeks,
            report.sound_slow_seeks,
            report.clock_ms,
            report.lag_ms,
            report.layers,
            report.active_layers,
            report.visible,
            report.passes,
            report.executed,
            report.skipped,
        );
        if let Some(render) = render {
            use std::fmt::Write as _;
            if let Some(p) = self.engine.render_phases() {
                let _ = write!(
                    line,
                    " plan={:.1} snap={:.1} image={:.1} text={:.1} copy_text={:.1} \
                     rest={:.1} encode={:.1} readback={:.1} tail={:.1} \
                     text_bake={:.1} text_cpu={:.1} tcpu_rb={:.1}/{:.0} tcpu_asset={:.1}/{:.0} tcpu_cache={} tcpu_store={} text_paint={:.1} tgpu={}/{}/{} tgpu_c={} tgpu_fb={} image_paint={:.1} \
                     image_composite={:.1} decode={:.1} decode_bytes={} \
                     uploads={} upload_bytes={} draws={} copy_bytes={} copies={} snapshots_alloc={} \
                     surfaces={} blits={} alias={} reused={} materialized={} cpu_fb={}",
                    p.plan_us as f64 / 1e3,
                    p.snap_us as f64 / 1e3,
                    p.image_us as f64 / 1e3,
                    p.text_us as f64 / 1e3,
                    p.copy_text_us as f64 / 1e3,
                    p.rest_us as f64 / 1e3,
                    p.encode_us as f64 / 1e3,
                    p.readback_us as f64 / 1e3,
                    p.tail_us as f64 / 1e3,
                    p.text_bake_us as f64 / 1e3,
                    p.text_cpu_base_us as f64 / 1e3,
                    p.text_cpu_readback_us as f64 / 1e3,
                    p.text_cpu_readbacks as f64,
                    p.text_cpu_asset_us as f64 / 1e3,
                    p.text_cpu_asset_bytes as f64,
                    p.text_cpu_cached,
                    p.text_cpu_stores,
                    p.text_paint_us as f64 / 1e3,
                    p.text_gpu_layers,
                    p.text_gpu_glyphs,
                    p.text_gpu_draws,
                    p.text_gpu_cached,
                    p.text_gpu_fallback,
                    p.image_paint_us as f64 / 1e3,
                    p.image_composite_us as f64 / 1e3,
                    p.decode_us as f64 / 1e3,
                    p.decode_bytes,
                    p.uploads,
                    p.upload_bytes,
                    p.draw_calls,
                    p.copy_bytes,
                    p.copy_count,
                    p.snapshot_alloc,
                    p.surface_passes,
                    p.blits,
                    p.alias_hits,
                    p.reused_layers,
                    p.materialized,
                    p.cpu_fallbacks,
                );
                let _ = write!(
                    line,
                    " imgactions=merge:{} merge2:{} transition:{} bitwise:{} \
                     paint:{} pixel:{} sampled:{} memo=chains:{} hits:{}",
                    p.image_merge_ops,
                    p.image_merge2_ops,
                    p.image_transition_ops,
                    p.image_bitwise_ops,
                    p.image_paint_ops,
                    p.image_pixel_ops,
                    p.image_sampled_ops,
                    p.memo_chains,
                    p.memo_hits,
                );
            }
            let _ = write!(
                line,
                " text_draws={} glyphs={} text_missing={} missing_assets={} \n                 skipped_ops={} offscreen_passes={}",
                render.text_draws,
                render.text_glyphs,
                render.text_missing,
                render.missing_assets.len(),
                render.skipped_ops_total,
                render.offscreen_passes,
            );
            if !render.skipped.is_empty() {
                let skips: Vec<String> = render
                    .skipped
                    .iter()
                    .take(3)
                    .map(|skip| format!("{}:{} x{}", skip.kind, skip.reason, skip.count))
                    .collect();
                let _ = write!(line, " skip_top={}", skips.join("|"));
            }
            if !render.text_diags.is_empty() {
                let _ = write!(
                    line,
                    " text_diags={:?}",
                    render.text_diags.iter().take(2).collect::<Vec<_>>()
                );
            }
        }
        if !cmds.is_empty() {
            use std::fmt::Write as _;
            let _ = write!(line, " cmds={}", cmds.join(" "));
        }
        if let Some((script, pc, task)) = self.engine.current_position() {
            use std::fmt::Write as _;
            let _ = write!(line, " at={script}@{pc} task={task}");
        }
        if let Some(summary) = self.engine.frame_op_summary(6) {
            use std::fmt::Write as _;
            let _ = write!(
                line,
                " passtarget=screen:{} off:{} tex:{} \
                 opmix=layer:{} group:{} trans:{} mask:{} copy:{} image:{}",
                summary.screen_passes,
                summary.offscreen_passes,
                summary.texture_passes,
                summary.layer_ops,
                summary.group_ops,
                summary.transition_ops,
                summary.mask_ops,
                summary.copy_ops,
                summary.image_ops,
            );
            if !summary.top_targets.is_empty() {
                let targets: Vec<String> = summary
                    .top_targets
                    .iter()
                    .map(|(id, count)| format!("{id}:{count}"))
                    .collect();
                let _ = write!(line, " top={}", targets.join(" "));
            }
            if !summary.image_actions.is_empty() {
                let actions: Vec<String> = summary
                    .image_actions
                    .iter()
                    .take(8)
                    .map(|(name, count)| format!("{name}:{count}"))
                    .collect();
                let _ = write!(line, " imgacts={}", actions.join(","));
            }
            let _ = write!(
                line,
                " logs=image:{} copy:{}",
                summary.image_log_len, summary.copy_log_len
            );
        }
        use std::io::Write as _;
        let writer = self.spike_writer.as_mut().expect("checked above");
        if writeln!(writer, "{line}").is_ok() {
            let _ = writer.flush();
            self.spike_rows += 1;
        }
    }

    /// 长 tick 的逐命令耗时(top-8;`--profile-commands` 诊断)。
    fn observe_tick_profile(&mut self, tick_ms: f64) {
        if !self.profile_commands || tick_ms < self.opts.spike_ms {
            return;
        }
        let (rows, total_ns) = self.engine.take_command_profile(8);
        if rows.is_empty() {
            return;
        }
        host_line!(
            "[cmdprofile] host={} tick={tick_ms:.1}ms sampled_total={:.1}ms",
            self.frames,
            total_ns as f64 / 1e6
        );
        for (name, hits, ns) in rows {
            host_line!(
                "  {name}: {:.1}ms ({:.1}%) hits={hits} avg={:.3}us/op",
                ns as f64 / 1e6,
                ns as f64 * 100.0 / total_ns.max(1) as f64,
                ns as f64 / hits.max(1) as f64 / 1000.0
            );
        }
        for (name, script, pc, hits) in self.engine.take_profile_sites(5) {
            let line = self
                .engine
                .script_position(script, pc)
                .map(|line| format!(" line {line}"))
                .unwrap_or_default();
            host_line!(
                "  [site] {name} {} pc{pc}{line} hits={hits}",
                self.engine.script_name(script)
            );
        }
    }

    /// 记录一帧节奏样本(逐帧 CSV + 退出摘要)。
    fn record_frame(
        &mut self,
        interval_ms: f64,
        work_ms: f64,
        tick_ms: f64,
        render_ms: f64,
        draw_ms: f64,
    ) {
        let host_frame = self.frames;
        let report = self.engine.last_report();
        let engine_frame = report.frame;
        let clock_ms = report.clock_ms;
        let lag_ms = report.lag_ms;
        let sound_decode_ms = report.sound_decode_ms;
        let sound_stream_ms = report.sound_stream_ms;
        let sound_decodes = report.sound_decodes;
        let sound_stream_frames = report.sound_stream_frames;
        let sound_underruns = report.sound_underruns;
        let sound_seeks = report.sound_seeks;
        let sound_slow_seeks = report.sound_slow_seeks;
        // 渲染曲线:每宿主帧一个样本,环形只留最近 N 个。面板关闭期间
        // 也采样,打开时看到的是真实历史而不是重新开始的空曲线。
        self.render_samples.push_back(render_ms as f32);
        while self.render_samples.len() > ui::RENDER_GRAPH_SAMPLES {
            self.render_samples.pop_front();
        }
        // FPS 曲线:同一滚动窗口;数值来自独立的 1 秒实际呈现统计。
        let fps = self.fps_now();
        self.fps_samples.push_back(fps);
        while self.fps_samples.len() > ui::RENDER_GRAPH_SAMPLES {
            self.fps_samples.pop_front();
        }
        self.frame_rows.push(FrameRow {
            host_frame,
            engine_frame,
            interval_ms,
            work_ms,
            tick_ms,
            render_ms,
            draw_ms,
            phases: self.engine.render_phases(),
            clock_ms,
            lag_ms,
            sound_decode_ms,
            sound_stream_ms,
            sound_decodes,
            sound_stream_frames,
            sound_underruns,
            sound_seeks,
            sound_slow_seeks,
        });
        // 长跑有界:只保留最近 20 万帧(约 55 分钟@60fps)。
        if self.frame_rows.len() > FRAME_STATS_CAP {
            self.frame_rows.drain(..FRAME_STATS_CAP / 2);
        }
    }

    /// 真实输入事件入队(时间戳 + 当前已完成的逻辑帧);下一次 tick
    /// 消费后由 `flush_input_latency` 结算“事件 → 画完”的毫秒与逻辑帧差。
    fn note_input_event(&mut self, kind: &'static str) {
        if self.pending_inputs.len() < PENDING_INPUT_CAP {
            self.pending_inputs
                .push((Instant::now(), kind, self.engine.frame()));
        }
    }

    fn flush_input_latency(&mut self) {
        if self.pending_inputs.is_empty() {
            return;
        }
        let now = Instant::now();
        let now_frame = self.engine.frame();
        for (at, kind, event_frame) in self.pending_inputs.drain(..) {
            let lag_frames = now_frame.saturating_sub(event_frame);
            self.input_latencies.push((
                now.duration_since(at).as_secs_f64() * 1000.0,
                lag_frames,
                kind,
            ));
        }
        if self.input_latencies.len() > INPUT_LATENCY_CAP {
            self.input_latencies.drain(..INPUT_LATENCY_CAP / 2);
        }
    }

    /// 打印指定宿主帧的 VM 命令耗时 top-10(`--profile-frames`)。
    fn print_profile(&mut self) {
        if !self.profile_frames.contains(&self.frames) {
            return;
        }
        let (rows, total_ns) = self.engine.take_command_profile(10);
        if rows.is_empty() {
            return;
        }
        host_line!(
            "[profile] command time (host frame {}, engine frame {}, sampled total {:.1}ms):",
            self.frames,
            self.engine.last_report().frame,
            total_ns as f64 / 1e6
        );
        for (name, hits, ns) in rows {
            let ms = ns as f64 / 1e6;
            let share = if total_ns > 0 {
                ns as f64 * 100.0 / total_ns as f64
            } else {
                0.0
            };
            let per_op = if hits > 0 {
                ns as f64 / hits as f64 / 1000.0
            } else {
                0.0
            };
            host_line!("  {name}: {ms:.1}ms ({share:.1}%) hits={hits} avg={per_op:.3}us/op");
        }
        let [calls, init, ty, other, skips, rows] = self.engine.varact_stats();
        host_line!(
            "  [varact] calls={calls} init={init} type={ty} other={other} \
             restore_skips={skips} restore_rows={rows}"
        );
        for ((script, pc), hits) in self.engine.take_varact_sites(5) {
            host_line!(
                "  [varact site] {} pc{pc} hits={hits}",
                self.engine.script_name(script)
            );
        }
        let (ops, bytes) = self.engine.varact_op_stats();
        host_line!(
            "  [varact ops] copy={} cut={} upper={} upper2={} lower={} lower2={} \
             hantozen={} zentohan={} src_bytes={bytes}",
            ops[0],
            ops[1],
            ops[2],
            ops[3],
            ops[4],
            ops[5],
            ops[6],
            ops[7]
        );
        // 调用点:回答“这 50 万条 LET 到底来自哪”。
        for (name, script, pc, hits) in self.engine.take_profile_sites(10) {
            let line = self
                .engine
                .script_position(script, pc)
                .map(|line| format!(" line {line}"))
                .unwrap_or_default();
            host_line!(
                "  [site] {name} {} pc{pc}{line} hits={hits}",
                self.engine.script_name(script)
            );
        }
    }

    /// 退出时的节奏/输入延迟摘要,可选逐帧 CSV(`--frame-stats`)。
    fn finish_timing(&mut self) {
        // 前 5 帧含首帧场景装载,单列;稳态口径从第 6 帧起。
        let mut steady: Vec<f64> = self
            .frame_rows
            .iter()
            .filter(|row| row.host_frame > 5)
            .map(|row| row.interval_ms)
            .collect();
        if !steady.is_empty() {
            let n = steady.len();
            let avg = steady.iter().sum::<f64>() / n as f64;
            steady.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p50 = steady[n / 2];
            let p95 = steady[(n * 95 / 100).min(n - 1)];
            let max = steady[n - 1];
            host_line!(
                "frame pacing (steady, skip first 5): n={n} avg={avg:.2}ms p50={p50:.2}ms \
                 p95={p95:.2}ms max={max:.2}ms => {:.1}fps",
                1000.0 / avg
            );
        }
        let first: Vec<String> = self
            .frame_rows
            .iter()
            .take(5)
            .map(|row| format!("{:.1}", row.interval_ms))
            .collect();
        if !first.is_empty() {
            host_line!("frame pacing (first 5 intervals): {} ms", first.join(", "));
        }
        if !self.input_latencies.is_empty() {
            let mut by_kind: std::collections::BTreeMap<&'static str, Vec<(f64, u64)>> =
                std::collections::BTreeMap::new();
            for (ms, lag_frames, kind) in &self.input_latencies {
                by_kind.entry(*kind).or_default().push((*ms, *lag_frames));
            }
            for (kind, mut samples) in by_kind {
                let n = samples.len();
                let avg_ms = samples.iter().map(|(ms, _)| *ms).sum::<f64>() / n as f64;
                let avg_frames = samples.iter().map(|(_, lag)| *lag as f64).sum::<f64>() / n as f64;
                samples.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                let p95_ms = samples[(n * 95 / 100).min(n - 1)].0;
                let max_ms = samples[n - 1].0;
                let mut lag_samples: Vec<u64> = samples.iter().map(|(_, lag)| *lag).collect();
                lag_samples.sort_unstable();
                let p95_frames = lag_samples[(n * 95 / 100).min(n - 1)];
                let max_frames = lag_samples[n - 1];
                host_line!(
                    "input latency [{kind}]: n={n} avg={avg_ms:.2}ms p95={p95_ms:.2}ms \
                     max={max_ms:.2}ms | frames avg={avg_frames:.2} p95={p95_frames} \
                     max={max_frames}"
                );
            }
        }
        if let Some(path) = self.opts.frame_stats.clone() {
            // 渲染子阶段列(微秒→毫秒):`plan/snap/image/text/copy_text/rest/
            // encode/readback/tail` 是阶段,`text_bake/text_paint/image_paint/
            // image_composite` 是阶段内部的细项,最后四项是计数。
            // soft 后端不提供 ⇒ 全部留空(列数不变,分析侧按空值处理)。
            let mut text = String::from(
                "host_frame,engine_frame,interval_ms,work_ms,tick_ms,render_ms,draw_ms,\
                 plan_ms,snap_ms,image_ms,text_ms,copy_text_ms,rest_ms,encode_ms,\
                 readback_ms,tail_ms,text_bake_ms,text_paint_ms,text_hash_ms,text_base_ms,\
                 image_paint_ms,image_pixel_ms,image_composite_ms,\
                 uploads,upload_bytes,upload_asset_bytes,draw_calls,readback_bytes,\
                 merge_ops,merge2_ops,paint_ops,pixel_ops,memo_chains,memo_hits,\
                 surface_passes,blits,alias_hits,reused_layers,materialized,cpu_fallbacks,\
                 copy_bytes,copy_count,\
                 decode_ms,decode_bytes,clock_ms,lag_ms,\
                 sound_decode_ms,sound_stream_ms,sound_decodes,sound_stream_frames,\
                 sound_underruns,sound_seeks,sound_slow_seeks,text_gpu_layers,text_gpu_glyphs,text_gpu_draws,text_gpu_cached,text_gpu_fallback\n",
            );
            for row in &self.frame_rows {
                use std::fmt::Write as _;
                let _ = write!(
                    text,
                    "{},{},{:.3},{:.3},{:.3},{:.3},{:.3}",
                    row.host_frame,
                    row.engine_frame,
                    row.interval_ms,
                    row.work_ms,
                    row.tick_ms,
                    row.render_ms,
                    row.draw_ms
                );
                match row.phases {
                    Some(p) => {
                        let _ = writeln!(
                            text,
                            ",{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},\
                             {:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},\
                             {},{},{},{},{},{},\
                             {},{},{},{},{},{},{},{},\
                             {:.3},{},{},{},{:.3},{:.3},{},{},{},{},{},{},{},{},{},{}",
                            p.plan_us as f64 / 1e3,
                            p.snap_us as f64 / 1e3,
                            p.image_us as f64 / 1e3,
                            p.text_us as f64 / 1e3,
                            p.copy_text_us as f64 / 1e3,
                            p.rest_us as f64 / 1e3,
                            p.encode_us as f64 / 1e3,
                            p.readback_us as f64 / 1e3,
                            p.tail_us as f64 / 1e3,
                            p.text_bake_us as f64 / 1e3,
                            p.text_paint_us as f64 / 1e3,
                            p.text_hash_us as f64 / 1e3,
                            p.text_base_us as f64 / 1e3,
                            p.image_paint_us as f64 / 1e3,
                            p.image_pixel_us as f64 / 1e3,
                            p.image_composite_us as f64 / 1e3,
                            p.uploads,
                            p.upload_bytes,
                            p.upload_asset_bytes,
                            p.draw_calls,
                            p.readback_bytes,
                            p.image_merge_ops,
                            p.image_merge2_ops,
                            p.image_paint_ops,
                            p.image_pixel_ops,
                            p.memo_chains,
                            p.memo_hits,
                            p.surface_passes,
                            p.blits,
                            p.alias_hits,
                            p.reused_layers,
                            p.materialized,
                            p.cpu_fallbacks,
                            p.copy_bytes,
                            p.copy_count,
                            p.decode_us as f64 / 1e3,
                            p.decode_bytes,
                            row.clock_ms,
                            row.lag_ms,
                            row.sound_decode_ms,
                            row.sound_stream_ms,
                            row.sound_decodes,
                            row.sound_stream_frames,
                            row.sound_underruns,
                            row.sound_seeks,
                            row.sound_slow_seeks,
                            row.phases.map_or(0, |p| p.text_gpu_layers),
                            row.phases.map_or(0, |p| p.text_gpu_glyphs),
                            row.phases.map_or(0, |p| p.text_gpu_draws),
                            row.phases.map_or(0, |p| p.text_gpu_cached),
                            row.phases.map_or(0, |p| p.text_gpu_fallback)
                        );
                    }
                    None => {
                        let _ = writeln!(text, ",{0}", ",".repeat(50));
                    }
                }
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            match std::fs::write(&path, text) {
                Ok(()) => host_line!(
                    "frame stats: {} rows → {}",
                    self.frame_rows.len(),
                    path.display()
                ),
                Err(error) => {
                    host_error!("yu-desktop: 写逐帧统计 {} 失败: {error}", path.display())
                }
            }
        }
        if let Some(mut writer) = self.spike_writer.take() {
            use std::io::Write as _;
            let _ = writer.flush();
            host_line!("spike log: {} rows", self.spike_rows);
        }
    }

    fn finish(&mut self) {
        // 步进器:退出前把环形缓冲里还没落盘的帧写出去 —— 主人看到问题
        // 直接关窗口,现场也不能丢。
        if self.stepper.has_ring() {
            match self.stepper.dump_ring() {
                Ok(count) => host_line!(
                    "yu-desktop: stepper 退出补写 {count} 帧 → {}",
                    self.stepper.dir().display()
                ),
                Err(error) => host_error!("yu-desktop: stepper 退出补写失败: {error}"),
            }
        }
        if self.stepper.ui().captured > 0 {
            host_line!(
                "yu-desktop: stepper 共落盘 {} 帧 → {}",
                self.stepper.ui().captured,
                self.stepper.dir().display()
            );
        }
        if let Some(path) = self.opts.shot.clone() {
            // 流式模式下 last_surface 是上一帧后缓冲;截图前同步读回当前帧。
            let _ = self.engine.refresh_screen_surface();
            match self.engine.write_png(&path) {
                Ok(bytes) => host_line!("shot: {} ({bytes} bytes)", path.display()),
                Err(error) => host_error!("yu-desktop: 写截图失败: {error}"),
            }
        }
        let elapsed = self.started.elapsed().as_secs_f64();
        let fps = if elapsed > 0.0 {
            self.frames as f64 / elapsed
        } else {
            0.0
        };
        host_line!(
            "yu-desktop: frames={} elapsed={elapsed:.2}s avg_fps={fps:.1} backend={} viewport={}x{}",
            self.frames,
            self.engine.backend(),
            self.viewport.0,
            self.viewport.1
        );
        if let Some((composites, offscreen, snapshots)) = self.engine.gpu_resource_counts() {
            host_line!(
                "yu-desktop: gpu targets composites={composites} offscreen={offscreen}                  snapshots={snapshots} textures={} target_bytes={}MB",
                self.engine.textures_cached(),
                self.engine.target_bytes().unwrap_or(0) / (1024 * 1024)
            );
        }
        self.finish_timing();
        // 退出时把诊断摘要写进日志(JSONL + 控制台):即使窗口一闪而过,
        // 复盘也能看到挂号表与“为什么卡”的判定。
        //
        // 级别按 Diag 自身 severity 映射,**不能一律 ERROR**:Verbose 跟踪
        // 不是错误;默认门面级别 warn 时也不该被它刷屏。排序同理——旧
        // 实现按 last_frame 取前 12,高频 Verbose 会把真正的
        // Unimplemented/Recoverable 挤出摘要(2026-11-25 v555 实测)。
        let snapshot = self.diagnostics.snapshot();
        let has_actionable = snapshot.diag_rows.iter().any(|row| {
            matches!(
                row.severity,
                yu_log::Severity::Fatal
                    | yu_log::Severity::Unimplemented
                    | yu_log::Severity::Recoverable
            )
        });
        let header_level = if snapshot.stuck.last_fatal.is_some() {
            log::Level::Error
        } else if has_actionable {
            // 有需要动作的挂号时,头部与明细同一档出现;纯 Info/Verbose 的
            // 会话保持安静(默认门面级别 warn)。
            log::Level::Warn
        } else {
            log::Level::Info
        };
        log::log!(
            target: "yu-desktop",
            header_level,
            "exit diag: total={} engine_frame={} main_finished={} stuck=\"{}\" fatal={:?}",
            self.diagnostics.total_diags(),
            snapshot.stuck.engine_frame,
            self.engine.main_finished(),
            snapshot.stuck.hint(),
            snapshot.stuck.last_fatal
        );
        let mut rows: Vec<&crate::diagnostics::DiagRow> = snapshot.diag_rows.iter().collect();
        rows.sort_by_key(|row| {
            (
                severity_rank(row.severity),
                std::cmp::Reverse(row.count),
                row.code.as_str(),
            )
        });
        for row in rows.into_iter().take(12) {
            let level = match row.severity {
                yu_log::Severity::Fatal => log::Level::Error,
                yu_log::Severity::Unimplemented | yu_log::Severity::Recoverable => {
                    log::Level::Warn
                }
                yu_log::Severity::Info => log::Level::Info,
                yu_log::Severity::Verbose => log::Level::Debug,
            };
            log::log!(
                target: "yu-desktop",
                level,
                "diag {} severity={} count={} last_frame={} at {}",
                row.code,
                row.severity.as_str(),
                row.count,
                row.last_frame,
                row.last_where
            );
        }
        if let Some(freeze) = &self.freeze {
            log::error!(
                target: "yu-desktop",
                "exit frozen: phase={} msg={} location={} engine_frame={}",
                freeze.record.phase.as_str(),
                freeze.record.message,
                freeze.record.location,
                freeze.record.engine_frame
            );
        }
        // 退出前同步落盘:stderr 走 64KB 块缓冲、JSONL 走后台队列,而
        // `yu-cli` 最后是 `process::exit`(不跑析构)—— 不显式 flush 会丢尾部。
        if let Some(console) = &self.console {
            console.flush();
        } else if let Some(console) = HOST_CONSOLE.get() {
            console.flush();
        }
    }

    /// 唤醒目标:`next_frame` 前 0.8ms。
    ///
    /// Windows 的 `WaitUntil` 实测比截止时间晚 ~0.3ms;提前量让工作正好
    /// 落在截止时间上,避免 60Hz 下每十几帧错过一次 vblank(58.8fps)。
    /// 只提前唤醒,不改变 `next_frame` 的节拍相位。
    fn wait_target(&self) -> Instant {
        self.next_frame
            .checked_sub(Duration::from_micros(WAIT_LEAD_US))
            .unwrap_or(self.next_frame)
    }

    /// 固定节拍推进(目标 60Hz):截止时间按帧长递增,而不是“本帧工作
    /// 结束后再睡满一帧”。后者把每帧耗时与睡眠串行,实测把 60Hz 压到
    /// ~38fps(P1 §5.7)。
    ///
    /// 错过截止时间时**对齐到下一个未来槽位**(保留相位),而不是
    /// `now + frame`——后者等于把本帧工作和一整帧睡眠再次串行。
    /// 不补跑逻辑帧:实时钟走的是**墙钟**(`tick_realtime`),漏掉的
    /// 时间会一次性体现在下一次 tick 的 delta 里(官方 `_OS_TIME` 语义),
    /// 不再有 `max_step` 截断可依赖——这是有意的:截断会让动画永久变慢。
    fn schedule_next_frame(&mut self, event_loop: &ActiveEventLoop) {
        let frame = Duration::from_secs_f64(1.0 / f64::from(self.opts.fps.max(1)));
        self.next_frame += frame;
        let now = Instant::now();
        if self.next_frame <= now {
            let behind = now.duration_since(self.next_frame);
            let missed = (behind.as_nanos() / frame.as_nanos().max(1)) as u32 + 1;
            self.next_frame += frame.saturating_mul(missed);
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(self.wait_target()));
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let (vw, vh) = self.viewport;
        // 窗口客户区 = **物理像素**的 yscfg 分辨率,不是逻辑像素。
        //
        // 官方 v555 exe 的 manifest 是 `<dpiAware>True/PM</dpiAware>`,
        // `FUN_00457788` 把 `in_ECX[3]/[4]`(= yscfg 宽高)直接交给
        // `CreateWindowExA`;DPI-aware 进程里这就是物理像素。
        // 旧实现用 `LogicalSize`:150% 缩放时 winit 再乘 1.5,1920×1080 的
        // 工程变成 2880×1620 的窗口,和官方对不上(2026-11-25 取证)。
        let physical = PhysicalSize::new(
            self.opts.width.unwrap_or(vw),
            self.opts.height.unwrap_or(vh),
        );
        let mut attrs = Window::default_attributes()
            .with_title(self.opts.title.clone())
            .with_inner_size(physical)
            .with_min_inner_size(LogicalSize::new(320.0, 240.0));
        if let Some(icon) = self.opts.icon.as_ref().and_then(window_icon) {
            attrs = attrs.with_window_icon(Some(icon));
        }
        if self.opts.fullscreen {
            attrs = attrs.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        let window = match event_loop.create_window(attrs) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.fail(event_loop, format!("创建窗口失败: {error}"));
                return;
            }
        };
        let presenter = match self.engine.wgpu_renderer() {
            Some(renderer) => Presenter::new(window.clone(), self.opts.pixel, renderer.gpu()),
            None => {
                Err("桌面宿主需要 --backend wgpu(当前引擎是 soft);请用 --backend wgpu".to_string())
            }
        };
        let presenter = match presenter {
            Ok(presenter) => presenter,
            Err(error) => {
                self.fail(event_loop, error);
                return;
            }
        };
        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(
            &presenter.device,
            presenter.format,
            egui_wgpu::RendererOptions::default(),
        );
        host_line!(
            "yu-desktop: window={}x{} viewport={}x{} gpu={} format={:?}",
            window.inner_size().width,
            window.inner_size().height,
            vw,
            vh,
            presenter.adapter,
            presenter.format
        );
        self.window = Some(window.clone());
        self.presenter = Some(presenter);
        self.egui_state = Some(egui_state);
        self.egui_renderer = Some(egui_renderer);
        // 先给一张黑帧,避免首 tick(~2s)期间窗口空白。
        self.last_surface = Some(Arc::new(Surface {
            width: vw.max(1),
            height: vh.max(1),
            rgba: [0, 0, 0, 255].repeat(vw.max(1) as usize * vh.max(1) as usize),
        }));
        self.next_frame = Instant::now();
        // 窗口/交换链/首张呈现的初始化时间**不计入首帧 delta**:否则脚本
        // 在 f1 读到的 `_OS_TIME` 会凭空多出数百 ms,开场的第一个淡出
        // 直接跳到中段(启动期本来就有字体/纹理/场景构建长帧)。
        self.engine.reset_realtime_clock();
        window.request_redraw();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window.id() != window_id {
            return;
        }
        // egui 只在面板/冻结横幅/DIALOG 模态真正可见时才允许消费游戏输入。
        // 惰性化后 `egui_ctx` 保留“上一帧指针在面板上”的记忆;若仍按它
        // 拦截事件,隐藏面板后游戏会永久收不到鼠标/键盘。
        // DIALOG 模态期间官方引擎是同步阻塞(0x440370 暂停计时器):
        // 指针/滚轮/键盘一律不进游戏,只喂 egui(模态按钮/输入框)。
        let dialog_pending = self.dialog_pending();
        let egui_ui_active = self.show_debug || self.freeze.is_some() || dialog_pending;
        let egui_consumed = {
            let response = self
                .egui_state
                .as_mut()
                .map(|state| state.on_window_event(&window, &event));
            egui_ui_active && response.is_some_and(|response| response.consumed)
        };

        match event {
            WindowEvent::CloseRequested => {
                // 引擎语义:WM_CLOSE 只推 `@_WINDOW_EXEC_CLOSE=1`,由脚本
                // 弹确认框/决定是否 END;宿主不得直接退出。脚本不处理时,
                // 第二次关闭请求强制退出(宿主兜底,不是引擎语义)。
                self.close_requests += 1;
                match panic_guard::close_decision(
                    self.engine.lifecycle().is_terminal(),
                    self.close_requests,
                ) {
                    CloseAction::Exit => {
                        self.stopping = true;
                        event_loop.exit();
                    }
                    CloseAction::SignalEngine => {
                        self.engine.request_window_close();
                        host_line!("yu-desktop: close requested → @_WINDOW_EXEC_CLOSE=1");
                    }
                }
            }
            WindowEvent::Resized(size) => {
                // 0x0(=最小化)不重配 surface:`Presenter::resize` 显式忽略,
                // 保持上一张有效配置;还原时的 Resized 会带回真实尺寸。
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.resize(size.width, size.height);
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let size = window.inner_size();
                if let Some(presenter) = self.presenter.as_mut() {
                    presenter.resize(size.width, size.height);
                }
            }
            WindowEvent::Focused(false) => self.release_all(),
            WindowEvent::RedrawRequested => self.draw(event_loop),
            WindowEvent::CursorMoved { position, .. } => {
                if !(egui_consumed
                    || egui_ui_active && self.egui_ctx.egui_wants_pointer_input()
                    || dialog_pending)
                {
                    self.note_mouse_activity(MouseActivity::Move);
                    self.update_cursor_from_position(position.x, position.y);
                    self.note_input_event("cursor");
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if egui_consumed
                    || (egui_ui_active && self.egui_ctx.egui_wants_pointer_input())
                    || dialog_pending
                {
                    return;
                }
                if let Some(name) = winit_pointer_button(button).name() {
                    if state == ElementState::Pressed {
                        self.note_mouse_activity(MouseActivity::Click);
                    }
                    self.set_button(name, state == ElementState::Pressed);
                    self.note_input_event("mouse");
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if egui_consumed
                    || (egui_ui_active && self.egui_ctx.egui_wants_pointer_input())
                    || dialog_pending
                {
                    return;
                }
                // 引擎 `FUN_0045a3b4` WM_MOUSEWHEEL → 一格脉冲;脚本读
                // `_MOUSE_U/_MOUSE_D`(ycd 码 5/6)。winit 正 y = 向上。
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => f64::from(y),
                    MouseScrollDelta::PixelDelta(position) => position.y,
                };
                if let Some(name) = wheel_button(dy) {
                    self.note_mouse_activity(MouseActivity::Wheel);
                    self.engine.pulse_input(name);
                    self.note_input_event("wheel");
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                let pressed = event.state == ElementState::Pressed;
                // 冻结后 Esc = 退出(横幅上的 “Esc / Quit” 提示)。
                if self.freeze.is_some() && pressed && code == KeyCode::Escape {
                    host_line!("yu-desktop: Esc while frozen → exit");
                    self.stopping = true;
                    event_loop.exit();
                    return;
                }
                // F1 只在显式启用调试面板(`--debug-ui`)时归宿主;否则
                // 透传给游戏(引擎不把 F1 当调试键)。
                if code == KeyCode::F1 && pressed && !event.repeat && self.opts.debug_ui {
                    self.show_debug = !self.show_debug;
                    return;
                }
                // 步进器快捷键:只在调试面板启用时归宿主,且不吃 repeat
                // (按住不放不该连续推进几百帧)。
                if self.opts.debug_ui && pressed && !event.repeat {
                    match code {
                        KeyCode::F5 => {
                            self.stepper.toggle_pause();
                            host_line!(
                                "yu-desktop: stepper 手动暂停={}",
                                self.stepper.paused()
                            );
                            return;
                        }
                        KeyCode::F6 => {
                            let frames = self.stepper.step_frames();
                            self.stepper.request_step(frames);
                            host_line!("yu-desktop: stepper 推进 {frames} 帧");
                            return;
                        }
                        KeyCode::F7 => {
                            self.stepper.request_step(1);
                            return;
                        }
                        KeyCode::F8 => {
                            self.stepper.toggle_record();
                            host_line!(
                                "yu-desktop: stepper 录制={} (目录 {})",
                                self.stepper.recording(),
                                self.stepper.dir().display()
                            );
                            return;
                        }
                        KeyCode::F9 => {
                            self.stepper.request_capture();
                            return;
                        }
                        _ => {}
                    }
                }
                if egui_consumed
                    || (egui_ui_active
                        && (self.egui_ctx.egui_wants_keyboard_input()
                            || self.egui_ctx.egui_wants_pointer_input()))
                    || dialog_pending
                {
                    return;
                }
                if pressed && !event.repeat {
                    self.last_keyboard_activity_ms = self.now_ms();
                }
                if let Some(name) = key_button(&key_code_name(code)) {
                    self.set_button(&name, pressed);
                    self.note_input_event("key");
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.stopping {
            event_loop.exit();
            return;
        }
        self.pump_capture();
        let now = Instant::now();
        let wait_target = self.wait_target();
        if now < wait_target {
            event_loop.set_control_flow(ControlFlow::WaitUntil(wait_target));
            return;
        }
        let frame_started = Instant::now();
        let interval_ms = frame_started
            .duration_since(self.last_frame_start)
            .as_secs_f64()
            * 1000.0;
        self.last_frame_start = frame_started;

        // ---- 冻结:不再推进引擎,只出横幅帧(保留最后一帧) ----
        let keep_drawing = self
            .freeze
            .as_ref()
            .map(panic_guard::Freeze::keep_drawing)
            .unwrap_or(false);
        if self.freeze.is_some() {
            if keep_drawing {
                let draw_started = Instant::now();
                let outcome =
                    panic_guard::catch(Phase::Draw, self.frames, self.engine.frame(), || {
                        self.draw(event_loop)
                    });
                let draw_ms = draw_started.elapsed().as_secs_f64() * 1000.0;
                if let Err(record) = outcome {
                    self.enter_freeze(record);
                }
                if self.frames <= 8 || self.frames.is_multiple_of(60) {
                    host_error!("frame {} (frozen): draw={draw_ms:.1}ms", self.frames);
                }
            }
            self.frames = self.frames.saturating_add(1);
            let work_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
            self.record_frame(interval_ms, work_ms, 0.0, 0.0, 0.0);
            if let Some(limit) = self.frames_limit() {
                if self.frames >= limit {
                    host_line!(
                        "yu-desktop: frame limit {limit} reached while frozen;                          保留最后一帧并退出(进程未崩溃)"
                    );
                    self.stopping = true;
                    event_loop.exit();
                    return;
                }
            }
            self.schedule_next_frame(event_loop);
            return;
        }

        // 脚本在 tick 内读 `@_MOUSE_X/Y`;坐标来源只有 `CursorMoved`
        // (与 winit/系统一致的普通鼠标路径,不做额外轮询)。
        self.apply_script(event_loop);
        if self.stopping {
            event_loop.exit();
            return;
        }

        // ---- 帧步进器:本帧推进 / 定步推进 / 停住 ----
        //
        // HALT 时**不 tick**:逻辑帧号、逻辑时钟、脚本任务全部冻住,只重绘
        // 最后一帧。这跟「卡住」不是一回事(诊断横幅由 `attention_hint`
        // 抑制),是主人明确要求停住。
        //
        // `--step-to` 是同一套机制的自动化:还没到目标帧就喂一帧步进,
        // 到了就把待办清掉、保持暂停(之后由主人 F5/F6 接管)。
        if let Some(target) = self.step_to {
            if self.engine.frame() < target {
                if self.stepper.pending_steps() == 0 {
                    self.stepper.request_step(1);
                }
            } else {
                host_line!(
                    "yu-desktop: --step-to {target} 已到达(逻辑帧 {}),保持暂停",
                    self.engine.frame()
                );
                self.step_to = None;
            }
        }
        let tick_kind = self.stepper.tick_kind();
        if tick_kind == stepper::TickKind::Halt {
            let draw_started = Instant::now();
            if let Err(record) =
                panic_guard::catch(Phase::Draw, self.frames, self.engine.frame(), || {
                    self.draw(event_loop)
                })
            {
                self.enter_freeze(record);
            }
            let draw_ms = draw_started.elapsed().as_secs_f64() * 1000.0;
            self.frames = self.frames.saturating_add(1);
            let work_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
            // 暂停帧也进录制环形缓冲:主人按「抓取」时想取的往往正是
            // 「停在这一帧」的样子。
            //
            // 与实时路径同理:零拷贝上屏时 `last_surface` 可能是上一帧后
            // 缓冲,必须同步读回当前屏幕再取证(否则落盘的是过期/黑色帧)。
            if self.stepper.wants_capture(stepper::Phase::Live) {
                if let Err(error) = self.engine.refresh_screen_surface() {
                    host_error!("yu-desktop: 暂停帧取证读回失败: {error}");
                }
                if let Some(fresh) = self.engine.last_surface_shared() {
                    self.last_surface = Some(fresh);
                }
            }
            let paused_surface = self.last_surface.clone();
            if let Some(surface) = paused_surface {
                self.stepper.observe(
                    &self.engine,
                    self.diagnostics.snapshot(),
                    self.frames,
                    stepper::Timings {
                        interval_ms,
                        draw_ms,
                    },
                    stepper::Phase::Live,
                    Some(surface),
                );
            }
            self.record_frame(interval_ms, work_ms, 0.0, 0.0, draw_ms);
            if let Some(limit) = self.frames_limit() {
                if self.frames >= limit {
                    host_line!("yu-desktop: frame limit {limit} reached while paused");
                    self.stopping = true;
                    event_loop.exit();
                    return;
                }
            }
            self.schedule_next_frame(event_loop);
            return;
        }

        // 从暂停恢复(或从推进切回实时)时丢弃暂停期间的墙钟:恢复后的
        // 第一帧不该一次吃掉几十秒时间差(那会把动画瞬移过去)。
        if self.stepper.take_resumed() {
            self.engine.reset_realtime_clock();
            host_line!("yu-desktop: 步进器恢复实时,已重置实时时钟");
        }

        // `--profile-frames` 的窗口 = 这一帧(否则第一次打印会把此前
        // 所有帧的累计都算进来,曾把設定点击误读成 1.8s)。
        if !self.profile_frames.is_empty() || self.profile_commands {
            self.engine.reset_command_profile();
        }
        let tick_started = Instant::now();
        let selftest = self.opts.panic_selftest == Some(self.frames);
        let engine_frame = self.engine.frame();
        let stepped = tick_kind == stepper::TickKind::Step;
        let outcome = panic_guard::catch(Phase::Tick, self.frames, engine_frame, || {
            if selftest {
                panic!(
                    "yu-desktop panic selftest (injected at host frame {})",
                    self.frames
                );
            }
            // 推进帧用**固定步长**(每帧 `1000/fps` 逻辑毫秒):同一脚本在
            // 任何机器上的第 N 帧都是同一个画面 —— 这是复现中间帧(眨眼)
            // 需要的口径。实时帧仍走墙钟(`@_OS_TIME` 语义)。
            if stepped || self.opts.fixed_step {
                self.engine.tick()
            } else {
                self.engine.tick_realtime()
            }
        });
        match outcome {
            Ok(Ok(rendered)) => {
                self.last_surface = Some(rendered.surface);
                self.frames += 1;
                // `WINDOW[NO=0 CAPTION=]` 的宿主动作:官方同时设置原生
                // 标题栏;gfx 只存窗口状态,WINDOWINFO 读回也在那里。
                if let Some(title) = self.engine.take_window_caption_text() {
                    log::info!(target: "yu-desktop", "window caption -> {title}");
                    if let Some(window) = self.window.as_ref() {
                        window.set_title(&title);
                    }
                }
                if stepped {
                    self.stepper.after_tick();
                }
            }
            Ok(Err(error)) => {
                self.fail(event_loop, format!("tick 失败: {error}"));
                return;
            }
            Err(record) => {
                self.enter_freeze(record);
                self.frames += 1;
                let draw_started = Instant::now();
                if let Err(record) =
                    panic_guard::catch(Phase::Draw, self.frames, self.engine.frame(), || {
                        self.draw(event_loop)
                    })
                {
                    self.enter_freeze(record);
                }
                let draw_ms = draw_started.elapsed().as_secs_f64() * 1000.0;
                host_error!(
                    "frame {}: frozen after panic (draw={draw_ms:.1}ms); engine stopped,                      last frame kept, Esc/Quit exits",
                    self.frames
                );
                self.schedule_next_frame(event_loop);
                return;
            }
        }
        // 文本取证(`YU_TEXT_TRACE=1`):逐帧记录文本状态/排版/绘制项/脚本落点。
        // 只在显式环境变量下运行,默认零开销;用于定位「剧情文本为空」的
        // VM→gfx 断点,不属于产品行为。
        if std::env::var_os("YU_TEXT_TRACE").is_some() {
            // 命令级计数(TEXT/WORD/_/RETURNCODE 等):判定「脚本到底有没有
            // 走到文本产生路径」。`text-trace` 只能看 gfx 侧结果,分不清
            // 「脚本没执行 WORD」与「执行了但 gfx 丢弃」。该接口是**取走**
            // 语义:开启 trace 的这一帧,诊断账本拿不到命令计数(调试开关
            // 的取舍,默认路径不受影响)。
            let mut deltas = self.engine.take_command_hit_deltas();
            let mut text_cmds: Vec<String> = Vec::new();
            for (opcode, hits) in deltas.drain(..) {
                let name = self.engine.command_name(opcode);
                if matches!(
                    name.as_str(),
                    "TEXT" | "WORD" | "_" | "RETURNCODE" | "CGACT" | "CG" | "CGEND" | "FONT"
                ) {
                    text_cmds.push(format!("{name}={hits}"));
                }
            }
            if !text_cmds.is_empty() {
                host_line!("[text-cmds] host={} {}", self.frames, text_cmds.join(" "));
            }
            let (bytes_len, flags_len, font_name, font_size, origin) = {
                let gfx = self.engine.gfx_state().expect("gfx state");
                let (bytes, flags, style, origin) = gfx.text_state();
                (
                    bytes.len(),
                    flags.map(|f| f.len()).unwrap_or(0),
                    style
                        .name
                        .as_deref()
                        .map(|b| String::from_utf8_lossy(b).into_owned()),
                    (style.size_x, style.size_y),
                    origin,
                )
            };
            let (layout_chars, draws, runs, layer_count, layout_target) =
                match self.engine.last_frame() {
                    Some(f) => (
                        f.text_layout.as_ref().map(|l| l.chars).unwrap_or(0),
                        f.text_draws.len(),
                        f.text.len(),
                        f.layers.len(),
                        f.text_layout
                            .as_ref()
                            .map(|l| match &l.target {
                                Some(t) => t.display(),
                                None => "<screen>".to_string(),
                            }),
                    ),
                    None => (0, 0, 0, 0, None),
                };
            // 后端报告:栅格化成功/缺字数与失败原因 —— 判定「字体问题 vs
            // 层不可见 vs 根本没正文 draw」的第一手依据。
            let (rep_draws, rep_glyphs, rep_missing, rep_skipped, rep_diags, rep_failed) =
                match self.engine.render_report() {
                    Some(r) => (
                        r.text_draws,
                        r.text_glyphs,
                        r.text_missing,
                        r.skipped_text,
                        r.text_diags.join("|"),
                        r.failed_targets.len(),
                    ),
                    None => (0, 0, 0, 0, String::new(), 0),
                };
            // 每条 `CGACT[TEXT]` 绘制项的目标层状态:层是否存在/可见/z。
            // 只在有 draw 时逐条展开(演出期 draws 可达数千,避免日志爆量),
            // 超过 8 条时只列前 8 条 + 汇总。
            let mut draw_detail = String::new();
            if draws > 0 {
                let gfx = self.engine.gfx_state().expect("gfx state");
                if let Some(f) = self.engine.last_frame() {
                    for (i, d) in f.text_draws.iter().enumerate() {
                        if i >= 8 {
                            draw_detail.push_str(&format!(" +{}more", draws - 8));
                            break;
                        }
                        let head: String = String::from_utf8_lossy(
                            &d.bytes[..d.bytes.len().min(24)],
                        )
                        .chars()
                        .flat_map(|c| c.escape_default())
                        .collect();
                        match gfx.layer(&d.target) {
                            Some(l) => {
                                // 基图种类决定文本合成能否拿到基面:`Asset` 解析
                                // 失败 = `text.layer_base: asset.missing`(整层
                                // draw 被丢弃)。`TextureRef` 走 `Debug` 打印(本
                                // crate 只在 dev 依赖里引 yu-gfx,产品路径不新增
                                // 依赖),资产键原始字节一并暴露。
                                let tex = format!("seq={} {:?}", l.seq, l.texture);
                                let tex = if tex.len() > 160 {
                                    format!("{}…", &tex[..160])
                                } else {
                                    tex
                                };
                                let size = l
                                    .image_size()
                                    .map(|s| format!("{}x{}", s.width, s.height))
                                    .unwrap_or_else(|| "-".to_string());
                                draw_detail.push_str(&format!(
                                    " [{} tgt={} n={} vis={} z={} xy=({},{}) size={size} fill={:?} tex={tex}]",
                                    i,
                                    d.target.display(),
                                    d.bytes.len(),
                                    l.visible,
                                    l.z,
                                    d.x,
                                    d.y,
                                    l.fill
                                ));
                            }
                            None => draw_detail.push_str(&format!(
                                " [{} tgt={} n={} MISSING xy=({},{})]",
                                i,
                                d.target.display(),
                                d.bytes.len(),
                                d.x,
                                d.y
                            )),
                        }
                        if i == 0 {
                            draw_detail.push_str(&format!(" b0=\"{head}\""));
                        }
                    }
                }
            }
            let pos = self.engine.current_position();
            let slen = |id: u16| {
                self.engine.debug_var_value(id).and_then(|v| match v {
                    yu_rt::value::Value::Str(b) => Some(b.len()),
                    _ => None,
                })
            };
            let (s6120, s6123, s6208, s6209) = (slen(6120), slen(6123), slen(6208), slen(6209));
            if bytes_len > 0
                || layout_chars > 0
                || draws > 0
                || s6123.unwrap_or(0) > 0
                || s6208.unwrap_or(0) > 0
                || self.frames % 120 == 0
            {
                // 目标层基图来源链:文本合成只认 `layer.texture`,但一个
                // `Asset` 键可能由 `CG[FILE]`/`CGACT[COPY2]`/`LOAD` 三条
                // 路径之一写入。判「该层本该是空白表面还是图片」必须知道
                // 谁写的、哪个 pc 写的,不能只看最终 texture。
                let mut origin_detail = String::new();
                if draws > 0 {
                    let gfx = self.engine.gfx_state().expect("gfx state");
                    if let Some(f) = self.engine.last_frame() {
                        let mut seen: Vec<String> = Vec::new();
                        for d in f.text_draws.iter() {
                            let id = d.target.display();
                            if seen.iter().any(|s| *s == id) || seen.len() >= 3 {
                                continue;
                            }
                            seen.push(id.clone());
                            let copies = gfx
                                .copies()
                                .iter()
                                .filter(|c| c.dest == d.target)
                                .count();
                            origin_detail.push_str(&format!(
                                " [origin {} copy_log_dest={copies}]",
                                id
                            ));
                        }
                    }
                }
                host_line!(
                    "[text-trace] host={} engine={} bytes={} flags={} layout={} layout_tgt={:?} draws={} runs={} layers={} rep(draws={} glyphs={} missing={} skipped_text={} failed_tgt={}) diags={:?} font={:?} size={}x{} origin={:?} v1023={:?} v6205={:?} v6240={:?} v6237={:?} v6124={:?} v6125={:?} v1150={:?} v1153={:?} s6120={:?} s6123={:?} s6208={:?} s6209={:?} pos={:?}{}",
                    self.frames,
                    self.engine.frame(),
                    bytes_len,
                    flags_len,
                    layout_chars,
                    layout_target,
                    draws,
                    runs,
                    layer_count,
                    rep_draws,
                    rep_glyphs,
                    rep_missing,
                    rep_skipped,
                    rep_failed,
                    rep_diags,
                    font_name,
                    font_size.0,
                    font_size.1,
                    origin,
                    self.engine.debug_var_int(1023),
                    self.engine.debug_var_int(6205),
                    self.engine.debug_var_int(6240),
                    self.engine.debug_var_int(6237),
                    self.engine.debug_var_int(6124),
                    self.engine.debug_var_int(6125),
                    self.engine.debug_var_int(1150),
                    self.engine.debug_var_int(1153),
                    s6120,
                    s6123,
                    s6208,
                    s6209,
                    pos,
                    draw_detail
                );
            }
        }
        // 屏幕层序取证(`YU_FRAME_LAYERS=1`):逐帧打印**屏幕 pass 实际发射的
        // 层序**与后端跳过的层。转场"突然一帧黑"这类现象只有把「本帧画了
        // 哪些层、哪些被跳过」并排看才能定位;只看 `drawn=11` 总量分不出
        // 是少了某层还是某层像素变黑。默认零开销。
        if std::env::var_os("YU_FRAME_LAYERS").is_some() {
            if let Some(f) = self.engine.last_frame() {
                // 只遍历屏幕 pass 的 op;scren 层序即最终合成序。
                let mut order: Vec<String> = Vec::new();
                for pass in &f.passes {
                    if !format!("{:?}", pass.target).contains("Screen") {
                        continue;
                    }
                    for op in &pass.ops {
                        // 紧凑格式:id / z / alpha / visible / 纹理种类。
                        // 转场"白↔黑"闪烁的判据是 alpha 或纹理种类逐帧变,
                        // 不是 op 数量变,所以这三项必须一起打印。
                        let s = format!("{op:?}");
                        // 从 Debug 文本里抠出关键字段(避免依赖 gfx 内部字段名)。
                        let id = s
                            .find("id: LayerId([")
                            .and_then(|i| {
                                let rest = &s[i + 13..];
                                let bytes: Vec<u8> = rest
                                    .split(']')
                                    .next()?
                                    .split(',')
                                    .filter_map(|t| t.trim().parse::<u8>().ok())
                                    .collect();
                                Some(String::from_utf8_lossy(&bytes).into_owned())
                            })
                            .unwrap_or_else(|| "?".into());
                        let z = s
                            .find("z: ")
                            .map(|i| {
                                s[i + 3..]
                                    .split(',')
                                    .next()
                                    .unwrap_or("?")
                                    .trim()
                                    .to_string()
                            })
                            .unwrap_or_else(|| "?".into());
                        let a = s
                            .find("alpha: ")
                            .map(|i| {
                                s[i + 7..]
                                    .split(',')
                                    .next()
                                    .unwrap_or("?")
                                    .trim()
                                    .to_string()
                            })
                            .unwrap_or_else(|| "?".into());
                        let tex = if s.contains("snapshot") {
                            "snap"
                        } else if s.contains("solid_black_1x1") {
                            "solid"
                        } else if s.contains("asset") {
                            "asset"
                        } else if s.contains("offscreen") {
                            "offs"
                        } else {
                            "?"
                        };
                        order.push(format!("{id}(z={z},a={a},{tex})"));
                    }
                }
                let missing: Vec<String> = self
                    .engine
                    .render_report()
                    .map(|r| {
                        r.skipped
                            .iter()
                            .filter(|s| s.reason.contains("asset.missing"))
                            .map(|s| s.target.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                host_line!(
                    "[frame-layers] host={} eng={} screen_ops={} missing={:?} order=[{}]",
                    self.frames,
                    self.engine.frame(),
                    order.len(),
                    missing,
                    order.join(" | ")
                );
            }
        }
        // 诊断账本:取走引擎/声音诊断、聚合 skipped、更新卡住判定。
        if let Some(surface) = self.last_surface.as_ref() {
            let host_frame = self.frames;
            self.diagnostics
                .observe(&mut self.engine, &surface.rgba, host_frame);
        }
        let tick_host_ms = tick_started.elapsed().as_secs_f64() * 1000.0;
        let draw_started = Instant::now();
        if let Err(record) =
            panic_guard::catch(Phase::Draw, self.frames, self.engine.frame(), || {
                self.draw(event_loop)
            })
        {
            self.enter_freeze(record);
            self.frames = self.frames.saturating_add(1);
            self.schedule_next_frame(event_loop);
            return;
        }
        let draw_ms = draw_started.elapsed().as_secs_f64() * 1000.0;
        let work_ms = frame_started.elapsed().as_secs_f64() * 1000.0;
        let (engine_tick_ms, engine_render_ms) = {
            let report = self.engine.last_report();
            (report.tick_ms, report.render_ms)
        };
        self.record_frame(
            interval_ms,
            work_ms,
            engine_tick_ms,
            engine_render_ms,
            draw_ms,
        );
        self.flush_input_latency();
        // 长会话资源趋势(`--res-probe`):每 60 帧一行全量计数。
        //
        // 「越玩越卡但 render 耗时不变」只能从**资源规模**和**纹理 churn** 上看:
        // 显存/合成目标/快照单调增长,或者层表面每帧新建(`created` 高、
        // `reused` 低)都会让 GPU 侧变慢,而 CPU 的 `render_ms` 完全反映不出来
        // (它只量规划)。
        if self.opts.res_probe && self.frames % 60 == 0 {
            let (cache_bytes, evicted) = self.engine.texture_cache_bytes();
            let cached = self.engine.textures_cached();
            let detail = self.engine.render_resource_snapshot().unwrap_or_default();
            let build = self.engine.frame_build_ms();
            host_line!(
                "yu-desktop: [res] frame={} assets={}MB/{}files/evicted={evicted} | {detail} \
                 | tick={engine_tick_ms:.1}ms build={build:.1}ms render={engine_render_ms:.1}ms \
                 draw={draw_ms:.1}ms interval={interval_ms:.1}ms",
                self.frames,
                cache_bytes / (1024 * 1024),
                cached,
            );
        }
        // 立绘层表面**退化判异**(`--spl-probe`):只在异常时打印。
        //
        // 立绘基图是 `solid1x1`,像素靠加工链产出;层表面一旦退化成 1×1,
        // 该层就"闪一下没了",而 `render_ms`/帧报告完全看不出来(它只是个
        // 画不出来的 1×1 quad)。
        //
        // 判据必须对照**声明尺寸**:`SPLTR10x` 这类层的声明尺寸本来就是
        // `1x1`(过渡临时层),它一直是 1×1 属于正常,报出来只是噪声。
        if self.opts.spl_probe {
            let now: Vec<(String, u32, u32)> = self.engine.sprite_surface_sizes();
            let summary = self.engine.frame_op_summary(0);
            let mut degraded: Vec<String> = Vec::new();
            for (name, w, h) in &now {
                // 声明尺寸(`Some((W, H))`):`0x0`/`None` = 未声明,不判。
                let declared = summary.as_ref().and_then(|s| {
                    s.sprite_layers
                        .iter()
                        .find(|row| row.starts_with(name))
                        .and_then(|row| {
                            let rest = row.split("size=Some((").nth(1)?;
                            let nums: Vec<u32> = rest
                                .trim_start_matches('(')
                                .split(&[',', ')', ' '][..])
                                .filter_map(|t| t.trim().parse::<u32>().ok())
                                .collect();
                            (nums.len() >= 2).then(|| (nums[0], nums[1]))
                        })
                });
                let Some((dw, dh)) = declared else { continue };
                if dw <= 8 || dh <= 8 {
                    continue; // 声明本身就小(过渡临时层),1×1 正常
                }
                if *w <= 8 || *h <= 8 {
                    degraded.push(format!("{name}={w}x{h}(decl {dw}x{dh})"));
                } else if (*w as u64) * (*h as u64) < (dw as u64) * (dh as u64) / 4 {
                    degraded.push(format!("{name}={w}x{h}(decl {dw}x{dh}, 缩小>4x)"));
                }
            }
            for line in degraded {
                let key = line.split('=').next().unwrap_or("").to_string();
                // 每层每 60 帧最多报一次:闪烁可能反复发生,只报首次会漏频率。
                let count = self.spl_shrunk_seen.entry(key).or_insert(0);
                *count += 1;
                if *count == 1 || self.frames % 60 == 0 {
                    host_error!(
                        "yu-desktop: [spl] 层表面退化 frame={} {line} 累计={count}",
                        self.frames
                    );
                }
            }
            self.spl_last_sizes = now;
        }
        self.observe_spike(interval_ms, work_ms, engine_tick_ms, engine_render_ms, draw_ms);
        self.observe_tick_profile(engine_tick_ms);
        // 帧步进器取证:推进帧逐帧立即落盘;实时帧在录制中才进环形缓冲。
        let capture_phase = if stepped {
            stepper::Phase::Step
        } else {
            stepper::Phase::Live
        };
        // 取证**必须**先同步读回当前帧。
        //
        // 零拷贝上屏(wgpu streaming)时 `last_surface` 是**上一帧后缓冲**,
        // 首帧更是空 ⇒ 直接拿它写 PNG 会得到纯黑图(实测 309 帧全黑、
        // 屏幕指纹全同)。`--shot` 路径早就有这一步(`finish` 里调
        // `refresh_screen_surface`),取证路径漏了。
        //
        // 只在真的要取证时付这次整帧读回:未开 `--capture-dir` 且无环形
        // 缓冲时 `observe` 是 no-op,不该为它每帧多拷 3.6MB。
        if self.stepper.wants_capture(capture_phase) {
            if let Err(error) = self.engine.refresh_screen_surface() {
                host_error!("yu-desktop: 取证读回屏幕失败: {error}");
            }
            if let Some(fresh) = self.engine.last_surface_shared() {
                self.last_surface = Some(fresh);
            }
        }
        let capture_surface = self.last_surface.clone();
        if let Some(surface) = capture_surface {
            // 环形缓冲只持有 `Arc<Surface>`,不复制整屏像素;证据体在入环
            // 时就冻结(见 `stepper::Stepper::observe`)。
            self.stepper.observe(
                &self.engine,
                self.diagnostics.snapshot(),
                self.frames,
                stepper::Timings {
                    interval_ms,
                    draw_ms,
                },
                capture_phase,
                Some(surface),
            );
        }
        if self.frames <= 8 || self.frames.is_multiple_of(60) {
            let report = self.engine.last_report();
            // 周期采样是**进度**不是告警:走 Verbose,默认不显示,
            // `--log-level verbose` 才出现。真正的长帧另有阈值分支
            // (下方 render_ms > 30 的 host_error!),那条保持 WARN 可见。
            host_verbose!(
                "frame {}: host_tick={tick_host_ms:.1}ms engine_tick={:.1}ms engine_render={:.1}ms draw={draw_ms:.1}ms gpu_targets={}MB",
                self.frames,
                report.tick_ms,
                report.render_ms,
                self.engine.target_bytes().unwrap_or(0) / (1024 * 1024)
            );
        }
        // 渲染侧长帧取证(文本页签曾出现 175ms render):把后端报告里
        // 的文本/跳过项打出来,区分“文本栅格化”与“VM 慢”。
        let render_ms = self.engine.last_report().render_ms;
        if render_ms > 30.0 {
            let detail = self.engine.render_report().map(|report| {
                (
                    report.ops_drawn,
                    report.layers,
                    report.active_layers,
                    report.passes,
                    report.skipped_text,
                    report.missing_assets.len(),
                    report.text_diags.clone(),
                    report
                        .skipped
                        .iter()
                        .take(3)
                        .map(|skip| format!("{}:{} x{}", skip.kind, skip.reason, skip.count))
                        .collect::<Vec<_>>(),
                )
            });
            if let Some((ops, layers, active, passes, text, missing, text_diags, skips)) = detail {
                host_error!(
                    "[render spike] frame {} render={render_ms:.1}ms ops={ops} layers={layers} \
                     active={active} passes={passes} text_runs={text} missing_assets={missing} \
                     skip_top={} text_diags={:?}",
                    self.frames,
                    skips.join(" | "),
                    text_diags.iter().take(3).collect::<Vec<_>>()
                );
            }
        }
        if self.profile_commands && (self.frames == 1 || self.frames == 4) {
            let top = self.engine.top_commands(10);
            if !top.is_empty() {
                host_line!("[profile] top commands (frame {}):", self.frames);
                for (name, hits) in top {
                    host_line!("  {name}: {hits}");
                }
            }
        }
        // `--profile-frames` 指定的帧按**耗时**打印 top-10(与上面的
        // 频度表互补:P0-6)。
        self.print_profile();
        if self.fatal.is_some() {
            return;
        }
        self.update_cursor_presentation();
        // 脚本 `END`(主任务结束)→ 正常收尾。
        // v555 的主任务走完后 title/scenario 子任务仍在跑,必须用
        // `lifecycle()`(内部已排除 live_tasks>0);单用 `main_finished`
        // 会让窗口在启动链刚跑完时提前退出。
        if self.engine.lifecycle().is_terminal() {
            self.stopping = true;
            event_loop.exit();
            return;
        }
        if let Some(limit) = self.frames_limit() {
            if self.frames >= limit {
                self.stopping = true;
                event_loop.exit();
                return;
            }
        }
        self.schedule_next_frame(event_loop);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // 真正收尾在 `run()` 里调用 `finish()`(此时 engine 仍可用)。
    }
}

/// winit 鼠标按钮 → 平台中性的指针按钮(命名与 `event.button` 同源)。
fn winit_pointer_button(button: MouseButton) -> PointerButton {
    match button {
        MouseButton::Left => PointerButton::Left,
        MouseButton::Middle => PointerButton::Middle,
        MouseButton::Right => PointerButton::Right,
        MouseButton::Back => PointerButton::Other(3),
        MouseButton::Forward => PointerButton::Other(4),
        MouseButton::Other(n) => PointerButton::Other(n),
    }
}

/// 引擎抽出的 RGBA 图标 → winit `WindowIcon`(非预乘,逐像素 clone)。
fn window_icon(image: &IconImage) -> Option<winit::window::Icon> {
    let expected = usize::try_from(image.width)
        .ok()?
        .checked_mul(usize::try_from(image.height).ok()?)?;
    if expected == 0 || image.rgba.len() != expected.checked_mul(4)? {
        return None;
    }
    Some(winit::window::Icon::from_rgba(image.rgba.clone(), image.width, image.height).ok()?)
}

/// 平台中性光标形状 → winit 光标。
fn winit_cursor_icon(shape: CursorShape) -> CursorIcon {
    match shape {
        CursorShape::Default => CursorIcon::Default,
        CursorShape::Text => CursorIcon::Text,
        CursorShape::Wait => CursorIcon::Wait,
        CursorShape::Crosshair => CursorIcon::Crosshair,
        CursorShape::VerticalArrows => CursorIcon::NsResize,
        CursorShape::DiagonalDown => CursorIcon::NwseResize,
        CursorShape::DiagonalUp => CursorIcon::NeswResize,
        CursorShape::HorizontalArrows => CursorIcon::EwResize,
        CursorShape::FourWay => CursorIcon::AllScroll,
        CursorShape::NotAllowed => CursorIcon::NotAllowed,
        CursorShape::Hand => CursorIcon::Pointer,
        CursorShape::Progress => CursorIcon::Progress,
        CursorShape::Help => CursorIcon::Help,
    }
}
