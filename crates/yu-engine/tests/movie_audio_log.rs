//! 影片音频**交付链**的日志回归(issue #5)。
//!
//! # 为什么需要它
//!
//! 「OP 画面正常但全程无声」此前在日志里**不可观测**:音轨没解出来、
//! 样本没进混音环、`MOVIE[VOLUME]=0`,三种原因留下的痕迹完全一样(都没有
//! 行)。用户交上来的日志因此被误判成设备问题(issue #5)。
//!
//! 本用例钉住三件事:
//!
//! 1. **正常播放也留行** —— 开播、音频就绪、结束结算各一条;只在异常时
//!    打印就无法区分「没问题」和「这条路径没走到」,而那正是上次误判的
//!    原因;
//! 2. 结算行带 `pushed/played` 计数,能区分「样本没交付」与「交付了但
//!    混音侧没消费」;
//! 3. 有音轨但一个样本都拿不到时,收尾必须是 **warn** 且写明无声。
//!
//! 走真实路径:合成工程 → `Engine::new` → `tick` → 断言 `log` 输出。
//! 影片后端用假宿主(解码器不在本 crate 的职责内),但交付链是引擎自己的。

#[path = "../../yu-rt/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use support::{ex, GroupSpec, ProjectBuilder};
use yu_engine::engine::{Backend, Engine, EngineOptions};
use yu_engine::project::Project;
use yu_rt::event::{
    MovieAudioInfo, MovieBackend, MovieFrame, MovieGeometry, MovieHost, MovieHostFactory,
};
use yu_vfs::{DataSource, EntryKind, LookupKey, MemSource};

const OP_END: u8 = 14;
/// `WAIT`(让出 1 帧,保证多 tick 观察交付链)。
const OP_WAIT: u8 = 102;

/// 从 fixture 命令表取 opcode(同 `yu-rt/tests/fixture/common.rs` 口径)。
fn opcode_of(b: &ProjectBuilder, name: &str) -> u8 {
    b.commands
        .iter()
        .position(|c| c.0 == name)
        .expect("fixture command present") as u8
}

/// 捕获到的日志行。
fn captured() -> &'static Mutex<Vec<String>> {
    static LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(Vec::new()))
}

/// 测试专用 logger:全部级别都收进 `captured()`。
struct CaptureLogger;

impl log::Log for CaptureLogger {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let line = format!("{}: {}", record.target(), record.args());
        if let Ok(mut guard) = captured().lock() {
            guard.push(line);
        }
    }

    fn flush(&self) {}
}

fn install_capture_logger() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // `max_level` 不设就是 `Off`,`log::info!` 会被静态过滤掉 —— 这与
        // issue #5 的线上 bug 同源,测试里必须显式打开。
        log::set_max_level(log::LevelFilter::Trace);
        let _ = log::set_boxed_logger(Box::new(CaptureLogger));
    });
}

fn take_log() -> Vec<String> {
    captured().lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default()
}

/// 假影片后端:报告一条可用音轨,每个 tick 交付 `samples` 个 i16。
struct FakeMovieHost {
    /// 每 tick 交付的 i16 个数(0 = 有音轨但从不交付)。
    samples: usize,
    /// 样本率(进 `MovieAudioInfo`)。
    rate: u32,
    playing: bool,
}

impl MovieHost for FakeMovieHost {
    fn open(&mut self, _file: &[u8], _bytes: &[u8]) -> Result<(), yu_log::Diag> {
        Ok(())
    }

    fn set_playing(&mut self, playing: bool) -> Result<(), yu_log::Diag> {
        self.playing = playing;
        Ok(())
    }

    fn set_volume(&mut self, _volume: i64) {}

    fn set_geometry(&mut self, _geometry: MovieGeometry) {}

    fn is_playing(&mut self) -> bool {
        self.playing
    }

    fn frame(&mut self, _now_ms: u64) -> Option<MovieFrame<'_>> {
        None
    }

    fn take_audio(&mut self, out: &mut Vec<i16>) -> Option<MovieAudioInfo> {
        out.extend(std::iter::repeat_n(1000i16, self.samples));
        Some(MovieAudioInfo {
            sample_rate: self.rate,
            channels: 2,
        })
    }

    fn backend_label(&self) -> &'static str {
        "fake(libav)"
    }

    fn close(&mut self) {}
}

