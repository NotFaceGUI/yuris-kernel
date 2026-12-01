//! `MOVIE` 播放后端:**内嵌 FFmpeg 软解**(libavformat + libavcodec)。
//!
//! # 为什么需要它
//!
//! YU-RIS 5xx 的 OP/ED 是 **ASF(WMV)容器 + VC-1 Advanced + WMA**,
//! Android 系统媒体栈(MediaExtractor/MediaCodec)不提供 ASF 解复用与
//! VC-1 解码,`yu-movie-android` 的 `open` 必然失败;内置 pl_mpeg 只解
//! MPEG-1。桌面一直能播是因为桌面注入的是 `yu-movie-ffmpeg`(系统
//! ffmpeg 子进程)。本 crate 把同一套 FFmpeg 解码**静态链进 APK**,
//! 覆盖系统栈不支持的容器/编码。
//!
//! # 分层
//!
//! FFmpeg 的 `AVFrame`/`AVPacket` 布局随大版本变化,直接把结构体抄进
//! Rust 很脆。这里把全部 FFmpeg 调用收在 [`src/shim.c`](shim.c) 的 C ABI
//! 后面,Rust 只见不透明句柄与定长错误串:
//!
//! - 解复用 + 解码:`avformat`/`avcodec` 的 send/receive API;
//! - 像素:`swscale` → RGBA8(行优先,alpha=255);
//! - 采样:`swresample` → 交错 s16 立体声。
//!
//! 端口契约与 `yu-movie-android` 相同;时钟/队列实现各自独立(本后端
//! 使用 ffplay 式音频主时钟,系统媒体栈后端仍由宿主换能器驱动)。
//!
//! # 线程
//!
//! 解码在**独立线程**(ffplay 的 `video_thread` 模型):worker 独占 C 会话,
//! 把解码好的 RGBA 帧与 PCM 放进有界共享队列;渲染线程的 `frame()` 只
//! 按音频主时钟取帧,不再在 tick 里做 1080p60 软解 —— 否则 120fps 的
//! 帧预算(8.3ms)会被 8~10ms 的解码直接吃掉。
//!
//! # 限制
//!
//! - 只随 APK 带 LGPL 组件;库由 `tools/android/build-ffmpeg.sh` 构建,
//!   换 FFmpeg 版本时同步改脚本里的版本与 sha256。

#![cfg(target_os = "android")]

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use yu_log::{Boundary, Diag};
use yu_rt::event::{MovieAudioInfo, MovieFrame, MovieGeometry, MovieHost};

/// 视频帧队列上限(每帧已转 RGBA;0.5.7 的 12 帧/32MB 旧参数)。
///
/// 1080p 仍受 32MB 字节预算限制为 3 帧;720p 可到 8 帧,给解码抖动留余量。
const FRAME_QUEUE_LIMIT: usize = 12;
/// 视频帧队列的常驻字节预算(1080p 的 RGBA 一帧约 8.3MB)。
const FRAME_QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// 后端解码 PCM 的本地背压上限(秒)。
///
/// 不是 ffplay 的 `SAMPLE_QUEUE_SIZE`(9 帧);引擎每 tick 取走,正常远低于
/// 此值。上限只防“无声音域/宿主不取”时无限增长,不是行为语义。
const AUDIO_QUEUE_SECONDS: usize = 8;
/// 分线程后 demux 读线程的总包队列预算(ffplay `MAX_QUEUE_SIZE`)。
const MAX_QUEUE_BYTES: usize = 15 * 1024 * 1024;
/// 每流至少攒够这么多包再让 read 线程继续(ffplay `MIN_FRAMES`)。
const MIN_FRAMES: usize = 25;
/// ffplay `stream_has_enough_packets`:包时长超过 1s 才算“够”。
const STREAM_ENOUGH_SECONDS: f64 = 1.0;

/// 视频帧队列上限:按媒体尺寸和 32MB 预算计算,上限 12。
fn frame_queue_limit(media: (u32, u32)) -> usize {
    let frame_bytes = (media.0 as usize)
        .saturating_mul(media.1 as usize)
        .saturating_mul(4)
        .max(1);
    (FRAME_QUEUE_BYTES / frame_bytes).clamp(2, FRAME_QUEUE_LIMIT)
}

/// FFmpeg `AVERROR(EAGAIN)` 由 C 侧宏返回,不在 Rust 里硬编码平台 errno。
fn av_error_eagain() -> c_int {
    static VALUE: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| unsafe { ye_movie_error_eagain() })
}
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct YeMovie {
    _private: [u8; 0],
}

/// FFmpeg `AVPacket` 不透明句柄(分线程 API 用;只经 shim 读写)。
#[repr(C)]
struct AVPacket {
    _private: [u8; 0],
}

