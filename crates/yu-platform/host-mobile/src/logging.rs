//! Android 独立调试日志:**单一日志器,双写 logcat + 文件**。
//!
//! # 为什么自建
//!
//! `log` crate 只允许安装**一个**全局 logger。宿主此前混用了两套:
//!
//! - `android_logger`(写 logcat,是 Android 上唯一可见的通道);
//! - `yu_log::facade`(用 `log::set_boxed_logger` 抢占同一个位置,只写
//!   **stderr** —— 而 Android 上 Rust 的 stderr 不进 logcat)。
//!
//! 两者互相抢占的结果是「谁后装谁生效」:`[spike]`/`[summary]`/`[cgdiff]`
//! 这些诊断时有时无,排查成本极高(实测多轮全是空日志)。
//!
//! 本模块用**一个** logger 同时做两件事:
//!
//! 1. 调 `__android_log_write` 写 logcat(固定 tag `yu-kernel`);
//! 2. 追加写 `<游戏目录>/debug/<名字>`(纯文本,`BufWriter`,
//!    每 `FLUSH_EVERY` 行或遇到 error 就 flush)。
//!
//! 不再依赖 `android_logger` 与 `yu_log::facade`,也没有 stderr 路径。
//!
//! # 两个出口各有一个门槛(2026-11-29 修)
//!
//! 旧实现把门槛写死在 `Once::call_once` 里:`init()` 只装一次、`min` 只
//! 赋值一次。后果是一次**致命**的误诊——
//!
//! - `RunConfig::default().quiet = true`,进程冷启动第一次 `init_logcat`
//!   就把门槛锁成 `Warn`;
//! - 用户随后打开「调试日志」,壳带着 `log_level=verbose` 再启动 → `Once`
//!   直接返回,**门槛仍是 `Warn`**;
//! - 而自证日志打印的是**配置值**,于是文件里写着 `level=Verbose`,
//!   实际一条 `info` 都没有。用户把这份日志交上来,我们据此得出的每个结论
//!   都是站不住的(issue #5 就踩了这一脚:`[movie]` 全是 info,零输出)。
//!
//! 现在的规则:
//!
//! - **门槛可以随时改**。`init`/`set_level` 每次都重新落门槛,进程内
//!   重启(start → shutdown → start)能跟着新配置走;
//! - **文件门槛独立于 `quiet`**。`quiet` 只压 logcat(省发布版的
//!   logcat 开销);只要请求了日志文件,文件就按 `log_level` 记录
//!   (缺省 `Info`)——排查时拿到的是真数据,不是"配置说 verbose"。
//! - `log::set_max_level` 始终 ≥ 两个出口门槛的较大者,静态过滤**永不**
//!   单独把某一行吞掉:真正取舍只在 [`AndroidLogger::enabled`] 一处。
//!
//! # 先 `set_file` 后 `init` 也安全
//!
//! 旧 `start_engine` 里 `init_file_logging`(:1390)排在 `init_logcat`
//! (:1435)**之前**:首次启动就直接开调试日志时,`set_file` 找不到 logger,
//! 句柄被静默丢弃,文件永远不会被写。现在 `set_file` 在 logger 未安装时
//! 登记待办,`init` 装好后补上([`drain_pending_file`]);调用方顺序不再
//! 影响结果。
//!
//! # 线程安全
//!
//! `log` 会从多个线程调用(渲染线程、音频监督线程)。文件写者用
//! `Mutex` 串行化;logcat 的 `__android_log_write` 本身线程安全。

#![allow(unsafe_code)]

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

use yu_log::LogLevel;

/// logcat tag,**含结尾 NUL**(编译期拼好,写日志路径零分配)。
///
/// `__android_log_write` 要 C 字符串;每次写日志现拼一个 `Vec` 纯属浪费,
/// 而这条路径每帧都可能走。
#[cfg(target_os = "android")]
const TAG: &[u8] = b"yu-kernel\0";
/// 每写这么多行落一次盘(BufWriter,掉电最多丢 ~120 行)。
const FLUSH_EVERY: u32 = 120;

