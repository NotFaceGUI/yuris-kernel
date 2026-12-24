//! `yu-host-android` · Android 宿主(NDK cdylib + JNI 入口)。
//!
//! 与桌面/浏览器宿主**共用同一份 `yu-engine` 装配**(架构 v2 §2.5):平台差异
//! 只在①端口装配与④出口出现。
//!
//! ```text
//! Java/Kotlin 侧                         本 crate(so)
//!   nativeInit(dataRoot, saveRoot, entry)  → Project::discover + Engine::new
//!   nativeTick()                           → Engine::tick_realtime()
//!   nativeFrameSize()                      → [w, h]
//!   nativeCopyFrame(int[])                 → RGBA → ARGB_8888 像素
//!   nativeSetInput(button, pressed)        → Engine::set_input
//!   nativeSetCursor(x, y)                  → Engine::set_cursor
//!   nativeStatus()                         → 诊断摘要(浮层显示)
//!   nativeVersion()                        → 构建目标标记
//!   nativeShutdown()                       → drop Engine
//! ```
//!
//! # 渲染路径
//!
//! 壳固定走 `wgpu`:Java 侧把 `TextureView` 的 Surface 交给 so,`present`
//! 模块经 `ANativeWindow` 在同一 device 上零拷贝上屏。单次启动 GPU 不可用
//! 时显式失败、不静默降级;失败返回配置界面后,壳把重试参数切到 `soft`。
//!
//! `soft` 仍是 so 的缺省后端(不传 `backend` 时)与开发机会话测试的参考
//! 实现:确定性、零 GPU 依赖,帧以 RGBA 交给 Java 侧画到 Bitmap,且与
//! native `--backend soft` 出**同构**的帧。
//!
//! # 线程模型
//!
//! `Engine` 内部是 `Rc`/`RefCell`(单线程),因此除
//! `nativeShutdown` / `nativeResizeSurface` / `nativeSuspend` /
//! `nativeResume`(只登记原子请求,可从任意线程调用)外,其余 `native*`
//! 调用**必须在同一个线程**上发生(Android 侧用一个专用渲染线程)。状态
//! 放在 `thread_local`,跨线程调用会拿到「未初始化」而不是未定义行为。
//!
//! # 数据与存档
//!
//! Android 有真实文件系统,因此**不引入 AAsset 内存映射**:
//! `dataRoot` 是游戏目录(app 私有目录内 / 外置存储皆可),`saveRoot` 是可写
//! 存档目录。二者语义与桌面完全一致(A1/A2),存档字节也逐字节一致。

// JNI 导出必须是 C ABI 符号,`#[no_mangle]` 属于 unsafe 范畴;unsafe 只允许
// 出现在 `jni_entry` 模块里(与 `yu-sound::acm` 同一纪律)。
#![deny(unsafe_code)]
#![allow(clippy::result_large_err)]

// 全局分配器:只替换本 so 内 Rust 侧的 malloc(mimalloc),不触碰 JVM/Java 堆。
// 依赖与 `local_dynamic_tls` 见 Cargo.toml 的 android target 段。
#[cfg(target_os = "android")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod logging;
// 外置影片后端组合(MediaCodec 优先 + FFmpeg 软解兜底);只有 Android
// 目标链接 libav* 静态库。
#[cfg(target_os = "android")]
mod movie;
pub mod present;
pub mod sound;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use yu_backend_wgpu::GpuBackend;
use yu_engine::engine::{Backend, BlockCodec, CompatMode, Engine, EngineOptions};
use yu_engine::host_ui::{
    self, HostAlertQueue, HostDialog, HostDialogAnswer, HostDialogSource, HOST_DIALOG_ID_BASE,
};
use yu_engine::project::Project;
use yu_log::LogLevel;

/// 一个运行会话(初始化成功到 shutdown)。
struct Session {
    engine: Engine,
    /// 最近一帧的尺寸与像素(Java 侧按需拉取;不跨界共享引用)。
    frame_w: u32,
    frame_h: u32,
    /// 最近一帧的呈现面(Arc 共享;CPU 回退路径从这里取 RGBA,#71)。
    frame_pixels: Option<Arc<yu_render_core::Surface>>,
    ticks: u64,
    /// 已写进 logcat 的长帧条数(上限,避免慢场景把日志刷爆)。
    spikes_logged: u32,
    /// 零拷贝上屏器。`Some` = 已绑定原生窗口,`tick` 时直接上屏(不读回
    /// CPU);`None` = 走 `nativeCopyFrame` 的旧路径(CPU 后端必须如此)。
    presenter: Option<present::NativePresenter>,
    /// 建上屏器要用的 GPU 上下文(GPU 后端才 `Some`;与引擎共享同一 device)。
    gpu: Option<yu_backend_wgpu::GpuContext>,
    /// 音频输出设备(持有 stream 即出声;drop 即停)。
    audio: Option<sound::SoundSink>,
    /// 上屏失败计数(诊断;nativeStatus 可见)。
    present_failures: u64,
    /// 逐 opcode 耗时采样是否已开启(`tuning.vm_profile`)。
    ///
    /// 真机实测 tick p50=7.7ms、每帧约 1.5 万条命令 ⇒ **每条命令 380ns**,
    /// 而 PC 上同一份代码只要 88ns。这个 4.3 倍差距必须按 opcode 拆开看:
    /// 是分派慢(`LET`/`IF`),还是图形命令慢(`CG`/`CGEND`),修法完全不同。
    vm_profile: bool,
    /// 上次 reset 到现在的帧数(每 60 帧 dump 一次)。
    vm_profile_frames: u32,
    /// 是否渲染上屏(归因实验开关)。
    video: bool,
    /// 发布模式(状态串最小化)。
    quiet: bool,
    /// 内核 panic 后冻结:现场已不可信,不再推进,保留最后一帧与错误对话框。
    frozen: bool,
    /// 已消费的内核诊断总数(状态串用;诊断本体已进宿主消息队列)。
    diags_total: u64,
    /// 音频抓取:已启动时的目标样本数(诊断爆音)。
    audio_capture_target: usize,
    /// 抓取结果的落盘路径(数据目录下 debug/audio-capture.wav)。
    capture_path: Option<PathBuf>,
}

thread_local! {
    /// 单线程会话槽(见模块文档「线程模型」)。
    ///
    /// 初始化器**已经**是 `const {}`;`missing_const_for_thread_local` 在多条目
    /// 宏里对已 const 的项仍会报一次(clippy 误报),逐项关掉。
    #[allow(clippy::missing_const_for_thread_local)]
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
    /// 最近一次失败原因(供 `nativeStatus` 报告;成功初始化时清空)。
    #[allow(clippy::missing_const_for_thread_local)]
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    /// `nativeCopyFrame` 的转换缓冲(容量跨帧复用,稳态零分配)。
    ///
    /// 只在 CPU 回退路径上用到;零拷贝上屏时壳不读像素,这里一直空着。
    #[allow(clippy::missing_const_for_thread_local)]
    static ARGB_SCRATCH: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };
}

/// 挂起请求(跨线程)。
///
/// `Engine` 是 `Rc`/`RefCell` 单线程状态,只能在持有它的线程(渲染线程)上
/// 调 `suspend()`。而 Android 的 `onPause`/`onResume` 跑在 **UI 线程**:
/// 直接 `SESSION.with(..)` 会拿到该线程的**空槽** ⇒ 永远返回 -1、引擎根本
/// 没被挂起。这里只置原子请求,由渲染线程在下一帧 tick 前自己执行
/// (见 `apply_pending_lifecycle`)。
static SUSPEND_REQUEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static RESUME_REQUEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 上屏尺寸变更请求(跨线程)。
///
/// 与挂起同因:`onSurfaceTextureSizeChanged` 在 **UI 线程**上跑,而
/// presenter 属于渲染线程的会话。旧的实现直接在调用线程 `SESSION.with(..)`
/// ⇒ 拿到空槽、返回 -1,**这次尺寸变更被静默丢弃**(旋转/分屏后交换链
/// 停在旧尺寸)。这里只记尺寸,由渲染线程执行。
///
/// 上屏尺寸变更请求(跨线程)。
///
/// 与挂起同因:`onSurfaceTextureSizeChanged` 在 **UI 线程**上跑,而
/// presenter 属于渲染线程的会话。旧的实现直接在调用线程 `SESSION.with(..)`
/// ⇒ 拿到空槽、返回 -1,**这次尺寸变更被静默丢弃**(旋转/分屏后交换链
/// 停在旧尺寸)。这里只记尺寸,由渲染线程执行。
///
/// 打包成一个 `u64`(宽在高 32 位、高在低 32 位)而不是两个原子量:
/// 两次独立写入之间被消费会读到**半新半旧**的一对,交换链尺寸就错了。
/// `0` = 无请求(调用方一律 `max(1, ..)`,宽不可能是 0)。
static RESIZE_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 会话销毁请求(跨线程;见 [`request_shutdown`])。
static SHUTDOWN_REQUEST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// DIALOG 快照(渲染线程刷新;任意线程可读)。
///
/// 内核的权威状态在 `Engine::pending_dialogs()`(thread-local 会话里),
/// UI 线程碰不到;这里在每次成功 tick 后把**呈现视图**复制一份,壳按
/// [`pending_dialogs_json`] 轮询即可。没有待答对话框时 `json` 是空串,
/// 稳态不分配。
static DIALOG_SNAPSHOT: Mutex<DialogSnapshot> = Mutex::new(DialogSnapshot::new());

/// 跨线程 DIALOG 回答队列(UI 线程写入;渲染线程在 tick 开始时应用)。
///
/// 与挂起/缩放/销毁请求同一模式:UI 线程不能直接摸 `SESSION`,这里先
/// 入队并立即从快照移除(避免下一次轮询把已回答的框再弹一次),渲染
/// 线程在下一帧 `tick` 里把它交给引擎。
static DIALOG_ANSWERS: Mutex<Vec<HostDialogAnswer>> = Mutex::new(Vec::new());

/// 宿主消息队列(内核诊断/脚本错误/panic/启动失败)。
///
/// 与脚本 DIALOG 合并进同一份 [`DIALOG_SNAPSHOT`]:官方错误路径本身就是
/// `MessageBoxA`,壳不该为错误另写一套上屏;`source=host` + 高位置 ID 让
/// `answer_dialog` 能区分「回答脚本」与「确认宿主消息」。
static ALERT_SNAPSHOT: Mutex<AlertSnapshot> = Mutex::new(AlertSnapshot::new());

struct AlertSnapshot {
    queue: HostAlertQueue,
    /// 队列映射出的 DIALOG 视图(缓存;队列变化时重建)。
    dialogs: Vec<HostDialog>,
}

impl AlertSnapshot {
    const fn new() -> Self {
        Self {
            queue: HostAlertQueue::new(),
            dialogs: Vec::new(),
        }
    }
}

/// 当前线程最近一次 panic 的摘要(panic hook 写入,`catch_unwind` 读走)。
struct PanicRecord {
    message: String,
    location: String,
    backtrace: String,
}

thread_local! {
    static LAST_PANIC: RefCell<Option<PanicRecord>> = const { RefCell::new(None) };
}

struct DialogSnapshot {
    /// 内核脚本 DIALOG(不含宿主消息)。
    script: Vec<HostDialog>,
    /// 合并后的呈现列表(脚本在前,宿主消息在后)。
    dialogs: Vec<HostDialog>,
    json: String,
}

impl DialogSnapshot {
    const fn new() -> Self {
        Self {
            script: Vec::new(),
            dialogs: Vec::new(),
            json: String::new(),
        }
    }

    /// 用当前 `script` + 给定宿主消息重建合并列表与 JSON。
    fn merge(&mut self, host_dialogs: Vec<HostDialog>) {
        let mut dialogs = self.script.clone();
        dialogs.extend(host_dialogs);
        self.dialogs = dialogs;
        self.json = if self.dialogs.is_empty() {
            String::new()
        } else {
            host_ui::dialogs_json(&self.dialogs)
        };
    }
}

/// 取锁失败(poison)时继续用内部值:对话框快照是可重建的展示状态,
/// 不应该因为别的线程 panic 就让整个壳失效。
fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 把会话里的待答 DIALOG 与宿主消息合并进线程安全快照(仅在变化时重建)。
fn refresh_dialog_snapshot(engine: &Engine) {
    let script: Vec<HostDialog> = engine.host_dialogs();
    // 先把宿主消息取出来再锁 DIALOG_SNAPSHOT:两条锁永不嵌套,避免
    // UI 线程 answer_dialog 与本函数形成 ABBA。
    let host_dialogs = { lock_or_recover(&ALERT_SNAPSHOT).dialogs.clone() };
    let mut merged = script.clone();
    merged.extend(host_dialogs.iter().cloned());
    let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
    if script == snapshot.script && merged == snapshot.dialogs {
        return;
    }
    snapshot.script = script;
    snapshot.merge(host_dialogs);
}

/// 清空快照与未应用的回答(会话启动/销毁时调用,避免旧会话的答案
/// 落到新会话上)。
fn clear_dialog_state() {
    {
        let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
        snapshot.script.clear();
        snapshot.dialogs.clear();
        snapshot.json.clear();
    }
    lock_or_recover(&DIALOG_ANSWERS).clear();
}

/// 清空宿主消息队列(会话启动/销毁时调用)。
fn clear_alert_state() {
    let mut alerts = lock_or_recover(&ALERT_SNAPSHOT);
    alerts.queue.clear();
    alerts.dialogs.clear();
}

/// 入库一条宿主消息,并立即并入 DIALOG 快照。
///
/// 立即合并而不是等下一次 tick:启动失败时没有下一帧,但错误仍必须
/// 能被壳读到。返回分配的宿主消息 ID(0 = 被去重/丢弃)。
fn push_host_alert(push: impl FnOnce(&mut HostAlertQueue) -> u64) -> u64 {
    let (id, host_dialogs) = {
        let mut alerts = lock_or_recover(&ALERT_SNAPSHOT);
        let id = push(&mut alerts.queue);
        if id > 0 {
            alerts.dialogs = alerts.queue.dialogs();
        }
        (id, alerts.dialogs.clone())
    };
    if id == 0 {
        return 0;
    }
    let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
    snapshot.merge(host_dialogs);
    id
}

/// 确认一条宿主消息并同步快照。
fn dismiss_host_alert(id: u64) -> bool {
    let (dismissed, host_dialogs) = {
        let mut alerts = lock_or_recover(&ALERT_SNAPSHOT);
        let dismissed = alerts.queue.dismiss_dialog(id);
        if dismissed {
            alerts.dialogs = alerts.queue.dialogs();
        }
        (dismissed, alerts.dialogs.clone())
    };
    if dismissed {
        let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
        snapshot.merge(host_dialogs);
    }
    dismissed
}

/// 会话已失败/panic 时丢弃脚本 DIALOG:引擎不再推进,这些框永远无法
/// 回答;保留它们会把真正的错误对话框堵在队列后面。宿主消息不受影响。
fn drop_script_dialogs() {
    let host_dialogs = { lock_or_recover(&ALERT_SNAPSHOT).dialogs.clone() };
    let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
    snapshot.script.clear();
    snapshot.merge(host_dialogs);
}

/// 把本帧内核诊断/脚本错误入库(去重与上限由队列负责)。
///
/// 只有崩溃级(Fatal/脚本错误/启动/tick 失败/panic)会进 DIALOG 快照;
/// Recoverable 警告不弹给用户,只留在 logcat/诊断日志里。
fn record_engine_alerts(diags: &[yu_log::Diag], script_errors: &[String]) {
    if diags.is_empty() && script_errors.is_empty() {
        return;
    }
    let host_dialogs = {
        let mut alerts = lock_or_recover(&ALERT_SNAPSHOT);
        let mut changed = false;
        for diag in diags {
            if alerts.queue.ingest_diag(diag) > 0 {
                changed = true;
            }
        }
        for error in script_errors {
            if alerts.queue.ingest_script_error(error) > 0 {
                changed = true;
            }
        }
        if !changed {
            return;
        }
        alerts.dialogs = alerts.queue.dialogs();
        alerts.dialogs.clone()
    };
    let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
    snapshot.merge(host_dialogs);
}

fn take_last_panic() -> PanicRecord {
    LAST_PANIC.with(|slot| slot.borrow_mut().take()).unwrap_or_else(|| PanicRecord {
        message: "内核 panic(没有捕获到消息)".to_string(),
        location: "unknown".to_string(),
        backtrace: String::new(),
    })
}

/// 启动路径的 panic 边界:把 panic 变成一条可呈现的宿主消息 + `Err`,
/// 而不是让 unwind 越过 JNI 边界直接 abort。
fn guard_boot<T>(run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(result) => result,
        Err(_) => {
            let record = take_last_panic();
            push_host_alert(|queue| {
                queue.push_panic(&record.message, &record.location, &record.backtrace)
            });
            log::error!(
                target: "yu-host-android",
                "[panic] 启动阶段: {} at {}",
                record.message,
                record.location
            );
            Err(format!("内核启动 panic: {}", record.message))
        }
    }
}

/// 当前待回答 DIALOG 的 JSON 契约;**空串 = 没有**。
///
/// 可从任意线程调用(快照由渲染线程在 tick 后刷新)。有新对话框的帧
/// 必须发生在 `nativeTick` 返回之后。
pub fn pending_dialogs_json() -> String {
    lock_or_recover(&DIALOG_SNAPSHOT).json.clone()
}