fn factory(samples_per_tick: usize) -> MovieHostFactory {
    MovieHostFactory::new(move || {
        Box::new(FakeMovieHost {
            samples: samples_per_tick,
            rate: 48_000,
            playing: false,
        }) as Box<dyn MovieHost>
    })
}

/// 把 `MemSource` 落到临时工程目录。
fn materialize(src: &MemSource, dir: &Path) {
    fn walk(src: &MemSource, key: &LookupKey, dir: &Path) {
        for entry in src.list(key).expect("list") {
            let mut raw = key.as_bytes().to_vec();
            if !raw.is_empty() {
                raw.push(b'/');
            }
            raw.extend_from_slice(&entry.name);
            let child_key = LookupKey::new(&raw, src.codec()).expect("child key");
            let child = dir.join(String::from_utf8_lossy(&entry.name).as_ref());
            match entry.kind {
                EntryKind::Dir => {
                    std::fs::create_dir_all(&child).expect("mkdir");
                    walk(src, &child_key, &child);
                }
                EntryKind::File => {
                    std::fs::write(&child, src.open(&child_key).expect("read")).expect("write");
                }
            }
        }
    }
    std::fs::create_dir_all(dir).expect("root");
    walk(src, &LookupKey::root(), dir);
}

/// 脚本:`MOVIE[FILE, PLAY=1, VOLUME=255]` 后空转到被 MOVIEEND 收尾。
///
/// 用 `MOVIE` + 两个空 `RETURNCODE` 让引擎跑够 tick,再发 `MOVIEEND`。
fn movie_project(end_movie: bool, waits: usize) -> ProjectBuilder {
    let mut b = ProjectBuilder::new();
    b.labels = vec![("SYSTEM_START", 0, 0, 0)];
    b.entry(0, 0);
    let slot = b
        .commands
        .iter_mut()
        .find(|c| c.0 == "MOVIE")
        .expect("fixture MOVIE command");
    slot.1 = vec![
        ("FILE", 1, 0),
        ("PLAY", 0, 0),
        ("X", 0, 0),
        ("Y", 0, 0),
        ("SX", 0, 0),
        ("SY", 0, 0),
        ("VOLUME", 0, 0),
    ];
    let op_movie = opcode_of(&b, "MOVIE");
    let mut script = vec![GroupSpec::new(op_movie)
        .window(0, ex::s("pac/op.mpg"))
        .window(1, ex::i8_(1))
        .window(6, ex::i16_(255))];
    // `WAIT` 让出,给音频交付链留出多轮 tick。
    // (`RETURNCODE` 是文本行尾标记,不推进任务,不能用它延展帧数。)
    for _ in 0..waits {
        script.push(GroupSpec::new(OP_WAIT).window(0, ex::i8_(1)));
    }
    if end_movie {
        let op_end_movie = opcode_of(&b, "MOVIEEND");
        script.push(GroupSpec::new(op_end_movie));
    }
    script.push(GroupSpec::new(OP_END));
    b.scripts = vec![script];
    b
}