/// 门槛值:`0` = 该出口关闭;`1..=5` = [`log::Level`] 的判别值
/// (`Error=1`、`Warn=2`、`Info=3`、`Debug=4`、`Trace=5`)。
///
/// 用 `u8` 而不是 `AtomicCell<Option<log::Level>>`:门槛每写一行都要读,
/// 无锁原子读最省;`log::Level` 没有 `repr(u8)` 承诺,所以只借它做
/// 「级别 → 数值」的换算,不把它当存储格式。
const OFF: u8 = 0;

fn value_of(level: log::Level) -> u8 {
    // `log::Level` 的判别值就是 1..=5(公开且稳定,`to_level_filter` 同源)。
    level as u8
}

fn level_of(value: u8) -> Option<log::Level> {
    match value {
        1 => Some(log::Level::Error),
        2 => Some(log::Level::Warn),
        3 => Some(log::Level::Info),
        4 => Some(log::Level::Debug),
        5 => Some(log::Level::Trace),
        _ => None,
    }
}

fn filter_of(value: u8) -> log::LevelFilter {
    level_of(value).map_or(log::LevelFilter::Off, |level| level.to_level_filter())
}

/// `yu_log::LogLevel` → `log::Level`(本模块**唯一**的映射)。
///
/// 与 [`LogLevel::facade_level`] 同口径:内核的 `verbose` 是比 `trace` 更
/// 松的一档,门面侧取最低档 `Trace`(保证「开了 verbose 只多不少」)。
#[must_use]
pub fn to_log_level(level: LogLevel) -> log::Level {
    match level {
        LogLevel::Quiet | LogLevel::Warn => log::Level::Warn,
        LogLevel::Error => log::Level::Error,
        LogLevel::Info => log::Level::Info,
        LogLevel::Debug => log::Level::Debug,
        LogLevel::Trace | LogLevel::Verbose => log::Level::Trace,
    }
}

/// 依赖 crate 的文件门槛:**封顶 `Info`**。
///
/// # 为什么依赖要单独一档
///
/// `verbose` 会把全局静态过滤放到 `Trace`,而 wgpu_core / naga / jni 在
/// 正常播放时**每帧**都有 trace —— 实测一份真机日志 4,480,671 行、328MB,
/// 其中内核自己的行只有三十几条,音频诊断被彻底埋掉,`grep` 要跑几分钟。
///
/// 依赖的诊断价值:`warn`/`error` 是必须留的(驱动不支持、着色器编译失败、
/// 音频流断开);`info` 偶有有用的启动信息(选到哪个 backend/adapter);
/// `debug`/`trace` 是它们内部的每帧实现流水,对排查内核问题零价值。
///
/// 所以封顶取 **`Info`** 而不是 `Warn`:砍掉 debug/trace 的洪水,同时不
/// 丢掉 GPU 初始化的那几行。内核 target 则按配置档原样给(`is_kernel_target`)。
#[must_use]
pub fn dependency_level(level: LogLevel) -> log::Level {
    cap_dependency(to_log_level(level))
}

/// 这条记录的 target 是不是内核自己发的。
///
/// 内核的 target 是 `yu-kernel`(宿主诊断行统一用这个)、`yu-cli::*`、
/// `yu-engine`、`yu-font`、`yu-render`、`yu-android`、`yu-ios` 等
/// `yu` 前缀。依赖 crate(wgpu / naga / jni / image / cpal / oboe …)
/// 一律不算;这是**唯一**的依赖判别点,别在别处再写一份前缀表。
#[must_use]
pub fn is_kernel_target(target: &str) -> bool {
    target == "yu-kernel"
        || target.starts_with("yu-")
        || target.starts_with("yu_")
        // 内核经 `log` 门面转发的宿主行也带这些前缀(见 `log_line` 的 target)。
        || target == "yu"
}

/// 依赖 crate 的文件门槛(**已是 `log::Level` 时用这个**):封顶 `Info`。
///
/// 与 [`dependency_level`] 同一规则,只是入口类型不同;`set_file` 收到的
/// 就是 `log::Level`,这里不再绕回 `LogLevel`。
#[must_use]
pub fn cap_dependency(level: log::Level) -> log::Level {
    if level > log::Level::Info {
        log::Level::Info
    } else {
        level
    }
}

