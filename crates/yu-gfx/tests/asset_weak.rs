//! B1 回归:单一 `TextureStore` + `SurfaceStore.provide_asset_weak` 弱引用投影。
//!
//! 预算回收后弱引用自然失效;隐藏层/再次 `CG`/`CGACT` 根合成/ONMOUSE/SAVE/LOAD
//! 像素必须保持与首次加载逐字节一致,缺资产诊断计数同口径。

mod support;

use std::cell::RefCell;
use std::rc::Rc;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, RgbaImage};
use support::*;
use yu_gfx::surface_session::SurfaceSession;
use yu_gfx::{
    Clear, GfxConfig, GfxState, ImageFormat, LayerId, SizeU32, SurfaceBase, SurfaceSource,
    TextureRef, TextureSampler, Viewport,
};
use yu_rt::event::VmEvent;
use yu_rt::value::Value;
use yu_vfs::{Codec, MemSource};

fn fixture_png() -> Vec<u8> {
    let img = RgbaImage::from_fn(2, 2, |x, y| match (x, y) {
        (0, 0) => image::Rgba([10, 20, 30, 255]),
        (1, 0) => image::Rgba([40, 50, 60, 128]),
        (0, 1) => image::Rgba([70, 80, 90, 255]),
        _ => image::Rgba([0, 0, 0, 0]),
    });
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), 2, 2, ExtendedColorType::Rgba8)
        .expect("encode fixture png");
    out
}

fn expected_pixels() -> Vec<u8> {
    vec![
        10, 20, 30, 255, 40, 50, 60, 128, 70, 80, 90, 255, 0x80, 0x80, 0x80, 0,
    ]
}

fn make_state() -> (GfxState, Rc<RefCell<SurfaceSession>>) {
    let mut source = MemSource::new(Codec::Cp932);
    source.insert(b"pic.png", fixture_png()).expect("insert pic");
    let mut config = GfxConfig::new(Viewport::new(4, 4));
    config.image_probe_order = vec![ImageFormat::Png];
    config.clear = Clear::explicit([0, 0, 0, 255]);
    let viewport = config.viewport;
    let clear = config.clear;
    let mut gfx = GfxState::new(table(), config);
    let mut tuning = yu_gfx::RenderTuning::default();
    tuning.perf_probe = true;
    let session = Rc::new(RefCell::new(SurfaceSession::with_store(
        gfx.surface_store_handle(),
        Box::new(source),
        Codec::Cp932,
        vec![ImageFormat::Png],
        tuning,
        viewport,
        clear,
        Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new())),
    )));
    gfx.set_surface_session(Rc::clone(&session));
    (gfx, session)
}

fn cg(frame: u64, id: &str, file: &str, extra: Vec<(u8, Value)>) -> VmEvent {
    let t = table();
    let mut args = vec![
        arg(&t, "CG", "ID", s(id)),
        arg(&t, "CG", "FILE", s(file)),
    ];
    for (slot, value) in extra {
        args.push(yu_rt::event::ArgValue::new(slot, value));
    }
    call(frame, "CG", args)
}

struct Probe(Rc<RefCell<SurfaceSession>>);

impl TextureSampler for Probe {
    fn size(&mut self, texture: &TextureRef) -> Option<SizeU32> {
        let tex = self.0.borrow_mut().resolve_ref_shared(texture)?;
        Some(SizeU32 {
            width: tex.width,
            height: tex.height,
        })
    }

    fn sample(&mut self, texture: &TextureRef, x: i64, y: i64) -> Option<[u8; 4]> {
        if x < 0 || y < 0 {
            return None;
        }
        let tex = self.0.borrow_mut().resolve_ref_shared(texture)?;
        if x >= i64::from(tex.width) || y >= i64::from(tex.height) {
            return None;
        }
        let at = (y as usize * tex.width as usize + x as usize) * 4;
        Some([tex.rgba[at], tex.rgba[at + 1], tex.rgba[at + 2], tex.rgba[at + 3]])
    }

    fn layer_size(&mut self, id: &LayerId) -> Option<SizeU32> {
        self.0.borrow_mut().layer_size(id)
    }