/// 回答一条 DIALOG(可从任意线程调用)。
///
/// 先用快照校验(未知 id / 按钮越界 / INPUT 必填 / `INPUTLIMIT`),
/// 再把文本编码成 CP932;编码失败**不**入队,直接返回错误让壳保持
/// 对话框打开。调用线程持有会话时立即应用,否则入队由渲染线程在下一
/// 帧 `tick` 前应用。
pub fn answer_dialog(id: u64, button: u8, text: Option<&str>) -> Result<(), String> {
    // 宿主消息的确认必须先于快照查找:失败路径会 `nativeShutdown()` 清空
    // 快照,但壳手里还握着 shutdown 前捕获的 JSON。按 ID 区间幂等关闭,
    // 不能报“不存在/已回答”把用户卡在一个永远关不掉的对话框上。
    if id >= HOST_DIALOG_ID_BASE {
        if button != 1 {
            return Err(format!("宿主 DIALOG#{id} 只有 OK 按钮(收到 {button})"));
        }
        let _ = dismiss_host_alert(id);
        return Ok(());
    }
    let dialog = {
        let snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
        snapshot
            .dialogs
            .iter()
            .find(|dialog| dialog.id == id)
            .cloned()
            .ok_or_else(|| format!("DIALOG#{id} 不存在或已回答"))?
    };
    let count = dialog.buttons.count();
    if button == 0 || button > count {
        return Err(format!(
            "DIALOG#{id} 按钮序号 {button} 越界(合法 1..={count})"
        ));
    }
    // 宿主消息(错误/警告/panic)与脚本 DIALOG 共用呈现器,但没有 VM
    // 写回:确认只关闭队列项,不能送进 `answer_host_dialog`。
    if dialog.source == HostDialogSource::Host {
        // 幂等:失败路径可能已经 shutdown 并清空队列,但壳手里还握着刚
        // 捕获的 JSON。用户确认这条历史消息时按成功处理,不能把人卡在
        // 一个永远关不掉的对话框上。
        let _ = dismiss_host_alert(id);
        return Ok(());
    }
    let input_text = if dialog.input {
        let text = text.ok_or_else(|| format!("DIALOG#{id} 是文本输入框,回答必须带文本"))?;
        if dialog.input_limit > 0 && text.chars().count() > dialog.input_limit as usize {
            return Err(format!(
                "DIALOG#{id} 输入 {} 字,超过 INPUTLIMIT={}",
                text.chars().count(),
                dialog.input_limit
            ));
        }
        // 先编码一次做校验:不可映射字符要立刻回给壳(官方自绘对话框
        // 取控件文本后按 ANSI 保存,编码失败不存在"写一半"的分支)。
        yu_rt::dialog::DialogRequest::encode_input(text)
            .map_err(|diag| format!("DIALOG#{id} 输入无法编码为 CP932: {diag}"))?;
        Some(text.to_string())
    } else {
        None
    };
    let answer = HostDialogAnswer {
        id,
        button,
        input_text,
    };

    // 会话在本线程(渲染线程自己回答)⇒ 立即应用;否则入队。
    let owns_session = SESSION.with(|slot| slot.borrow().is_some());
    if owns_session {
        let result = SESSION.with(|slot| {
            let mut slot = slot.borrow_mut();
            let Some(session) = slot.as_mut() else {
                return Err("会话已释放".to_string());
            };
            session
                .engine
                .answer_host_dialog(&answer)
                .map_err(|diag| format!("{diag}"))
        });
        result?;
    } else {
        lock_or_recover(&DIALOG_ANSWERS).push(answer);
    }

    // 立即从快照移除:壳回答后不应再被下一次轮询弹一次。若引擎稍后
    // 拒绝这条回答(例如任务已不在),下一次 tick 的 refresh 会把它补回来。
    {
        let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
        snapshot.script.retain(|dialog| dialog.id != id);
    }
    let host_dialogs = { lock_or_recover(&ALERT_SNAPSHOT).dialogs.clone() };
    let mut snapshot = lock_or_recover(&DIALOG_SNAPSHOT);
    snapshot.merge(host_dialogs);
    Ok(())
}

/// 把 UI 线程排队的回答应用给引擎(必须在会话线程、tick 开始时调用)。
fn drain_dialog_answers(engine: &mut Engine) {
    let answers = {
        let mut queue = lock_or_recover(&DIALOG_ANSWERS);
        std::mem::take(&mut *queue)
    };
    for answer in answers {
        if let Err(diag) = engine.answer_host_dialog(&answer) {
            log::warn!(
                target: "yu-kernel",
                "[dialog] DIALOG#{} 回答应用失败: {diag}",
                answer.id
            );
        }
    }
}

/// `tick` 的「宿主请求销毁」返回码。
///
/// 与引擎的生命周期码(0 running / 1 finished / 2 exited / 3 exited+restart)
/// 共用同一个 `int` 出口,取一个它们不用的值。壳收到它就**静默退出线程**,
/// 不能当成「游戏结束」去 `finish()`(那会把正在销毁的 Activity 重入)。
pub const TICK_HOST_SHUTDOWN: i32 = 4;

fn set_error(message: impl Into<String>) {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some(message.into()));
}

fn clear_error() {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = None);
}

fn last_error() -> Option<String> {
    LAST_ERROR.with(|slot| slot.borrow().clone())
}

// ------------------------------------------------------------ 会话管理(纯 Rust)

/// 读取 `dataRoot/fonts/` 下的字体字节(宿主字体来源;空/缺目录 = 不注入)。
///
/// 只认字体后缀,按文件名排序保证跨设备确定性(同 family 后载者覆盖先载者,
/// 与桌面「系统枚举 + 附加字节」的合并顺序同口径)。
fn load_host_fonts(data_root: &std::path::Path) -> Vec<Vec<u8>> {
    let dir = data_root.join("fonts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "ttf" | "otf" | "ttc" | "otc"
                    )
                })
                .unwrap_or(false)
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| std::fs::read(&path).ok())
        .collect()
}

/// 枚举本机可用的字体族(去重、排序;供 Android 侧做选择下拉)。
///
/// Android 的系统字体经 [`yu_font::FontSource`] 的系统目录扫描得到(见
/// DIV-AND-001);桌面同函数枚举系统字体。失败时返回空表 —— 调用方据此
/// 只提供「导入字体文件」这一条路。
pub fn list_font_families() -> Vec<String> {
    let mut families: Vec<String> = match yu_font::FontSource::load_with_extra_bytes(&[]) {
        Ok(source) => source.family_names(),
        Err(_) => Vec::new(),
    };
    families.sort_by_key(|name| name.to_lowercase());
    families.dedup();
    families
}

/// 初始化会话。返回给 Java 的摘要(`OK ...` / `ERR: ...`)。
pub fn init_session(
    data_root: PathBuf,
    save_root: PathBuf,
    entry: String,
) -> Result<String, String> {
    init_session_with_fonts(data_root, save_root, entry, Vec::new(), None)
}

/// 外置影片后端的具体实现路由(JSON `movie_backend` 的扩展取值)。
///
/// 壳里把「系统媒体解码(MediaCodec)」与「外置 FFmpeg(软解)」拆成两个
/// 独立选项:前者性能好但受机型解码器支持限制,后者用 APK 内置的全量
/// FFmpeg,任何 FFmpeg 认识的容器/编码都能出画面和声音。
///
/// 这两个取值在引擎侧统一映射为 `MovieBackend::External`(不回退内置
/// pl_mpeg),由宿主工厂决定用哪条实现;`auto` 保持原来的组合策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MovieRoute {
    /// 组合策略:FFmpeg 软解优先 → MediaCodec → 内置 pl_mpeg(缺省)。
    #[default]
    Auto,
    /// 只用系统媒体栈(MediaExtractor + MediaCodec)。
    SystemOnly,
    /// 只用 APK 内置的 FFmpeg 软解(全部影片走软解)。
    FfmpegOnly,
}

/// 运行配置(与 `yu-cli` 的旗标一一对应;JSON 键名见各字段文档)。
///
/// 之所以做成「一个 JSON」而不是几十个 JNI 参数:壳(不同模拟器 app)只需
/// 拼一组键值,**新增能力不必改 JNI 签名**,老壳也不会因为缺键而失败。
/// 未给的键取 [`RunConfig::default`](与 CLI 缺省一致)。
#[derive(Clone, Debug, PartialEq)]
pub struct RunConfig {
    // ---- 数据与存档 ----
    /// 游戏根目录(含 `data.ypf` 或 `data/`)。
    pub data_root: PathBuf,
    /// 存档根。缺省 = `data_root/save`。
    pub save_root: PathBuf,
    // ---- 脚本 ----
    /// 入口标签,缺省 `SYSTEM_START`(与 CLI 一致)。
    pub entry: String,
    /// 调试模式:`@_DEBUGMODE=1`(DIV-L-001)。缺省 false。
    pub debug_mode: bool,
    /// 显式脚本密钥(8 位十六进制)。缺省 = 启动时自动解析。
    pub script_key: Option<[u8; 4]>,
    /// 宿主显式字体 family(等价 CLI `--font`)。Android 壳选了字体时,
    /// 作为默认字体/游戏字体清单第一项;游戏内仍可切换其它字体。
    pub force_font: Option<String>,
    /// 宿主附加字体字节(用户导入的字体文件内容)。
    pub font_bytes: Vec<Vec<u8>>,
    /// 用户导入的字体文件路径(JSON 键 `font_file`;读不到显式报错)。
    pub font_file: Option<PathBuf>,
    /// 强制字体(JSON 键 `font_lock`;默认 `true`)。
    ///
    /// 等价 CLI `--font-lock`:传入字体覆盖脚本/游戏存档里的字体选择。
    pub font_lock: bool,
    /// 文本编码路线(JSON 键 `patch`:`auto|original|gbk|big5|cp949|cp1252|utf8|tunnel`)。
    ///
    /// 与 CLI `--patch` 同义;`auto` 才会读产物签名。
    pub patch: yu_engine::patch::PatchKind,
    /// 运行时翻译文件(JSON 键 `translate`;`translate.json` 或 `.yusub` 的绝对路径)。
    /// 缺省 `None` = 不装载翻译。
    pub translate: Option<PathBuf>,
    // ---- 声音 ----
    /// `@_OS_SOUND` 注入值。缺省 true(对拍口径)。
    pub os_sound: bool,
    /// 是否真的接音频输出端口。缺省 true。`false` 只静音,不影响 `@_OS_SOUND`。
    pub audio_output: bool,
    // ---- 视频 ----
    /// 渲染后端(缺省 soft)。取值解析/文案由 [`Backend::parse`] 唯一提供。
    ///
    /// GPU 是增强路径:设备不支持 Vulkan/GLES 时**显式失败**,不自动降级
    /// (自动降级会让"GPU 模式画错"永远对不上号)。
    pub backend: Backend,
    /// GPU 底层接口(缺省 [`GpuBackend::Auto`] = 先 GLES 再 Vulkan)。
    ///
    /// Android 模拟器的 gfxstream Vulkan 在 `vkQueueSubmit` 里空指针崩溃
    /// (实测 `vulkan.ranchu.so` SIGSEGV),所以 `auto` 先试 GLES,失败再试
    /// Vulkan。真机上两者都能用时也优先 GLES —— 对本引擎(纯 2D 图元 +
    /// 文本纹理)GLES 的驱动兼容性更好。
    pub gpu_backend: GpuBackend,
    /// 视口像素格式代号(`@_SCREEN_COLOR`)。缺省 32。
    pub screen_color: u32,
    /// 渲染模式代号(`@_DX_MODE`)。缺省 0。
    pub dx_mode: u32,
    /// 每秒逻辑帧数。缺省 60。
    pub fps: u32,
    // ---- 存档 ---
    /// 存档块压缩层。缺省 `None` = 自动判定。
    pub save_codec: Option<BlockCodec>,
    /// 媒体只读(`@_MEDIA_READONLY`)。缺省 false。
    pub media_readonly: bool,
    // ---- 诊断 ----
    /// 记录事件流(占内存;对拍用)。缺省 false。
    pub record_events: bool,
    /// 调试日志文件(JSONL)。非空即开启;路径相对 `data_root` 时落游戏目录,
    /// 便于 adb pull 取回分析。缺省 `None` = 不写文件。
    pub log_file: Option<PathBuf>,
    /// 日志门槛(缺省 [`LogLevel::Info`])。取值解析只有 `yu_log::LogLevel`
    /// 一份 —— 与 CLI `--log-level` 完全同一组,不再有「CLI 收 debug/trace
    /// 而 Android 拒收」的差异。
    pub log_level: LogLevel,
    /// 抓取混音输出到 `<data_root>/debug/audio-capture.wav`(诊断爆音)。
    /// 值 = 抓取多少毫秒(0 = 不抓)。
    pub audio_capture_ms: u32,
    /// 纯音自测:旁路引擎输出,直接给设备灌 1kHz 正弦(诊断爆音)。
    pub audio_tone: bool,
    /// 强制输出采样率(设备支持才生效;`None` = 用设备默认)。
    pub audio_rate: Option<u32>,
    /// 是否渲染上屏(默认 true)。`false` = 只跑 VM + 声音,用于归因实验:
    /// 把合成/上屏整条链路从时序里摘掉,单独判断卡顿是否由渲染抢 CPU 引起。
    pub render: bool,
    /// 全屏影片解码后端(JSON `movie_backend`:`auto|builtin|external`)。
    ///
    /// 缺省 `auto`:先走 APK 内置的全量 FFmpeg 软解,打不开再试设备
    /// MediaCodec,两者都失败由引擎回退内置 pl_mpeg;`builtin` 只用
    /// 内置;`external` 只用外置实现,不支持时显式报诊断、不静默回退。
    ///
    /// 另接受两个扩展取值(壳的「视频解码」下拉新增):
    /// - `media`:引擎按 `external` 处理,宿主只走系统媒体栈;
    /// - `ffmpeg`:引擎按 `external` 处理,宿主只走 APK 内置 FFmpeg 软解。
    pub movie_backend: yu_engine::engine::MovieBackend,
    /// 数据兼容模式(JSON `compat_mode`:`auto|strict|loose`)。
    ///
    /// 缺省 `auto`:先按严格校验启动,失败再按宽松重试;`strict` 保留
    /// 旧行为(索引校验失配 = 启动失败);`loose` 容忍第三方补丁包的
    /// 旧索引哈希(失配告警后继续读取)。
    pub compat_mode: CompatMode,
    /// MATH3D 位置缩放(JSON `math3d_scale`,界面名「3D 缩放系数」)。
    ///
    /// 官方 0.474 HD 构建(官方 0.474 HD 构建的 `FUN_00441a2c`)把 MATH3D
    /// 位置项乘 1.28(= 1024/800;脚本 `es_Sprite` 的 `MAC.FOUT` 用
    /// `/1.28` 抵消);0.495 SDK 与其它 800×600 构建无此缩放。
    /// `None` = 自动扫描官方 exe 的构建指纹;`Some(v)` = 显式覆盖。
    /// 可给 JSON 数字或数字字符串(壳的设置项是文本框,留空 = 自动)。
    pub math3d_scale: Option<f64>,
    /// `movie_backend=media|ffmpeg` 时外置后端的具体实现路由。
    ///
    /// 与 `movie_backend` 分开是为了不改跨平台引擎枚举:引擎只认识
    /// auto/builtin/external,Android 宿主在解析 JSON 时把 media/ffmpeg
    /// 折成 external + 路由。
    pub movie_route: MovieRoute,
    /// 外置影片后端写临时文件的目录(JSON `cache_dir`)。
    ///
    /// 缺省 = `save_root/.movie-cache`;Android 壳传 `getCacheDir()`,避免让
    /// 影片临时文件出现在用户可见的游戏/存档目录。
    pub cache_dir: Option<PathBuf>,
    /// 渲染/诊断运行参数(与桌面 `EngineOptions.tuning` 同一份结构)。
    ///
    /// JSON 键与 CLI 旗标同名:`prefetch` `prefetch_mb` `asset_cache_mb`
    /// `text_gpu` `png_backend` `vm_profile` `asset_timing` … 完整列表见
    /// [`yu_render_core::RenderTuning`] 字段;不再经宿主 setenv 转手。
    pub tuning: yu_render_core::RenderTuning,
    /// **发布模式**(默认 true):关掉一切只为排查存在的开销。
    ///
    /// - logcat 只放 `warn` 以上(不再每帧/每秒写 info);
    /// - 不启用混音抓取(WAV 落盘 = 1MB 内存 + 写 /sdcard);
    /// - `nativeStatus()` 只算最小字段(不再每秒拼整条状态串、取诊断、读阶段计数)。
    ///
    /// 诊断时置 `false`(或 `log_level=verbose`,会自动置 false)。
    pub quiet: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            data_root: PathBuf::new(),
            save_root: PathBuf::new(),
            entry: "SYSTEM_START".to_string(),
            debug_mode: false,
            script_key: None,
            force_font: None,
            font_bytes: Vec::new(),
            patch: yu_engine::patch::PatchKind::Auto,
            translate: None,
            font_file: None,
            font_lock: true,
            os_sound: true,
            audio_output: true,
            screen_color: 32,
            dx_mode: 0,
            fps: 60,
            save_codec: None,
            media_readonly: false,
            record_events: false,
            backend: Backend::Soft,
            gpu_backend: GpuBackend::Auto,
            log_file: None,
            log_level: LogLevel::Info,
            audio_capture_ms: 0,
            audio_tone: false,
            audio_rate: None,
            render: true,
            movie_backend: yu_engine::engine::MovieBackend::Auto,
            compat_mode: CompatMode::Auto,
            math3d_scale: None,
            movie_route: MovieRoute::Auto,
            cache_dir: None,
            tuning: yu_render_core::RenderTuning::default(),
            quiet: true,
        }
    }
}

impl RunConfig {
    /// 从 JSON 文本解析;缺省键保持 [`Default`]。
    ///
    /// 支持的键(全部可选):
    /// `data_root` `save_root` `entry` `debug_mode` `script_key` `font`
    /// `font_file` `font_lock` `patch` `translate` `os_sound` `audio` `backend` `fps`
    /// `screen_color` `dx_mode`
    /// `save_codec` `media_readonly` `record_events` `log_file` `log_level`
    /// `compat_mode`(auto|strict|loose) `math3d_scale`(3D 缩放系数)
    /// `prefetch` `prefetch_mb` `prefetch_window` `asset_cache_mb`
    /// `asset_name_fallback` `bilinear_scale` `snapshot_defer`
    /// `text_base_cache` `text_gpu` `font_fallback` `pipeline_prewarm` `png_backend`
    /// `vm_profile` `asset_timing` `tick_split` `cg_timing` `readback_debug`
    /// `trans_debug` `text_gpu_debug` `render_timing` `render_trace_geometry`
    /// `p8_timing` `font_trace` `png_cmp`
    pub fn from_json(text: &str) -> Result<Self, String> {
        let mut config = Self::default();
        config.apply_json(text)?;
        Ok(config)
    }

