//! 官方 `emote_test.psb` 驱动 E-mote 宿主全链路:
//! 图层探测 → 玩家装载 → PLAY/VAR/DATA → prepare/render → EMOTEINFO。
//!
//! 缺样本/缺 key/无 GPU 适配器时**显式 SKIP 并打印**(不空跑通过)。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use yu_emote_host::{EmoteConfig, EmoteFrameImage, EmoteHost};
use yu_format::Codec;
use yu_gfx::{ImageFormat, LayerId};
use yu_rt::event::NamedArg;
use yu_rt::value::Value;
use yu_vfs::{Codec as VfsCodec, MemSource, Mount};

static SKIPPED: AtomicUsize = AtomicUsize::new(0);

fn sample_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("YURIS_EMOTE_SAMPLE") {
        let path = PathBuf::from(path);
        return path.exists().then_some(path);
    }
    let candidates = [
        std::env::var("YURIS_SAMPLE_SDK0495")
            .ok()
            .map(|sdk| Path::new(&sdk).join("data/cg/stand/emote_test.psb")),
        std::env::var("YURIS_SAMPLE_ERIS_ROOT")
            .ok()
            .map(|root| Path::new(&root).join("data/cg/stand/emote_test.psb")),
    ];
    candidates.into_iter().flatten().find(|path| path.exists())
}

fn sample_key() -> Option<u32> {
    let raw = std::env::var("YURIS_EMOTE_KEY").ok()?;
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).ok()
    } else {
        trimmed.parse::<u32>().ok()
    }
}

fn arg(name: &str, value: Value) -> NamedArg {
    NamedArg {
        name: name.to_string(),
        value,
        values: None,
    }
}

fn id() -> NamedArg {
    arg("ID", Value::Str(b"SPLBUF1".to_vec()))
}

fn label(text: &str) -> Value {
    Value::Str(
        Codec::Cp932
            .encode(text, b"test label")
            .expect("encode label"),
    )
}

fn data_map(bytes: &[u8]) -> BTreeMap<String, i64> {
    let text = Codec::Cp932
        .decode(bytes, b"EMOTEINFO[DATA]")
        .expect("decode data");
    let mut out = BTreeMap::new();
    for pair in text.split('\u{2260}').collect::<Vec<_>>().chunks(2) {
        if pair.len() != 2 {
            break;
        }
        if let Ok(value) = pair[1].parse::<i64>() {
            out.insert(pair[0].to_string(), value);
        }
    }
    out
}

