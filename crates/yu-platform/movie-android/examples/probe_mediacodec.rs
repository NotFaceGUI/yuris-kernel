//! MediaCodec(系统媒体栈)后端探针:验证 `external` 路由的格式覆盖。
//!
//!   cargo build -p yu-movie-android --example probe_mediacodec \
//!     --target x86_64-linux-android --release

#[cfg(target_os = "android")]
fn main() {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use yu_movie_android::AndroidMovieHost;
    use yu_rt::event::{MovieGeometry, MovieHost};

    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: probe <file> [seconds]");
        std::process::exit(2);
    };
    let seconds: f64 = args.get(2).and_then(|value| value.parse().ok()).unwrap_or(3.0);
    let bytes = std::fs::read(path).expect("read");
    let name = std::path::Path::new(path)
        .file_name()
        .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
    let temp = PathBuf::from("/data/local/tmp/yu-mc-probe");
    let _ = std::fs::create_dir_all(&temp);
    let mut host = AndroidMovieHost::new(temp);
    if let Err(error) = host.open(name.as_bytes(), &bytes) {
        println!("MEDIACODEC file={name} open=fail code={} detail={}", error.code, error.detail);
        std::process::exit(1);
    }
    println!("MEDIACODEC file={name} open=ok media={:?}", host.media_size());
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
    let mut audio = None;
    let mut buf = Vec::new();
    while start.elapsed().as_secs_f64() < seconds {
        let now = start.elapsed().as_millis() as u64;
        if host.take_frame(now).is_some() {
            frames += 1;
        }
        buf.clear();
        if let Some(info) = host.take_audio(&mut buf) {
            audio_frames += (buf.len() / usize::from(info.channels.max(1))) as u64;
            audio = Some(info);
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    println!(
        "MEDIACODEC done frames={frames} audio_frames={audio_frames} audio={audio:?} playing={}",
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