    /// 把一段 JSON 铺到已有配置上(未出现的键保持原值)。
    ///
    /// 宿主用它做 `<训练目录>/debug/run-config.json` 覆盖:调壳不方便时
    /// 直接改文件即可打开诊断开关(纯音、关渲染、指定采样率等)。
    pub fn apply_json(&mut self, text: &str) -> Result<(), String> {
        let value = yu_engine::json::parse(text)?;
        let Some(object) = value.as_object() else {
            return Err("配置必须是 JSON 对象".to_string());
        };
        let config = self;
        // `data_root` / `save_root` 是路径键(不是字符串开关),必须先解析,
        // 否则 `start_session_json` 的必填校验永远看到空路径。
        if let Some(v) = object.get("data_root").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.data_root = PathBuf::from(v);
            }
        }
        if let Some(v) = object.get("save_root").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.save_root = PathBuf::from(v);
            }
        }
        if let Some(v) = object.get("entry").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.entry = v.to_string();
            }
        }
        if let Some(v) = object.get("debug_mode").and_then(|v| v.as_bool()) {
            config.debug_mode = v;
        }
        if let Some(v) = object.get("script_key").and_then(|v| v.as_str()) {
            config.script_key = Some(parse_script_key(v)?);
        }
        if let Some(v) = object.get("font").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.force_font = Some(v.to_string());
            }
        }
        if let Some(v) = object.get("font_file").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.font_file = Some(PathBuf::from(v));
            }
        }
        if let Some(v) = object.get("font_lock").and_then(|v| v.as_bool()) {
            config.font_lock = v;
        }
        if let Some(v) = object.get("patch").and_then(|v| v.as_str()) {
            config.patch = yu_engine::patch::PatchKind::parse(v)?;
        }
        if let Some(v) = object.get("translate").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.translate = Some(PathBuf::from(v));
            }
        }
        if let Some(v) = object.get("os_sound").and_then(|v| v.as_bool()) {
            config.os_sound = v;
        }
        if let Some(v) = object.get("audio").and_then(|v| v.as_bool()) {
            config.audio_output = v;
        }
        if let Some(v) = object.get("backend").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.backend = Backend::parse(v).map_err(|error| error.message)?;
            }
        }
        if let Some(v) = object.get("gpu_backend").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.gpu_backend = GpuBackend::parse(v)?;
            }
        }
        if let Some(v) = object.get("audio_capture_ms").and_then(|v| v.as_u64()) {
            config.audio_capture_ms = v.min(u64::from(u32::MAX)) as u32;
        }
        // 纯音自测:旁路引擎,直接给设备灌 1kHz 正弦。用来把「引擎/混音」与
        // 「环 → oboe → 系统」两段彻底分开(爆音定位的决定性手段)。
        if let Some(v) = object.get("audio_tone").and_then(|v| v.as_bool()) {
            config.audio_tone = v;
        }
        if let Some(v) = object.get("render").and_then(|v| v.as_bool()) {
            config.render = v;
        }
        if let Some(v) = object.get("compat_mode").and_then(|v| v.as_str()) {
            config.compat_mode = CompatMode::parse(v)?;
        }
        // 3D 缩放系数(MATH3D 位置缩放):数字或数字字符串。
        if let Some(v) = object.get("math3d_scale") {
            let parsed = v
                .as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
            if let Some(scale) = parsed {
                if !scale.is_finite() || scale <= 0.0 {
                    return Err("math3d_scale 必须是有限正数".to_string());
                }
                config.math3d_scale = Some(scale);
            }
        }
        if let Some(v) = object.get("movie_backend").and_then(|v| v.as_str()) {
            let raw = v.trim().to_ascii_lowercase();
            if !raw.is_empty() {
                match raw.as_str() {
                    // 壳的「视频解码」拆项:系统媒体栈 / 外置 FFmpeg。
                    // 引擎侧都按 external(不回退内置 pl_mpeg),宿主路由决定实现。
                    "media" | "system" | "mediacodec" => {
                        config.movie_backend = yu_engine::engine::MovieBackend::External;
                        config.movie_route = MovieRoute::SystemOnly;
                    }
                    "ffmpeg" | "libav" | "software" => {
                        config.movie_backend = yu_engine::engine::MovieBackend::External;
                        config.movie_route = MovieRoute::FfmpegOnly;
                    }
                    _ => {
                        config.movie_backend = yu_engine::engine::MovieBackend::parse(&raw)?;
                        config.movie_route = MovieRoute::Auto;
                    }
                }
            }
        }
        if let Some(v) = object.get("cache_dir").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.cache_dir = Some(PathBuf::from(v));
            }
        }
        apply_tuning_json(&mut config.tuning, object)?;
        let quiet_explicit = object.get("quiet").and_then(|v| v.as_bool());
        if let Some(v) = object.get("audio_rate").and_then(|v| v.as_u64()) {
            if v > 0 {
                config.audio_rate = Some(v.min(u64::from(u32::MAX)) as u32);
            }
        }
        if let Some(v) = object.get("log_file").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.log_file = Some(PathBuf::from(v));
            }
        }
        if let Some(v) = object.get("log_level").and_then(|v| v.as_str()) {
            // 取值表与 CLI 完全同一份(含 debug/trace);空串 = 不改。
            if !v.trim().is_empty() {
                config.log_level = LogLevel::parse(v)?;
            }
        }
        if let Some(v) = object.get("fps").and_then(|v| v.as_u64()) {
            if v > 0 {
                config.fps = v.min(u64::from(u32::MAX)) as u32;
            }
        }
        if let Some(v) = object.get("screen_color").and_then(|v| v.as_u64()) {
            config.screen_color = v.min(u64::from(u32::MAX)) as u32;
        }
        if let Some(v) = object.get("dx_mode").and_then(|v| v.as_u64()) {
            config.dx_mode = v.min(u64::from(u32::MAX)) as u32;
        }
        if let Some(v) = object.get("save_codec").and_then(|v| v.as_str()) {
            if !v.trim().is_empty() {
                config.save_codec = Some(BlockCodec::parse(v)?);
            }
        }
        if let Some(v) = object.get("media_readonly").and_then(|v| v.as_bool()) {
            config.media_readonly = v;
        }
        if let Some(v) = object.get("record_events").and_then(|v| v.as_bool()) {
            config.record_events = v;
        }
        // 显式 `quiet` 优先;否则只在本次真的给了 `log_level` 时才推断
        // —— `apply_json` 会被调用两次(壳的 JSON + 调试覆盖文件),
        // 无条件按 `log_level` 重算会把上一次的显式设置冲掉。
        if let Some(quiet) = quiet_explicit {
            config.quiet = quiet;
        } else if object.get("log_level").is_some() {
            // `log_level=verbose`(壳打开「调试日志」时设置)= 明确要诊断,
            // 自动退出发布模式。`debug`/`trace` 同理(它们比缺省更松)。
            config.quiet = !matches!(
                config.log_level,
                LogLevel::Debug | LogLevel::Trace | LogLevel::Verbose
            );
        }
        Ok(())
    }
}

/// `--script-key` 同口径(解析本体只有 `yu_engine::keys::ScriptKey::parse_hex`)。
fn parse_script_key(value: &str) -> Result<[u8; 4], String> {
    yu_engine::keys::ScriptKey::parse_hex(value)
}

/// 把 JSON 里的运行参数铺到 [`RenderTuning`](yu_render_core::RenderTuning)。
///
/// 键名与桌面 CLI 旗标一一对应(见 `docs/cross-platform.md` 的宿主参数表);
/// 取值类型错(例如 `prefetch: "yes"`)直接报错,不静默忽略。
fn apply_tuning_json(
    tuning: &mut yu_render_core::RenderTuning,
    object: &std::collections::BTreeMap<String, yu_engine::json::Value>,
) -> Result<(), String> {
    let flag = |key: &str, dst: &mut bool| {
        if let Some(value) = object.get(key) {
            let on = value
                .as_bool()
                .ok_or_else(|| format!("{key} 需要 true/false"))?;
            *dst = on;
        }
        Ok::<(), String>(())
    };
    let number = |key: &str, dst: &mut usize| {
        if let Some(value) = object.get(key) {
            let n = value
                .as_u64()
                .ok_or_else(|| format!("{key} 需要非负整数"))?;
            *dst = n as usize;
        }
        Ok::<(), String>(())
    };
    flag("prefetch", &mut tuning.prefetch)?;
    number("prefetch_mb", &mut tuning.prefetch_mb)?;
    number("prefetch_window", &mut tuning.prefetch_window)?;
    number("asset_cache_mb", &mut tuning.asset_cache_mb)?;
    flag("asset_name_fallback", &mut tuning.asset_name_fallback)?;
    flag("bilinear_scale", &mut tuning.bilinear_scale)?;
    flag("snapshot_defer", &mut tuning.snapshot_defer)?;
    flag("text_base_cache", &mut tuning.text_base_cache)?;
    flag("text_gpu", &mut tuning.text_gpu)?;
    flag("font_fallback", &mut tuning.font_fallback)?;
    flag("pipeline_prewarm", &mut tuning.pipeline_prewarm)?;
    if let Some(value) = object.get("png_backend") {
        let text = value
            .as_str()
            .ok_or_else(|| "png_backend 需要字符串".to_string())?;
        tuning.png_backend = yu_render_core::PngBackend::parse(text)?;
    }
    flag("asset_timing", &mut tuning.asset_timing)?;
    flag("tick_split", &mut tuning.tick_split)?;
    flag("cg_timing", &mut tuning.cg_timing)?;
    flag("readback_debug", &mut tuning.readback_debug)?;
    flag("trans_debug", &mut tuning.trans_debug)?;
    flag("text_gpu_debug", &mut tuning.text_gpu_debug)?;
    flag("render_timing", &mut tuning.render_timing)?;
    flag("render_trace_geometry", &mut tuning.render_trace_geometry)?;
    flag("p8_timing", &mut tuning.p8_timing)?;
    flag("font_trace", &mut tuning.font_trace)?;
    flag("png_cmp", &mut tuning.png_cmp)?;
    flag("vm_profile", &mut tuning.vm_profile)?;
    Ok(())
}

/// [`init_session`] + 宿主字体(用户导入的字体字节 / 用户选的字体族)。
///
/// `font_family` 非空时走 [`EngineOptions::font`] 的默认字体语义:字体加入
/// 游戏字体清单第一项,游戏启动选中它;游戏内切换其它字体仍然生效。
pub fn init_session_with_fonts(
    data_root: PathBuf,
    save_root: PathBuf,
    entry: String,
    extra_fonts: Vec<Vec<u8>>,
    font_family: Option<String>,
) -> Result<String, String> {
    // 路径系统变量:Android 没有 USERPROFILE,主目录/个人目录由宿主给值。
    let path_overrides = yu_engine::host_paths::HostPathOverrides {
        appdata_path: Some(save_root.clone()),
        personal_path: Some(data_root.clone()),
        ..Default::default()
    };
    // 宿主字体字节:游戏通常点名 Windows 日文字体(ＭＳ ゴシック),Android
    // 系统里没有。用户导入的与 `dataRoot/fonts/` 下的都作为宿主能力注入。
    // `dataRoot/fonts/` 的装载与默认 family 选择统一在 `start_engine`;
    // 这里只传显式字体参数,两个启动入口行为一致。
    let font_bytes = extra_fonts;
    let mut config = RunConfig {
        data_root,
        save_root: save_root.clone(),
        entry,
        font_bytes,
        force_font: font_family.filter(|name| !name.trim().is_empty()),
        ..RunConfig::default()
    };
    // 老接口同样要应用 run-config.json(与 JSON 入口同一套键)。
    apply_run_config_file(&mut config);
    let started = guard_boot(|| start_engine(config, path_overrides)).map_err(|error| {
        push_host_alert(|queue| queue.push_boot_error(&error));
        error
    })?;
    store_session(started)
}

/// 把启动产物装进线程本地会话,返回摘要。
fn store_session(started: StartedEngine) -> Result<String, String> {
    let viewport = started.engine.viewport();
    let summary = started.summary.clone();
    let capture = started.audio_capture;
    let capture_path = started.capture_path.clone();
    // 新会话初始状态:清掉所有跨线程请求位的残留。
    //
    // 为什么必需:上一轮 `onDestroy` 可能登记过销毁/挂起请求,而那个线程
    // 已经退出、没人消费。不清掉的话,新会话的**第一帧**就会被这些陈旧的
    // 请求销毁或挂起(表现为「重进游戏立刻闪退/黑屏」)。
    SHUTDOWN_REQUEST.store(false, std::sync::atomic::Ordering::Release);
    SUSPEND_REQUEST.store(false, std::sync::atomic::Ordering::Release);
    RESUME_REQUEST.store(false, std::sync::atomic::Ordering::Release);
    // 上一轮的 DIALOG 快照/未应用回答不能落到新会话(旧 id 在新会话里
    // 没有意义);宿主消息同理。
    clear_dialog_state();
    clear_alert_state();
    // 新会话从「未挂起」开始:上一轮若在后台被销毁,音频闸门可能留在
    // paused 状态;不清掉的话新会话会静音到第一次 onResume。
    sound::set_output_paused(false);
    SESSION.with(|slot| {
        *slot.borrow_mut() = Some(Session {
            engine: started.engine,
            frame_w: viewport.width,
            frame_h: viewport.height,
            frame_pixels: None,
            ticks: 0,
            spikes_logged: 0,
            presenter: None,
            gpu: started.gpu,
            audio: started.audio,
            present_failures: 0,
            vm_profile: started.vm_profile,
            vm_profile_frames: 0,
            video: started.render,
            quiet: started.quiet,
            frozen: false,
            diags_total: 0,
            audio_capture_target: capture,
            capture_path,
        });
    });
    Ok(summary)
}

/// 按 [`GpuBackend`] 建 GPU 上下文,带**显式回退链**。
///
/// 回退链本身在 [`GpuBackend::ladder`](Android 目标下 `auto` = GLES →
/// Vulkan):移动 Vulkan 驱动崩溃率高(华为 Maleoon 选 Vulkan 直接闪退,
/// 模拟器 gfxstream 在 `vkQueueSubmit` 崩溃),而本引擎是纯 2D 图元 +
/// 纹理合成,GLES 足够;GLES 的 `read_write` storage image 不完整只会让
/// GPU 文本 pass 在建管线后的像素探针处被停用,文本回退 CPU 合成
/// (像素与 soft 一致,只是慢),不再需要靠 Vulkan 保证文本。
///
/// GLES 的设备请求曾因 `Limits::default()` 超出移动端上限
/// (`max_storage_buffers_per_shader_stage` 8 > 4)而失败,回退链等于没有
/// —— 现在在 `GpuContext::new` 里收紧到适配器支持范围。
fn create_gpu_context(gpu_backend: GpuBackend) -> Result<yu_backend_wgpu::GpuContext, String> {
    use yu_backend_wgpu::DeviceOptions;
    let mut failures = Vec::new();
    // 平台特性位是**碰驱动之前**唯一能拿到的权威信号。某些设备(HarmonyOS
    // 的 Maleoon 等)根本没有可用的 Vulkan loader,或带一个不完整的桩:
    // wgpu 遇到加载失败会安静跳过,但桩驱动在 `vkCreateInstance` 内直接
    // SIGSEGV —— 进程级崩溃,`Result`/panic hook 都接不住,"Vulkan 不支持
    // 就闪退"即此。为 false 时 auto 跳过 Vulkan、显式选 Vulkan 也给出
    // 明确错误,不再拿进程去试驱动。JNI 失败(`None`)= 不知道,交给 wgpu。
    let platform_vulkan = jni_entry::vulkan_platform_supported();
    log_line(
        "gpu",
        &format!(
            "platform: android.hardware.vulkan.version={}",
            match platform_vulkan {
                Some(true) => "true(支持,auto 仍优先 GLES)",
                Some(false) => "false(无 Vulkan,auto 跳过 Vulkan)",
                None => "unknown(JNI 不可用,交给 wgpu 尝试)",
            }
        ),
    );
    for (name, backends) in gpu_backend.ladder() {
        if backends == wgpu::Backends::VULKAN && platform_vulkan == Some(false) {
            let message = "vulkan: 平台未声明 Vulkan 支持,跳过(避免不完整驱动崩溃)";
            log_line("yu-host-android", message);
            failures.push(message.to_string());
            continue;
        }
        log_line("gpu", &format!("尝试后端 {name}"));
        let options = DeviceOptions {
            backends: Some(backends),
            // GLES 建窗口 surface 必须能从 instance 取到 display handle;
            // Android 是零大小标记,构造完全安全。
            display: Some(yu_backend_wgpu::AndroidNdkDisplay),
            ..DeviceOptions::default()
        };
        log_line("gpu", "creating instance/adapter/device...");
        match yu_backend_wgpu::GpuContext::new(&options) {
            Ok(context) => {
                log_line(
                    "yu-host-android",
                    &format!(
                        "gpu: requested={name} actual={:?} adapter={} text_storage={}                          (text_storage=false ⇒ 文本走 CPU 合成,plan 会明显变慢)",
                        context.backend, context.adapter_info.name, context.text_storage
                    ),
                );
                return Ok(context);
            }
            Err(diag) => {
                log_line(
                    "yu-host-android",
                    &format!("gpu: {name} 不可用: {} {}", diag.code, diag.detail),
                );
                failures.push(format!("{name}: {} {}", diag.code, diag.detail));
            }
        }
    }
    Err(format!(
        "GPU 后端都不可用({});该设备不支持 GPU 加速,请改用 CPU",
        failures.join("; ")
    ))
}

/// `nativeInitAndroidContext` 是否已完成(壳可能不调用;供可选探测门控)。
#[cfg(target_os = "android")]
static ANDROID_CONTEXT_INIT: std::sync::Once = std::sync::Once::new();

/// `nativeInitAndroidContext` 收到的 Context 的 **JNI 全局引用**。
///
/// `ndk-context` 存的是传入时的 jobject 原始指针(= JNI **局部**引用),
/// 只在当次 JNI 调用内有效;跨调用/跨线程拿它调方法会 SIGSEGV(实测
/// 在 ART `GetObjectClass` 里空指针崩,`nativeInitJson` → `create_gpu_context`
/// 首次触发)。可选的 Vulkan 特性查询在渲染线程、晚于初始化调用,必须
/// 用全局引用来保证对象存活。这里另存 application context,顺带避免
/// 全局引用把 Activity 钉死。
#[cfg(target_os = "android")]
static ANDROID_APP_CONTEXT: std::sync::OnceLock<jni::objects::GlobalRef> =
    std::sync::OnceLock::new();