#[test]
fn official_psb_drives_the_emote_host() {
    let Some(path) = sample_path() else {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!(
            "SKIP official_psb_drives_the_emote_host: 缺 YURIS_EMOTE_SAMPLE / \
             YURIS_SAMPLE_SDK0495 下的 emote_test.psb"
        );
        return;
    };
    let Some(key) = sample_key() else {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!(
            "SKIP official_psb_drives_the_emote_host: 缺 YURIS_EMOTE_KEY\
             (加密 PSB 需要每游戏 body key)"
        );
        return;
    };
    let bytes = std::fs::read(&path).expect("read emote_test.psb");
    let mut source = MemSource::new(VfsCodec::Cp932);
    source
        .insert(b"cg/stand/emote_test.psb", bytes)
        .expect("insert psb");
    let mut mount = Mount::new(VfsCodec::Cp932);
    mount.push(Box::new(source));

    let config = EmoteConfig {
        screen: [800, 1080],
        key: Some(key),
        probe_order: vec![ImageFormat::Psb, ImageFormat::Png],
        codec: Codec::Cp932,
        dx_mode: 0,
    };
    let mut host = match EmoteHost::new_cpu(config) {
        Ok(host) => host,
        Err(error) => {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            println!("SKIP official_psb_drives_the_emote_host: E-mote 设备不可用: {error}");
            return;
        }
    };

    let layer = LayerId::new(b":/W0/SPLBUF1".to_vec());
    let canvas = host
        .probe_layer(&layer, 1, b"cg/stand/emote_test", None, &mount)
        .expect("psb layer recognized");
    if !host.is_available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!(
            "SKIP official_psb_drives_the_emote_host: E-mote 设备不可用: {:?}",
            host.take_diags()
        );
        return;
    }
    assert!(canvas.width > 0 && canvas.height > 0, "canvas={canvas:?}");

    // PLAY=1 + EMOTEINFO[ANIMATION]/[LABEL+PLAY]
    host.apply(
        "EMOTE",
        &[
            id(),
            arg("LABEL", label("sample_00")),
            arg("PLAY", Value::Int(1)),
        ],
    )
    .expect("EMOTE PLAY");
    assert_eq!(
        host.query("EMOTEINFO", &[id(), arg("ANIMATION", Value::Int(1))])
            .expect("ANIMATION"),
        Value::Int(1)
    );
    assert_eq!(
        host.query(
            "EMOTEINFO",
            &[
                id(),
                arg("LABEL", label("sample_00")),
                arg("PLAY", Value::Int(1)),
            ]
        )
        .expect("LABEL+PLAY"),
        Value::Int(1)
    );

    host.prepare(0, &BTreeMap::new()).expect("prepare 0");
    let frames = host.frame_textures();
    assert!(!frames.is_empty(), "prepare 0 应产出外部画面");
    match &frames[0].image {
        EmoteFrameImage::Cpu { image } => {
            assert!(
                image.rgba.chunks_exact(4).any(|pixel| pixel[3] > 0),
                "E-mote 画布应含非透明像素"
            );
        }
        EmoteFrameImage::Gpu { .. } => panic!("new_cpu 应返回 CPU 帧"),
    }
    host.prepare(100, &BTreeMap::new()).expect("prepare 100ms");

    // DATA 串:官方 `%s≠%d≠` + ×1000
    let data = host
        .query("EMOTEINFO", &[id(), arg("DATA", Value::Int(1))])
        .expect("DATA");
    let data_bytes = match data {
        Value::Str(bytes) => bytes,
        other => panic!("EMOTEINFO[DATA] 应为字符串: {other:?}"),
    };
    let values = data_map(&data_bytes);
    assert!(!values.is_empty(), "DATA 串应含变量");

    // 官方样本含物理/眼部图控制变量,它们不接受直接写;在 DATA 表里找
    // 一个可立即写的变量验证 VAR/VAR2 映射(找不到则显式记录,不硬断言)。
    let mut writable: Vec<String> = Vec::new();
    for label in values.keys().take(64) {
        let encoded = Codec::Cp932
            .encode(label, b"test variable")
            .expect("encode variable");
        host.apply(
            "EMOTE",
            &[
                id(),
                arg("VAR", Value::Str(encoded)),
                arg("VAR2", Value::Float(0.5)),
                arg("VARNUM", Value::Int(1)),
                arg("TIME", Value::Int(0)),
            ],
        )
        .expect("EMOTE VAR");
        let after = match host
            .query("EMOTEINFO", &[id(), arg("DATA", Value::Int(1))])
            .expect("DATA after VAR")
        {
            Value::Str(bytes) => data_map(&bytes),
            other => panic!("EMOTEINFO[DATA] 应为字符串: {other:?}"),
        };
        if after.get(label).copied() == Some(500) {
            writable.push(label.clone());
        }
        if writable.len() >= 3 {
            break;
        }
    }
    println!("writable variables: {writable:?}");
    assert!(
        !writable.is_empty(),
        "官方样本应至少有一个可直接写的变量(DATA 表: {:?})",
        values.keys().take(16).collect::<Vec<_>>()
    );

    // 存读档往返:DATA 串原样回写,可写变量恢复为保存值。
    host.apply(
        "EMOTE",
        &[id(), arg("DATA", Value::Str(data_bytes.clone()))],
    )
    .expect("EMOTE DATA restore");
    let restored = match host
        .query("EMOTEINFO", &[id(), arg("DATA", Value::Int(1))])
        .expect("DATA restored")
    {
        Value::Str(bytes) => data_map(&bytes),
        other => panic!("EMOTEINFO[DATA] 应为字符串: {other:?}"),
    };
    for label in &writable {
        assert_eq!(
            restored.get(label),
            values.get(label),
            "读档后变量 `{label}` 应恢复为 {:?}",
            values.get(label)
        );
    }

    // 释放前的诊断不得含“玩家缺失”。
    let diags = host.take_diags();
    for diag in &diags {
        eprintln!("[emote-test diag] {}: {}", diag.code, diag.detail);
    }
    assert!(
        diags
            .iter()
            .all(|diag| diag.code != "rt.emote.player_missing"),
        "不应出现玩家缺失诊断: {diags:?}"
    );

    // 释放后查询按缺对象路径写 0
    host.release_missing(&BTreeSet::new());
    assert_eq!(
        host.query("EMOTEINFO", &[id(), arg("ANIMATION", Value::Int(1))])
            .expect("after release"),
        Value::Int(0)
    );
}

#[test]
fn skip_counter_is_visible_to_the_harness() {
    let _ = SKIPPED.load(Ordering::Relaxed);
}
