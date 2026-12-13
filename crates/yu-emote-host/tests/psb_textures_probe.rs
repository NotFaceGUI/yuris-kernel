//! 探针:官方样本的纹理页是否含彩色像素(v4/v2 解码路径的基本自证)。
//! 缺样本/缺 key 时显式 SKIP。

use std::path::{Path, PathBuf};

use yu_emote::{EmotePlayer, EmotePlayerOptions, SericaEmote};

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

#[test]
fn psb_texture_pages_are_colored() {
    let Some(path) = sample_path() else {
        println!("SKIP psb_texture_pages_are_colored: 缺样本");
        return;
    };
    let Some(key) = sample_key() else {
        println!("SKIP psb_texture_pages_are_colored: 缺 YURIS_EMOTE_KEY");
        return;
    };
    let bytes = std::fs::read(&path).expect("read psb");
    let emote = SericaEmote::from_bytes(&bytes, Some(key)).expect("parse psb");
    println!("screen={:?}", emote.screen_size());
    let player = EmotePlayer::new(
        emote,
        EmotePlayerOptions {
            canvas: [800, 600],
            ..EmotePlayerOptions::default()
        },
    )
    .expect("player");
    let pages = player.textures().expect("textures");
    assert!(!pages.is_empty(), "样本应至少有一页纹理");
    let mut total_opaque = 0usize;
    let mut total_colored = 0usize;
    for (id, page) in pages {
        let mut opaque = 0usize;
        let mut colored = 0usize;
        let mut sample = None;
        for px in page.rgba8.chunks_exact(4) {
            if px[3] > 0 {
                opaque += 1;
                if px[0].abs_diff(px[1]) > 6 || px[1].abs_diff(px[2]) > 6 {
                    colored += 1;
                }
                if sample.is_none() && px[3] > 128 {
                    sample = Some([px[0], px[1], px[2], px[3]]);
                }
            }
        }
        println!(
            "page {id}: {}x{} opaque={opaque} colored={colored} sample={sample:?}",
            page.width, page.height
        );
        total_opaque += opaque;
        total_colored += colored;
    }
    assert!(total_opaque > 0, "纹理页应含不透明像素");
    assert!(total_colored > 0, "纹理页应含彩色像素");
}