/// 把交错 f32 样本写成 16-bit PCM WAV(诊断:拉回电脑做波形分析)。
fn write_wav_f32(
    path: &std::path::Path,
    samples: &[f32],
    rate: u32,
    channels: u16,
) -> Result<usize, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("创建目录 {} 失败: {e}", parent.display()))?;
        }
    }
    let data_bytes = samples.len() * 2;
    let mut out = Vec::with_capacity(44 + data_bytes);
    let ch = u32::from(channels);
    let byte_rate = rate * ch * 2;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_bytes) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    // 16-bit PCM 的 block align = 声道数 × 2 字节。
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_bytes as u32).to_le_bytes());
    for sample in samples {
        let clamped = sample.clamp(-1.0, 1.0);
        out.extend_from_slice(&((clamped * 32767.0) as i16).to_le_bytes());
    }
    std::fs::write(path, &out).map_err(|e| format!("写 {} 失败: {e}", path.display()))?;
    Ok(out.len())
}

/// 安装 panic hook:Rust panic 会直接 abort 进程,而默认 hook 的输出在
/// Android 上不一定进 logcat。这里显式把 panic 位置与消息写到日志通道,
/// 否则现场只剩一个 SIGABRT 栈、看不到原因(实测:只有 `Fatal signal 6`)。
/// 初始化 `log` 门面(Android 上直通 logcat)。
///
/// 不做这步的话,引擎内部所有 `log::info!/warn!/error!` 都会被静默丢弃 ——
/// 排查时只能看到我们自己手写的行,看不到引擎/字体/渲染的诊断(实测教训)。
#[cfg(target_os = "android")]
/// 安装安卓独立调试日志(logcat + 文件双写)。
///
/// 只有**一个** logger、两条出口,不存在 `log` 宏被抢占的问题
/// (见 [`crate::logging`] 的模块文档)。
///
/// 每次启动都调:门槛跟随本次配置(`quiet` 只决定 logcat 门槛)。
/// logger 本身只在进程内装一次。
#[cfg(target_os = "android")]
fn init_logcat(quiet: bool) {
    crate::logging::init(if quiet {
        log::Level::Warn
    } else {
        log::Level::Info
    });
}

#[cfg(not(target_os = "android"))]
fn init_logcat(_quiet: bool) {}

fn install_panic_hook() {
    use std::sync::Once;
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            // 先抓现场,再写日志:日志出口自己也可能 panic(磁盘满等),
            // 但 hook 里要保证记录不丢。
            let record = PanicRecord {
                message: panic_payload_message(info.payload()),
                location: info
                    .location()
                    .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                    .unwrap_or_else(|| "unknown".to_string()),
                backtrace: panic_backtrace_summary(),
            };
            LAST_PANIC.with(|slot| *slot.borrow_mut() = Some(record));
            log::error!(target: "yu-host-android", "[panic] {info}");
            flush_logs();
        }));
    });
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// backtrace 只留前 16 行:对话框里够定位,完整栈仍由 logcat/jsonl 保留。
fn panic_backtrace_summary() -> String {
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    trace
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .take(16)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 初始化文件日志(JSONL):`log_file` 指向的文件 + 门槛。
///
/// 与 CLI `--log-file` 同一条通道(`yu_log::facade` + `JsonlFile`),所以
/// Android 抓到的 JSONL 与桌面完全同格式,可直接用同一套工具分析。
///
/// 门槛取 `log_level` 而非 `quiet`:日志文件是排查工具,只要用户要了它,
/// 就应该拿到配置档位的全部行(`quiet` 只压 logcat 与状态浮层的开销)。
fn init_file_logging(path: &std::path::Path, level: LogLevel) -> Result<(), String> {
    #[cfg(target_os = "android")]
    crate::logging::set_file(path, crate::logging::to_log_level(level))
        .map_err(|e| format!("创建日志文件 {} 失败: {e}", path.display()))?;
    #[cfg(not(target_os = "android"))]
    let _ = (path, level);
    Ok(())
}

/// 把文件日志缓冲落盘(JSONL 是 `BufWriter`,需显式 flush)。
///
/// 调用点:`start_engine` 收尾、`shutdown`、以及壳每次取 `status` 时。
pub fn flush_logs() {
    crate::logging::flush();
}

/// 宿主诊断行:统一走新日志器(自动进 logcat + 文件)。
fn log_line(target: &str, message: &str) {
    log::warn!(target: "yu-kernel", "[{target}] {message}");
}

/// 应用 `<游戏目录>/debug/run-config.json`(与壳 JSON 同一套键)。
///
/// 两个启动入口(`nativeInit` 老接口与 `nativeInitJson`)都调用这里:
/// 调壳不方便时直接改文件即可打开诊断开关。解析失败不静默 —— 写进
/// logcat 一条 warn(此时文件日志可能还没装好)。
fn apply_run_config_file(config: &mut RunConfig) {
    let path = config.data_root.join("debug").join("run-config.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    if let Err(error) = config.apply_json(&text) {
        log::warn!(
            target: "yu-kernel",
            "[boot] {} 解析失败: {error}",
            path.display()
        );
    }
}

/// 从 JSON 配置启动会话(壳侧唯一推荐入口)。
///
/// `json` 里的 `data_root` / `save_root` 是必填(壳知道自己选的目录);
/// 其余键见 [`RunConfig::from_json`]。返回摘要或 `ERR: ...`。
pub fn start_session_json(json: &str) -> Result<String, String> {
    let mut config = RunConfig::from_json(json)?;
    if config.data_root.as_os_str().is_empty() {
        return Err("配置缺 data_root(游戏目录)".to_string());
    }
    if config.save_root.as_os_str().is_empty() {
        config.save_root = config.data_root.join("save");
    }
    // 调试覆盖:壳(JAVA)不方便重编时,把 `<游戏目录>/debug/run-config.json`
    // 铺在启动参数之上即可打开诊断开关(纯音/关渲染/指定采样率…)。
    // 文件不存在是常态,不报错、不留日志噪声。
    let override_path = config.data_root.join("debug").join("run-config.json");
    if let Ok(text) = std::fs::read_to_string(&override_path) {
        config
            .apply_json(&text)
            .map_err(|error| format!("{} 解析失败: {error}", override_path.display()))?;
    }
    let path_overrides = yu_engine::host_paths::HostPathOverrides {
        // `$_SYSTEM_PATH` 是游戏起動パス:显式给 `data_root`。
        //
        // 旧规则「= 存档根父目录」只在 `save_root = data_root/save` 时成立;
        // iOS 宿主把存档放在 app 容器(与游戏数据分开),沿用旧规则会把
        // `$_SYSTEM_PATH` 指到存档目录,脚本按系统路径找游戏文件就会失败。
        // Android 默认 save_root 仍是 data_root/save,本项与旧行为一致;
        // 外置存档目录(`EXTRA_SAVE_DIR`)也因此得到正确的游戏根。
        system_path: Some(config.data_root.clone()),
        appdata_path: Some(config.save_root.clone()),
        personal_path: Some(config.data_root.clone()),
        ..Default::default()
    };
    let started = guard_boot(|| start_engine(config, path_overrides)).map_err(|error| {
        push_host_alert(|queue| queue.push_boot_error(&error));
        error
    })?;
    store_session(started)
}

/// 按 [`RunConfig`] 启动引擎,返回 `(Engine, 摘要)`。
///
/// 所有运行参数都在这里落到 [`EngineOptions`];`path_overrides` 由调用方给
/// (桌面宿主可留默认)。
pub fn start_engine(
    config: RunConfig,
    path_overrides: yu_engine::host_paths::HostPathOverrides,
) -> Result<StartedEngine, String> {
    let RunConfig {
        data_root,
        save_root,
        entry,
        debug_mode,
        script_key,
        force_font,
        mut font_bytes,
        font_file,
        font_lock,
        patch,
        translate,
        backend,
        gpu_backend,
        os_sound,
        audio_output,
        screen_color,
        dx_mode,
        fps,
        save_codec,
        media_readonly,
        record_events,
        log_file,
        log_level,
        audio_capture_ms,
        audio_tone,
        audio_rate,
        render,
        movie_backend,
        compat_mode,
        math3d_scale,
        movie_route,
        cache_dir,
        tuning,
        quiet,
    } = config;
    let vm_profile = tuning.vm_profile;

    // 日志器**必须先装**,再挂文件:旧顺序(`init_file_logging` 在前、
    // `init_logcat` 在后)让首次启动就开调试日志时 `set_file` 找不到
    // logger,句柄被静默丢弃 —— 文件从此永远不写(issue #5 现场)。
    // `set_file` 现在也支持「先登记、init 后补装」,两处都改才彻底。
    init_logcat(quiet);
    install_panic_hook();
    // 日志:非空 `log_file` 即开启。相对路径落游戏目录,便于 adb pull。
    // 文件门槛取 `log_level`(缺省 `Info`),**不受 `quiet` 影响** ——
    // `quiet` 只压 logcat。否则用户开了调试日志却只拿到 warn,等于没开。
    let log_note = match &log_file {
        Some(path) => {
            let resolved = if path.is_absolute() {
                path.clone()
            } else {
                data_root.join(path)
            };
            match init_file_logging(&resolved, log_level) {
                Ok(()) => format!(" log={}", resolved.display()),
                // 日志文件打不开**不能**让游戏起不来:那是「想看日志」
                // 变成「连游戏都进不去」。降级继续跑,并在 logcat 里
                // 大声留痕(摘要里也带 FAILED,用户截图就能看见)。
                Err(error) => {
                    log::warn!(
                        target: "yu-kernel",
                        "[boot] 日志文件 {} 打开失败: {error};本次不写文件日志,游戏继续",
                        resolved.display()
                    );
                    format!(" log=FAILED({})", resolved.display())
                }
            }
        }
        None => String::new(),
    };
    // 用户导入的字体文件:读不到就显式失败(不静默忽略 —— 否则用户会
    // 以为换上了其实没换)。
    let mut host_font_index = None;
    if let Some(path) = font_file.as_ref() {
        match std::fs::read(path) {
            Ok(bytes) => {
                let families = yu_font::families_from_bytes(&bytes);
                log::info!(
                    target: "yu-font",
                    "[font] import file {}: {} bytes families={:?}",
                    path.display(),
                    bytes.len(),
                    &families[..families.len().min(4)]
                );
                host_font_index = Some(font_bytes.len());
                font_bytes.push(bytes);
            }
            Err(error) => {
                log::error!(
                    target: "yu-font",
                    "[font] import file {} read failed: {error}",
                    path.display()
                );
                return Err(format!("字体读取失败 {}: {error}", path.display()));
            }
        }
    }
    // 宿主字体:`dataRoot/fonts/` 必须对**所有**启动入口生效。JSON 入口
    // (`nativeInitJson`) 不经过 `init_session_with_fonts`,以前只有老接口
    // 会装载它,Tyranor 的「导入字体」因此在 JSON 路径上完全不生效。
    let host_fonts = load_host_fonts(&data_root);
    let host_font_count = host_fonts.len();
    log::info!(
        target: "yu-font",
        "[font] host fonts in {}/fonts: {} file(s)",
        data_root.display(),
        host_font_count
    );
    font_bytes.extend(host_fonts);
    // 统一字体选择:显式 family 优先;只给了字体文件则用该文件的 face
    // 作为默认(进清单第一项);两者都没有时,把首个已注入字体的第一
    // family 设为默认 —— 否则脚本未点名时 Default 解析失败
    // (`Default(script gave no font) -> unresolvable`),导入的字体不会
    // 成为正文默认字体,游戏内切换也看不到它。
    let mut force_font = force_font.filter(|name| !name.trim().is_empty());
    // 旧版导入字体时把文件名当 family 存进了配置(如 "simsun.ttc"),
    // 内核会优先按 Family("simsun.ttc") 解析,失败后宿主默认字体不存在,
    // 正文空白。`font_file` 已给出时,文件名不是 family,清掉让它走
    // `HostFont` 从字体字节读真实 family。
    if let (Some(path), Some(name)) = (font_file.as_ref(), force_font.as_deref()) {
        if path.file_name().is_some_and(|file| file.to_string_lossy() == name) {
            force_font = None;
        }
    }
    // 「强制字体」(默认开):传入字体覆盖存档/脚本里的字体选择,等价
    // 桌面 `--font-lock`。只有显式给了字体才有意义。
    if force_font.is_none() && host_font_index.is_none() && !font_bytes.is_empty() {
        force_font = font_bytes
            .iter()
            .find_map(|bytes| yu_font::families_from_bytes(bytes).into_iter().next());
    }
    let font = match force_font {
        Some(family) => yu_engine::engine::FontChoice::Family(family),
        None => match host_font_index {
            Some(index) => yu_engine::engine::FontChoice::HostFont(index),
            None => yu_engine::engine::FontChoice::Script,
        },
    };
    let font_note = match &font {
        yu_engine::engine::FontChoice::Family(name) => format!(" font={name}"),
        yu_engine::engine::FontChoice::HostFont(index) => format!(" font=host[{index}]"),
        yu_engine::engine::FontChoice::Script => " font=script".to_string(),
    };
    log::info!(
        target: "yu-font",
        "[font] selection:{} host_file={:?} lock={font_lock} fallback={}",
        font_note,
        font_file.as_ref().map(|path| path.display().to_string()),
        tuning.font_fallback
    );
    let font_bytes_count = font_bytes.len();
    // 自证:日志链路一旦装好就立刻打一条。新日志器**单一路径双写**
    // (logcat + 文件),所以这一条必然两边都出现,不再需要「两条出口
    // 分别验证」的绕路。
    //
    // **打印的是实际生效门槛,不是配置值**(`logging::logcat_level()` /
    // `file_level()`)。issue #5 的日志里写着 `level=Verbose` 而实际一条
    // info 都没有 —— 配置值与生效值分离时,自证行必须报后者,否则它自己
    // 就是误导的一部分。
    let effective_logcat = logging::logcat_level();
    let effective_file = logging::file_level();
    let effective_dep = logging::file_dependency_level();
    log::warn!(
        target: "yu-kernel",
        "[boot] logging ready (quiet={quiet}, requested={log_level:?}, logcat={effective_logcat:?}, file={}, dep={}, png_backend={}, tuning={{prefetch={} snapshot_defer={} font_fallback={} vm_profile={} asset_timing={} tick_split={} cg_timing={}}})",
        effective_file.map_or_else(|| "none".to_string(), |level| format!("{level:?}")),
        effective_dep.map_or_else(|| "none".to_string(), |level| format!("{level:?}")),
        tuning.png_backend.as_str(),
        tuning.prefetch,
        tuning.snapshot_defer,
        tuning.font_fallback,
        tuning.vm_profile,
        tuning.asset_timing,
        tuning.tick_split,
        tuning.cg_timing
    );
    flush_logs();
    // 存档根必须存在:缺目录会让 SAVE 与既读记录全部静默失败。
    std::fs::create_dir_all(&save_root)
        .map_err(|e| format!("创建存档目录失败 {}: {e}", save_root.display()))?;
    let project = Project::discover(&data_root, None)
        .map_err(|failure| format!("数据入口装配失败: {failure}"))?;
    let dataset = project.describe();
    // 存档块压缩层:与 CLI `--save-codec` 同义(只影响写盘);`None` = 自动。
    let codec = save_codec;
    // 后端:GPU 失败必须显式报错,不自动降级(自动降级 = 用户以为在看 GPU
    // 结果其实是 CPU)。
    let chosen_backend = backend;
    // GPU 上下文由宿主建(引擎侧 `gpu_context` 注入口):这样才能控制
    // 底层接口与回退顺序,而不是交给进程级环境变量。
    let gpu_context = if chosen_backend == Backend::Wgpu {
        Some(create_gpu_context(gpu_backend)?)
    } else {
        None
    };
    // 引擎与上屏器必须共用同一个 device,所以这里留一份克隆给宿主。
    let gpu_for_present = gpu_context.clone();
    // 外置影片后端的临时文件目录:壳传 app cache;缺省退回存档根下。
    // (extractor 只接 fd/URI,整段影片字节必须先落盘。)
    let movie_temp_dir = cache_dir.unwrap_or_else(|| save_root.join(".movie-cache"));
    #[allow(unused_mut)] // 非 Android 构建没有外置工厂,不需要改写 options
    let mut options = EngineOptions {
        backend: chosen_backend,
        gpu_context,
        entry: entry.clone(),
        // 长跑宿主:首帧前预热字体,避免第一次文本场景的枚举停顿。
        warm_text: true,
        debug_mode,
        screen_color,
        dx_mode,
        fps,
        // `@_OS_SOUND` 注入与是否真出声解耦(架构 §2.5 R5)。
        os_sound,
        media_readonly,
        record_events,
        // 归因实验:关掉渲染时引擎复用首帧呈现面,VM/声音照常推进。
        render,
        // 渲染/诊断参数与桌面同一份结构(Android 不再 setenv 转手)。
        tuning,
        gpu_backend,
        script_key,
        save_codec: codec,
        save_root: Some(save_root.clone()),
        path_overrides,
        font_bytes,
        font,
        font_lock,
        patch: yu_engine::patch::PatchSelection::new(patch),
        translate,
        // `@_TIME` 注入系统本地时间(存档菜单的现实日期)。以前这里缺省
        // `None` ⇒ Android 上恒 1970,与桌面出现脚本可见的行为分歧。
        local_time: yu_engine::host_clock::local_now(),
        movie_backend,
        compat: compat_mode,
        math3d_position_scale: math3d_scale,
        ..EngineOptions::default()
    };
    // Android 注入外置后端工厂:每次 boot/restart 创建一个新的
    // MediaCodec + FFmpeg 组合会话(Auto 模式下由引擎先试它,失败回退
    // 内置 pl_mpeg)。ASF/VC-1/WMA 这类系统栈不认的影片由 FFmpeg 软解。
    // `movie_route` 来自壳的「视频解码」选项:media=只走系统栈,
    // ffmpeg=只走内置全量 FFmpeg。
    #[cfg(target_os = "android")]
    {
        options.movie_external_factory = Some(yu_engine::engine::MovieHostFactory::new(move || {
            Box::new(crate::movie::AndroidMovieHosts::with_route(
                movie_temp_dir.clone(),
                movie_route,
            ))
        }));
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = movie_temp_dir;
        let _ = movie_route;
    }
    log::warn!(
        target: "yu-kernel",
        "[boot] render features: prefetch={} snapshot_defer={} bilinear_scale={} text_gpu={} png_backend={}",
        tuning.prefetch,
        tuning.snapshot_defer,
        tuning.bilinear_scale,
        tuning.text_gpu,
        tuning.png_backend.as_str()
    );
    let mut engine =
        Engine::new(project, options).map_err(|failure| format!("引擎启动失败: {failure}"))?;
    // 音频输出:与 `@_OS_SOUND` 解耦 —— `os_sound` 决定 VM 可见变量,
    // `audio_output` 才决定是否真的打开设备(架构 §2.5 R5)。
    //
    // 打不开设备不致命:静音继续跑,但必须留痕(否则用户只会觉得"没声音"
    // 而查不到原因)。
    let mut audio_sink = None;
    let audio_note = if !audio_output {
        " audio=off".to_string()
    } else {
        match sound::SoundSink::open_with_rate(audio_rate) {
            Ok(sink) => {
                let description = sink.describe();
                // 纯音自测:旁路引擎,只验「环 → oboe → 系统」这段。
                if audio_tone {
                    sink.set_tone(true);
                }
                engine.attach_audio(Box::new(sink.handle()));
                // 真正的 sink 留在这里(它持有 stream,drop 即停声)。
                audio_sink = Some(sink);
                format!(" audio={description}")
            }
            Err(error) => {
                log_line("yu-host-android", &format!("音频设备打开失败: {error}"));
                format!(" audio=FAILED({error})")
            }
        }
    };
    if engine.font_summary().is_none() {
        engine.warm_text();
    }
    let viewport = engine.viewport();
    // 版本角标:引擎版本名 + 内核支持判据(壳只显示,不自行比较版本号)。
    let identity = engine.identity();
    let summary = format!(
        "OK backend={} entry={} viewport={}x{} fps={} yuris={} yuris_supported={} boot_ms={:.1} os_sound={}          save_codec={} data={} save={}{}{} font_bytes={} host_fonts={}{}",
        engine.backend(),
        engine.entry(),
        viewport.width,
        viewport.height,
        fps,
        identity.engine_version_text(),
        u8::from(identity.engine_supported()),
        engine.boot_ms(),
        os_sound,
        save_codec.map_or("auto", BlockCodec::as_str),
        dataset.summary(),
        save_root.display(),
        audio_note,
        log_note,
        font_bytes_count,
        host_font_count,
        font_note,
    );
    let summary = if chosen_backend == Backend::Wgpu {
        let gpu = engine.wgpu_renderer().map(|r| r.adapter().backend.clone());
        format!("{summary} gpu={}", gpu.unwrap_or_else(|| "?".to_string()))
    } else {
        summary
    };
    log_line("yu-host-android", &summary);
    flush_logs();
    // 发布模式下忽略抓取请求(壳无条件传 3000ms,那是诊断用的)。
    let audio_capture_ms = if quiet { 0 } else { audio_capture_ms };
    let capture_samples = (u64::from(audio_capture_ms) * 44100 / 1000 * 2) as usize;
    let capture_path = (capture_samples > 0)
        .then(|| data_root.join("debug").join("audio-capture.wav"));
    Ok(StartedEngine {
        engine,
        summary,
        render,
        quiet,
        gpu: gpu_for_present,
        audio: audio_sink,
        audio_capture: capture_samples,
        capture_path,
        vm_profile,
    })
}

/// [`start_engine`] 的产物:引擎 + 摘要 + 可复用的 GPU 上下文。
pub struct StartedEngine {
    pub engine: Engine,
    pub summary: String,
    /// 是否渲染上屏(`false` = 纯音频归因模式)。
    pub render: bool,
    /// 发布模式(见 [`RunConfig::quiet`])。
    pub quiet: bool,
    /// GPU 后端时为 `Some`,零拷贝上屏用它建 surface(必须同一 device)。
    pub gpu: Option<yu_backend_wgpu::GpuContext>,
    /// 音频输出设备。`Some` 时引擎已挂上,回调驱动播放位置。
    /// 必须在会话存活期间持有(drop 即停声)。
    pub audio: Option<sound::SoundSink>,
    /// 音频抓取目标样本数(`RunConfig::audio_capture` 非 0 时)。
    pub audio_capture: usize,
    /// 抓取落盘路径。
    pub capture_path: Option<PathBuf>,
    /// 逐 opcode 耗时归因(宿主每 60 帧打印一次 top-8)。
    pub vm_profile: bool,
}


/// 推进一帧。返回 `0` 成功 / `-1` 未初始化 / `-2` tick 失败。
pub fn tick() -> i32 {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(session) = slot.as_mut() else {
            set_error("nativeTick 在 nativeInit 之前被调用");
            return -1;
        };
        // 跨线程销毁请求:壳的 `onDestroy` 在 UI 线程上请求,这里(会话所属
        // 线程)真正释放。返回 [`TICK_HOST_SHUTDOWN`] —— **不能**复用 1:
        // 1 是「脚本正常走完」,壳收到它会 `finish()` 回配置界面,而这时
        // Activity 正在销毁,那是无意义的重入。
        if SHUTDOWN_REQUEST.swap(false, std::sync::atomic::Ordering::AcqRel) {
            log_line("yu-host-android", "shutdown requested from another thread");
            clear_dialog_state();
            clear_alert_state();
            drop(slot.take());
            flush_logs();
            return TICK_HOST_SHUTDOWN;
        }
        // UI 线程排队的 DIALOG 回答:必须在 tick 之前应用,任务才能在同一
        // 帧从 DIALOG 的下一条继续。
        drain_dialog_answers(&mut session.engine);
        // 跨线程挂起/恢复:必须在 tick 之前、在**本线程**执行。
        if apply_pending_lifecycle(session) {
            return 0;
        }
        if session.frozen {
            set_error("会话已因内核 panic 冻结");
            return -2;
        }
        // panic 边界:unwind 越过 `extern "system"` 是 UB/abort,必须在这里
        // 拦住;捕获后把消息投进同一份 DIALOG 快照(错误上屏不再另走一套)。
        let tick_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.engine.tick_realtime()
        }));
        let tick_result = match tick_result {
            Ok(result) => result,
            Err(_) => {
                let record = take_last_panic();
                push_host_alert(|queue| {
                    queue.push_panic(&record.message, &record.location, &record.backtrace)
                });
                drop_script_dialogs();
                session.frozen = true;
                log::error!(
                    target: "yu-host-android",
                    "[panic] tick 阶段: {} at {}",
                    record.message,
                    record.location
                );
                set_error(format!("内核 panic: {}", record.message));
                return -2;
            }
        };
        match tick_result {
            Ok(rendered) => {
                session.ticks += 1;
                // 内核诊断/脚本错误:本帧取走,升级成宿主消息后与脚本
                // DIALOG 合并同一份快照。`take_diags` 在这里唯一消费,
                // `status_text` 只读累计数,不再二次 drain。
                let diags = session.engine.take_diags();
                session.diags_total = session
                    .diags_total
                    .saturating_add(u64::try_from(diags.len()).unwrap_or(u64::MAX));
                let script_errors = session.engine.script_errors();
                record_engine_alerts(&diags, &script_errors);
                // 快照必须在本帧结束后刷新:新挂起的 DIALOG 要让壳在
                // `nativeTick` 返回后立刻看到。
                refresh_dialog_snapshot(&session.engine);
                // 逐 opcode 耗时归因(`tuning.vm_profile`):每 60 帧把本窗口
                // 累计耗时 top-8 打进 logcat。
                //
                // 采样器本身有开销(每条命令两次 `Instant::now()` ≈ 40~50ns),
                // 所以只在显式开启时运行 —— 但**结论仍有效**:它给出的是
                // 各 opcode 的**相对**占比,正好用来判断该优化哪一条。
                if session.vm_profile {
                    session.vm_profile_frames += 1;
                    if session.vm_profile_frames >= 60 {
                        session.vm_profile_frames = 0;
                        let (rows, total_ns) = session.engine.take_command_profile(8);
                        let top: Vec<String> = rows
                            .iter()
                            .filter(|(_, _, ns)| *ns > 0)
                            .map(|(name, hits, ns)| {
                                format!(
                                    "{name}={:.1}ms/{}x/{:.0}ns",
                                    *ns as f64 / 1e6,
                                    hits,
                                    if *hits > 0 { *ns as f64 / *hits as f64 } else { 0.0 }
                                )
                            })
                            .collect();
                        log_line(
                            "yu-kernel",
                            &format!(
                                "[vmprof] 60帧 total={:.1}ms | {}",
                                total_ns as f64 / 1e6,
                                top.join(" ")
                            ),
                        );
                        session.engine.reset_command_profile();
                    }
                }
                // 长帧取证:只记超过阈值的帧(logcat),正常帧零额外开销。
                //
                // 安卓侧此前**没有任何逐帧耗时出口**:`nativeStatus()` 只在
                // 壳开调试时才调,发布模式完全看不到。于是「角色出场卡」
                // 「切动作卡」只能靠猜。这里按桌面 `--spike-log` 的口径把
                // 慢帧写进 logcat —— 修不修得动先放一边,至少要能量到。
                //
                // 阈值 8ms(约半帧;超过就算一次可感知的慢帧),只读
                // `RenderedFrame.report` 里的既有字段,不做额外取数。
                //
                // **只在诊断模式(!quiet)开**:发布模式里 8ms 阈值的慢帧
                // 很常见,每帧都要取渲染阶段 + 拼 resource_snapshot 再写
                // logcat,前 2000 帧是纯浪费;要看时开「调试日志」即可。
                {
                    let report = &rendered.report;
                    if !session.quiet && report.ms >= 8.0 && session.spikes_logged < 2000 {
                        session.spikes_logged += 1;
                        // 慢帧必须自带**归因**:只有 tick/render 两个数无法判断
                        // 是 VM 慢还是渲染规划慢,更分不出 `plan` 里是图像加工、
                        // 文本合成(含整层同步读回)还是绘制规划。
                        // 真机实测 `render=76ms 而 ops 只有 14` —— 就是靠这
                        // 组字段才定位到「文本基面同步读回」。
                        let ph = session.engine.render_phases().unwrap_or_default();
                        // `dec/up` 只统计本帧 render 阶段的解码/上传
                        // (tick 末尾的 preload 已在 `begin_frame` 前完成并
                        // 被清零);preload 本身看上面的 `preload=`。
                        log::warn!(
                            target: "yu-kernel",
                            "[spike] frame={} tick={:.1}ms render={:.1}ms total={:.1}ms \
                             preload={:.1}ms/{} err={} build={:.1}ms \
                             cmds={} ops={} passes={} layers={} visible={} \
                             plan[snap={} image={} text={} copy_text={} rest={}]us \
                             text_cpu[rb={}us x{} asset={}us] rb={}us enc={}us \
                             dec={}us/{}B up={}/{}B cpu={} res=[{}]",
                            report.frame,
                            report.tick_ms,
                            report.render_ms,
                            report.ms,
                            // **`tick_ms` 包含 preload**:它从 `vm.tick_at()` 之前
                            // 开始、到 `frame()` 之后结束,中间夹着
                            // `preload_assets()`(纹理解码;GPU 上传已延迟到
                            // `plan` 首绘)。
                            // 真机 566 层场景一次 `tick=2883ms` 里 render 只占
                            // 257ms —— 差额就在预加载。不打出这几项无法归因。
                            session.engine.preload_ms(),
                            session.engine.preload_counts().0,
                            session.engine.preload_counts().1,
                            session.engine.frame_build_ms(),
                            report.commands,
                            report.ops,
                            report.passes,
                            report.layers,
                            report.visible,
                            ph.snap_us,
                            ph.image_us,
                            ph.text_us,
                            ph.copy_text_us,
                            ph.rest_us,
                            ph.text_cpu_readback_us,
                            ph.text_cpu_readbacks,
                            ph.text_cpu_asset_us,
                            ph.readback_us,
                            ph.encode_us,
                            ph.decode_us,
                            ph.decode_bytes,
                            ph.uploads,
                            ph.upload_bytes,
                            ph.cpu_fallbacks,
                            session
                                .engine
                                .render_resource_snapshot()
                                .unwrap_or_default()
                        );
                    }
                }
                // 音频抓取:启动满 2 秒后抓 3 秒,再落盘供数值分析。
                if session.audio_capture_target > 0
                    && session.ticks == 120
                {
                    session.engine.start_audio_capture(session.audio_capture_target);
                }
                if session.audio_capture_target > 0 && session.ticks == 300 {
                    if let Some(samples) = session.engine.take_audio_capture() {
                        let path = session.capture_path.clone();
                        if let Some(path) = path {
                            match write_wav_f32(&path, &samples, 44100, 2) {
                                Ok(bytes) => log_line(
                                    "yu-host-android",
                                    &format!("audio capture: {} samples -> {} ({} bytes)", samples.len(), path.display(), bytes),
                                ),
                                Err(error) => log_line("yu-host-android", &format!("audio capture 写盘失败: {error}")),
                            }
                        }
                    }
                    session.audio_capture_target = 0;
                }
                session.frame_w = rendered.surface.width;
                session.frame_h = rendered.surface.height;
                // 零拷贝路径:GPU 后端 + 已绑定原生窗口时,直接把引擎屏幕
                // 纹理呈现到窗口,**不做 CPU 读回**(省掉整帧 1.9MB 拷贝)。
                // CPU 后端没有 GPU 纹理,仍走 `frame_pixels` 给壳画 Bitmap。
                let mut presented = false;
                if !session.video {
                    // 纯音频归因:不做任何上屏工作(呈现面复用首帧)。
                    presented = true;
                }
                if session.presenter.is_some() && !presented {
                    // 借出 presenter 与 engine 的屏幕纹理(不同字段,可同时借用)。
                    // 分别借用两个字段(不该用裸指针):engine 只读取纹理,
                    // presenter 可变。Rust 允许对不同字段同时借用。
                    let (engine, presenter_slot) = (&session.engine, &mut session.presenter);
                    let screen = engine.screen_texture();
                    if let (Some(presenter), Some((id, w, h, texture))) =
                        (presenter_slot.as_mut(), screen)
                    {
                        match presenter.present(texture, id, w, h) {
                            Ok(()) => presented = true,
                            Err(error) => {
                                session.present_failures += 1;
                                if session.present_failures <= 3 {
                                    let message = format!("上屏失败: {error}");
                                    log_line("yu-host-android", &message);
                                    set_error(message);
                                }
                            }
                        }
                    }
                }
                if !presented && session.video {
                    // 回退:保留 CPU 像素供壳按旧路径绘制。GPU 路径下这只是
                    // 诊断副本,不影响上屏。
                    session.frame_pixels = Some(Arc::clone(&rendered.surface));
                }
                // 退出信号(跨平台统一):`1` = 游戏已结束,壳据此
                // `finish()` 回到自己的界面,而不是继续 tick 一个死会话。
                // 以前只有非 quiet 状态串里带 `main_finished=1`,发布模式
                // 永远看不到 ⇒ 游戏 END 后画面停住、音乐继续。
                session.engine.lifecycle().host_code()
            }
            Err(failure) => {
                let message = format!("tick 失败: {failure}");
                push_host_alert(|queue| queue.push_runtime_error(&message));
                drop_script_dialogs();
                set_error(message);
                -2
            }
        }
    })
}