/// 单一日志器。
struct AndroidLogger {
    /// logcat 的最低级别(由 `quiet` 决定:发布模式 `Warn`,诊断模式 `Info`)。
    logcat: AtomicU8,
    /// 内核 target 的文件最低级别(`OFF` = 没请求日志文件)。
    file: AtomicU8,
    /// 依赖 target 的文件最低级别(封顶 `Warn`,见 [`dependency_level`])。
    file_dep: AtomicU8,
    /// 文件写者(未开启「调试日志」时为 `None`)。
    sink: Mutex<Option<FileSink>>,
}

impl AndroidLogger {
    fn new(logcat: u8) -> Self {
        Self {
            logcat: AtomicU8::new(logcat),
            file: AtomicU8::new(OFF),
            file_dep: AtomicU8::new(OFF),
            sink: Mutex::new(None),
        }
    }

    fn logcat_value(&self) -> u8 {
        self.logcat.load(Ordering::Relaxed)
    }

    fn file_value(&self) -> u8 {
        self.file.load(Ordering::Relaxed)
    }

    fn file_dep_value(&self) -> u8 {
        self.file_dep.load(Ordering::Relaxed)
    }

    /// 这个 target 的文件门槛。
    fn file_level_for(&self, target: &str) -> u8 {
        if is_kernel_target(target) {
            self.file_value()
        } else {
            self.file_dep_value()
        }
    }

    /// 这次记录该不该走**任一**出口。
    ///
    /// `log` 的宏先过 `max_level()`(静态),再来这里(动态);静态那层由
    /// [`sync_max_level`] 保证不低于这里的上限,所以本函数是唯一取舍点。
    fn accepts(&self, metadata: &log::Metadata<'_>) -> bool {
        let value = value_of(metadata.level());
        value <= self.logcat_value() || value <= self.file_level_for(metadata.target())
    }
}

struct FileSink {
    writer: std::io::BufWriter<std::fs::File>,
    /// 自上次 flush 以来写入的行数。
    pending: u32,
}

impl log::Log for AndroidLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.accepts(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        let level = record.level();
        let value = value_of(level);
        // 两个出口各判一次:文件开着时 info 要进文件,但 logcat 仍按 quiet
        // 压着 —— 这正是旧实现缺的分离。
        let to_logcat = value <= self.logcat_value();
        // 文件侧还要按 target 分档:内核按配置档,依赖封顶 Warn
        // (见 [`dependency_level`])。少了这一步,`verbose` 会把
        // wgpu_core/naga 的每帧 trace 全写进文件(实测 328MB)。
        let to_file = value <= self.file_level_for(record.target());
        if !to_logcat && !to_file {
            return;
        }
        // 正文 = `<target>: <message>`(与 logcat 常规习惯一致)。
        let body = format!("{}: {}", record.target(), record.args());
        if to_logcat {
            write_logcat(level, &body);
        }
        if to_file {
            if let Ok(mut guard) = self.sink.lock() {
                if let Some(sink) = guard.as_mut() {
                    let _ = writeln!(
                        sink.writer,
                        "[{}] {} {}",
                        level_mark(level),
                        timestamp_ms(),
                        body
                    );
                    sink.pending += 1;
                    // error 立刻落盘:崩溃/被杀之前至少留下最后一条
                    // (120 行的缓冲期对 error 太长)。
                    if sink.pending >= FLUSH_EVERY || level == log::Level::Error {
                        let _ = sink.writer.flush();
                        sink.pending = 0;
                    }
                }
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.sink.lock() {
            if let Some(sink) = guard.as_mut() {
                let _ = sink.writer.flush();
                sink.pending = 0;
            }
        }
    }
}

/// 写一条到 logcat。
///
/// `__android_log_write(prio, tag, text)`:`prio` 是 ANDROID_LOG_* 值
/// (2=VERBOSE,3=DEBUG,4=INFO,5=WARN,6=ERROR),`tag`/`text` 需 NUL 结尾。
#[cfg(target_os = "android")]
fn write_logcat(level: log::Level, body: &str) {
    let prio = match level {
        log::Level::Error => 6,
        log::Level::Warn => 5,
        log::Level::Info => 4,
        log::Level::Debug => 3,
        log::Level::Trace => 2,
    };
    // C 字符串:正文可能含 NUL(极少),就地替换。预留 +1 给结尾 NUL,
    // 避免 `to_vec()` 恰好满容量、`push(0)` 再触发一次扩容。
    let bytes = body.as_bytes();
    let mut text = Vec::with_capacity(bytes.len() + 1);
    text.extend_from_slice(bytes);
    for byte in &mut text {
        if *byte == 0 {
            *byte = b' ';
        }
    }
    text.push(0);
    // SAFETY: 两个指针都指向本函数内/编译期有效的 NUL 结尾字节缓冲;
    // `__android_log_write` 只读取它们,不保留引用。
    unsafe {
        ndk_sys::__android_log_write(
            prio,
            TAG.as_ptr().cast::<std::ffi::c_char>(),
            text.as_ptr().cast::<std::ffi::c_char>(),
        );
    }
}

/// 非 Android 平台:写到 stderr(仅开发机测试路径)。
#[cfg(not(target_os = "android"))]
fn write_logcat(level: log::Level, body: &str) {
    eprintln!("[{level}] {}", body);
}

/// 级别单字符标记(文件行首,便于 grep)。
fn level_mark(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "E",
        log::Level::Warn => "W",
        log::Level::Info => "I",
        log::Level::Debug => "D",
        log::Level::Trace => "T",
    }
}