extern "C" {
    fn ye_movie_open(path: *const c_char, err: *mut c_char, err_len: c_int) -> *mut YeMovie;
    fn ye_movie_close(movie: *mut YeMovie);
    fn ye_movie_video(
        movie: *mut YeMovie,
        rgba: *mut u8,
        rgba_cap: c_int,
        out_pts: *mut f64,
        out_w: *mut c_int,
        out_h: *mut c_int,
    ) -> c_int;
    /// 取一帧音频。缓冲由 shim 按 `swr_get_out_samples()` 精确分配、
    /// 只增不减复用;`out` 是**出参指针**,调用方必须在下次调用前拷贝。
    ///
    /// 返回:>0 = i16 个数;0 = 暂无输出;-1 = 结束;-2 = 错误。
    fn ye_movie_audio(
        movie: *mut YeMovie,
        out: *mut *mut i16,
        out_i16: *mut c_int,
        out_pts: *mut f64,
    ) -> c_int;
    fn ye_movie_info(
        movie: *const YeMovie,
        width: *mut c_int,
        height: *mut c_int,
        fps: *mut f64,
        sample_rate: *mut c_int,
        channels: *mut c_int,
        duration: *mut f64,
    ) -> c_int;
    /// 分线程:demux 线程只读一个包(返回 1 / 0 / -1 EOF / -2 错误)。
    fn ye_movie_read_packet(movie: *mut YeMovie, out: *mut *mut AVPacket) -> c_int;
    fn ye_movie_packet_stream(pkt: *const AVPacket) -> c_int;
    fn ye_movie_packet_size(pkt: *const AVPacket) -> c_int;
    fn ye_movie_packet_free(pkt: *mut AVPacket);
    fn ye_movie_send_video(movie: *mut YeMovie, pkt: *mut AVPacket) -> c_int;
    fn ye_movie_send_audio(movie: *mut YeMovie, pkt: *mut AVPacket) -> c_int;
    fn ye_movie_video_stream(movie: *const YeMovie) -> c_int;
    fn ye_movie_audio_stream(movie: *const YeMovie) -> c_int;
    fn ye_movie_video_threads(movie: *const YeMovie) -> c_int;
    fn ye_movie_error_eagain() -> c_int;
    fn ye_movie_packet_duration_sec(movie: *const YeMovie, pkt: *const AVPacket) -> f64;
    /// 容器里是否有音频流(即使解码器打不开)。
    fn ye_movie_audio_present(movie: *const YeMovie) -> c_int;
    /// 是否成功选出一条能解出样本的音频轨。
    fn ye_movie_audio_ready(movie: *const YeMovie) -> c_int;
    /// 音频诊断:`wmapro 44100Hz 2ch fltp` / `unavailable: ...` / `none`。
    fn ye_movie_audio_desc(movie: *const YeMovie, buf: *mut c_char, len: c_int) -> c_int;
    /// 逐轨选轨摘要:`#0/wmav2=ok #1/mp2=open-fail`(空串 = 无音轨)。
    fn ye_movie_audio_tracks(movie: *const YeMovie, buf: *mut c_char, len: c_int) -> c_int;
    fn ye_movie_version() -> *const c_char;
}

fn fail(detail: impl Into<String>) -> Diag {
    Diag::recoverable("movie.decode", Boundary::Platform).with_detail(detail.into())
}

/// 临时文件守卫:drop 时删除(app 私有 cache 目录)。
///
/// extractor/libav 都只接受路径;整段影片落在 cache,`close`/Drop 清理。
struct TempFile {
    _file: File,
    path: PathBuf,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl TempFile {
    fn write(temp_dir: &Path, bytes: &[u8]) -> Result<Self, Diag> {
        std::fs::create_dir_all(temp_dir).map_err(|error| {
            fail(format!(
                "创建影片临时目录 {} 失败: {error}",
                temp_dir.display()
            ))
        })?;
        let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = temp_dir.join(format!("yu-movie-{}-{serial}.tmp", std::process::id()));
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| fail(format!("创建影片临时文件 {} 失败: {error}", path.display())))?;
        if let Err(error) = file.write_all(bytes) {
            let _ = std::fs::remove_file(&path);
            return Err(fail(format!(
                "写影片临时文件 {} 失败: {error}",
                path.display()
            )));
        }
        file.flush()
            .map_err(|error| fail(format!("刷影片临时文件 {} 失败: {error}", path.display())))?;
        Ok(Self { _file: file, path })
    }
}

/// FFmpeg 会话句柄(RAII)。
struct MovieHandle {
    ptr: *mut YeMovie,
}

// 句柄只在渲染线程上使用;显式声明避免以后被误跨线程移动。
impl Drop for MovieHandle {
    fn drop(&mut self) {
        unsafe { ye_movie_close(self.ptr) };
        self.ptr = std::ptr::null_mut();
    }
}

struct Session {
    handle: MovieHandle,
    /// 【必须最后声明】文件要在 handle 释放后再删。
    _temp: TempFile,
}

// SAFETY: `Session` 在 `open` 后**整体移交给解码线程**,渲染线程不再持有
// 或访问它;C 句柄只被 worker 单线程使用(FFmpeg 上下文不绑定创建线程)。
// 这是 ffplay 把 demux/decode 放进独立线程的同一前提。
unsafe impl Send for Session {}

// SAFETY: 分线程后 demux 线程只调用 `ye_movie_read_packet`(AVFormatContext),
// video/audio 线程只调用各自的 `ye_movie_send_*`/`ye_movie_video|audio`
// (vctx/actx、sws/swr、各自 EOF 标志),访问的是 YeMovie 的不相交字段。
unsafe impl Sync for Session {}

/// 一条待解码的 FFmpeg 包(分线程 PacketQueue 元素)。
struct Packet {
    ptr: *mut AVPacket,
    size: usize,
    /// 容器给出的包时长(秒);0 = 未给,队列门限退回只看包数。
    duration: f64,
}

// SAFETY: 包的所有权在 `Drop`/成功送包后释放;队列由 `Shared` 的 Mutex 保护。
unsafe impl Send for Packet {}

impl Packet {
    fn data(ptr: *mut AVPacket, size: usize, duration: f64) -> Self {
        Self {
            ptr,
            size,
            duration,
        }
    }

    /// 解复用 EOF 的冲刷哨兵(`ye_movie_send_*` 接受 NULL = flush)。
    fn null() -> Self {
        Self {
            ptr: std::ptr::null_mut(),
            size: 0,
            duration: 0.0,
        }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: 指针来自 `ye_movie_read_packet` 且只释放一次。
            unsafe { ye_movie_packet_free(self.ptr) };
        }
    }
}

/// 解码线程与渲染线程共享的队列/命令。
struct Shared {
    state: Mutex<SharedState>,
    /// 唤醒解码线程(目标推进、队列腾空、暂停/停止)。
    wake: Condvar,
}