/// 用 Java `Surface` 建立零拷贝上屏(由 `jni_entry` 内的 unsafe 包装调用)。
///
/// `attach` 是「把 JNI 句柄转成 presenter」的闭包:把 unsafe 隔离在
/// [`jni_entry`] 里,本函数保持安全 Rust。
///
/// # Errors
///
/// 未初始化、CPU 后端、或窗口/surface 创建失败时返回错误文本。
pub fn attach_surface(
    attach: impl FnOnce(&yu_backend_wgpu::GpuContext) -> Result<present::NativePresenter, String>,
) -> Result<String, String> {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return Err("attachSurface 在 nativeInit 之前被调用".to_string());
        };
        // CPU 后端没有 GPU 纹理可上屏,直接拒绝(壳据此继续用 Bitmap 路径)。
        let Some(context) = session.gpu.as_ref() else {
            return Err("当前是 CPU 后端,零拷贝上屏需要 GPU".to_string());
        };
        let presenter = attach(context)?;
        let (width, height) = presenter.size();
        session.presenter = Some(presenter);
        let summary = format!("surface attached: {}x{}", width, height);
        log_line("yu-host-android", &summary);
        Ok(summary)
    })
}

/// 当前帧尺寸。
pub fn frame_size() -> (u32, u32) {
    SESSION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|session| (session.frame_w, session.frame_h))
            .unwrap_or((0, 0))
    })
}

/// 当前帧 RGBA 副本(空 = 还没有帧)。
pub fn frame_rgba() -> Vec<u8> {
    SESSION.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|session| {
                session
                    .frame_pixels
                    .as_ref()
                    .map(|surface| surface.rgba.clone())
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    })
}

/// RGBA → `ARGB_8888`(`0xAARRGGBB`),可直接交给
/// `Bitmap.createBitmap(pixels, w, h, ARGB_8888)`。
///
/// 换算放在内核侧只有一处,Java 壳不必再关心通道序。
pub fn rgba_to_argb(rgba: &[u8]) -> Vec<u32> {
    rgba.chunks_exact(4)
        .map(|pixel| {
            (u32::from(pixel[3]) << 24)
                | (u32::from(pixel[0]) << 16)
                | (u32::from(pixel[1]) << 8)
                | u32::from(pixel[2])
        })
        .collect()
}

