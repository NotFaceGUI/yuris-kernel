//! Android 影片格式探针(测试夹具,不随 app 发布)。
//!
//! 直接驱动 `LibavMovieHost`,按内核的音频主时钟模型跑 N 秒:
//! - 影片 PCM 先进入模拟的 10.9s 环,按设备速率消费;
//! - 可听 PTS = 已写末端 − 环内未消费帧/源率;
//! - 每 tick 把可听 PTS 作为 `set_av_clock` 交给 host,视频按它呈现。
//!
//! 输出:容器打开结果、尺寸、首帧耗时、视频帧数、音频帧数、已写 PTS、
//! 可听 PTS、迟到丢帧、帧队列/视频包队列深度、环欠载。用于在没有游戏
//! 工程数据时按格式矩阵验证 FFmpeg 软解后端与主时钟。
//!
//! 构建(在仓库根):
//!   cargo build -p yu-movie-libav --example probe_libav \
//!     --target x86_64-linux-android --release
//! 真机/模拟器:
//!   adb push probe /data/local/tmp/
//!   adb shell /data/local/tmp/probe /data/local/tmp/movies/op.wmv 10

#[cfg(target_os = "android")]
fn main() {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use yu_movie_libav::LibavMovieHost;
    use yu_rt::event::{MovieGeometry, MovieHost};

    /// 与 `yu_sound::movie::RING_SAMPLES` 同口径:2^20 个 i16 ≈ 10.9s@48k。
    const RING_FRAMES: usize = 1 << 19;

    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: probe <file> [seconds]");
        std::process::exit(2);
    };
    let seconds: f64 = args.get(2).and_then(|value| value.parse().ok()).unwrap_or(10.0);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            println!("PROBE open=fail read {path}: {error}");
            std::process::exit(1);
        }
    };
    let name = std::path::Path::new(path)
        .file_name()
        .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
    let temp = PathBuf::from("/data/local/tmp/yu-movie-probe");
    let _ = std::fs::create_dir_all(&temp);
    let mut host = LibavMovieHost::new(temp);
    if let Err(error) = host.open(name.as_bytes(), &bytes) {
        println!("PROBE file={name} bytes={} open=fail detail={}", bytes.len(), error.detail);
        std::process::exit(1);
    }
    println!(
        "PROBE file={name} bytes={} open=ok backend={} media={:?}",
        bytes.len(),
        host.backend_label(),
        host.media_size()
    );
    host.set_geometry(MovieGeometry {
        x: 0.0,
        y: 0.0,
        sx: 0.0,
        sy: 0.0,
    });
    let _ = host.set_playing(true);

    let start = Instant::now();
    let mut frames = 0u64;
    let mut audio_frames = 0u64;
    let mut audio_info: Option<yu_rt::event::MovieAudioInfo> = None;
    let mut ring: VecDeque<i16> = VecDeque::new();
    let mut ring_end_pts = 0.0f64;
    let mut consumed_frames = 0u64;
    let mut underrun_frames = 0u64;
    let mut buf: Vec<i16> = Vec::new();
    let mut next_log = 1.0f64;
    while start.elapsed().as_secs_f64() < seconds {
        let now = start.elapsed().as_millis() as u64;
        let wall = start.elapsed().as_secs_f64();

        // 1) 模拟设备按源率消费环(内容时间轴与设备率无关)。
        if let Some(info) = audio_info {
            let channels = usize::from(info.channels.max(1));
            let rate = f64::from(info.sample_rate.max(1));
            let target = (wall * rate) as u64;
            let want = target.saturating_sub(consumed_frames) as usize;
            let have = ring.len() / channels;
            let take = want.min(have);
            if take < want {
                underrun_frames = underrun_frames.saturating_add((want - take) as u64);
            }
            if take > 0 {
                ring.drain(..take * channels);
            }
            // 设备时钟照常前进;没取到就是一段静音(欠载),不能在下一 tick
            // 把同一段缺口重复计入。
            consumed_frames = target;
        }

        // 2) 按环剩余空间向后端取 PCM(ffplay 队列满时阻塞生产者)。
        buf.clear();
        if let Some(info) = host.take_audio_limited(&mut buf, RING_FRAMES - ring.len() / 2) {
            let channels = usize::from(info.channels.max(1));
            audio_info = Some(info);
            audio_frames = audio_frames.saturating_add((buf.len() / channels) as u64);
            ring.extend(buf.iter().copied());
            if let Some(written) = host.audio_written_pts() {
                ring_end_pts = written;
            }
        }

        // 3) 可听位置 = 环末端 PTS − 未消费源帧/源率。
        if let Some(info) = audio_info {
            let channels = usize::from(info.channels.max(1));
            let rate = f64::from(info.sample_rate.max(1));
            let queued = (ring.len() / channels) as f64 / rate;
            let audible = (ring_end_pts - queued).max(0.0);
            host.set_av_clock(Some((audible * 1000.0) as u64));
        }

        // 4) 视频按主时钟取帧。
        if let Some((width, height, rgba)) = host.take_frame(now) {
            frames = frames.saturating_add(1);
            if frames == 1 {
                println!("PROBE first_frame={width}x{height} at={now}ms");
            }
            host.recycle_frame_buffer(rgba);
        }

        if wall >= next_log {
            next_log += 1.0;
            let (drops, last_pts, frameq, videoq) = host.probe_counters();
            let (queued_s, audible) = audio_info.map_or((0.0, 0.0), |info| {
                let channels = usize::from(info.channels.max(1));
                let rate = f64::from(info.sample_rate.max(1));
                let queued = (ring.len() / channels) as f64 / rate;
                (queued, (ring_end_pts - queued).max(0.0))
            });
            println!(
                "PROBE t={wall:.1}s frames={frames} audio_frames={audio_frames} \
                 written={ring_end_pts:.3} audible={audible:.3} queued={queued_s:.3} \
                 underrun={underrun_frames} drops={drops} last_pts={last_pts:?} \
                 frameq={frameq} videoq={videoq} playing={}",
                host.is_playing()
            );
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    let (drops, last_pts, frameq, videoq) = host.probe_counters();
    println!(
        "PROBE done frames={frames} audio_frames={audio_frames} audio={audio_info:?} \
         written={ring_end_pts:.3} underrun={underrun_frames} drops={drops} \
         last_pts={last_pts:?} frameq={frameq} videoq={videoq} playing={}",
        host.is_playing()
    );
    host.close();
    if frames == 0 {
        std::process::exit(1);
    }
}

#[cfg(not(target_os = "android"))]
fn main() {
    eprintln!("probe: Android-only fixture");
}
