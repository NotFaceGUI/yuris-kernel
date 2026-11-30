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
//! 时钟/帧队列/暂停语义与 `yu-movie-android` 保持一致(内核的
//! `MovieHost` 契约不变)。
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
use std::thread::JoinHandle;
use std::time::Duration;

use yu_log::{Boundary, Diag};
use yu_rt::event::{MovieAudioInfo, MovieFrame, MovieGeometry, MovieHost};

/// 每 tick 最多读的包数(防一条慢影片把 tick 拖长)。
const FEED_BUDGET: usize = 24;
/// 视频帧队列的喂包提前量(秒)。这是**视频**自己的 lead;音频有独立的
/// [`AUDIO_FEED_LEAD_SECONDS`],不能用一个值同时卡两条流(见 `pump` 注释)。
const FEED_LEAD_SECONDS: f64 = 0.35;
/// 音频解码端的喂包提前量(秒)。
///
/// ffplay 的 `read_thread` 按 `audioq.size + videoq.size` 的总包队列水位
/// 决定是否继续 `av_read_frame`,音频/视频各自有独立 packet queue;不会
/// 用视频帧队列的 lead 去卡音频喂包。这里没有独立 packet queue(那是 shim
/// 的下一步),但至少要让**音频解码端**保持在水位之上:低于该值就继续
/// 喂包,视频包留在 shim 的有界队列里等视频解码器 EAGAIN 解除。
///
/// 2.0s 远小于影片音频环(2^20 样本 ≈ 11.9s@44.1k 立体声),给解码抖动
/// 留余量,又不会让视频包队列无限涨。
const AUDIO_FEED_LEAD_SECONDS: f64 = 2.0;
/// 每 tick 最多排空的视频输出数。
const VIDEO_DRAIN_BUDGET: usize = 8;
/// 每 tick 最多排空的音频输出数。
const AUDIO_DRAIN_BUDGET: usize = 16;
/// 视频帧队列上限(每帧已转 RGBA)。
const FRAME_QUEUE_LIMIT: usize = 12;
/// 视频帧队列的常驻字节预算(1080p 的 RGBA 一帧约 8.3MB)。
const FRAME_QUEUE_BYTES: usize = 32 * 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[repr(C)]
struct YeMovie {
    _private: [u8; 0],
}