/// 把当前帧就地转换成 `ARGB_8888` 写进调用方给的缓冲(**复用容量**)。
///
/// # 为什么不是 `frame_rgba()` + [`rgba_to_argb`]
///
/// 旧写法每帧做 **3 次整帧分配 + 4 次全量拷贝**
/// (`frame_pixels.clone()` → `rgba_to_argb` 新 `Vec` → `Vec<jint>` 再来一份)。
/// 1080p 一帧是 8.3MB,三次分配四次拷贝在手机上就是每帧几毫秒的纯浪费,
/// 还让分配器长期高位运行(GC/碎片压力直接表现为掉帧)。
///
/// 这里只做一次转换,目标缓冲容量跨帧复用 —— 稳态下零分配。
///
/// 返回写入的像素数;`0` = 还没有帧。
pub fn fill_argb(out: &mut Vec<i32>) -> usize {
    // 先清空:无论有没有帧,调用方拿到的都必须是「本次的结果」。
    // 留着上一帧的像素会让壳在会话刚死掉时继续把旧画面送上屏(看着像卡住)。
    out.clear();
    SESSION.with(|slot| {
        let slot = slot.borrow();
        let Some(session) = slot.as_ref() else {
            return 0;
        };
        let Some(surface) = session.frame_pixels.as_ref() else {
            return 0;
        };
        let rgba = surface.rgba.as_slice();
        let pixels = rgba.len() / 4;
        if pixels == 0 {
            return 0;
        }
        // `clear()` 后 len=0,`reserve(pixels)` 即「容量至少 pixels」。
        // 旧写法 reserve(pixels - capacity) 在缩容/扩容边界会少要,
        // 随后的 push 仍能靠自动扩容兜住,但会多一次整帧重分配。
        out.reserve(pixels);
        for pixel in rgba.chunks_exact(4) {
            let argb = (u32::from(pixel[3]) << 24)
                | (u32::from(pixel[0]) << 16)
                | (u32::from(pixel[1]) << 8)
                | u32::from(pixel[2]);
            out.push(argb as i32);
        }
        pixels
    })
}

/// 注入输入按钮。
pub fn set_input(button: &str, pressed: bool) -> i32 {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return -1;
        };
        session.engine.set_input(button, pressed);
        0
    })
}

/// 注入光标位置(引擎视口像素坐标)。
pub fn set_cursor(x: i64, y: i64) -> i32 {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return -1;
        };
        session.engine.set_cursor(x, y);
        0
    })
}

/// 宿主窗口关闭按钮被按下(会话线程)。
///
/// 推 `@_WINDOW_EXEC_CLOSE=1` 给脚本,由脚本决定是否弹确认 DIALOG / END
/// (与桌面 `App` 的 CloseRequested 同语义)。当前 Java 壳没有接返回键;
/// 这里先给测试与后续壳留入口。
pub fn request_window_close() -> i32 {
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(session) = slot.as_mut() else {
            return -1;
        };
        session.engine.request_window_close();
        0
    })
}

/// 诊断摘要(浮层 / logcat 用)。
pub fn status_text() -> String {
    let mut out = String::new();
    SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            Some(session) => {
                // 发布模式:只算两个廉价字段。整条状态串要拼十几个 format、
                // 取诊断、读渲染阶段原子量 —— 每秒一次对帧时间没意义,对一个
                // 要上架的产品却是纯噪声。
                if session.quiet {
                    // 发布模式仍保留状态判据:壳/自动化用 `status=running`
                    // 判断会话是否活着,不能因为省字段就把它删掉。
                    // 生命周期同样必须留在发布模式 —— 它是退出信号,
                    // 不是诊断(少了它壳就不知道游戏已经结束)。
                    out.push_str(&format!(
                        "status={} frame={} fps=60",
                        session.engine.lifecycle().as_str(),
                        session.engine.last_report().frame
                    ));
                    if let yu_engine::engine::Lifecycle::Exited { restart } =
                        session.engine.lifecycle()
                    {
                        out.push_str(&format!(" restart={}", u8::from(restart)));
                    }
                    // 待答 DIALOG 是行为状态,不是诊断:壳没有 UI 时
                    // `dialog=1` 是「脚本正挂起在弹窗上」的唯一可见信号。
                    let dialog_count = lock_or_recover(&DIALOG_SNAPSHOT).dialogs.len();
                    if dialog_count > 0 {
                        out.push_str(&format!(" dialog={dialog_count}"));
                    }
                    if let Some((words, scenarios, calls)) =
                        session.engine.translation_counts()
                    {
                        out.push_str(&format!(
                            " translate={words} scenario={scenarios} calls={calls}"
                        ));
                    }
                    return;
                }
                let report = session.engine.last_report().clone();
                let diags = session.diags_total;
                let dialog_count = lock_or_recover(&DIALOG_SNAPSHOT).dialogs.len();
                let clipped = session.engine.sound_clipped_samples();
                let rt_silence = session.engine.sound_rt_silence_samples();
                let movie = session.engine.movie_backend_active();
                out.push_str(&format!(
                    "status=running backend={} movie={} entry={} frame={} ticks={} viewport={}x{} \
                     layers={} ops={} skipped={} drawable={} boot_ms={:.1} diags={} dialogs={}                      tick_ms={:.2} render_ms={:.2} snd[underrun={} clipped={} rtsil={} dec_ms={:.2}]",
                    session.engine.backend(),
                    movie,
                    session.engine.entry(),
                    report.frame,
                    session.ticks,
                    session.engine.viewport().width,
                    session.engine.viewport().height,
                    report.layers,
                    report.ops,
                    report.skipped,
                    report.drawable,
                    session.engine.boot_ms(),
                    diags,
                    dialog_count,
                    report.tick_ms,
                    report.render_ms,
                    report.sound_underruns,
                    clipped,
                    rt_silence,
                    report.sound_stream_ms,
                ));
                // 影片音频环:dropped>0 = 影片时钟快于设备;under>0 = 慢于
                // 设备。两者都会表现为爆音/断续,先看这两项再查混音。
                if let Some(movie) = session.engine.movie_audio_stats() {
                    if movie.pushed_frames > 0 {
                        out.push_str(&format!(
                            " mv[pushed={} played={} dropped={} under={}]",
                            movie.pushed_frames,
                            movie.played_frames,
                            movie.dropped_frames,
                            movie.underrun_frames
                        ));
                    }
                }
                if let Some(stats) = session.engine.translation_stats() {
                    out.push_str(&format!(
                        " tr[word={}/{} scen={}/{} units={} calls={}/{} lit={}/{} err={}]",
                        stats.word_hits,
                        stats.word_misses,
                        stats.scenario_line_hits,
                        stats.scenario_line_misses,
                        stats.scenario_units,
                        stats.call_hits,
                        stats.call_misses,
                        stats.literal_hits,
                        stats.literal_misses,
                        stats.scenario_rewrite_errors
                    ));
                }
                // 设备侧交付:short>0 = 环被抽干(我们补了静音)。
                if let Some(audio) = session.audio.as_ref() {
                    out.push_str(&format!(" dev[{}]", audio.stats_line()));
                }
                // 渲染阶段拆解:`readback_us` 是 GPU→CPU 整帧读回的耗时,
                // 也是 Android 上能否跑满 60fps 的关键项。
                //
                // `plan` 必须拆开看:`plan_us` 是总时长,里面 `image`(图像
                // 加工)/`text`(文本合成,**含整层同步读回**)/`snap`/`rest`
                // 是完全不同的瓶颈,只看 plan 总数无法定位「角色出场 35ms」
                // 这类尖峰(实测那一帧 ops 只有 14)。
                if let Some(phases) = session.engine.render_phases() {
                    out.push_str(&format!(
                        " phases[plan={} snap={} image={} text={} copy_text={} rest={} \
                         encode={} readback={} tail={}]us \
                         text_cpu[rb={}us x{} asset={}us/{}B cache={} store={}]",
                        phases.plan_us,
                        phases.snap_us,
                        phases.image_us,
                        phases.text_us,
                        phases.copy_text_us,
                        phases.rest_us,
                        phases.encode_us,
                        phases.readback_us,
                        phases.tail_us,
                        phases.text_cpu_readback_us,
                        phases.text_cpu_readbacks,
                        phases.text_cpu_asset_us,
                        phases.text_cpu_asset_bytes,
                        phases.text_cpu_cached,
                        phases.text_cpu_stores
                    ));
                }
                if !session.video {
                    out.push_str(" video=off");
                }
                // 生命周期(统一退出信号):running / finished / exited。
                let lifecycle = session.engine.lifecycle();
                out.push_str(&format!(" lifecycle={}", lifecycle.as_str()));
                if lifecycle.is_terminal() {
                    out.push_str(" main_finished=1");
                }
                if let yu_engine::engine::Lifecycle::Exited { restart } = lifecycle {
                    out.push_str(&format!(" restart={}", u8::from(restart)));
                }
                if session.engine.is_suspended() {
                    out.push_str(" suspended=1");
                }
                // 资产缓存取证:常驻字节/预算 + 已回收数。
                // 「越打越卡」时先看这两项 —— 常驻字节贴预算说明在反复解码,
                // 停在低位说明卡顿另有来源(不再是纹存)。
                let (cache_bytes, evicted) = session.engine.texture_cache_bytes();
                out.push_str(&format!(
                    " assets[cached={} decoded={} resident={}MB evicted={}]",
                    session.engine.textures_cached(),
                    session.engine.textures_decoded(),
                    cache_bytes / (1024 * 1024),
                    evicted
                ));
            }
            None => out.push_str("status=idle"),
        }
    });
    if let Some(error) = last_error() {
        out.push_str(&format!(" error={error}"));
    }
    // 每帧状态行都会调用 status_text;顺手 flush,避免日志长时间滞留缓冲。
    flush_logs();
    out
}

/// 挂起会话(壳 `onPause` / 页面隐藏 / 后台)。
///
/// 语义见 [`yu_engine::engine::Engine::suspend`]:丢弃暂停期间的真实时间
/// (恢复后不快进)并静音音频输出。**不做存档 flush** —— 存档在 `SAVE`
/// 命令时刻就已落盘,挂起时再写一次只会制造第二份不一致的现场。
///
/// 返回 `0` 成功、`-1` 会话未初始化。重复调用幂等。
pub fn suspend() -> i32 {
    // 音频闸门必须在**调用线程**立即生效:壳的 onPause 紧接着就关泵,
    // 渲染线程不会再 tick,挂起请求可能要等回到前台才被消费 —— 期间
    // 环形缓冲里已排队的音频还会继续播(实机「切后台还有声音」)。
    sound::set_output_paused(true);
    // 跨线程只置请求标志;真正的 `engine.suspend()` 由渲染线程执行
    // (见 [`tick`] 开头的 `apply_pending_lifecycle`)。
    SUSPEND_REQUEST.store(true, std::sync::atomic::Ordering::Release);
    0
}

/// 恢复会话(壳 `onResume`)。与 [`suspend`] 配对,未挂起时是 no-op。
///
/// 返回 `0` 成功、`-1` 会话未初始化。
pub fn resume() -> i32 {
    sound::set_output_paused(false);
    RESUME_REQUEST.store(true, std::sync::atomic::Ordering::Release);
    0
}

/// 渲染线程在每帧 tick 前执行挂起/恢复/改尺寸请求。
///
/// 返回 `true` 表示本帧已被挂起(调用方应跳过 tick)。
fn apply_pending_lifecycle(session: &mut Session) -> bool {
    use std::sync::atomic::Ordering;
    // 尺寸变更先做:它与挂起无关,后台回来那次 resize 不该被丢掉。
    let packed = RESIZE_REQUEST.swap(0, Ordering::AcqRel);
    if packed != 0 {
        let w = (packed >> 32) as u32;
        let h = (packed & 0xFFFF_FFFF) as u32;
        if let Some(presenter) = session.presenter.as_mut() {
            match presenter.resize(w, h) {
                Ok(()) => log_line(
                    "yu-host-android",
                    &format!("surface resized to {w}x{h} (on render thread)"),
                ),
                Err(error) => log_line(
                    "yu-host-android",
                    &format!("surface resize {w}x{h} 失败: {error}"),
                ),
            }
        }
    }
    if SUSPEND_REQUEST.swap(false, Ordering::AcqRel) {
        session.engine.suspend();
        log_line("yu-host-android", "session suspended (on render thread)");
        return true;
    }
    if RESUME_REQUEST.swap(false, Ordering::AcqRel) {
        session.engine.resume();
        log_line("yu-host-android", "session resumed (on render thread)");
    }
    false
}

/// 请求调整上屏尺寸(可在任意线程调用)。
///
/// 只记请求,真正的 `presenter.resize` 由渲染线程在下一帧 tick 前执行
/// (见 [`apply_pending_lifecycle`])。返回 `0` = 已登记。
pub fn request_resize(width: u32, height: u32) -> i32 {
    use std::sync::atomic::Ordering;
    let w = u64::from(width.max(1));
    let h = u64::from(height.max(1));
    RESIZE_REQUEST.store((w << 32) | h, Ordering::Release);
    0
}

/// 消费一次「跨线程销毁请求」,并在本线程真正释放会话。
///
/// 供壳在**不调用 `nativeTick`** 的空转路径上轮询(挂起/无 surface 时
/// 壳只 sleep,不 tick;而销毁请求只在 tick 里被取走 ⇒ 那个状态下退出
/// 应用,会话永远不会释放)。
///
/// 返回 `1` = 已释放(壳应退出渲染循环),`0` = 没有请求。
pub fn take_shutdown_request() -> i32 {
    if !SHUTDOWN_REQUEST.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return 0;
    }
    let released = SESSION.with(|slot| slot.borrow_mut().take().is_some());
    log_line(
        "yu-host-android",
        &format!("shutdown request consumed while idle (released={released})"),
    );
    flush_logs();
    TICK_HOST_SHUTDOWN
}

/// 会话生命周期代号(供壳在 `nativeTick` 之外主动查询)。
///
/// - `0` = running(可继续 tick)
/// - `1` = finished(主脚本走完)
/// - `2` = exited(脚本 `END`)
/// - `3` = exited 且带 `RESTART` 标志
/// - `-1` = 会话未初始化
///
/// 与 `nativeTick` 的返回值同一套判据(`Lifecycle::host_code`):
/// tick 返回 `1` ⇔ 这里返回 `1/2/3`。壳只需要看其中一个。
pub fn lifecycle_code() -> i32 {
    SESSION.with(|slot| {
        let slot = slot.borrow();
        let Some(session) = slot.as_ref() else {
            return -1;
        };
        match session.engine.lifecycle() {
            yu_engine::engine::Lifecycle::Running => 0,
            yu_engine::engine::Lifecycle::Finished => 1,
            yu_engine::engine::Lifecycle::Exited { restart: false } => 2,
            yu_engine::engine::Lifecycle::Exited { restart: true } => 3,
        }
    })
}

/// 释放会话(可再次 `init_session`)。返回是否真的释放了一个会话。
///
/// **只能在本线程调用**(会话在 `thread_local` 里)。壳在 `onDestroy`
/// (UI 线程)调用时走 [`request_shutdown`],由渲染线程自己收尾。
pub fn shutdown() -> bool {
    flush_logs();
    clear_dialog_state();
    clear_alert_state();
    SESSION.with(|slot| slot.borrow_mut().take().is_some())
}

/// 请求销毁会话(可在任意线程调用)。
///
/// 壳的 `onDestroy` 在 **UI 线程**上,而会话在渲染线程的 `thread_local`
/// 里:那里直接 `nativeShutdown()` 只能拿到空槽、返回 -1,**会话根本没被
/// 释放**(旧实现就是这样 —— 退出后引擎资源、音频设备、GPU 上下文全靠
/// 线程结束时的析构兜底)。这里只置标志,渲染线程在下一帧 tick 前看到它
/// 就自己收尾。
pub fn request_shutdown() -> i32 {
    SHUTDOWN_REQUEST.store(true, std::sync::atomic::Ordering::Release);
    0
}