    fn sample_layer(&mut self, id: &LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        self.0.borrow_mut().sample_layer(id, x, y)
    }
}

#[test]
fn weak_asset_eviction_reload_and_diagnostics_match_single_store() {
    let t = table();
    let (mut gfx, session) = make_state();
    let expected = expected_pixels();
    let key = b"pic";

    // 1) 首次 CG[FILE]:解码一次 + 透明灰归一化;弱引用投影到 SurfaceStore。
    gfx.consume_events(&[
        frame_start(1),
        cg(1, "L", "pic", vec![]),
        frame_end(1),
    ]);
    let px_first = layer_pixels(&gfx, ":/W0/L").expect("L surface");
    assert_eq!((px_first.width, px_first.height), (2, 2));
    assert_eq!(px_first.rgba, expected);
    assert_eq!(session.borrow().asset_misses, 0);
    {
        let textures = session.borrow().textures_handle();
        assert_eq!(textures.borrow().decoded_count(), 1);
    }

    // 2) 卸载层后缓存 Arc 只有缓存唯一强引用 → 预算可淘汰;
    //    SurfaceStore 只剩死弱引用,prune 清掉键。
    gfx.consume_events(&[
        frame_start(2),
        call(2, "CGEND", vec![arg(&t, "CGEND", "ID", s("L"))]),
        frame_end(2),
    ]);
    session.borrow().store_handle().borrow_mut().reclaim();
    {
        let textures = session.borrow().textures_handle();
        textures.borrow_mut().set_budget_bytes(1);
        assert_eq!(textures.borrow().evicted_count(), 1, "超预算应回收 pic");
        assert_eq!(
            textures.borrow_mut().take_evicted_keys(),
            vec![key.to_vec()]
        );
    }
    let store = session.borrow().store_handle();
    assert!(store.borrow().asset(key).is_none(), "弱引用应随回收失效");
    store.borrow_mut().prune_asset_refs();

    // 3) 隐藏层(A=0)仍拥有自身像素;再次 CG 会从唯一 store 重新解码。
    let alpha_slot = slot(&t, "CG", "A");
    gfx.consume_events(&[
        frame_start(3),
        cg(3, "H", "pic", vec![(alpha_slot, i(0))]),
        frame_end(3),
    ]);
    let px_hidden = layer_pixels(&gfx, ":/W0/H").expect("hidden layer surface");
    assert_eq!(px_hidden.rgba, expected);
    {
        let textures = session.borrow().textures_handle();
        assert_eq!(textures.borrow().decoded_count(), 2, "回收后再次 CG 必须重新解码");
    }

    // 4) ONMOUSE 对隐藏层采样自身表面(不判断 A/E)。
    gfx.set_pointer(0, 0);
    let mut probe = Probe(Rc::clone(&session));
    let onmouse = gfx
        .query_info_with(
            "CGINFO",
            &[
                arg(&t, "CGINFO", "ID", s("H")),
                arg(&t, "CGINFO", "ONMOUSE", i(1)),
            ],
            Some(&mut probe),
        )
        .expect("CGINFO[ONMOUSE]");
    let want = i64::from(expected[0])
        | (i64::from(expected[1]) << 8)
        | (i64::from(expected[2]) << 16);
    assert_eq!(onmouse, Value::Int(want));
    // 第二像素:透明灰 alpha=0 → ONMOUSE2 == 0,RGB == 0x808080。
    let onmouse2 = gfx
        .query_info_with(
            "CGINFO",
            &[
                arg(&t, "CGINFO", "ID", s("H")),
                arg(&t, "CGINFO", "SET", i(1)),
                arg(&t, "CGINFO", "SET2", i(1)),
                arg(&t, "CGINFO", "ONMOUSE2", i(1)),
            ],
            Some(&mut probe),
        )
        .expect("CGINFO[ONMOUSE2]");
    assert_eq!(onmouse2, Value::Int(0));

    // 5) 再次 CG + CGACT[ID=":/W0/"] 根前置重算 + COPY2 合成像素。
    gfx.consume_events(&[
        frame_start(4),
        cg(4, "L", "pic", vec![]),
        cg(4, "THUMB", "", vec![
            (slot(&t, "CG", "SX"), i(4)),
            (slot(&t, "CG", "SY"), i(4)),
            (slot(&t, "CG", "E"), i(0)),
            (slot(&t, "CG", "A"), i(0)),
        ]),
        call(
            4,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s(":/W0/")),
                arg(&t, "CGACT", "ID2", s("THUMB")),
                arg(&t, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(4),
    ]);
    let px_l = layer_pixels(&gfx, ":/W0/L").expect("L re-CG surface");
    assert_eq!(px_l.rgba, expected);
    let thumb = layer_pixels(&gfx, ":/W0/THUMB").expect("CGACT THUMB surface");
    assert_eq!((thumb.width, thumb.height), (4, 4));
    assert_eq!(&thumb.rgba[0..4], &expected[0..4], "根合成像素");

    // 6) SAVE 读取当前表面 + LOAD 重新解析资产(预算回收后)像素一致。
    let layer_l = LayerId::new(b":/W0/L".to_vec());
    let saved = session
        .borrow_mut()
        .read_layer_pixels(&layer_l)
        .expect("SAVE 读层像素");
    assert_eq!(saved.rgba, expected);

    gfx.consume_events(&[
        frame_start(5),
        call(5, "CGEND", vec![arg(&t, "CGEND", "ID", s("L"))]),
        call(5, "CGEND", vec![arg(&t, "CGEND", "ID", s("H"))]),
        frame_end(5),
    ]);
    session.borrow().store_handle().borrow_mut().reclaim();
    {
        let textures = session.borrow().textures_handle();
        textures.borrow_mut().set_budget_bytes(1);
        let _ = textures.borrow_mut().take_evicted_keys();
        assert!(textures.borrow().resident_bytes() <= 1 || textures.borrow().cache_len() == 0);
    }
    assert!(store.borrow().asset(key).is_none());
    store.borrow_mut().prune_asset_refs();
    let resolved = session
        .borrow_mut()
        .ensure_asset_shared(key)
        .expect("回收后 resolve 资产");
    assert_eq!(
        resolved.rgba, expected,
        "透明灰归一化在解码进入资产缓存时原地完成一次;resolve/层装载共享同一份像素"
    );
    let loaded_layer = LayerId::new(b":/W0/LOADED".to_vec());
    session
        .borrow()
        .store_handle()
        .borrow_mut()
        .load(
            &loaded_layer,
            &SurfaceSource::Base(SurfaceBase::Asset {
                key: key.to_vec(),
                format: ImageFormat::Png,
            }),
            None,
            None,
            5,
        )
        .expect("LOAD surface");
    let loaded = layer_pixels(&gfx, ":/W0/LOADED").expect("LOAD surface");
    assert_eq!(loaded.rgba, expected);

    // 7) 缺资产诊断:asset_misses 与 TextureStore issues 同源、按键可定位。
    let misses_before = session.borrow().asset_misses;
    gfx.consume_events(&[
        frame_start(7),
        cg(7, "M", "missing", vec![]),
        frame_end(7),
    ]);
    assert_eq!(session.borrow().asset_misses, misses_before + 1);
    assert_eq!(
        session.borrow().perf_snapshot().asset_misses,
        1,
        "perf 探针口径的 miss 计数一致"
    );
    let issues = session.borrow().textures_handle().borrow().issues();
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].key, b"missing".to_vec());
    assert!(store.borrow().asset(b"missing").is_none());

    // 合法资产不新增 miss/issue(begin_frame 清本帧 issues)。
    session.borrow().textures_handle().borrow_mut().begin_frame();
    let misses_after_missing = session.borrow().asset_misses;
    gfx.consume_events(&[
        frame_start(8),
        cg(8, "OK", "pic", vec![]),
        frame_end(8),
    ]);
    assert_eq!(session.borrow().asset_misses, misses_after_missing);
    assert!(
        session
            .borrow()
            .textures_handle()
            .borrow()
            .issues()
            .is_empty(),
        "合法资产不应留下 issue"
    );
}