/// 自进程启动以来的毫秒数(定位「第几秒发生」足够;不做日期格式化)。
fn timestamp_ms() -> u128 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
}

/// 全局 logger 句柄(供 `flush` / 门槛更新 / 文件挂载)。
static LOGGER: Mutex<Option<&'static AndroidLogger>> = Mutex::new(None);

/// 日志器还没装时登记的日志文件(见模块文档「先 `set_file` 后 `init`」)。
/// 存 `(路径, 内核门槛, 依赖门槛)`。
static PENDING_FILE: Mutex<Option<(PathBuf, u8, u8)>> = Mutex::new(None);

/// 把静态过滤跟出口门槛对齐。
///
/// **只能放宽、不能收紧到比 `enabled()` 更严** —— 否则 `log` 宏在进
/// `enabled()` 之前就被 `max_level()` 拦掉,门槛更新就成了空操作。
/// 这正是旧实现「文件里写着 verbose、实际没有 info」的根因之一。
///
/// 静态过滤是**进程级单值**,不能按 target 分档;所以取所有出口门槛里
/// 最松的那个([`max_threshold`]),让 `enabled()` 做真正的取舍。依赖侧
/// 的封顶不影响静态过滤 —— 那层过滤在动态判断里(见 [`AndroidLogger::log`]),
/// 所以 `verbose` 时 wgpu 的行仍会被静态放过一次、再由动态门槛挡掉,
/// 每行只多一次原子读。
fn sync_max_level() {
    log::set_max_level(filter_of(max_threshold()));
}

/// 所有出口门槛里最松的一档(`OFF` = 全关)。
fn max_threshold() -> u8 {
    match LOGGER.lock() {
        Ok(slot) => match *slot {
            Some(logger) => logger
                .logcat_value()
                .max(logger.file_value())
                .max(logger.file_dep_value()),
            None => OFF,
        },
        Err(_) => OFF,
    }
}

/// 当前门槛三元组:`(logcat, 文件-内核, 文件-依赖)`。
fn thresholds() -> (u8, u8, u8) {
    match LOGGER.lock() {
        Ok(slot) => match *slot {
            Some(logger) => (
                logger.logcat_value(),
                logger.file_value(),
                logger.file_dep_value(),
            ),
            None => (OFF, OFF, OFF),
        },
        Err(_) => (OFF, OFF, OFF),
    }
}