fn engine_for(builder: &ProjectBuilder, name: &str, samples: usize) -> (Engine, PathBuf) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp/engine-movie-audio-log")
        .join(format!("pid{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    materialize(&builder.build(), &root.join("data"));
    // 影片文件本体:MPEG-1 PS 头就够(假后端不看内容,引擎只看是否存在)。
    // `pac/` 未必由合成工程创建,先确保目录存在。
    std::fs::create_dir_all(root.join("data/pac")).expect("mkdir pac");
    std::fs::write(
        root.join("data/pac/op.mpg"),
        [0x00u8, 0x00, 0x01, 0xBA, 0x21],
    )
    .expect("write movie");
    let project = Project::discover(&root, None).expect("project");
    let engine = Engine::new(
        project,
        EngineOptions {
            entry: "SYSTEM_START".to_string(),
            backend: Backend::Soft,
            // 必须开声音域:交付链在 `sync_movie_audio` 里,`sound` 为
            // `None` 时连日志都不会走(那正是 issue #5 无法观测的盲区)。
            os_sound: true,
            movie_backend: MovieBackend::External,
            movie_external_factory: Some(factory(samples)),
            save_root: Some(root.join("save")),
            ..EngineOptions::default()
        },
    )
    .expect("engine");
    (engine, root)
}

/// 正常播放 + 全程无声,两段必须**顺序**跑。
///
/// # 为什么只有一个 `#[test]`
///
/// `log` 的全局 logger 是进程级单例,而同一测试二进制里的用例并行跑、
/// 共享同一个捕获缓冲 —— 两个用例会互相偷走对方行(实测:断言「开播必须
/// 留行」时缓冲已被另一个用例 `take_log()` 清空)。这里把两段写进一个
/// 用例,顺序严格可控。
#[test]
fn movie_audio_delivery_is_always_logged() {
    install_capture_logger();

    // ---- 第一段:正常播放(有音轨、有样本) ----
    take_log(); // 丢掉启动阶段其它 crate 的残留
    let (mut engine, root) = engine_for(&movie_project(true, 4), "healthy", 1024);
    // 脚本 = MOVIE + 4×WAIT + MOVIEEND + END。`WAIT` 每次让出一帧,
    // 取 16 保证 `MOVIEEND` 必定跑到(tick 不足会静默略过收尾)。
    for _ in 0..16 {
        engine.tick().expect("tick");
    }
    let joined = take_log().join("\n");
    assert!(
        joined.contains("[movie] 音频开播"),
        "开播必须留行(正常播放也要有):\n{joined}"
    );
    assert!(
        joined.contains("[movie] 音频就绪 48000Hz 2ch"),
        "首次拿到样本必须留行,便于确认解码器真的在出数据:\n{joined}"
    );
    assert!(
        joined.contains("[movie] 音频结束"),
        "`MOVIEEND` 必须结算,否则无从判断这一段有没有声音:\n{joined}"
    );
    // 结算行必须带 pushed,才能区分「没交付」与「交付了但没消费」。
    assert!(
        joined.contains("pushed="),
        "结束行要带混音侧计数:\n{joined}"
    );
    // 正常路径不该出现"未交付"告警。
    assert!(
        !joined.contains("全程未交付任何音频样本"),
        "有样本时不得误报告警:\n{joined}"
    );
    let _ = std::fs::remove_dir_all(root);

    // ---- 第二段:有音轨但后端从不交付样本 ----
    // 这正是 issue #5 里最可能的实际形态,必须一眼可查。
    take_log();
    // 无声告警的阈值是 120 tick,脚本要跑够帧数才能触发。脚本里 130 个
    // `WAIT` + 引擎侧 140 tick,保证「持续无声」与 `MOVIEEND` 都跑到。
    let (mut engine, root) = engine_for(&movie_project(true, 130), "silent", 0);
    for _ in 0..140 {
        engine.tick().expect("tick");
    }
    let joined = take_log().join("\n");
    assert!(
        joined.contains("影片在播但未交付任何音频样本"),
        "持续无声必须告警(tick 阈值内):\n{joined}"
    );
    assert!(
        joined.contains("全程未交付任何音频样本"),
        "收尾必须明确写「无声」,而不是静默:\n{joined}"
    );
    let _ = std::fs::remove_dir_all(root);

    // ---- 第三段:没有 MOVIEEND,直接销毁会话(等价于用户关游戏) ----
    //
    // 实测现场:第二次播 OP 中途退出,日志停在 `音频就绪`,没有结束行 ——
    // 无法判断是没声音还是用户自己退的。`Engine::drop` 必须补结算。
    take_log();
    let (mut engine, root) = engine_for(&movie_project(false, 4), "drop", 1024);
    for _ in 0..6 {
        engine.tick().expect("tick");
    }
    assert!(
        take_log().join("\n").contains("音频就绪"),
        "前置:这一段必须真的交付过音频"
    );
    drop(engine);
    let joined = take_log().join("\n");
    assert!(
        joined.contains("音频结束(进程退出)"),
        "没有 MOVIEEND 时 Drop 必须补结算,否则日志看起来像播到一半断了:\n{joined}"
    );
    assert!(
        joined.contains("pushed="),
        "收尾行要带混音计数:\n{joined}"
    );
    let _ = std::fs::remove_dir_all(root);
}