struct SharedState {
    /// 停止(close/Drop)。
    stop: bool,
    /// 已解码视频帧(RGBA;由 worker 填入,渲染线程取走)。
    frames: VecDeque<Frame>,
    /// RGBA 复用池:渲染线程换下的旧帧缓冲回到这里,worker 直接复用,
    /// 避免每帧 8.3MB 的分配/释放。
    free: Vec<Vec<u8>>,
    /// 已解码音频(交错 i16)。
    audio: Vec<i16>,
    /// `audio` 末端的影片 PTS(秒)。
    audio_end: Option<f64>,
    /// 按流分开的待解码包(ffplay videoq/audioq)。
    videoq: VecDeque<Packet>,
    audioq: VecDeque<Packet>,
    videoq_bytes: usize,
    audioq_bytes: usize,
    videoq_duration: f64,
    audioq_duration: f64,
    demux_eof: bool,
    video_flush_sent: bool,
    audio_flush_sent: bool,
    /// worker 上报的媒体尺寸。
    media: Option<(u32, u32)>,
    video_eof: bool,
    audio_done: bool,
    errors: u32,
    /// 解码耗时统计(`pump` 每次调用)。
    decode_us_sum: u64,
    decode_us_max: u64,
    decode_ticks: u64,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(SharedState {
                stop: false,
                frames: VecDeque::new(),
                free: Vec::new(),
                audio: Vec::new(),
                audio_end: None,
                videoq: VecDeque::new(),
                audioq: VecDeque::new(),
                videoq_bytes: 0,
                audioq_bytes: 0,
                videoq_duration: 0.0,
                audioq_duration: 0.0,
                demux_eof: false,
                video_flush_sent: false,
                audio_flush_sent: false,
                media: None,
                video_eof: false,
                audio_done: false,
                errors: 0,
                decode_us_sum: 0,
                decode_us_max: 0,
                decode_ticks: 0,
            }),
            wake: Condvar::new(),
        }
    }

    /// 取共享锁;中毒时取回内部数据继续(单线程逻辑,不 panic 放大)。
    fn lock(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 一条已解码、已转 RGBA 的视频帧。
struct Frame {
    pts: f64,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl Session {
    fn open(temp_dir: &Path, file: &[u8], bytes: &[u8]) -> Result<Self, Diag> {
        if bytes.is_empty() {
            return Err(fail(format!("影片为空:{}", String::from_utf8_lossy(file))));
        }
        let temp = TempFile::write(temp_dir, bytes)?;
        let path = CString::new(temp.path.as_os_str().as_bytes())
            .map_err(|_| fail("影片临时路径含 NUL".to_string()))?;
        let mut err = [0 as c_char; 256];
        // SAFETY: path 是有效 C 字符串;失败时 err 由 shim 写入 NUL 结尾文本。
        let ptr = unsafe { ye_movie_open(path.as_ptr(), err.as_mut_ptr(), 256) };
        if ptr.is_null() {
            let detail = unsafe { CStr::from_ptr(err.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            return Err(fail(format!(
                "libav 打不开影片 {}: {detail}",
                String::from_utf8_lossy(file)
            )));
        }
        Ok(Self {
            handle: MovieHandle { ptr },
            _temp: temp,
        })
    }

    fn info(&self) -> MovieInfo {
        let (mut width, mut height, mut fps) = (0, 0, 0.0);
        let (mut rate, mut channels, mut duration) = (0, 0, 0.0);
        // SAFETY: 句柄有效;只写调用方提供的标量。
        unsafe {
            ye_movie_info(
                self.handle.ptr,
                &mut width,
                &mut height,
                &mut fps,
                &mut rate,
                &mut channels,
                &mut duration,
            );
        }
        MovieInfo {
            width: width.max(0) as u32,
            height: height.max(0) as u32,
            fps,
            sample_rate: rate.max(0) as u32,
            duration,
        }
    }

    fn audio_present(&self) -> bool {
        // SAFETY: 句柄在 Session 生命周期内有效。
        unsafe { ye_movie_audio_present(self.handle.ptr) != 0 }
    }

    fn audio_ready(&self) -> bool {
        // SAFETY: 同上。
        unsafe { ye_movie_audio_ready(self.handle.ptr) != 0 }
    }

    fn audio_desc(&self) -> String {
        let mut buf = [0 as c_char; 256];
        // SAFETY: 句柄有效;buf 是调用方栈上缓冲。
        unsafe {
            ye_movie_audio_desc(self.handle.ptr, buf.as_mut_ptr(), 256);
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }

    /// 逐轨选轨摘要(`#0/wmav2=ok`;空串 = 容器里没有音轨)。
    fn audio_tracks(&self) -> String {
        let mut buf = [0 as c_char; 512];
        // SAFETY: 同上;shim 里该字段是 `YE_ERR_LEN*2` 字节的定长缓冲。
        unsafe {
            ye_movie_audio_tracks(self.handle.ptr, buf.as_mut_ptr(), 512);
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }

    fn video_stream(&self) -> c_int {
        // SAFETY: 句柄在 Session 生命周期内有效。
        unsafe { ye_movie_video_stream(self.handle.ptr) }
    }

    fn audio_stream(&self) -> c_int {
        // SAFETY: 同上。
        unsafe { ye_movie_audio_stream(self.handle.ptr) }
    }

    fn video_threads(&self) -> c_int {
        // SAFETY: 句柄在 Session 生命周期内有效。
        unsafe { ye_movie_video_threads(self.handle.ptr) }
    }
}

struct MovieInfo {
    width: u32,
    height: u32,
    fps: f64,
    sample_rate: u32,
    duration: f64,
}

/// ffplay 分线程播放器:demux 线程 + video 解码线程 + audio 解码线程。
///
/// 三条线程共享 `Session`(C 会话)与 `Shared`(Rust 队列);访问的 C
/// 字段互不相交(格式上下文 / vctx / actx),包队列按流分开。
struct Player {
    session: Arc<Session>,
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

/// 启动一条具名线程;失败时由 `Player::start` 统一回收已启动的线程,
/// 不让半启动的播放器把 `Session`/队列永远挂住。
fn spawn_named(
    name: &str,
    threads: &mut Vec<std::thread::JoinHandle<()>>,
    body: impl FnOnce() + Send + 'static,
) -> Result<(), Diag> {
    let thread = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)
        .map_err(|error| fail(format!("启动影片 {name} 线程失败: {error}")))?;
    threads.push(thread);
    Ok(())
}

impl Player {
    fn start(
        session: Session,
        shared: Arc<Shared>,
        info: &MovieInfo,
        audio: Option<MovieAudioInfo>,
    ) -> Result<Self, Diag> {
        let session = Arc::new(session);
        let video_stream = session.video_stream();
        let audio_stream = session.audio_stream();
        let has_audio = audio.is_some() && audio_stream >= 0;
        {
            let mut state = shared.lock();
            state.media = Some((info.width, info.height));
        }
        let mut threads = Vec::new();
        let spawned = (|| -> Result<(), Diag> {
            {
                let session = Arc::clone(&session);
                let shared = Arc::clone(&shared);
                spawn_named("demux", &mut threads, move || {
                    demux_loop(session, shared, video_stream, audio_stream, has_audio)
                })?;
            }
            {
                let session = Arc::clone(&session);
                let shared = Arc::clone(&shared);
                spawn_named("video", &mut threads, move || {
                    video_loop(session, shared)
                })?;
            }
            if let Some(info) = audio {
                let session = Arc::clone(&session);
                let shared = Arc::clone(&shared);
                spawn_named("audio", &mut threads, move || {
                    audio_loop(session, shared, info)
                })?;
            }
            Ok(())
        })();
        if let Err(error) = spawned {
            shared.lock().stop = true;
            shared.wake.notify_all();
            for thread in threads.drain(..) {
                let _ = thread.join();
            }
            return Err(error);
        }
        Ok(Self {
            session,
            shared,
            threads,
        })
    }

    fn stop(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
        }
        self.shared.wake.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        // Session 在最后一个线程 join 之后才释放;此处显式保活到 join 结束。
        let _ = &self.session;
    }
}

/// ffplay `read_thread`:只做 `av_read_frame` 并按流路由,按总包队列水位限流。
fn demux_loop(
    session: Arc<Session>,
    shared: Arc<Shared>,
    video_stream: c_int,
    audio_stream: c_int,
    has_audio: bool,
) {
    let handle = session.handle.ptr;
    loop {
        {
            let mut state = shared.lock();
            loop {
                if state.stop {
                    break;
                }
                // ffplay `read_thread`:总包字节超上限,或**每条流**都
                // “够用”(包数 > MIN_FRAMES 且时长 > 1s)时才停读。
                let total = state.videoq_bytes + state.audioq_bytes;
                // ffplay `stream_has_enough_packets`:流不存在视为“够”;
                // 否则包数 > MIN_FRAMES 且时长未知或 >1s。
                let video_enough = video_stream < 0
                    || (state.videoq.len() > MIN_FRAMES
                        && (state.videoq_duration <= 0.0
                            || state.videoq_duration > STREAM_ENOUGH_SECONDS));
                let audio_enough = !has_audio
                    || (state.audioq.len() > MIN_FRAMES
                        && (state.audioq_duration <= 0.0
                            || state.audioq_duration > STREAM_ENOUGH_SECONDS));
                // ffplay `read_thread`:队列有界,暂停也继续预取;只有总字节
                // 超上限,或**每条流**都“够用”时才停读。暂停时停读会让恢复
                // 瞬间队列已空,产生卡顿。
                if total <= MAX_QUEUE_BYTES && !(video_enough && audio_enough) {
                    break;
                }
                // ffplay 用 10ms 超时轮询,不依赖每次消费都精准唤醒。
                state = shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(10))
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
            if state.stop {
                break;
            }
        }
        let mut packet: *mut AVPacket = std::ptr::null_mut();
        let ret = unsafe { ye_movie_read_packet(handle, &mut packet) };
        if ret == 1 {
            let stream = unsafe { ye_movie_packet_stream(packet) };
            let size = unsafe { ye_movie_packet_size(packet) }.max(0) as usize;
            let duration = unsafe { ye_movie_packet_duration_sec(handle, packet) };
            let packet = Packet::data(packet, size, duration);
            let mut state = shared.lock();
            if stream == video_stream {
                state.videoq_bytes = state.videoq_bytes.saturating_add(size);
                state.videoq_duration += duration;
                state.videoq.push_back(packet);
            } else if has_audio && stream == audio_stream {
                state.audioq_bytes = state.audioq_bytes.saturating_add(size);
                state.audioq_duration += duration;
                state.audioq.push_back(packet);
            } else {
                drop(packet);
            }
            drop(state);
            shared.wake.notify_all();
        } else if ret == -1 {
            let mut state = shared.lock();
            state.demux_eof = true;
            if video_stream >= 0 {
                state.videoq.push_back(Packet::null());
            }
            if has_audio {
                state.audioq.push_back(Packet::null());
            }
            drop(state);
            shared.wake.notify_all();
            break;
        } else {
            let mut state = shared.lock();
            state.errors = state.errors.saturating_add(1);
            state.demux_eof = true;
            if video_stream >= 0 {
                state.videoq.push_back(Packet::null());
            }
            if has_audio {
                state.audioq.push_back(Packet::null());
            }
            drop(state);
            shared.wake.notify_all();
            break;
        }
    }
}

/// ffplay `video_thread`:从 videoq 取包、送解码器、把 RGBA 帧投进帧队列。
fn video_loop(session: Arc<Session>, shared: Arc<Shared>) {
    let handle = session.handle.ptr;
    let mut pending: Option<Packet> = None;
    loop {
        {
            let state = shared.lock();
            if state.stop {
                break;
            }
        }
        let packet = if let Some(packet) = pending.take() {
            packet
        } else {
            let mut state = shared.lock();
            let packet = if let Some(packet) = state.videoq.pop_front() {
                state.videoq_bytes = state.videoq_bytes.saturating_sub(packet.size);
                state.videoq_duration = (state.videoq_duration - packet.duration).max(0.0);
                // 队列里的 null 就是 demux 的冲刷哨兵;标记后不再补发第二个。
                if packet.ptr.is_null() {
                    state.video_flush_sent = true;
                }
                shared.wake.notify_all();
                packet
            } else if state.demux_eof && !state.video_flush_sent {
                state.video_flush_sent = true;
                Packet::null()
            } else {
                let eof = state.video_eof;
                drop(state);
                if eof {
                    break;
                }
                let state = shared.lock();
                let _ = shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            };
            drop(state);
            packet
        };
        let started = std::time::Instant::now();
        let mut wait_us = 0u128;
        let ret = unsafe { ye_movie_send_video(handle, packet.ptr) };
        if ret == av_error_eagain() {
            pending = Some(packet);
        } else {
            drop(packet);
            if ret < 0 {
                let mut state = shared.lock();
                state.errors = state.errors.saturating_add(1);
            }
        }
        let mut produced = false;
        loop {
            let media = {
                let state = shared.lock();
                state.media.unwrap_or((0, 0))
            };
            if media.0 == 0 || media.1 == 0 {
                break;
            }
            let need = (media.0 as usize)
                .saturating_mul(media.1 as usize)
                .saturating_mul(4);
            let mut rgba = {
                let mut state = shared.lock();
                state.free.pop().unwrap_or_default()
            };
            rgba.resize(need, 0);
            let mut pts = 0.0;
            let mut fw = 0;
            let mut fh = 0;
            let ret = unsafe {
                ye_movie_video(
                    handle,
                    rgba.as_mut_ptr(),
                    need as c_int,
                    &mut pts,
                    &mut fw,
                    &mut fh,
                )
            };
            match ret {
                1 => {
                    let used = (fw.max(0) as usize)
                        .saturating_mul(fh.max(0) as usize)
                        .saturating_mul(4);
                    if used == 0 || used > rgba.len() {
                        let mut state = shared.lock();
                        state.free.push(rgba);
                        break;
                    }
                    rgba.truncate(used);
                    let mut state = shared.lock();
                    let limit = frame_queue_limit((fw.max(0) as u32, fh.max(0) as u32));
                    // 帧队列满时解码线程在等渲染消费;这段是背压,不是解码耗时。
                    // 旧实现把它算进 `解码均值`,真机日志因此显示 30ms,误导了
                    // 「软解跑满」的判断。
                    let wait_started = std::time::Instant::now();
                    while !state.stop && state.frames.len() >= limit {
                        state = shared
                            .wake
                            .wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                    wait_us = wait_us.saturating_add(wait_started.elapsed().as_micros());
                    if state.stop {
                        break;
                    }
                    state.media = Some((fw.max(0) as u32, fh.max(0) as u32));
                    state.frames.push_back(Frame {
                        pts,
                        width: fw.max(0) as u32,
                        height: fh.max(0) as u32,
                        rgba,
                    });
                    drop(state);
                    shared.wake.notify_all();
                    produced = true;
                }
                0 => {
                    let mut state = shared.lock();
                    state.free.push(rgba);
                    break;
                }
                -1 => {
                    let mut state = shared.lock();
                    state.video_eof = true;
                    state.free.push(rgba);
                    break;
                }
                -3 => {
                    let mut state = shared.lock();
                    state.media = Some((fw.max(0) as u32, fh.max(0) as u32));
                    state.free.push(rgba);
                    continue;
                }
                _ => {
                    let mut state = shared.lock();
                    state.errors = state.errors.saturating_add(1);
                    state.video_eof = true;
                    state.free.push(rgba);
                    break;
                }
            }
        }
        let us = started
            .elapsed()
            .as_micros()
            .saturating_sub(wait_us)
            .min(u128::from(u64::MAX)) as u64;
        {
            let mut state = shared.lock();
            state.decode_us_sum = state.decode_us_sum.saturating_add(us);
            state.decode_us_max = state.decode_us_max.max(us);
            state.decode_ticks = state.decode_ticks.saturating_add(1);
        }
        if !produced {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// ffplay `audio_thread`:从 audioq 取包、解码/重采样、把 PCM 投进共享队列。
fn audio_loop(session: Arc<Session>, shared: Arc<Shared>, info: MovieAudioInfo) {
    let handle = session.handle.ptr;
    let rate = info.sample_rate.max(1);
    let channels = usize::from(info.channels.max(1));
    let cap = rate as usize * AUDIO_QUEUE_SECONDS * channels;
    let mut pending: Option<Packet> = None;
    loop {
        {
            let state = shared.lock();
            if state.stop {
                break;
            }
        }
        let packet = if let Some(packet) = pending.take() {
            packet
        } else {
            let mut state = shared.lock();
            let packet = if let Some(packet) = state.audioq.pop_front() {
                state.audioq_bytes = state.audioq_bytes.saturating_sub(packet.size);
                state.audioq_duration = (state.audioq_duration - packet.duration).max(0.0);
                // 队列里的 null 就是 demux 的冲刷哨兵;标记后不再补发第二个。
                if packet.ptr.is_null() {
                    state.audio_flush_sent = true;
                }
                shared.wake.notify_all();
                packet
            } else if state.demux_eof && !state.audio_flush_sent {
                state.audio_flush_sent = true;
                Packet::null()
            } else {
                let done = state.audio_done;
                drop(state);
                if done {
                    break;
                }
                let state = shared.lock();
                let _ = shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(5))
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            };
            drop(state);
            packet
        };
        let started = std::time::Instant::now();
        let ret = unsafe { ye_movie_send_audio(handle, packet.ptr) };
        if ret == av_error_eagain() {
            pending = Some(packet);
        } else {
            drop(packet);
            if ret < 0 {
                let mut state = shared.lock();
                state.errors = state.errors.saturating_add(1);
            }
        }
        let mut produced = false;
        loop {
            let mut out: *mut i16 = std::ptr::null_mut();
            let mut count: c_int = 0;
            let mut pts = 0.0;
            let ret = unsafe { ye_movie_audio(handle, &mut out, &mut count, &mut pts) };
            if count > 0 && !out.is_null() {
                let count = count as usize;
                // SAFETY: shim 保证 `out` 在下次调用前有效且至少 count 个 i16。
                let slice = unsafe { std::slice::from_raw_parts(out, count) };
                let frames = count / channels;
                let end = pts + frames as f64 / f64::from(rate);
                let mut state = shared.lock();
                while !state.stop && state.audio.len() > cap {
                    state = shared
                        .wake
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                if state.stop {
                    break;
                }
                state.audio.extend_from_slice(slice);
                state.audio_end = Some(end);
                drop(state);
                shared.wake.notify_all();
                produced = true;
            } else if ret == -1 {
                let mut state = shared.lock();
                state.audio_done = true;
                drop(state);
                break;
            } else if ret == 0 {
                break;
            } else {
                let mut state = shared.lock();
                state.errors = state.errors.saturating_add(1);
                state.audio_done = true;
                break;
            }
        }
        if !produced {
            std::thread::sleep(Duration::from_millis(1));
        }
        let us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        {
            let mut state = shared.lock();
            state.decode_us_sum = state.decode_us_sum.saturating_add(us);
            state.decode_us_max = state.decode_us_max.max(us);
            state.decode_ticks = state.decode_ticks.saturating_add(1);
        }
    }
}

/// Android 上的 libav 影片后端(渲染线程侧)。
///
/// 只持有显示状态与共享队列;C 会话与全部解码在 worker 线程里
/// (ffplay 的 `video_thread` 模型:解码不占渲染 tick)。
pub struct LibavMovieHost {
    temp_dir: PathBuf,
    /// 分线程播放器(demux/video/audio);close/Drop 时 stop + join。
    worker: Option<Player>,
    /// 与 worker 共享的帧/音频队列与命令。
    shared: Arc<Shared>,
    audio: Option<MovieAudioInfo>,
    /// 容器声明了音轨(即使音频解码器没打开)。
    audio_present: bool,
    playing: bool,
    ended: bool,
    /// 本次播放已经过的媒体毫秒(暂停时冻结;恢复时从该点继续)。
    position_ms: u64,
    /// 播放起点(宿主单调时钟毫秒)。`None` = 下一次 `frame` 重新锚定。
    start_ms: Option<u64>,
    /// 当前显示的帧(从共享队列取走;换下时缓冲回收到 `shared.free`)。
    current: Option<Frame>,
    /// 最近一次真正呈现(或被 `take_frame` 取走)的帧 PTS(秒)。
    ///
    /// `current` 会被 `take_frame` 移空,同步日志不能只看它,否则大多数
    /// 采样行会打成 `画面=--`(诊断质量)。
    last_shown_pts: Option<f64>,
    /// 官方 `MOVIE[VOLUME]` 原值(混音在声音域;这里保存以备诊断)。
    _volume: i64,
    /// 官方 `MOVIE` 几何(呈现尺寸由内核换算;这里保存以备将来直出)。
    _geometry: MovieGeometry,
    /// 已交付到声音域的音频末端 PTS(秒;影片时间轴)。
    ///
    /// `None` = 本片没有可用音轨。这是音画同步的主时钟来源:引擎用
    /// `已写 PTS − 未播完的缓冲` 得到"此刻可听的音频位置",画面按它
    /// 呈现(ffplay/mpv 的 audio-master 模型;见
    /// `docs/divergences/DIV-AND-004-movie-av-sync.md`)。
    audio_written: Option<f64>,
    /// 引擎注入的可听音频时钟(毫秒;影片时间轴)。`None` = 回退墙钟。
    av_clock_ms: Option<u64>,
    /// 已呈现帧序号;与 `returned_seq` 相等 = 画面未变化,不必重传纹理。
    present_seq: u64,
    returned_seq: u64,
    /// 按音频时钟判定为明显迟到而跳过的帧数(诊断)。
    late_drops: u64,
    /// 上次同步日志的宿主时刻(毫秒;0 = 还没打过)。
    last_sync_log_ms: u64,
}

impl LibavMovieHost {
    /// `temp_dir`:app 私有 cache 目录(宿主从 `getCacheDir()` 传入)。
    #[must_use]
    pub fn new(temp_dir: PathBuf) -> Self {
        Self {
            temp_dir,
            worker: None,
            shared: Arc::new(Shared::new()),
            audio: None,
            audio_present: false,
            playing: false,
            ended: false,
            position_ms: 0,
            start_ms: None,
            current: None,
            last_shown_pts: None,
            _volume: 256,
            _geometry: MovieGeometry::default(),
            audio_written: None,
            av_clock_ms: None,
            present_seq: 0,
            returned_seq: 0,
            late_drops: 0,
            last_sync_log_ms: 0,
        }
    }

    /// 容器有音轨,但没有任何一条轨能解出样本(视频仍可播放)。
    ///
    /// 组合后端据此在 `auto` 模式下再试 MediaCodec,避免“软解有画面、
    /// 硬解也许有声音”的机器一直静音。
    #[must_use]
    pub fn audio_declared_but_missing(&self) -> bool {
        self.worker.is_some() && self.audio_present && self.audio.is_none()
    }

    /// 已选出一条可用音轨(`false` = 本片无音轨或音轨打不开)。
    ///
    /// 与 [`Self::audio_declared_but_missing`] 互补:两者都为 `false` 时
    /// 影片本身就没有音频轨。
    #[must_use]
    pub fn audio_ready_hint(&self) -> bool {
        self.audio.is_some()
    }

    /// 真机/探针自证计数:迟到丢帧、最后呈现 PTS、帧队列与视频包队列深度。
    ///
    /// 只读诊断,不影响播放;`examples/probe_libav.rs` 用它输出格式矩阵结果。
    #[doc(hidden)]
    #[must_use]
    pub fn probe_counters(&self) -> (u64, Option<f64>, usize, usize) {
        let state = self.shared.lock();
        (
            self.late_drops,
            self.last_shown_pts,
            state.frames.len(),
            state.videoq.len(),
        )
    }

    /// 取所有 PTS 已到可听时钟的帧,显示最新一帧。
    ///
    /// 这是 0.5.7 的呈现语义:tick 只推进,不为每帧造 `frame_timer`;
    /// 只把解码已交付且时间已到的帧替换到 `current`,超过 100ms 才计迟到。
    /// ffplay 的 `frame_timer` 在 120Hz tick/decode 抖动下会频繁丢帧,
    /// 真机对比 0.5.7(这版语义)明显更顺滑。
    fn refresh_frame(&mut self, master: f64) {
        let mut state = self.shared.lock();
        while let Some(front) = state.frames.front() {
            if front.pts > master + 1e-6 {
                break;
            }
            if front.pts + 0.1 < master {
                self.late_drops = self.late_drops.saturating_add(1);
            }
            let frame = state.frames.pop_front().expect("checked front");
            self.last_shown_pts = Some(frame.pts);
            if let Some(old) = self.current.replace(frame) {
                state.free.push(old.rgba);
            }
            self.present_seq = self.present_seq.saturating_add(1);
        }
        drop(state);
        self.shared.wake.notify_all();
    }

    /// 每 2 秒一行同步自证:画面/可听/墙钟/差值/解码耗时/丢帧。
    ///
    /// 这是真机上判断「音画到底差多少、卡顿是不是解码慢」的唯一依据;
    /// 没有这行就只能靠猜。
    fn log_sync(&mut self, now_ms: u64, wall: f64, display: f64) {
        if self.last_sync_log_ms != 0
            && now_ms.saturating_sub(self.last_sync_log_ms) < 2_000
        {
            return;
        }
        self.last_sync_log_ms = now_ms.max(1);
        let (sum, max, ticks) = {
            let mut state = self.shared.lock();
            let values = (state.decode_us_sum, state.decode_us_max, state.decode_ticks);
            state.decode_us_sum = 0;
            state.decode_us_max = 0;
            state.decode_ticks = 0;
            values
        };
        let shown = self.last_shown_pts;
        let diff_ms = shown.map_or(f64::NAN, |pts| (pts - display) * 1000.0);
        let avg_us = if ticks > 0 { sum / ticks } else { 0 };
        // `时钟=无` = 本片没有音频主时钟、画面走墙钟;这是判断"同步是否
        // 真的生效"的唯一直接证据(不能只看 可听≈墙钟 猜)。
        let clock = match self.av_clock_ms {
            Some(ms) => format!("{:.3}s", ms as f64 / 1000.0),
            None => "无".to_string(),
        };
        let written = match self.audio_written {
            Some(sec) => format!("{sec:.3}s"),
            None => "--".to_string(),
        };
        match shown {
            Some(pts) => log::info!(
                target: "yu-kernel",
                "[movie] 同步 画面={pts:.3}s 可听={display:.3}s 墙钟={wall:.3}s \
                 差={diff_ms:+.0}ms 时钟={clock} 已写={written} 播放={} \
                 解码均值={}ms 峰值={}ms 迟到丢帧={}",
                self.playing,
                avg_us / 1000,
                max / 1000,
                self.late_drops,
            ),
            None => log::info!(
                target: "yu-kernel",
                "[movie] 同步 画面=-- 可听={display:.3}s 墙钟={wall:.3}s \
                 时钟={clock} 已写={written} 播放={} \
                 解码均值={}ms 峰值={}ms 迟到丢帧={}",
                self.playing,
                avg_us / 1000,
                max / 1000,
                self.late_drops,
            ),
        }
    }
}

impl Drop for LibavMovieHost {
    fn drop(&mut self) {
        self.close();
    }
}

impl MovieHost for LibavMovieHost {
    fn open(&mut self, file: &[u8], bytes: &[u8]) -> Result<(), Diag> {
        self.close();
        let session = Session::open(&self.temp_dir, file, bytes)?;
        let info = session.info();
        if info.width == 0 || info.height == 0 {
            return Err(fail("libav 未给出可解码的视频尺寸".to_string()));
        }
        let version = unsafe { CStr::from_ptr(ye_movie_version()) }
            .to_string_lossy()
            .into_owned();
        let audio_present = session.audio_present();
        let audio_ready = session.audio_ready();
        let audio = session.audio_desc();
        let tracks = session.audio_tracks();
        // 这一整组必须**在正常播放时也可见**:它是「用的是哪个解码器、
        // 音轨选没选上、样本率多少」的唯一权威记录。旧实现全用 info,
        // 而 `quiet=true` 的冷启动会把门槛锁在 warn —— issue #5 里用户
        // 交上来的日志一条都没有,于是「没声音」被误判成设备问题。
        // 现在:成功记 info(文件档位 info 可见),失败记 warn(任何档位
        // 都可见),两边都留。
        if audio_present && !audio_ready {
            log::warn!(
                target: "yu-kernel",
                "[movie] 影片有音轨但没有可用音频解码器,本片将无声:{} ({audio}; 逐轨: {tracks})",
                String::from_utf8_lossy(file)
            );
        }
        // warn:这条是「用了哪个解码器、音轨选没选上」的唯一权威记录,
        // 发布档(logcat 门槛 Warn)也必须能看到。
        log::warn!(
            target: "yu-kernel",
            "[movie] libav {version} 解码:{} ({}x{}, fps(容器)={:.3}, 线程={}, 时长={:.1}s, 音频={audio}, 逐轨={})",
            String::from_utf8_lossy(file),
            info.width,
            info.height,
            if info.fps > 0.0 { info.fps } else { 0.0 },
            session.video_threads(),
            info.duration,
            if tracks.is_empty() { "无音轨" } else { &tracks },
        );
        if audio_ready {
            // 单独一行、固定字段:用户/脚本按 `[movie] 音轨` grep 就够,
            // 不必从上面那长行里抠。
            log::warn!(
                target: "yu-kernel",
                "[movie] 音轨已选中:{} 声道={} 样本率={}Hz",
                audio,
                2,
                info.sample_rate,
            );
        }
        self.audio = audio_ready.then(|| MovieAudioInfo {
            sample_rate: info.sample_rate.max(1),
            channels: 2,
        });
        self.audio_present = audio_present;
        let shared = Arc::new(Shared::new());
        {
            let mut state = shared.lock();
            state.media = Some((info.width, info.height));
        }
        let player = Player::start(session, Arc::clone(&shared), &info, self.audio)?;
        self.shared = shared;
        self.worker = Some(player);
        self.playing = false;
        self.ended = false;
        self.position_ms = 0;
        self.start_ms = None;
        self.current = None;
        self.last_shown_pts = None;
        self.audio_written = None;
        self.av_clock_ms = None;
        self.present_seq = 0;
        self.returned_seq = 0;
        self.late_drops = 0;
        self.last_sync_log_ms = 0;
        Ok(())
    }

    fn set_playing(&mut self, playing: bool) -> Result<(), Diag> {
        if playing == self.playing {
            return Ok(());
        }
        self.playing = playing;
        // 暂停:把当前进度留在 position_ms(由 frame 最后写入);恢复时
        // 用 now - position 重新锚定。
        self.start_ms = None;
        // 解码线程不看暂停位(ffplay video/audio_thread 一直解到队列满),
        // 所以这里不需要唤醒它们;暂停只冻结显示/混音时钟。
        Ok(())
    }

    fn set_volume(&mut self, volume: i64) {
        // 音量由声音域按 COM/DSBVOLUME 曲线应用;这里只记录原值。
        self._volume = volume;
    }

    fn set_geometry(&mut self, geometry: MovieGeometry) {
        self._geometry = geometry;
    }

    fn is_playing(&mut self) -> bool {
        // 没有 worker = `open` 失败或已 `close`;此时不能报“正在播放”,
        // 否则 `MOVIEINFO[PLAY]` 的等待循环无法退出。
        self.worker.is_some() && self.playing && !self.ended
    }

    fn media_size(&mut self) -> Option<(u32, u32)> {
        let state = self.shared.lock();
        state.media
    }

    fn frame(&mut self, now_ms: u64) -> Option<MovieFrame<'_>> {
        if self.worker.is_none() {
            return None;
        }
        if self.playing && !self.ended {
            let start = *self
                .start_ms
                .get_or_insert(now_ms.saturating_sub(self.position_ms));
            let target = now_ms.saturating_sub(start) as f64 / 1000.0;
            self.position_ms = (target * 1000.0) as u64;
            self.shared.wake.notify_all();
            // 与 0.5.7 一致:音频时钟就绪就用它,未就绪先按墙钟推进;
            // 不用 frame_timer 的逐帧延迟,避免 120Hz tick 下频繁抽帧。
            let display = self.av_clock_ms.map_or(target, |ms| ms as f64 / 1000.0);
            self.refresh_frame(display);
            self.log_sync(now_ms, target, display);
            let (eof, empty) = {
                let state = self.shared.lock();
                (state.video_eof, state.frames.is_empty())
            };
            if eof && empty {
                self.ended = true;
                self.playing = false;
            }
        }
        // 画面没变就不返回:调用方保留上一帧纹理。旧实现每 tick 都返回
        // 同一帧,引擎于是每 tick 复制 8.3MB 并重传 GPU(60Hz ≈ 500MB/s),
        // 这是手机端卡顿与发热的固定开销。
        if self.present_seq == self.returned_seq {
            return None;
        }
        self.returned_seq = self.present_seq;
        self.current.as_ref().map(|frame| MovieFrame {
            width: frame.width,
            height: frame.height,
            rgba: &frame.rgba,
        })
    }

    fn take_frame(&mut self, now_ms: u64) -> Option<(u32, u32, Vec<u8>)> {
        // `frame()` 负责选帧/日志/序号;这里把像素**移出**而不是拷贝,
        // 引擎直接交给纹理存储(免一次 8.3MB memcpy)。
        if self.frame(now_ms).is_none() {
            return None;
        }
        let frame = self.current.take()?;
        self.last_shown_pts = Some(frame.pts);
        Some((frame.width, frame.height, frame.rgba))
    }

    fn recycle_frame_buffer(&mut self, rgba: Vec<u8>) {
        // 引擎上传完纹理后归还旧缓冲;worker 下一帧直接复用。
        // 1080p 一块 8.3MB,上限 4 块(≈33MB),不能按帧数放大。
        let mut state = self.shared.lock();
        if state.free.len() < 2 {
            state.free.push(rgba);
        }
    }

    fn audio_written_pts(&self) -> Option<f64> {
        // 有可用音轨就从 0 起算(首帧解码前 written=0):画面在声音真正
        // 开始前保持不动。音频 EOF 后仍返回最后末端,让下游影片环按自己的
        // 读头把剩余样本播完;真正清空由引擎的 `finish_movie_audio` 负责。
        self.audio.map(|_| self.audio_written.unwrap_or(0.0))
    }

    fn set_av_clock(&mut self, clock_ms: Option<u64>) {
        if clock_ms.is_none() {
            self.av_clock_ms = None;
            return;
        }
        // 暂停:冻结在暂停时刻(官方 `MOVIE[PLAY=0]` 画面停在最后一帧)。
        if !self.playing {
            return;
        }
        // ffplay `set_clock` 直接接受音频回调推进的位置;小幅回退也必须接受,
        // 否则设备环水位抖动会让画面永久留在声音前面,失去重新锁相的机会。
        self.av_clock_ms = clock_ms;
    }

    fn take_audio(&mut self, out: &mut Vec<i16>) -> Option<MovieAudioInfo> {
        self.take_audio_limited(out, usize::MAX)
    }

    fn take_audio_limited(
        &mut self,
        out: &mut Vec<i16>,
        max_frames: usize,
    ) -> Option<MovieAudioInfo> {
        let info = self.audio?;
        let channels = usize::from(info.channels.max(1));
        let rate = info.sample_rate.max(1);
        let mut state = self.shared.lock();
        if state.audio.is_empty() {
            return Some(info);
        }
        let total_frames = state.audio.len() / channels;
        let take_frames = max_frames.min(total_frames);
        if take_frames > 0 {
            let take_samples = take_frames * channels;
            out.extend_from_slice(&state.audio[..take_samples]);
            state.audio.drain(..take_samples);
            let remaining = state.audio.len() / channels;
            if let Some(end) = state.audio_end {
                // 前缀末端 = 整段末端 − 剩余源帧/源率;主时钟只按真正
                // 交给声音域的末尾推进。
                self.audio_written = Some(end - remaining as f64 / f64::from(rate));
            }
        }
        drop(state);
        self.shared.wake.notify_all();
        Some(info)
    }

    fn backend_label(&self) -> &'static str {
        "libav"
    }

    fn close(&mut self) {
        {
            let mut state = self.shared.lock();
            state.stop = true;
        }
        self.shared.wake.notify_all();
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
        }
        // worker 已退出:C 会话与临时文件已在那边释放;换一份干净的共享态。
        self.shared = Arc::new(Shared::new());
        self.audio = None;
        self.audio_present = false;
        self.playing = false;
        self.ended = false;
        self.position_ms = 0;
        self.start_ms = None;
        self.current = None;
        self.last_shown_pts = None;
        self.audio_written = None;
        self.av_clock_ms = None;
        self.present_seq = 0;
        self.returned_seq = 0;
        self.late_drops = 0;
        self.last_sync_log_ms = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `open` 失败(无 session)后 `PLAY=1` 不能报“正在播放”。
    #[test]
    fn play_without_session_is_not_playing() {
        let mut host = LibavMovieHost::new(std::env::temp_dir());
        host.set_playing(true).expect("PLAY 本身不应报错");
        assert!(!host.is_playing(), "没有 session 不能报告正在播放");
        assert!(host.frame(1000).is_none());
    }
}