/// 安装日志器(**logger 本身只装一次**;门槛每次调用都更新)。
///
/// `min`:logcat 门槛(发布模式 `Warn`,诊断模式 `Info`)。
///
/// 重复调用是**有意**支持的:宿主的 `start_engine` 每次启动都会调一次,
/// 而进程内可能先跑过一轮 `quiet=true` 的会话。
pub fn init(min: log::Level) {
    use std::sync::Once;
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let logger: &'static AndroidLogger = Box::leak(Box::new(AndroidLogger::new(value_of(min))));
        if log::set_boxed_logger(Box::new(&*logger)).is_ok() {
            // 装成功才登记:失败时 `LOGGER` 留空,`logcat_level()` 报
            // `None`,自证行如实写「没装上」—— 不留「以为装好了」的假象。
            if let Ok(mut slot) = LOGGER.lock() {
                *slot = Some(logger);
            }
        } else {
            // 已有别人的 logger 占位(正常宿主不会发生):不能 panic,
            // 也不能假装装好了。eprintln 在 Android 上进不了 logcat,所以
            // 同时留一条 warn(去向由对方 logger 决定)。
            eprintln!("[yu-kernel] 日志器安装失败:全局 logger 已被占用,此后日志可能缺失");
            log::warn!(
                target: "yu-kernel",
                "[boot] 日志器安装失败:全局 logger 已被占用,此后内核日志可能缺失"
            );
        }
    });
    // 门槛跟随**本次**启动的配置(旧实现锁死在第一次,这是 issue #5 的根因)。
    // 没装上时不碰 `max_level`:改它是别人的地盘。
    if let Ok(slot) = LOGGER.lock() {
        if let Some(logger) = *slot {
            logger.logcat.store(value_of(min), Ordering::Release);
            drop(slot);
            sync_max_level();
        }
    }
    drain_pending_file();
}

/// 只改 logcat 门槛(不动文件门槛)。
///
/// 给「运行中切调试开关」这类场景用;`start_engine` 走 [`init`] 即可。
pub fn set_level(min: log::Level) {
    if let Ok(slot) = LOGGER.lock() {
        if let Some(logger) = *slot {
            logger.logcat.store(value_of(min), Ordering::Release);
        }
    }
    sync_max_level();
}

