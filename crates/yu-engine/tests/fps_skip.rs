//! F1: 脚本 `FPS[SET]/[SKIP]` 宿主可读暴露与官方 skip tick 语义回归。
//!
//! - F1-01: `FPS[SET=n SKIP=b]` 后 `Engine::script_fps_skip()` 读到同值,
//!   不新增事件/诊断;
//! - F1-02: `tick_realtime_skip_render_at` 只跳过 render,VM/命令/状态/逻辑帧
//!   全部推进;同一脚本序列下最终变量/帧号/像素与每帧完整渲染路径一致。

#[path = "../../yu-rt/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};

use support::{ex, GroupSpec, Init, ProjectBuilder, VarSpec};
use yu_engine::engine::{Backend, Engine, EngineOptions};
use yu_engine::project::Project;
use yu_vfs::{DataSource, EntryKind, LookupKey, MemSource};

const OP_END: u8 = 14;
const OP_FPS: u8 = 29;
const OP_LET: u8 = 54;
const OP_WAIT: u8 = 102;

fn base() -> ProjectBuilder {
    let mut b = ProjectBuilder::new();
    b.labels = vec![("SYSTEM_START", 0, 0, 0)];
    b.entry(0, 0);
    b
}

fn fps_project(fps: i8, skip: i8) -> ProjectBuilder {
    let mut b = base();
    b.scripts = vec![vec![
        GroupSpec::new(OP_FPS)
            .window(0, ex::i8_(fps))
            .window(1, ex::i8_(skip)),
        GroupSpec::new(OP_END),
    ]];
    b
}

fn skip_project() -> (ProjectBuilder, u16) {
    let mut b = base();
    let sys = b.sysvars.len() as u16;
    b.vars = vec![VarSpec {
        kind: 1,
        group: 0,
        script_id: 0,
        var_id: sys,
        value_type: 1,
        dims: vec![],
        init: Init::Int(0),
    }];
    b.scripts = vec![vec![
        GroupSpec::new(OP_FPS)
            .window(0, ex::i8_(60))
            .window(1, ex::i8_(1)),
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, sys))
            .window(0, ex::cat(&[ex::get(0x40, sys), ex::i8_(1), ex::op(0x2b)])),
        GroupSpec::new(OP_WAIT).window(0, ex::i8_(1)),
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, sys))
            .window(0, ex::cat(&[ex::get(0x40, sys), ex::i8_(10), ex::op(0x2b)])),
        GroupSpec::new(OP_WAIT).window(0, ex::i8_(1)),
        GroupSpec::new(OP_LET)
            .window(0, ex::r#ref(0x40, sys))
            .window(0, ex::cat(&[ex::get(0x40, sys), ex::i8_(100), ex::op(0x2b)])),
        GroupSpec::new(OP_END),
    ]];
    (b, sys)
}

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
                    std::fs::write(&child, src.open(&child_key).expect("read"))
                        .expect("write");
                }
            }
        }
    }
    std::fs::create_dir_all(dir).expect("root");
    walk(src, &LookupKey::root(), dir);
}

fn engine_for(builder: &ProjectBuilder, name: &str) -> (Engine, PathBuf) {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp/engine-fps-skip")
        .join(format!("pid{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    materialize(&builder.build(), &root.join("data"));
    let project = Project::discover(&root, None).expect("project");
    let engine = Engine::new(
        project,
        EngineOptions {
            entry: "SYSTEM_START".to_string(),
            backend: Backend::Wgpu,
            os_sound: false,
            save_root: Some(root.join("save")),
            ..EngineOptions::default()
        },
    )
    .expect("engine");
    (engine, root)
}

#[test]
fn engine_exposes_script_fps_and_skip_without_extra_diags() {
    let (mut on, root_on) = engine_for(&fps_project(30, 1), "on");
    assert_eq!(on.script_fps_skip(), (60, false), "未执行 FPS 前取初值");
    on.tick().expect("tick on");
    assert_eq!(on.script_fps_skip(), (30, true));
    assert!(
        on.take_diag_report().diags.is_empty(),
        "只读暴露不应产生额外诊断"
    );
    let _ = std::fs::remove_dir_all(&root_on);

    let (mut off, root_off) = engine_for(&fps_project(24, 0), "off");
    off.tick().expect("tick off");
    assert_eq!(off.script_fps_skip(), (24, false));
    let _ = std::fs::remove_dir_all(&root_off);
}

#[test]
fn skip_render_tick_preserves_vm_state_frames_and_final_pixels() {
    let (pb_full, var) = skip_project();
    let (mut full, root_full) = engine_for(&pb_full, "full");
    let (pb_skip, _) = skip_project();
    let (mut skipped, root_skipped) = engine_for(&pb_skip, "skipped");
    let t0 = std::time::Instant::now();

    for (i, dt) in [0u64, 16, 32].into_iter().enumerate() {
        let now = t0 + std::time::Duration::from_millis(dt);
        if i == 1 {
            skipped
                .tick_realtime_skip_render_at(now)
                .expect("skip tick");
            assert_eq!(skipped.frame(), 2, "skip tick 仍推进逻辑帧");
            assert_eq!(skipped.last_report().render_ms, 0.0, "skip tick 不渲染");
        } else {
            skipped.tick_realtime_at(now).expect("tick");
        }
        full.tick_realtime_at(now).expect("tick");
        assert_eq!(full.frame(), skipped.frame(), "逻辑帧号同步");
        assert_eq!(
            full.debug_var_int(var),
            skipped.debug_var_int(var),
            "skip tick 仍执行全部脚本命令"
        );
    }
    assert_eq!(full.debug_var_int(var), Some(111));
    assert_eq!(skipped.debug_var_int(var), Some(111));
    let a = full.last_surface().expect("full surface");
    let b = skipped.last_surface().expect("skipped surface");
    assert_eq!((a.width, a.height), (b.width, b.height));
    assert_eq!(a.rgba, b.rgba, "最后一帧完整渲染后像素一致");
    let _ = std::fs::remove_dir_all(&root_full);
    let _ = std::fs::remove_dir_all(&root_skipped);
}