/// 构建目标标记(Java 侧版本核对用)。
pub fn version_tag() -> String {
    format!(
        "yu-host-android/{} host={} arch={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// 探测一个路径是不是引擎认得的数据入口,返回 JSON 给壳。
///
/// 判据就是 [`Project::discover`] 本身(官方挂载规则):根目录 `*.ypf`、
/// `pac/*.ypf`、`data/` 布局、根级散盘(`ysbin/`、`cg/` …)、
/// `update1..9.ypf` 增量层,含 `.ypf` 的 `YPF\0` 魔数校验。
///
/// 目录选择器**不再自己抄一份规则**:壳里手抄的版本只认「根目录 `*.ypf`
/// 或 `data/`」,把 `pac/bn.ypf` 这种商业多包布局和根级散盘全判成「没有
/// data.ypf」,引擎能跑的游戏在选目录这一步就被拒了。
///
/// 返回 `{"ok":true,"root":"…","kind":"packed|loose","packs":N,"updates":N}`
/// 或 `{"ok":false,"reason":"…"}`(reason 可直接给用户看)。
pub fn probe_game_root(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "{\"ok\":false,\"reason\":\"路径为空\"}".to_string();
    }
    match Project::discover(std::path::Path::new(trimmed), None) {
        Ok(project) => {
            // 引擎版本来自 `ysc.ybn` 容器头(数据自证),不是猜的。
            // 版本只用于展示:壳只挡非 YU-RIS(见 `supported_engine_version`),
            // 未知(0)与各版本带(含 5xx 商业)都放行尝试。
            let version = project.ysc_version().unwrap_or(0);
            let supported = yu_engine::identity::supported_engine_version(version);
            format!(
                "{{\"ok\":true,\"root\":\"{}\",\"kind\":\"{}\",\"packs\":{},\
                 \"updates\":{},\"version\":{},\"supported\":{}}}",
                yu_engine::project::json_escape(&project.root().to_string_lossy()),
                project.entry().kind(),
                project.packs().base.len(),
                project.packs().updates.len(),
                version,
                supported,
            )
        }
        Err(failure) => format!(
            "{{\"ok\":false,\"reason\":\"{}\"}}",
            yu_engine::project::json_escape(&failure.to_string())
        ),
    }
}

/// 纯 Rust 的文本/角色表导出入口(JNI 与宿主测试共用;不启动引擎)。
pub fn export_text_to_paths(
    data_root: &str,
    out_dir: &str,
    format: &str,
    text_codec: &str,
    script_key: &str,
) -> Result<String, String> {
    use yu_engine::export::{self, ExportFormat, ExportOptions, TextCodecChoice};

    let format = ExportFormat::parse(format)?;
    let text_codec = if text_codec.trim().is_empty() {
        TextCodecChoice::Auto
    } else {
        TextCodecChoice::parse(text_codec)?
    };
    let script_key = if script_key.trim().is_empty() {
        None
    } else {
        Some(yu_engine::keys::ScriptKey::parse_hex(script_key)?)
    };
    let project = Project::discover(Path::new(data_root), None).map_err(|e| e.message)?;
    let options = ExportOptions {
        text_codec,
        script_key,
        // translate.json 与 CLI 一致包含 literals(按钮/菜单/对话框);
        // 之前按 CSV 判定会让安卓产物缺 UI 字面量,与桌面不可互换。
        include_literals: true,
        format,
        runtime_characters: false,
        runtime_ticks: 600,
        text_profile: None,
    };
    let report =
        export::export_project(&project, Path::new(out_dir), &options).map_err(|e| e.message)?;
    Ok(if format == ExportFormat::TranslateJson {
        export::summary_translate(&report)
    } else {
        export::summary(&report)
    })
}

// ---------------------------------------------------------------- JNI exports
//
// 类名固定 `org.yuris.kernel.NativeHost`;返回 `OK` / `ERR: ...` 表示成败
// (不抛 Java 异常,壳侧只看字符串)。
mod jni_entry {
    #![allow(unsafe_code)]

    use super::*;
    use jni::objects::{JClass, JIntArray, JString};
    use jni::sys::{jboolean, jint, jlong};
    use jni::JNIEnv;

    /// 平台是否声明 Vulkan 支持(`android.hardware.vulkan.version`)。
    ///
    /// 返回 `None` = JNI 失败/上下文未初始化,调用方按"不知道"处理(交给
    /// wgpu 尝试)。之所以查平台特性位而不是 `libvulkan.so` 能否加载:桩
    /// loader 能加载、但一调 `vkCreateInstance` 就崩,`dlopen` 探测不出这种
    /// 情况;系统特性位来自厂商 permission 声明,是碰驱动前最稳的信号。
    pub(super) fn vulkan_platform_supported() -> Option<bool> {
        #[cfg(target_os = "android")]
        {
            // 探测只是可选优化:上下文没交进来/全局引用没建成时返回
            // "不知道",让 wgpu 自己试,绝不因此打断启动。
            if !ANDROID_CONTEXT_INIT.is_completed() {
                return None;
            }
            let context = ANDROID_APP_CONTEXT.get()?;
            // JavaVM 指针在进程生命周期内有效(ndk-context 只存指针,
            // 不接管所有权);**对象**(context)必须用全局引用。
            let vm = unsafe { jni::JavaVM::from_raw(ndk_context::android_context().vm().cast()) }
                .ok()?;
            let mut env = vm.attach_current_thread().ok()?;
            let manager = env
                .call_method(
                    context.as_obj(),
                    "getPackageManager",
                    "()Landroid/content/pm/PackageManager;",
                    &[],
                )
                .ok()?
                .l()
                .ok()?;
            let feature = env.new_string("android.hardware.vulkan.version").ok()?;
            return Some(
                env.call_method(
                    &manager,
                    "hasSystemFeature",
                    "(Ljava/lang/String;)Z",
                    &[jni::objects::JValue::Object(&feature)],
                )
                .ok()?
                .z()
                .ok()?,
            );
        }
        #[cfg(not(target_os = "android"))]
        {
            None
        }
    }

    /// 把 Rust 字符串交给 Java(分配失败时给空串,调用方按返回值判错)。
    fn to_jstring<'local>(env: &mut JNIEnv<'local>, text: impl AsRef<str>) -> JString<'local> {
        match env.new_string(text.as_ref()) {
            Ok(value) => value,
            Err(_) => env
                .new_string("")
                .expect("allocating an empty Java string must succeed"),
        }
    }

    /// 读取一个 Java 字符串参数;失败返回中文错误(调用方转 `ERR: ...`)。
    fn jstring_arg(
        env: &mut JNIEnv<'_>,
        value: &JString<'_>,
        name: &str,
    ) -> Result<String, String> {
        env.get_string(value)
            .map(Into::into)
            .map_err(|error| format!("{name} 无法读取: {error}"))
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInit<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        data_root: JString<'local>,
        save_root: JString<'local>,
        entry: JString<'local>,
        font_path: JString<'local>,
        font_family: JString<'local>,
    ) -> JString<'local> {
        let data_root: String = match env.get_string(&data_root) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("dataRoot 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let save_root: String = match env.get_string(&save_root) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("saveRoot 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let entry: String = match env.get_string(&entry) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("entry 无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let entry = if entry.trim().is_empty() {
            "SYSTEM_START".to_string()
        } else {
            entry
        };
        // 用户在配置界面选的字体(空 = 不指定)。读不到就显式失败,不静默忽略。
        let font_path: String = match env.get_string(&font_path) {
            Ok(text) => text.into(),
            Err(_) => String::new(),
        };
        let extra_fonts = if font_path.trim().is_empty() {
            Vec::new()
        } else {
            match std::fs::read(&font_path) {
                Ok(bytes) => vec![bytes],
                Err(error) => {
                    let message = format!("字体读取失败 {font_path}: {error}");
                    set_error(message.clone());
                    return to_jstring(&mut env, format!("ERR: {message}"));
                }
            }
        };

        // 用户在下拉里选的字体族(空 = 不强制,走引擎默认回退表)。
        let font_family: String = match env.get_string(&font_family) {
            Ok(text) => text.into(),
            Err(_) => String::new(),
        };
        let font_family = if font_family.trim().is_empty() {
            None
        } else {
            Some(font_family)
        };

        match init_session_with_fonts(
            PathBuf::from(&data_root),
            PathBuf::from(&save_root),
            entry,
            extra_fonts,
            font_family,
        ) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, summary)
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeTick<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        tick() as jint
    }

    /// 从游戏根目录的 exe 资源里取窗口图标(`RT_GROUP_ICON` / `RT_ICON`)。
    ///
    /// 返回 `[width, height, ARGB_8888...]`;空数组 = 没有可解图标。
    /// 读取上限 64 MiB,且会扫根目录下所有 exe(按大小降序)—— **不要**
    /// 在 UI 线程调用,扫描/解码放后台线程。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeGameIcon<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        root: JString<'local>,
    ) -> JIntArray<'local> {
        let Ok(root) = env.get_string(&root) else {
            return JIntArray::default();
        };
        let path = PathBuf::from(root.to_string_lossy().into_owned());
        let Some(icon) = yu_engine::identity::load_icon(&path) else {
            return JIntArray::default();
        };
        let width = icon.width as usize;
        let height = icon.height as usize;
        let Some(count) = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_add(2))
        else {
            return JIntArray::default();
        };
        let Ok(count_i32) = jint::try_from(count) else {
            return JIntArray::default();
        };
        let Ok(array) = env.new_int_array(count_i32) else {
            return JIntArray::default();
        };
        let mut pixels = Vec::with_capacity(count);
        pixels.push(icon.width as jint);
        pixels.push(icon.height as jint);
        for rgba in icon.rgba.chunks_exact(4) {
            let a = u32::from(rgba[3]);
            let r = u32::from(rgba[0]);
            let g = u32::from(rgba[1]);
            let b = u32::from(rgba[2]);
            pixels.push(((a << 24) | (r << 16) | (g << 8) | b) as jint);
        }
        if env.set_int_array_region(&array, 0, &pixels).is_err() {
            return JIntArray::default();
        }
        array
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeFrameSize<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JIntArray<'local> {
        let (width, height) = frame_size();
        let Ok(array) = env.new_int_array(2) else {
            return JIntArray::default();
        };
        let _ = env.set_int_array_region(&array, 0, &[width as jint, height as jint]);
        array
    }

    /// 把当前帧写进调用方给的 `IntArray`(长度必须 ≥ `w*h`)。
    ///
    /// 写入 **ARGB_8888** 打包像素,可直接交给
    /// `Bitmap.createBitmap(pixels, w, h, ARGB_8888)`。
    /// 返回写入的像素数;负值 = 失败。
    ///
    /// 转换缓冲是本线程的 scratch,**跨帧复用容量**:稳态下这条路径零分配
    /// (见 [`fill_argb`])。它只在 CPU 回退路径上调用 —— 零拷贝上屏时
    /// 壳根本不读像素。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeCopyFrame<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
        out: JIntArray<'local>,
    ) -> jint {
        ARGB_SCRATCH.with(|scratch| {
            let mut scratch = scratch.borrow_mut();
            let written = fill_argb(&mut scratch);
            if written == 0 {
                return -1;
            }
            let len = env.get_array_length(&out).unwrap_or(0) as usize;
            if len < written {
                set_error(format!(
                    "nativeCopyFrame 目标数组太小:需要 {written},收到 {len}"
                ));
                return -2;
            }
            match env.set_int_array_region(&out, 0, &scratch) {
                Ok(()) => written as jint,
                Err(error) => {
                    set_error(format!("nativeCopyFrame 写入失败: {error}"));
                    -3
                }
            }
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSetInput<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        button: JString<'local>,
        pressed: jboolean,
    ) -> jint {
        let button: String = match env.get_string(&button) {
            Ok(text) => text.into(),
            Err(_) => return -1,
        };
        set_input(&button, pressed != 0) as jint
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSetCursor<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
        x: jint,
        y: jint,
    ) -> jint {
        set_cursor(i64::from(x), i64::from(y)) as jint
    }

    /// 从 JSON 配置启动(壳侧推荐入口;与 `yu-cli` 旗标一一对应)。
    ///
    /// 返回 `OK ...` 或 `ERR: ...`。新增能力只加 JSON 键,不改 JNI 签名。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInitJson<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        json: JString<'local>,
    ) -> JString<'local> {
        let json: String = match env.get_string(&json) {
            Ok(text) => text.into(),
            Err(error) => {
                let message = format!("配置无法读取: {error}");
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        match start_session_json(&json) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, summary)
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    /// 初始化 NDK 上下文(JavaVM + Application Context)。
    ///
    /// **必须在任何音频调用之前**由壳调用一次。oboe(cpal 的 Android 后端)
    /// 通过 `ndk-context` 取 JavaVM/Context 来创建 AudioTrack;不初始化就在
    /// 打开音频设备时 panic(`android context was not initialized`,已实测)。
    ///
    /// `context` 传 `applicationContext`(进程级;Activity 销毁后指针不悬垂)。
    /// 它的 Context 能拿到 AudioManager。
    #[cfg(target_os = "android")]
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeInitAndroidContext<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        activity: jni::objects::JObject<'local>,
    ) -> jint {
        let java_vm = env.get_java_vm();
        let Ok(vm) = java_vm else {
            set_error("取 JavaVM 失败");
            return -1;
        };
        let raw_vm = vm.get_java_vm_pointer() as *mut std::ffi::c_void;
        let raw_context = activity.as_raw() as *mut std::ffi::c_void;
        // `initialize_android_context` 内部 `assert!(previous.is_none())` ——
        // 调两次会 panic。配置界面与游戏界面都会调用,所以这里自己去重。
        ANDROID_CONTEXT_INIT.call_once(|| {
            // SAFETY: 句柄来自当前 JNIEnv/Activity 参数,进程内只在首次调用时
            // 交给 ndk-context;它只保存指针供 oboe 使用,不接管所有权。
            unsafe {
                ndk_context::initialize_android_context(raw_vm, raw_context);
            }
        });
        // 另存一份 **JNI 全局引用**给跨线程/跨调用使用(本地引用出了
        // 本次 JNI 调用即失效,拿原始指针调方法会崩)。优先 Application
        // Context:全局引用会把对象钉住,避免泄漏 Activity。
        if ANDROID_APP_CONTEXT.get().is_none() {
            let app = env
                .call_method(
                    &activity,
                    "getApplicationContext",
                    "()Landroid/content/Context;",
                    &[],
                )
                .ok()
                .and_then(|value| value.l().ok());
            let global = match app {
                Some(app) => env.new_global_ref(&app).ok(),
                None => env.new_global_ref(&activity).ok(),
            };
            if let Some(global) = global {
                let _ = ANDROID_APP_CONTEXT.set(global);
            } else {
                log::warn!(target: "yu-android", "[jni] Application Context 全局引用创建失败,跳过 Vulkan 平台探测");
            }
        }
        0
    }

    /// 绑定 Java 的 `Surface` 做零拷贝上屏。
    ///
    /// 必须在 `nativeInitJson` 之后、且 GPU 后端下调用;失败时壳继续用
    /// `nativeCopyFrame` 的 Bitmap 路径(不致命)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeAttachSurface<'local>(
        env: JNIEnv<'local>,
        _class: JClass<'local>,
        surface: jni::objects::JObject<'local>,
    ) -> jint {
        let raw_env = env.get_native_interface();
        let raw_surface = surface.as_raw();
        // SAFETY: `raw_env` 来自当前线程的 JNIEnv;`raw_surface` 是本调用
        // 参数里的 `android.view.Surface`,在调用期间有效。`attach_surface`
        // 内部只在构造期间使用这两个句柄。
        let result = attach_surface(|gpu| unsafe {
            super::present::NativePresenter::from_java_surface(raw_env, raw_surface, gpu)
                .map_err(|error| error.to_string())
        });
        match result {
            Ok(_) => 0,
            Err(message) => {
                set_error(message);
                -1
            }
        }
    }

    /// 窗口尺寸变化(壳在 `surfaceChanged` 里调用)。
    ///
    /// **可在任意线程调用**:`onSurfaceTextureSizeChanged` 跑在 UI 线程,
    /// 而 presenter 在渲染线程的会话里。这里只登记请求,渲染线程在下一帧
    /// 执行(见 [`request_resize`]);旧的直接 `SESSION.with` 在 UI 线程上
    /// 必然拿到空槽 ⇒ 尺寸变更被静默丢弃。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeResizeSurface<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
        width: jint,
        height: jint,
    ) -> jint {
        request_resize(width.max(1) as u32, height.max(1) as u32)
    }
    /// 列出本机可用字体族(换行分隔;空 = 一个都没有)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeListFonts<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        let families = list_font_families();
        to_jstring(&mut env, families.join("
"))
    }

    /// 目录选择器用的数据入口探测,见 [`probe_game_root`]。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeProbeGameRoot<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        path: JString<'local>,
    ) -> JString<'local> {
        let text: String = match env.get_string(&path) {
            Ok(value) => value.into(),
            Err(_) => String::new(),
        };
        to_jstring(&mut env, probe_game_root(&text))
    }

    /// 导出文本/角色表(跨平台 `yu-engine::export`;不启动引擎、不碰渲染线程)。
    ///
    /// - `format`:`translate-json`(只出 `translate.json`:角色 + 正文)或 `csv`;
    /// - `text_codec`:`auto`/`cp932`/`gbk`/`big5`(空 = `auto`);
    /// - `script_key`:显式 8 位十六进制密钥(空 = 自动探测)。
    ///
    /// 返回 `OK: <summary>` / `ERR: ...`。纯文件 IO,可在任意后台线程调用;
    /// 大工程会阻塞数秒,壳侧不要放在 UI 线程。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeExportText<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
        data_root: JString<'local>,
        out_dir: JString<'local>,
        format: JString<'local>,
        text_codec: JString<'local>,
        script_key: JString<'local>,
    ) -> JString<'local> {
        let data_root = match jstring_arg(&mut env, &data_root, "dataRoot") {
            Ok(value) => value,
            Err(message) => {
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let out_dir = match jstring_arg(&mut env, &out_dir, "outDir") {
            Ok(value) => value,
            Err(message) => {
                set_error(message.clone());
                return to_jstring(&mut env, format!("ERR: {message}"));
            }
        };
        let format_text = jstring_arg(&mut env, &format, "format").unwrap_or_default();
        let text_codec_text =
            jstring_arg(&mut env, &text_codec, "textCodec").unwrap_or_default();
        let script_key_text =
            jstring_arg(&mut env, &script_key, "scriptKey").unwrap_or_default();
        match export_text_to_paths(
            &data_root,
            &out_dir,
            &format_text,
            &text_codec_text,
            &script_key_text,
        ) {
            Ok(summary) => {
                clear_error();
                to_jstring(&mut env, format!("OK: {summary}"))
            }
            Err(message) => {
                set_error(message.clone());
                to_jstring(&mut env, format!("ERR: {message}"))
            }
        }
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeStatus<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, status_text())
    }

    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeVersion<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, version_tag())
    }

    /// 挂起会话(壳 `onPause`):停时钟、静音音频。返回 `0` 成功 / `-1` 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeSuspend<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        suspend()
    }

    /// 恢复会话(壳 `onResume`)。返回 `0` 成功 / `-1` 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeResume<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        resume()
    }

    /// 生命周期代号:0 running / 1 finished / 2 exited / 3 exited+restart / -1 未初始化。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeLifecycle<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> jint {
        lifecycle_code()
    }

    /// 销毁会话。**可从任意线程调用**:
    ///
    /// - 会话在本线程(渲染线程自己收尾)⇒ 立即释放,返回 0/-1 表示成败;
    /// - 会话不在本线程(壳在 `onDestroy` 的 UI 线程调用)⇒ 只登记请求
    ///   (见 [`request_shutdown`]),由渲染线程在下一帧执行,返回 0。
    ///
    /// 旧实现无条件走 `shutdown()`,在 UI 线程上必然拿到空槽 ⇒ 返回 -1
    /// 且**会话根本没释放**(退出时全靠线程析构兜底)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeShutdown<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        let owns_session = SESSION.with(|slot| slot.borrow().is_some());
        if owns_session {
            return if shutdown() { 0 } else { -1 };
        }
        request_shutdown()
    }

    /// 消费跨线程销毁请求(挂起空转时壳轮询;返回 `4` = 已释放会话)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeTakeShutdownRequest<'local>(
        _env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> jint {
        take_shutdown_request()
    }

    /// 当前待回答 DIALOG 的 JSON 契约(空串 = 没有)。
    ///
    /// 快照在每次成功 `nativeTick` 后刷新;**可从任意线程调用**,但要看
    /// 到新对话框必须在 tick 返回之后。字段见 `docs/cross-platform.md`
    /// 的「宿主 UI 契约:DIALOG」。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativePendingDialogs<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> JString<'local> {
        to_jstring(&mut env, pending_dialogs_json())
    }

    /// 启动进度 JSON(壳在 UI 线程轮询,显示 spinner)。
    ///
    /// 契约见 `yu_engine::host_ui::boot_progress_json`:
    /// `{"active":true,"stage":"mount","detail":"挂载游戏数据…"}`。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeBootProgress<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'local>,
    ) -> JString<'local> {
        to_jstring(&mut env, yu_engine::host_ui::boot_progress_json())
    }

    /// 回答一条 DIALOG(可从任意线程调用;渲染线程下一帧应用)。
    ///
    /// 返回 `OK` 或 `ERR: ...`。`ERR` 时壳应**保持对话框打开**(输入文本
    /// 不可映射 CP932、按钮越界、快照里没有该 id 都会走这里)。
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeAnswerDialog<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
        id: jlong,
        button: jint,
        text: JString<'local>,
    ) -> JString<'local> {
        if id < 0 || !(0..=255).contains(&button) {
            return to_jstring(
                &mut env,
                format!("ERR: DIALOG#{id} 参数越界(button={button})"),
            );
        }
        let text = if text.is_null() {
            None
        } else {
            match env.get_string(&text) {
                Ok(value) => Some(String::from(value)),
                Err(error) => {
                    return to_jstring(&mut env, format!("ERR: 回答文本无法读取: {error}"));
                }
            }
        };
        match answer_dialog(id as u64, button as u8, text.as_deref()) {
            Ok(()) => to_jstring(&mut env, "OK"),
            Err(message) => to_jstring(&mut env, format!("ERR: {message}")),
        }
    }

    /// 设备外置视频解码能力(JSON;壳的设置页展示用)。
    ///
    /// 由引擎侧 NDK 实测 `AMediaCodec_createDecoderByType` 得出,**与
    /// `movie_backend=external` 实际会尝试的 MIME 表同一份**;硬件/软件
    /// 标记不在这里(NDK 细粒度 API 要 Android 16),由 Java
    /// `MovieCodecProbe` 的 `MediaCodecList` 补足。
    ///
    /// ```json
    /// {"protocol":1,"codecs":[{"mime":"video/avc","decoder":true}, ...]}
    /// ```
    #[cfg(target_os = "android")]
    #[no_mangle]
    pub extern "system" fn Java_org_yuris_kernel_NativeHost_nativeMovieCodecs<'local>(
        mut env: JNIEnv<'local>,
        _class: JClass<'_>,
    ) -> JString<'local> {
        let codecs = yu_movie_android::probe_video_codecs();
        let mut json = String::from("{\"protocol\":1,\"codecs\":[");
        for (index, codec) in codecs.iter().enumerate() {
            if index > 0 {
                json.push(',');
            }
            json.push_str(&format!(
                "{{\"mime\":\"{}\",\"decoder\":{}}}",
                yu_engine::project::json_escape(codec.mime),
                codec.decoder
            ));
        }
        json.push_str("]}");
        to_jstring(&mut env, json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_text_validates_arguments_before_io() {
        let error = export_text_to_paths("nope", "out", "xml", "", "").unwrap_err();
        assert!(error.contains("format"), "应报 format,实际: {error}");

        // `utf8` 已是合法取值,这里用真正非法的编码验证「参数先于工程发现
        // 校验」的顺序。
        let error = export_text_to_paths("nope", "out", "translate-json", "utf16", "").unwrap_err();
        assert!(error.contains("text-codec"), "应报 text-codec,实际: {error}");

        let error =
            export_text_to_paths("nope", "out", "translate-json", "auto", "zz").unwrap_err();
        assert!(error.contains("script_key"), "应报 script_key,实际: {error}");
    }

    #[test]
    fn run_config_defaults_match_cli() {
        let config = RunConfig::from_json("{}").expect("空对象 = 全缺省");
        assert_eq!(config.entry, "SYSTEM_START", "与 CLI 缺省一致");
        assert!(config.os_sound, "@_OS_SOUND 对拍口径恒 true");
        assert!(config.audio_output, "默认真的出声");
        assert_eq!(config.fps, 60);
        assert_eq!(config.screen_color, 32);
        assert_eq!(config.save_codec, None, "None = 自动判定");
        assert!(!config.debug_mode);
        assert!(!config.media_readonly);
    }

    #[test]
    fn run_config_parses_every_cli_equivalent_key() {
        let json = r#"{
            "entry": "SYSTEM_TEST",
            "debug_mode": true,
            "script_key": "0x11223344",
            "font": "Noto Sans CJK JP",
            "os_sound": false,
            "audio": false,
            "fps": 30,
            "screen_color": 24,
            "dx_mode": 1,
            "save_codec": "snappy",
            "media_readonly": true,
            "record_events": true
        }"#;
        let config = RunConfig::from_json(json).expect("解析应成功");
        assert_eq!(config.entry, "SYSTEM_TEST");
        assert!(config.debug_mode);
        assert_eq!(config.script_key, Some([0x11, 0x22, 0x33, 0x44]));
        assert_eq!(config.force_font.as_deref(), Some("Noto Sans CJK JP"));
        assert!(!config.os_sound);
        assert!(!config.audio_output, "@_OS_SOUND 与出声解耦");
        assert_eq!(config.fps, 30);
        assert_eq!(config.screen_color, 24);
        assert_eq!(config.dx_mode, 1);
        assert_eq!(config.save_codec, Some(BlockCodec::Snappy));
        assert!(config.media_readonly);
        assert!(config.record_events);
    }

    #[test]
    fn run_config_parses_render_feature_switches() {
        let config = RunConfig::from_json(
            r#"{"data_root":"/g","prefetch":true,"snapshot_defer":true,
                "bilinear_scale":true,"text_gpu":false,"font_fallback":true,
                "asset_cache_mb":256,"png_backend":"libpng","vm_profile":true,
                "asset_timing":true,"tick_split":true,"cg_timing":true,
                "readback_debug":true}"#,
        )
        .expect("解析应成功");
        assert!(config.tuning.prefetch);
        assert!(config.tuning.snapshot_defer);
        assert!(config.tuning.bilinear_scale);
        assert!(!config.tuning.text_gpu);
        assert!(config.tuning.font_fallback);
        assert_eq!(config.tuning.asset_cache_mb, 256);
        assert_eq!(
            config.tuning.png_backend,
            yu_render_core::PngBackend::Libpng
        );
        assert!(config.tuning.vm_profile);
        assert!(config.tuning.asset_timing);
        assert!(config.tuning.tick_split);
        assert!(config.tuning.cg_timing);
        assert!(config.tuning.readback_debug);
        // 缺省关闭:老壳不传键时行为与引入前一致。
        let default = RunConfig::from_json(r#"{"data_root":"/g"}"#).unwrap();
        assert!(!default.tuning.prefetch);
        assert!(!default.tuning.snapshot_defer);
        assert!(!default.tuning.bilinear_scale);
        assert!(!default.tuning.font_fallback);
        assert_eq!(
            default.tuning.png_backend,
            yu_render_core::PngBackend::Image
        );
    }

    #[test]
    fn run_config_parses_movie_backend_and_cache_dir() {
        let config = RunConfig::from_json(
            r#"{"data_root":"/g","movie_backend":"external","cache_dir":"/data/cache"}"#,
        )
        .expect("解析应成功");
        assert_eq!(
            config.movie_backend,
            yu_engine::engine::MovieBackend::External
        );
        assert_eq!(config.cache_dir, Some(PathBuf::from("/data/cache")));

        // 缺省 auto:有外置后端就优先,没有就内置;老壳不传键不变。
        let default = RunConfig::from_json(r#"{"data_root":"/g"}"#).unwrap();
        assert_eq!(default.movie_backend, yu_engine::engine::MovieBackend::Auto);
        assert_eq!(default.movie_route, MovieRoute::Auto);
        assert_eq!(default.cache_dir, None);

        // 壳的「视频解码」拆项:media / ffmpeg 都折成引擎 External,
        // 由宿主路由决定实现;不静默回退内置 pl_mpeg。
        let media = RunConfig::from_json(r#"{"data_root":"/g","movie_backend":"media"}"#).unwrap();
        assert_eq!(
            media.movie_backend,
            yu_engine::engine::MovieBackend::External
        );
        assert_eq!(media.movie_route, MovieRoute::SystemOnly);
        let ffmpeg = RunConfig::from_json(r#"{"data_root":"/g","movie_backend":"ffmpeg"}"#).unwrap();
        assert_eq!(
            ffmpeg.movie_backend,
            yu_engine::engine::MovieBackend::External
        );
        assert_eq!(ffmpeg.movie_route, MovieRoute::FfmpegOnly);

        // 未知值仍然显式报错(不再猜测)。
        assert!(RunConfig::from_json(r#"{"data_root":"/g","movie_backend":"hardware"}"#).is_err());
    }

    #[test]
    fn run_config_parses_backend_and_logging() {
        let config = RunConfig::from_json(
            r#"{"data_root":"/g","backend":"wgpu","log_file":"debug/run.jsonl","log_level":"verbose"}"#,
        )
        .expect("解析应成功");
        assert_eq!(config.backend, Backend::Wgpu);
        assert_eq!(config.log_file, Some(PathBuf::from("debug/run.jsonl")));
        assert_eq!(config.log_level, LogLevel::Verbose);
        // 缺省 = CPU + 不写日志文件。
        let default = RunConfig::from_json(r#"{"data_root":"/g"}"#).unwrap();
        assert_eq!(default.backend, Backend::Soft);
        assert_eq!(default.log_file, None);
        assert_eq!(default.log_level, LogLevel::Info);
    }

    /// 取值集合必须与 CLI `--log-level` 完全一致:`debug`/`trace` 曾被
    /// Android 侧单独拒收(两份解析漂移),现在共用一个解析器。
    #[test]
    fn run_config_log_level_matches_cli_value_set() {
        for value in ["quiet", "error", "warn", "info", "debug", "trace", "verbose"] {
            let json = format!(r#"{{"log_level":"{value}"}}"#);
            let config = RunConfig::from_json(&json)
                .unwrap_or_else(|error| panic!("`{value}` 应被接受: {error}"));
            assert_eq!(config.log_level, yu_log::LogLevel::parse(value).unwrap());
        }
        assert!(RunConfig::from_json(r#"{"log_level":"loud"}"#).is_err());
    }

    /// `debug`/`trace` 与 `verbose` 一样要退出发布模式(它们比缺省更松)。
    #[test]
    fn run_config_debug_levels_leave_quiet_mode() {
        for value in ["debug", "trace", "verbose"] {
            let json = format!(r#"{{"log_level":"{value}"}}"#);
            let config = RunConfig::from_json(&json).expect("解析应成功");
            assert!(!config.quiet, "`{value}` 应退出发布模式");
        }
        let warn = RunConfig::from_json(r#"{"log_level":"warn"}"#).unwrap();
        assert!(warn.quiet, "warn 不退出发布模式");
    }

    /// 文本编码路线与 CLI `--patch` 同一份词表(含 big5 / cp949 / cp1252 / utf8 与别名)。
    #[test]
    fn run_config_patch_matches_cli_value_set() {
        for value in [
            "auto", "original", "gbk", "big5", "cp949", "uhc", "euc-kr", "cp1252",
            "windows-1252", "win1252", "es", "spanish", "utf8", "utf-8", "tunnel", "cp950",
        ] {
            let json = format!(r#"{{"patch":"{value}"}}"#);
            let config = RunConfig::from_json(&json).expect("解析应成功");
            assert_eq!(
                config.patch,
                yu_engine::patch::PatchKind::parse(value).expect("引擎侧同一份解析"),
            );
        }
        assert!(RunConfig::from_json(r#"{"patch":"euc-jp"}"#).is_err());
    }

    /// 后端取值与 CLI 同一份解析(大小写/空白容错也一致)。
    #[test]
    fn run_config_backend_aliases_match_engine_parser() {
        for value in ["soft", "wgpu", "SOFT", " Wgpu "] {
            let json = format!(r#"{{"backend":"{value}"}}"#);
            let config = RunConfig::from_json(&json).expect("解析应成功");
            assert_eq!(
                config.backend,
                Backend::parse(value).expect("引擎侧同一份解析"),
            );
        }
        assert!(RunConfig::from_json(r#"{"backend":"vulkan"}"#).is_err());
    }

    /// GPU 接口取值与引擎 `YURIS_WGPU_BACKEND` 同一份(`GpuBackend`)。
    #[test]
    fn run_config_gpu_backend_parses_through_shared_table() {
        for value in ["auto", "primary", "dx12", "vulkan", "gles", "gl", "all"] {
            let json = format!(r#"{{"gpu_backend":"{value}"}}"#);
            let config = RunConfig::from_json(&json).expect("解析应成功");
            assert_eq!(config.gpu_backend, GpuBackend::parse(value).unwrap());
        }
        assert!(RunConfig::from_json(r#"{"gpu_backend":"metal"}"#).is_err());
    }

    #[test]
    fn run_config_parses_path_keys() {
        let config = RunConfig::from_json(
            r#"{"data_root":"/sdcard/g","save_root":"/sdcard/g/sv"}"#,
        )
        .expect("解析应成功");
        assert_eq!(config.data_root, PathBuf::from("/sdcard/g"));
        assert_eq!(config.save_root, PathBuf::from("/sdcard/g/sv"));
    }

    #[test]
    fn run_config_rejects_bad_values() {
        assert!(RunConfig::from_json(r#"{"save_codec":"lz4"}"#).is_err());
        assert!(RunConfig::from_json(r#"{"script_key":"zz"}"#).is_err());
        assert!(RunConfig::from_json("[]").is_err(), "必须是对象");
        assert!(RunConfig::from_json("not json").is_err());
    }

    #[test]
    fn json_entry_requires_data_root() {
        let error = start_session_json(r#"{"entry":"SYSTEM_START"}"#).unwrap_err();
        assert!(error.contains("data_root"), "缺游戏目录要显式报错: {error}");
    }

    #[test]
    fn rgba_converts_to_argb_packing() {
        let rgba = [1u8, 2, 3, 4, 255, 0, 0, 255];
        let argb = rgba_to_argb(&rgba);
        assert_eq!(argb[0], 0x0401_0203, "A=4 R=1 G=2 B=3");
        assert_eq!(argb[1], 0xFFFF_0000, "不透明红");
    }

    /// `fill_argb` 是 `rgba_to_argb` 的零分配替身,二者必须同口径。
    #[test]
    fn fill_argb_without_session_is_empty() {
        // 无会话时:返回 0,不 panic,且必须清空 —— 否则壳会拿到上一帧的
        // 陈旧像素(看着像画面卡住)。
        let mut out: Vec<i32> = vec![7, 7, 7];
        assert_eq!(fill_argb(&mut out), 0);
        assert!(out.is_empty(), "无帧时必须清空而不是留下陈旧像素");
    }

    #[test]
    fn tick_before_init_is_reported_not_panicking() {
        // 未初始化:tick 返回 -1 并留下错误,不 panic、不 UB。
        assert_eq!(tick(), -1);
        assert!(status_text().contains("error="));
    }

    #[test]
    fn frame_size_and_status_are_safe_when_idle() {
        assert_eq!(frame_size(), (0, 0));
        assert!(frame_rgba().is_empty());
        assert!(status_text().contains("status=idle"));
        assert!(!shutdown(), "没有会话可释放");
    }

    #[test]
    fn pending_dialogs_json_is_empty_when_idle() {
        assert!(
            pending_dialogs_json().is_empty(),
            "无会话/无对话框必须是空串(壳按空串判\"没有\")"
        );
    }

    #[test]
    fn answering_unknown_dialog_is_rejected_without_panicking() {
        let error = answer_dialog(1, 1, None).unwrap_err();
        assert!(
            error.contains("不存在或已回答"),
            "未知 id 要显式拒绝而不是静默入队: {error}"
        );
    }

    #[test]
    fn window_close_without_session_is_reported() {
        assert_eq!(request_window_close(), -1, "无会话时显式返回 -1");
    }

    /// 探测用的临时目录(`Project::discover` 只读目录项与 4 字节魔数)。
    fn probe_scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("yu-probe-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建探测夹具目录");
        dir
    }

    /// 写一个只有魔数的最小 YPF(`discover` 只校验 `YPF\0`)。
    fn write_stub_ypf(path: &std::path::Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建包目录");
        }
        std::fs::write(path, b"YPF\0stub").expect("写最小 YPF");
    }

    #[test]
    fn probe_accepts_commercial_pac_layout() {
        // 商业发行版实测布局:没有 data.ypf、没有 data/,包全在 pac/ 下。
        let root = probe_scratch("pac");
        write_stub_ypf(&root.join("pac/bn.ypf"));
        write_stub_ypf(&root.join("pac/cg.ypf"));
        let reply = probe_game_root(&root.to_string_lossy());
        assert!(
            reply.contains("\"ok\":true"),
            "pac/*.ypf 是官方挂载规则里的合法入口: {reply}"
        );
        assert!(reply.contains("\"packs\":2"), "两个基础包都要数到: {reply}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_accepts_root_level_loose_disk() {
        // 散盘工程:根目录直接是 ysbin/、cg/ …(没有 data/ 包装)。
        let root = probe_scratch("loose");
        std::fs::create_dir_all(root.join("ysbin")).expect("创建 ysbin");
        let reply = probe_game_root(&root.to_string_lossy());
        assert!(reply.contains("\"ok\":true"), "根级散盘要认: {reply}");
        assert!(reply.contains("\"kind\":\"loose\""), "{reply}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_rejects_plain_directory() {
        let root = probe_scratch("plain");
        std::fs::create_dir_all(root.join("sub")).expect("创建普通子目录");
        let reply = probe_game_root(&root.to_string_lossy());
        assert!(
            reply.contains("\"ok\":false"),
            "普通目录不能被当数据入口: {reply}"
        );
        assert!(reply.contains("找不到数据入口"), "要带内核原因: {reply}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_rejects_fake_ypf_extension() {
        // 商业包 `pac/ed01..04.ypf` 实为 MPEG-PS:只有后缀、没有魔数不算包。
        let root = probe_scratch("fake");
        std::fs::write(root.join("movie.ypf"), [0x00, 0x00, 0x01, 0xBA])
            .expect("写伪装 .ypf");
        let reply = probe_game_root(&root.to_string_lossy());
        assert!(
            reply.contains("\"ok\":false"),
            "魔数不符的 .ypf 不能当入口(旧壳手抄版会误判为真): {reply}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn host_dialog_answer_is_idempotent_after_state_clear() {
        // tick 失败/panic 路径会先 `nativeShutdown()` 清空快照,再让壳显示
        // shutdown 前捕获的 JSON。此时确认宿主消息必须按 ID 区间幂等成功,
        // 不能报“不存在”把对话框卡死。
        assert!(
            answer_dialog(HOST_DIALOG_ID_BASE, 1, None).is_ok(),
            "已清空的宿主消息确认必须成功"
        );
        assert!(
            answer_dialog(HOST_DIALOG_ID_BASE, 2, None).is_err(),
            "宿主消息只有 OK 按钮,序号 2 必须显式拒绝"
        );
    }
}