/// 登记文件写者(开启「调试日志」时调用)。重复调用会替换旧文件。
///
/// `level`:内核 target 的文件门槛。**与 `quiet` 无关** —— 只要请求了
/// 文件,就按这里记录(宿主传 `log_level`,缺省 `Info`),否则排查时拿到的
/// 日志会像 issue #5 那样「配置写着 verbose、正文全是 warn」。
///
/// 依赖 target 的门槛由这里推出(封顶 `Warn`,见 [`dependency_level`]),
/// 调用方不需要也不应该各传一份。
pub fn set_file(path: &Path, level: log::Level) -> std::io::Result<()> {
    let kernel = value_of(level);
    let dep = value_of(cap_dependency(level));
    match attach_file(path, kernel, dep) {
        Ok(true) => {
            sync_max_level();
            Ok(())
        }
        Ok(false) => {
            // logger 还没装(调用方顺序为 `set_file` → `init`):登记待办,
            // `init` 装好后补上。返回 `Ok` —— 路径本身是可写的。
            if let Ok(mut slot) = PENDING_FILE.lock() {
                *slot = Some((path.to_path_buf(), kernel, dep));
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// 真正打开文件并挂到日志器上。返回 `Ok(false)` = 日志器尚未安装。
fn attach_file(path: &Path, kernel: u8, dep: u8) -> std::io::Result<bool> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // append:跨启动累积,排查时能看到上一轮留下的现场。
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let sink = FileSink {
        writer: std::io::BufWriter::with_capacity(64 * 1024, file),
        pending: 0,
    };
    let mut attached = false;
    if let Ok(slot) = LOGGER.lock() {
        if let Some(logger) = *slot {
            if let Ok(mut guard) = logger.sink.lock() {
                if let Some(old) = guard.as_mut() {
                    let _ = old.writer.flush();
                }
                *guard = Some(sink);
                logger.file.store(kernel, Ordering::Release);
                logger.file_dep.store(dep, Ordering::Release);
                attached = true;
            }
        }
    }
    Ok(attached)
}

/// `init` 装好 logger 后补装此前登记的日志文件。
fn drain_pending_file() {
    let pending = match PENDING_FILE.lock() {
        Ok(mut slot) => slot.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    let Some((path, kernel, dep)) = pending else {
        return;
    };
    match attach_file(&path, kernel, dep) {
        Ok(_) => sync_max_level(),
        // 文件开不出来必须留痕:否则用户以为"开了调试日志",实际什么都没有。
        Err(error) => log::warn!(
            target: "yu-kernel",
            "[boot] 补装日志文件 {} 失败: {error}",
            path.display()
        ),
    }
}

/// 把文件缓冲落盘(退出、panic、以及宿主每次取状态时调用)。
pub fn flush() {
    use log::Log as _;
    if let Ok(slot) = LOGGER.lock() {
        if let Some(logger) = *slot {
            logger.flush();
        }
    }
}

/// 当前**实际生效**的 logcat 门槛(`None` = 日志器未安装)。
///
/// 自证日志必须打印这个值而不是配置值 —— issue #5 的误诊就是拿配置值
/// 当成了生效值。
#[must_use]
pub fn logcat_level() -> Option<log::Level> {
    let (logcat, _, _) = thresholds();
    level_of(logcat)
}

/// 当前**实际生效**的**内核 target** 文件门槛(`None` = 没有日志文件)。
#[must_use]
pub fn file_level() -> Option<log::Level> {
    let (_, file, _) = thresholds();
    level_of(file)
}

/// 当前**实际生效**的**依赖 target** 文件门槛(`None` = 没有日志文件)。
///
/// 与 [`file_level`] 分开暴露:自证行要能看出「内核 verbose、依赖 warn」,
/// 否则下次又有人以为日志丢了。
#[must_use]
pub fn file_dependency_level() -> Option<log::Level> {
    let (_, _, dep) = thresholds();
    level_of(dep)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个只设门槛、不挂文件的日志器,用于断言 `accepts`。
    fn probe(logcat: u8, kernel: u8, dep: u8) -> AndroidLogger {
        let logger = AndroidLogger::new(logcat);
        logger.file.store(kernel, Ordering::Release);
        logger.file_dep.store(dep, Ordering::Release);
        logger
    }

    fn accepts_with(
        logger: &AndroidLogger,
        target: &'static str,
        level: log::Level,
    ) -> bool {
        logger.accepts(&log::Metadata::builder().target(target).level(level).build())
    }

    #[test]
    fn level_marks_are_single_chars() {
        for level in [
            log::Level::Error,
            log::Level::Warn,
            log::Level::Info,
            log::Level::Debug,
            log::Level::Trace,
        ] {
            assert_eq!(level_mark(level).len(), 1);
        }
    }

    #[test]
    fn level_discriminants_round_trip() {
        for level in [
            log::Level::Error,
            log::Level::Warn,
            log::Level::Info,
            log::Level::Debug,
            log::Level::Trace,
        ] {
            assert_eq!(level_of(value_of(level)), Some(level));
        }
        assert_eq!(level_of(OFF), None, "0 必须是「关闭」而不是某个级别");
    }

    /// 核心回归:**文件门槛独立于 logcat**,`quiet` 压不住文件里的 info。
    #[test]
    fn file_threshold_admits_info_while_logcat_is_quiet() {
        let quiet = value_of(log::Level::Warn);
        let info = value_of(log::Level::Info);
        let logger = probe(quiet, info, info);
        assert!(
            accepts_with(&logger, "yu-kernel", log::Level::Info),
            "文件要收到 info"
        );
        assert!(accepts_with(&logger, "yu-kernel", log::Level::Warn), "warn 两边都要");
        assert!(
            !accepts_with(&logger, "yu-kernel", log::Level::Debug),
            "debug 不该漏进来"
        );
        // 没有文件时退回旧行为:只剩 logcat 门槛。
        let nofile = probe(quiet, OFF, OFF);
        assert!(!accepts_with(&nofile, "yu-kernel", log::Level::Info));
    }

    /// **issue #5 续**:`verbose` 只让内核 target 下到 trace,依赖封顶 info。
    ///
    /// 真机实测:不封顶时一份日志 4,480,671 行 trace(328MB),几乎全是
    /// wgpu_core/naga/jni 的每帧流水,内核自己的音频诊断只有三十几条、被
    /// 彻底埋掉。
    #[test]
    fn verbose_writes_kernel_trace_but_caps_dependencies_at_info() {
        let verbose = to_log_level(LogLevel::Verbose);
        let dep = dependency_level(LogLevel::Verbose);
        assert_eq!(verbose, log::Level::Trace);
        assert_eq!(dep, log::Level::Info, "依赖侧必须封顶 info");

        let logger = probe(OFF, value_of(verbose), value_of(dep));
        // 内核 trace 要落盘(排查需要)。
        assert!(accepts_with(&logger, "yu-kernel", log::Level::Trace));
        assert!(accepts_with(&logger, "yu-engine", log::Level::Info));
        assert!(accepts_with(&logger, "yu-font", log::Level::Debug));
        // 依赖的 debug/trace 一律不进文件(328MB 就是这两档刷的)。
        for target in ["wgpu_core", "naga", "jni", "wgpu_hal", "image"] {
            assert!(
                !accepts_with(&logger, target, log::Level::Trace),
                "{target} 的 trace 不该进文件"
            );
            assert!(
                !accepts_with(&logger, target, log::Level::Debug),
                "{target} 的 debug 不该进文件"
            );
        }
        // 依赖的 info/warn/error 必须留:GPU 选型与驱动错误都在这一档。
        assert!(accepts_with(&logger, "wgpu_core", log::Level::Info));
        assert!(accepts_with(&logger, "wgpu_core", log::Level::Warn));
        assert!(accepts_with(&logger, "wgpu_hal", log::Level::Error));
    }

    /// 依赖门槛只封顶、不抬高:低于 info 的档原样跟随配置。
    #[test]
    fn dependency_level_only_caps_never_raises() {
        for (input, want) in [
            (LogLevel::Quiet, log::Level::Warn),
            (LogLevel::Error, log::Level::Error),
            (LogLevel::Warn, log::Level::Warn),
            (LogLevel::Info, log::Level::Info),
            // 这三档超出 info,一律压到 info。
            (LogLevel::Debug, log::Level::Info),
            (LogLevel::Trace, log::Level::Info),
            (LogLevel::Verbose, log::Level::Info),
        ] {
            assert_eq!(dependency_level(input), want, "{input:?}");
        }
    }

    /// 内核 target 判别:只认 `yu` 前缀,别把 `jni`/`wgpu` 误判进来。
    #[test]
    fn kernel_target_detection() {
        for target in [
            "yu-kernel",
            "yu-engine",
            "yu-font",
            "yu-cli::engine",
            "yu-android",
            "yu-ios",
            "yu-kernel::movie",
            "yu",
        ] {
            assert!(is_kernel_target(target), "{target} 应算内核");
        }
        for target in [
            "wgpu_core",
            "wgpu",
            "wgpu_hal",
            "naga",
            "jni",
            "image",
            "cpal",
            "oboe",
            "fontdb",
            "yuv", // 只是前缀相近,不是 yu- 开头
        ] {
            assert!(!is_kernel_target(target), "{target} 不该算内核");
        }
    }

    /// 两个出口都关掉时不能放行任何东西(否则每行都白拼一次 `format!`)。
    #[test]
    fn both_off_accepts_nothing() {
        let logger = probe(OFF, OFF, OFF);
        for level in [log::Level::Error, log::Level::Warn, log::Level::Info] {
            assert!(!accepts_with(&logger, "yu-kernel", level));
            assert!(!accepts_with(&logger, "wgpu_core", level));
        }
    }

    /// 静态过滤必须严格宽于动态门槛,否则 `log` 宏在 `enabled()` 之前
    /// 就把行吞了 —— 这正是旧实现「改了门槛也没用」的原因。
    #[test]
    fn filter_widens_to_the_looser_sink() {
        assert_eq!(filter_of(value_of(log::Level::Info).max(OFF)), log::LevelFilter::Info);
        assert_eq!(
            filter_of(value_of(log::Level::Warn).max(value_of(log::Level::Trace))),
            log::LevelFilter::Trace,
            "verbose 档下文件要让 trace 通得过静态过滤"
        );
        assert_eq!(filter_of(OFF), log::LevelFilter::Off);
    }

    #[test]
    fn log_level_mapping_matches_facade_convention() {
        assert_eq!(to_log_level(LogLevel::Quiet), log::Level::Warn);
        assert_eq!(to_log_level(LogLevel::Warn), log::Level::Warn);
        assert_eq!(to_log_level(LogLevel::Error), log::Level::Error);
        assert_eq!(to_log_level(LogLevel::Info), log::Level::Info);
        assert_eq!(to_log_level(LogLevel::Debug), log::Level::Debug);
        assert_eq!(to_log_level(LogLevel::Trace), log::Level::Trace);
        assert_eq!(
            to_log_level(LogLevel::Verbose),
            log::Level::Trace,
            "verbose 是内核独有最低档,门面侧取 Trace(只多不少)"
        );
    }
}
