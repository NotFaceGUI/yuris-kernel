//! pl_mpeg 内置后端探针:验证“没有 FFmpeg 时”的兜底覆盖范围。
//!
//!   cargo run -p yu-movie-plmpeg --example probe_plmpeg -- <file> [seconds]

use std::time::{Duration, Instant};

use yu_movie_plmpeg::PlmMovieHost;
use yu_rt::event::MovieHost;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let Some(path) = args.get(1) else {
        eprintln!("usage: probe <file> [seconds]");
        std::process::exit(2);
    };
    let seconds: f64 = args.get(2).and_then(|value| value.parse().ok()).unwrap_or(2.0);
    let bytes = std::fs::read(path).expect("read");
    let name = std::path::Path::new(path)
        .file_name()
        .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned());
    let mut host = PlmMovieHost::new();
    if let Err(error) = host.open(name.as_bytes(), &bytes) {
        println!("PLMPEG file={name} open=fail code={} detail={}", error.code, error.detail);
        std::process::exit(1);
    }
    println!(
        "PLMPEG file={name} open=ok media={:?}",
        host.media_size()
    );
    let _ = host.set_playing(true);
    let start = Instant::now();
    let mut frames = 0u64;
    let mut samples = 0u64;
    let mut audio = None;
    let mut buf = Vec::new();
    while start.elapsed().as_secs_f64() < seconds {
        let now = start.elapsed().as_millis() as u64;
        if host.frame(now).is_some() {
            frames += 1;
        }
        buf.clear();
        if let Some(info) = host.take_audio(&mut buf) {
            samples += (buf.len() / usize::from(info.channels.max(1))) as u64;
            audio = Some(info);
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    println!(
        "PLMPEG done frames={frames} audio_frames={samples} audio={audio:?} playing={}",
        host.is_playing()
    );
}
