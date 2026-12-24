//! `EngineOptions::translate` 单开关下的双格式端到端(合成工程,无真实样本依赖):
//! 同一个 `translate.json` 与其离线预编译产物 `.yusub` 分别经 `opts.translate`
//! 启动,WORD 译文原始编码字节与隧道解码文本必须一致。

#[path = "../../yu-rt/tests/support/mod.rs"]
mod support;

use std::path::{Path, PathBuf};

use support::{ex, GroupSpec, ProjectBuilder};
use yu_engine::engine::{Backend, Engine, EngineOptions};
use yu_engine::patch::{PatchKind, PatchSelection};
use yu_engine::project::Project;
use yu_engine::translation;
use yu_format::text::TextCodec;
use yu_vfs::{DataSource, EntryKind, LookupKey, MemSource};

const OP_CG: u8 = 1;
const OP_END: u8 = 14;
const OP_RETURNCODE: u8 = 79;
const OP_TEXT: u8 = 96;
const OP_WORD: u8 = 106;

fn word_project() -> ProjectBuilder {
    let mut builder = ProjectBuilder::new();
    builder.labels = vec![("SYSTEM_START", 0, 0, 0)];
    builder.entry(0, 0);
    let text = |slot: u8, payload: Vec<u8>| GroupSpec::new(OP_TEXT).window(slot, payload);
    builder.scripts = vec![vec![
        GroupSpec::new(OP_CG)
            .window(0, ex::s("MSG"))
            .window(2, ex::s(""))
            .window(3, ex::i32_(320))
            .window(4, ex::i32_(120)),
        text(0, ex::s("MSG")),
        GroupSpec::new(OP_WORD).window(0, b"JP-LINE-0".to_vec()),
        GroupSpec::new(OP_RETURNCODE).window(1, Vec::new()),
        GroupSpec::new(OP_END),
    ]];
    builder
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
                    std::fs::write(&child, src.open(&child_key).expect("read")).expect("write");
                }
            }
        }
    }
    std::fs::create_dir_all(dir).expect("root");
    walk(src, &LookupKey::root(), dir);
}

fn boot_texts(root: &Path, path: &Path) -> Vec<Vec<u8>> {
    let project = Project::discover(root, None).expect("project");
    let mut engine = Engine::new(
        project,
        EngineOptions {
            entry: "SYSTEM_START".to_string(),
            backend: Backend::Soft,
            os_sound: false,
            save_root: Some(root.join(format!(
                "save-{}",
                path.extension().unwrap().to_string_lossy()
            ))),
            translate: Some(path.to_path_buf()),
            ..EngineOptions::default()
        },
    )
    .expect("engine boot");
    let mut found: Vec<Vec<u8>> = Vec::new();
    for _ in 0..8 {
        engine.tick().expect("tick");
        if let Some(frame) = engine.last_frame() {
            for item in &frame.text {
                if !found.contains(&item.bytes) {
                    found.push(item.bytes.clone());
                }
            }
        }
        if !found.is_empty() {
            break;
        }
    }
    found
}

#[test]
fn translate_switch_accepts_json_and_yusub_identically() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/tmp/yusub-boot")
        .join(format!("pid{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    materialize(&word_project().build(), &root.join("data"));

    let project = Project::discover(&root, None).expect("project");
    let profile = PatchSelection::new(PatchKind::Original)
        .profile(&project)
        .expect("profile");
    let key = project.resolve_script_key(None).expect("script key");
    let source = project.open_source().expect("source");
    let aux = project.open_aux().expect("aux");

    let json_path = root.join("translate.json");
    let json = r#"{
        "schema": "yuris-translate-2",
        "text": [{"key":"w0","source":"word","script_id":0,"pc":2,"translation":"这是隧道译文","codec":"cp932"}]
    }"#
    .as_bytes();
    std::fs::write(&json_path, json).expect("write json");

    let loaded_json =
        translation::load(&json_path, &profile, source.as_ref(), Some(aux.as_ref()), key.bytes)
            .expect("load json");
    assert!(
        loaded_json.report.tunnel_chars > 0,
        "中文应通过隧道编码,实际 report={:?}",
        loaded_json.report
    );

    let (yusub_bytes, _) = translation::pack_yusub(
        json,
        &profile,
        source.as_ref(),
        Some(aux.as_ref()),
        key.bytes,
    )
    .expect("pack yusub");
    assert!(yusub_bytes.len() < json.len());
    let yusub_path = root.join("translate.yusub");
    std::fs::write(&yusub_path, &yusub_bytes).expect("write yusub");

    let from_json = boot_texts(&root, &json_path);
    let from_yusub = boot_texts(&root, &yusub_path);
    assert!(!from_json.is_empty(), "JSON 翻译应产生文本帧");
    assert_eq!(from_json, from_yusub, "同一 translate 开关下 JSON 与 YUSUB 必须等价");

    let tunnel = loaded_json.display.tunnel.as_ref().expect("tunnel");
    let text_codec = TextCodec::with_tunnel(loaded_json.display.default, tunnel);
    let decoded: String = from_json
        .iter()
        .flat_map(|bytes| text_codec.decode_lossy(bytes).0)
        .collect();
    assert!(
        decoded.contains("这是隧道译文"),
        "隧道解码后应包含译文,实际 `{decoded}`"
    );

    let _ = std::fs::remove_dir_all(&root);
}