extern "C" {
    fn ye_movie_open(path: *const c_char, err: *mut c_char, err_len: c_int) -> *mut YeMovie;
    fn ye_movie_close(movie: *mut YeMovie);
    fn ye_movie_feed(movie: *mut YeMovie) -> c_int;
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
    /// 容器里是否有音频流(即使解码器打不开)。
    fn ye_movie_audio_present(movie: *const YeMovie) -> c_int;
    /// 是否成功选出一条能解出样本的音频轨。
    fn ye_movie_audio_ready(movie: *const YeMovie) -> c_int;
    /// 音频诊断:`wmapro 44100Hz 2ch fltp` / `unavailable: ...` / `none`。
    fn ye_movie_audio_desc(movie: *const YeMovie, buf: *mut c_char, len: c_int) -> c_int;
    /// 逐轨选轨摘要:`#0/wmav2=ok #1/mp2=preflight-fail`(空串 = 无音轨)。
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

/// 解码线程与渲染线程共享的队列/命令。
struct Shared {
    state: Mutex<SharedState>,
    /// 唤醒解码线程(目标推进、队列腾空、暂停/停止)。
    wake: Condvar,
}

struct SharedState {
    /// 解码目标(秒,墙钟轴;解码要跑在显示前面)。
    target: f64,
    /// 是否在播(`MOVIE[PLAY]`)。
    playing: bool,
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
                target: 0.0,
                playing: false,
                stop: false,
                frames: VecDeque::new(),
                free: Vec::new(),
                audio: Vec::new(),
                audio_end: None,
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
}

struct MovieInfo {
    width: u32,
    height: u32,
    fps: f64,
    sample_rate: u32,
    duration: f64,
}

/// Android 上的 libav 影片后端(渲染线程侧)。
///
/// 只持有显示状态与共享队列;C 会话与全部解码在 worker 线程里
/// (ffplay 的 `video_thread` 模型:解码不占渲染 tick)。
pub struct LibavMovieHost {
    temp_dir: PathBuf,
    /// 解码线程(持有 Session;close/Drop 时 join)。
    worker: Option<JoinHandle<()>>,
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

    /// 从共享队列取走所有已到显示时刻的帧(只保留最新一帧)。
    ///
    /// 换下的旧帧缓冲回收到 `free` 池,worker 下一帧直接复用 ——
    /// 1080p 每帧 8.3MB,不能每帧分配/释放。
    fn advance_from_shared(&mut self, target: f64) {
        let mut state = self.shared.lock();
        while let Some(front) = state.frames.front() {
            if front.pts <= target + 1e-6 {
                // 明显迟到(>100ms,ffplay 的 AV_SYNC_THRESHOLD_MAX)的帧
                // 不再显示,直接跳到最新的一帧;正常 tick 抖动不算丢帧。
                if front.pts + 0.1 < target {
                    self.late_drops = self.late_drops.saturating_add(1);
                }
                let frame = state.frames.pop_front().expect("checked front");
                self.last_shown_pts = Some(frame.pts);
                if let Some(old) = self.current.replace(frame) {
                    state.free.push(old.rgba);
                }
                self.present_seq = self.present_seq.saturating_add(1);
            } else {
                break;
            }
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

/// 解码线程:独占 C 会话,把 RGBA 帧与 PCM 放进共享队列。
///
/// **解码绝不持有共享锁**:只在取缓冲/投递结果时短暂加锁,渲染 tick
/// 不会因为解码而阻塞。
struct Decoder {
    session: Session,
    shared: Arc<Shared>,
    media: Option<(u32, u32)>,
    audio_info: Option<MovieAudioInfo>,
    video_eof: bool,
    audio_done: bool,
    errors: u8,
    warned: bool,
    /// 已解出、尚未投递到共享队列的 PCM(交错 i16)。
    audio_out: Vec<i16>,
    audio_out_end: Option<f64>,
}

impl Decoder {
    fn frame_queue_limit(&self) -> usize {
        let (w, h) = self.media.unwrap_or((0, 0));
        let frame_bytes = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(4)
            .max(1);
        (FRAME_QUEUE_BYTES / frame_bytes).clamp(2, FRAME_QUEUE_LIMIT)
    }

    /// 帧缓冲回收(共享池有上限,避免异常路径把内存撑爆)。
    ///
    /// 1080p 一块 8.3MB;稳态只需要 1~2 块备用,上限 4 块 ≈ 33MB。
    /// 旧上限 `FRAME_QUEUE_LIMIT+2`(14 块)是按帧数写的,1080p 下会到
    /// 116MB —— 手机上不可接受。
    fn recycle(&self, rgba: Vec<u8>) {
        let mut state = self.shared.lock();
        if state.free.len() < 2 {
            state.free.push(rgba);
        }
    }

    fn run(mut self) {
        loop {
            let (target, playing, stop) = {
                let state = self.shared.lock();
                (state.target, state.playing, state.stop)
            };
            if stop {
                break;
            }
            if !playing {
                self.wait(50);
                continue;
            }
            let started = std::time::Instant::now();
            let progress = self.pump(target);
            let us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            {
                let mut state = self.shared.lock();
                state.decode_us_sum = state.decode_us_sum.saturating_add(us);
                state.decode_us_max = state.decode_us_max.max(us);
                state.decode_ticks = state.decode_ticks.saturating_add(1);
                state.media = self.media.or(state.media);
                state.video_eof = self.video_eof;
                // 只有本地尾巴也交完才报 audio_done:否则主线程会提前
                // 回退墙钟,把最后一段音频甩在时钟外。
                state.audio_done = self.audio_done && self.audio_out.is_empty();
                state.errors = u32::from(self.errors);
            }
            if !progress {
                self.wait(5);
            }
        }
    }

    fn wait(&self, ms: u64) {
        let state = self.shared.lock();
        let _ = self
            .shared
            .wake
            .wait_timeout(state, Duration::from_millis(ms));
    }

    /// 推进到 `target` 秒:喂包 → 排空输出 → 投递。
    fn pump(&mut self, target: f64) -> bool {
        let ptr = self.session.handle.ptr;
        let mut progress = false;
        let lead = target + FEED_LEAD_SECONDS;
        // 视频解码器已经 EOS 后不再喂包:继续喂只会反复拿 `-1/-2`。
        if !self.video_eof {
            for _ in 0..FEED_BUDGET {
                let (back, queued_audio_end) = {
                    let state = self.shared.lock();
                    (state.frames.back().map(|frame| frame.pts), state.audio_end)
                };
                let video_ahead = back.is_some_and(|pts| pts > lead);
                // ffplay 的 read_thread 按 audioq/videoq 各自的水位决定是否
                // 继续 av_read_frame;这里至少不能只用视频 lead 卡音频。
                // 有音轨且未结束时,音频解码端不到目标水位就继续喂;视频包
                // 由 shim 的有界 packet queue 吸收(视频帧队列仍由
                // `drain_video` 的 frame_queue_limit 封顶)。
                let audio_ahead = match self.audio_info {
                    None => true,
                    Some(_) if !self.audio_done => self
                        .audio_out_end
                        .or(queued_audio_end)
                        .is_some_and(|end| end >= target + AUDIO_FEED_LEAD_SECONDS),
                    Some(_) => true,
                };
                if video_ahead && audio_ahead {
                    break;
                }
                // SAFETY: 句柄由本线程独占(见 `unsafe impl Send for Session`)。
                let fed = unsafe { ye_movie_feed(ptr) };
                if fed == -2 {
                    // 解复用/解码的致命错误必须收敛成“结束”:否则
                    // `video_eof` 永远不置位,`MOVIEINFO[PLAY]` 的等待
                    // 循环会卡死。剩余已解出的帧照常播完。
                    self.video_eof = true;
                    if !self.warned {
                        self.warned = true;
                        log::warn!(
                            target: "yu-kernel",
                            "[movie] libav 解复用/解码出错,按播放结束处理"
                        );
                    }
                    break;
                }
                progress |= self.drain_video(VIDEO_DRAIN_BUDGET);
                progress |= self.drain_audio(AUDIO_DRAIN_BUDGET);
                if fed == -1 {
                    break;
                }
            }
        }
        progress |= self.drain_video(VIDEO_DRAIN_BUDGET);
        progress |= self.drain_audio(AUDIO_DRAIN_BUDGET);
        progress
    }

    fn drain_video(&mut self, budget: usize) -> bool {
        let ptr = self.session.handle.ptr;
        let mut any = false;
        for _ in 0..budget {
            // 共享队列满 → 停(渲染线程消费后再继续)。
            let mut buf = {
                let mut state = self.shared.lock();
                if state.frames.len() >= self.frame_queue_limit() {
                    break;
                }
                state.free.pop()
            };
            let (w, h) = self.media.unwrap_or((0, 0));
            if w == 0 || h == 0 {
                if let Some(buf) = buf.take() {
                    self.recycle(buf);
                }
                break;
            }
            let need = (w as usize)
                .saturating_mul(h as usize)
                .saturating_mul(4);
            let mut rgba = buf.take().unwrap_or_default();
            rgba.resize(need, 0);
            let (mut pts, mut fw, mut fh) = (0.0f64, 0, 0);
            // SAFETY: rgba 至少 need 字节;句柄由本线程独占。
            let ret = unsafe {
                ye_movie_video(
                    ptr,
                    rgba.as_mut_ptr(),
                    need as c_int,
                    &mut pts,
                    &mut fw,
                    &mut fh,
                )
            };
            match ret {
                1 => {
                    let (fw, fh) = (fw.max(0) as u32, fh.max(0) as u32);
                    let used = (fw as usize)
                        .saturating_mul(fh as usize)
                        .saturating_mul(4);
                    if used == 0 || used > rgba.len() {
                        self.recycle(rgba);
                        continue;
                    }
                    rgba.truncate(used);
                    if self.media != Some((fw, fh)) {
                        log::info!(
                            target: "yu-kernel",
                            "[movie] libav 视频尺寸变更:{}x{} → {fw}x{fh}",
                            w,
                            h
                        );
                        self.media = Some((fw, fh));
                    }
                    self.errors = 0;
                    let mut state = self.shared.lock();
                    state.frames.push_back(Frame {
                        pts,
                        width: fw,
                        height: fh,
                        rgba,
                    });
                    drop(state);
                    self.shared.wake.notify_all();
                    any = true;
                }
                0 => {
                    self.recycle(rgba);
                    break;
                }
                -1 => {
                    self.recycle(rgba);
                    self.video_eof = true;
                    break;
                }
                -3 => {
                    // 实际帧比码流头报的尺寸大:扩大后重试下一帧(丢这一帧)。
                    let (fw, fh) = (fw.max(0) as u32, fh.max(0) as u32);
                    if fw > 0 && fh > 0 {
                        self.media = Some((fw, fh));
                    }
                    self.recycle(rgba);
                    if !self.warned {
                        self.warned = true;
                        log::warn!(
                            target: "yu-kernel",
                            "[movie] libav 帧尺寸 {fw}x{fh} 超过预估缓冲,已调整"
                        );
                    }
                }
                _ => {
                    // 单个坏帧让 FFmpeg 自己跳过;连续多次才认定解码结束,
                    // 避免 `MOVIEINFO[PLAY]` 的等待循环永远退不出去。
                    self.recycle(rgba);
                    self.errors = self.errors.saturating_add(1);
                    if self.errors >= 8 {
                        self.video_eof = true;
                        if !self.warned {
                            self.warned = true;
                            log::warn!(
                                target: "yu-kernel",
                                "[movie] libav 连续视频解码错误,按播放结束处理"
                            );
                        }
                        break;
                    }
                }
            }
        }
        any
    }

    fn drain_audio(&mut self, budget: usize) -> bool {
        let Some(info) = self.audio_info else {
            return false;
        };
        let ptr = self.session.handle.ptr;
        // 启动瞬间读前队列会让解码器一次交付数秒音频;8s 上限避免丢片头。
        let cap = (info.sample_rate as usize)
            .saturating_mul(8)
            .saturating_mul(2);
        let mut any = false;
        for _ in 0..budget {
            if self.audio_out.len() > cap {
                break;
            }
            let mut out: *mut i16 = std::ptr::null_mut();
            let mut out_i16: c_int = 0;
            let mut pts = 0.0f64;
            // SAFETY: 句柄由本线程独占;`out` 由 shim 填写,返回后至少
            // `out_i16` 个 i16 可读,且在下次调用前有效。
            let ret = unsafe { ye_movie_audio(ptr, &mut out, &mut out_i16, &mut pts) };
            match ret {
                n if n > 0 && !out.is_null() && out_i16 > 0 => {
                    let count = (n as usize).min(out_i16 as usize);
                    // SAFETY: 同上;立即拷贝,不持有 shim 缓冲。
                    let slice = unsafe { std::slice::from_raw_parts(out, count) };
                    self.audio_out.extend_from_slice(slice);
                    // 记「解出到哪」:末样本之后 = 帧起点 + 帧时长。
                    // 主时钟只按**真正交付**的末尾推进(见 take_audio)。
                    let frames = count / usize::from(info.channels.max(1));
                    if info.sample_rate > 0 {
                        self.audio_out_end =
                            Some(pts + frames as f64 / f64::from(info.sample_rate));
                    }
                    any = true;
                }
                0 => break,
                -1 => {
                    // 音频轨结束。剩余缓冲交完后由 `audio_written_pts`
                    // 回退墙钟,避免时钟停在音频末尾把画面冻死。
                    self.audio_done = true;
                    break;
                }
                _ => break,
            }
        }
        if !self.audio_out.is_empty() {
            let mut state = self.shared.lock();
            let space = cap.saturating_sub(state.audio.len());
            // 共享为空时无条件投递:本地缓冲可能比 cap 多一帧(最后一次
            // 追加),否则它会永远等不到 `space >= len`(软上限允许超出
            // 一帧,音频内存很小)。
            if space >= self.audio_out.len() || state.audio.is_empty() {
                state.audio.append(&mut self.audio_out);
                state.audio_end = self.audio_out_end;
                drop(state);
                self.shared.wake.notify_all();
            }
        }
        any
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
            "[movie] libav {version} 解码:{} ({}x{}, fps={:.3}, 时长={:.1}s, 音频={audio}, 逐轨={})",
            String::from_utf8_lossy(file),
            info.width,
            info.height,
            if info.fps > 0.0 { info.fps } else { 0.0 },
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
        let decoder = Decoder {
            session,
            shared: Arc::clone(&shared),
            media: Some((info.width, info.height)),
            audio_info: self.audio,
            video_eof: false,
            audio_done: false,
            errors: 0,
            warned: false,
            audio_out: Vec::new(),
            audio_out_end: None,
        };
        let worker = std::thread::Builder::new()
            .name("yu-movie-dec".to_string())
            .spawn(move || decoder.run())
            .map_err(|error| fail(format!("启动影片解码线程失败: {error}")))?;
        self.shared = shared;
        self.worker = Some(worker);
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
        {
            let mut state = self.shared.lock();
            state.playing = playing;
            if !playing {
                // 暂停:丢掉已解码未播的音频,恢复时从当前位置重新补。
                state.audio.clear();
                state.audio_end = None;
            }
        }
        self.shared.wake.notify_all();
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
            {
                let mut state = self.shared.lock();
                state.target = target;
            }
            self.shared.wake.notify_all();
            // 解码按墙钟推进(worker 里跑在显示前面),显示按音频主时钟选帧。
            let display = self.av_clock_ms.map_or(target, |ms| ms as f64 / 1000.0);
            self.advance_from_shared(display);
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
        {
            let state = self.shared.lock();
            // 音频轨已结束且缓冲交完:回退墙钟,别把画面冻在音频末尾。
            if state.audio_done && state.audio.is_empty() {
                return None;
            }
        }
        // 有可用音轨就从 0 起算(首帧解码前 written=0):画面在声音真正
        // 开始前保持不动,而不是按墙钟先跑。
        self.audio.map(|_| self.audio_written.unwrap_or(0.0))
    }

    fn set_av_clock(&mut self, clock_ms: Option<u64>) {
        let Some(raw) = clock_ms else {
            self.av_clock_ms = None;
            return;
        };
        // 暂停:冻结在暂停时刻(官方 `MOVIE[PLAY=0]` 画面停在最后一帧)。
        if !self.playing {
            return;
        }
        // 单调:设备环重新填充/水位抖动会让原始值小幅回退,画面不能因此
        // 倒退(ffplay 的时钟同样单调)。但**大幅回退**必须接受:音频欠载/
        // 卡顿后引擎会 snap 回实测位置,主机若仍取 max 会把画面永久留在
        // 声音前面,失去重新锁相的机会。
        self.av_clock_ms = Some(match self.av_clock_ms {
            Some(prev) if raw + 250 >= prev => prev.max(raw),
            _ => raw,
        });
    }

    fn take_audio(&mut self, out: &mut Vec<i16>) -> Option<MovieAudioInfo> {
        let info = self.audio?;
        {
            let mut state = self.shared.lock();
            if !state.audio.is_empty() {
                // 主时钟只按**真正交给声音域**的末尾推进;解码进度留在
                // worker 的 `audio_out_end`,等这一 tick 交付后才算数。
                out.append(&mut state.audio);
                self.audio_written = state.audio_end;
            }
        }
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
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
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
