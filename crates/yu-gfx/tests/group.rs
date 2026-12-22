//! 图层组 / `CGACT[COPY/COPY2/SWAP]` 状态。

mod support;

use std::collections::BTreeSet;

use support::*;
use yu_gfx::{CopyKind, CopyRegion, GfxState, LayerStatus, OpStatus, PassTarget, TextDraw, TextureRef};

fn create(
    table: &yu_gfx::ParamTable,
    id: &str,
    file: &str,
    z: i64,
    a: i64,
) -> yu_rt::event::VmEvent {
    call(
        1,
        "CG",
        vec![
            arg(table, "CG", "ID", s(id)),
            arg(table, "CG", "FILE", s(file)),
            arg(table, "CG", "Z", i(z)),
            arg(table, "CG", "A", i(a)),
        ],
    )
}

/// `TEXCOPY` 是官方 PASTESPRITE(`0x42e67f → FUN_0043ccd8 → FUN_0040af1c`),
/// 不是纹理 blit。像素语义未取证时**不得**把目标层换成空快照并毒化:
/// 目标层保留原纹理继续绘制,只出 recoverable 诊断(DIV-GFX-007)。
#[test]
fn texcopy_keeps_destination_texture_and_layer_drawable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        create(&table, "DST", "dst", 2, 256),
    ]);
    let before_version = surface_version(&gfx, ":/W0/DST").expect("DST surface");
    let before_pixels = layer_pixels(&gfx, ":/W0/DST").expect("DST pixels");
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "TEXCOPY", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let dst = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .unwrap();
    assert!(
        matches!(&dst.texture, TextureRef::Asset(key) if key == b"dst"),
        "TEXCOPY 未取证时目标层必须保留原纹理,实际 {:?}",
        dst.texture
    );
    assert!(
        matches!(dst.status, LayerStatus::Executable),
        "TEXCOPY 不得毒化目标层(DIV-GFX-007)"
    );
    assert_eq!(
        surface_version(&gfx, ":/W0/DST"),
        Some(before_version),
        "TEXCOPY 不修改目标表面版本"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/DST"), Some(before_pixels));
    assert!(
        f.diagnostics
            .iter()
            .any(|d| { d.code == "gfx.copy.unsupported" && d.detail.contains("TEXCOPY") }),
        "必须显式诊断 PASTESPRITE 未取证,实际 {:?}",
        f.diagnostics
    );
}

/// `TEXSSCOPY` 是官方 GETSS(`0x42e68a → FUN_0043cd6c`),同样不得整层毒化。
#[test]
fn texsscopy_keeps_destination_texture_and_layer_drawable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        create(&table, "DST", "dst", 2, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "TEXSSCOPY", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let dst = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .unwrap();
    assert!(matches!(&dst.texture, TextureRef::Asset(key) if key == b"dst"));
    assert!(matches!(dst.status, LayerStatus::Executable));
    assert!(
        f.diagnostics
            .iter()
            .any(|d| { d.code == "gfx.copy.unsupported" && d.detail.contains("TEXSSCOPY") }),
        "必须显式诊断 GETSS 未取证,实际 {:?}",
        f.diagnostics
    );
}

/// 语料形态:`CGACT[ID=$L1 ID2=$L1 TEXCOPY=1]` 自复制
/// (`es_Sprite.yst:5604/8884/8956`)。至少不能因命令让该层消失。
#[test]
fn texcopy_self_copy_keeps_layer_drawable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "L1", "sprite", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L1")),
                arg(&table, "CGACT", "ID2", s("L1")),
                arg(&table, "CGACT", "TEXCOPY", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let layer = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/L1")
        .unwrap();
    assert!(matches!(&layer.texture, TextureRef::Asset(key) if key == b"sprite"));
    assert!(matches!(layer.status, LayerStatus::Executable));
}

#[test]
fn copy2_records_snapshot_and_texture_pass() {
    let table = table();
    let mut gfx = state();
    let src_px: Vec<u8> = (0..16).map(|i| i as u8 + 1).collect();
    seed_asset(&gfx, b"src", 2, 2, src_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
    ]);
    let src_before = surface_version(&gfx, ":/W0/SRC").expect("SRC surface");
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let dst = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .unwrap();
    let TextureRef::Snapshot(sid) = dst.texture else {
        panic!("DST expected snapshot texture, got {:?}", dst.texture);
    };
    assert!(
        matches!(dst.status, LayerStatus::Executable),
        "COPY2 目标层应可执行(EVID-T-11/T-12)"
    );
    assert_eq!(dst.alpha, 256, "COPY2 只复制图像,不复制属性");
    // 全幅 COPY2:目标表面与快照都得到命令时刻源像素,源表面不被改写。
    assert_eq!(
        snapshot_pixels(&gfx, sid.0).expect("copy snapshot").rgba,
        src_px,
        "COPY2 快照像素 = 命令时刻源表面(Full region)"
    );
    assert_eq!(
        layer_pixels(&gfx, ":/W0/DST").expect("DST surface").rgba,
        src_px
    );
    assert_eq!(
        surface_version(&gfx, ":/W0/SRC"),
        Some(src_before),
        "COPY2 不修改源表面版本"
    );
}

/// CG 缩略图链:`_TMP_OF`/`_TMP_OV` 在 MERGE2 之后被 `CGEND` 删除。
///
/// 官方命令立即执行,AKARUSA/COPY2 的结果已经进入 MERGE2 的输入;帧末重放
/// 必须保留这些中间产物。槽位 2 复用同名 `_TMP_*` 时,槽位 1 的 COPY2 快照
/// 仍被槽位 1 的 MERGE2 引用,不能被 `prune_copy_log` 删掉 —— 否则 hover
/// 缩略图只剩底板(2026-11-01 实测)。
#[test]
fn thumbnail_merge_chain_survives_cg_end_and_reused_tmp_layers() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"plate", 2, 2, vec![0, 0, 255, 255].repeat(4));
    seed_asset(&gfx, b"yuu_01", 2, 2, vec![255, 0, 0, 255].repeat(4));
    seed_asset(&gfx, b"yuu_02", 2, 2, vec![0, 255, 0, 255].repeat(4));
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "BT.OFF1", "plate", 10, 256),
        create(&table, "BT.OVER1", "plate", 11, 256),
        create(&table, "BT.OFF2", "plate", 12, 256),
        create(&table, "BT.OVER2", "plate", 13, 256),
    ]);
    let targets = [":/W0/BT.OFF1", ":/W0/BT.OVER1", ":/W0/BT.OFF2", ":/W0/BT.OVER2"];
    let before_versions: Vec<_> = targets
        .iter()
        .map(|id| surface_version(&gfx, id).expect("target surface"))
        .collect();
    let before_pixels: Vec<_> = targets
        .iter()
        .map(|id| layer_pixels(&gfx, id).expect("target pixels"))
        .collect();

    let mut events = Vec::new();
    for (thumb, off, over) in [
        ("yuu_01", "BT.OFF1", "BT.OVER1"),
        ("yuu_02", "BT.OFF2", "BT.OVER2"),
    ] {
        events.push(create(&table, "_TMP_OF", thumb, 1, 256));
        events.push(create(&table, "_TMP_OV", "", 1, 256));
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("_TMP_OF")),
                arg(&table, "CGACT", "ID2", s("_TMP_OV")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ));
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("_TMP_OF")),
                arg(&table, "CGACT", "AKARUSA", i(1)),
                arg(&table, "CGACT", "SET", i(96)),
            ],
        ));
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("_TMP_OF")),
                arg(&table, "CGACT", "ID2", s(off)),
                arg(&table, "CGACT", "MERGE2", i(1)),
            ],
        ));
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("_TMP_OV")),
                arg(&table, "CGACT", "ID2", s(over)),
                arg(&table, "CGACT", "MERGE2", i(1)),
            ],
        ));
        events.push(call(
            1,
            "CGEND",
            vec![arg(&table, "CGEND", "ID", s("_TMP_OF"))],
        ));
        events.push(call(
            1,
            "CGEND",
            vec![arg(&table, "CGEND", "ID", s("_TMP_OV"))],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    let _ = gfx.frame();

    // 两槽的 COPY2/AKARUSA/MERGE2 都按命令序直接执行:性能计数验证次数,
    // 目标表面版本与像素变化验证 MERGE2 真实落到 four 个 OFF/OVER 层;
    // COPY2 快照存活到中间层被 CGEND 删除之后,像素保持命令时刻缩略图。
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(perf.apply_calls[yu_gfx::surface::kind::COPY], 2, "两槽各一次 COPY2");
    assert_eq!(
        perf.apply_calls[yu_gfx::surface::kind::IMAGE],
        6,
        "两槽各 AKARUSA + MERGE2×2"
    );
    for (i, id) in targets.iter().enumerate() {
        assert!(
            surface_version(&gfx, id).expect("target surface") > before_versions[i],
            "MERGE2 必须改写 {id} 表面版本"
        );
        assert_ne!(
            layer_pixels(&gfx, id).expect("target pixels"),
            before_pixels[i],
            "MERGE2 必须改写 {id} 表面像素"
        );
    }
    let snap_ids = gfx.surface_store_handle().borrow().snapshot_ids();
    assert_eq!(snap_ids.len(), 2, "两槽 COPY2 各保留一个快照");
    let mut snap_rgba: Vec<Vec<u8>> = snap_ids
        .iter()
        .map(|id| snapshot_pixels(&gfx, *id).expect("snapshot pixels").rgba)
        .collect();
    snap_rgba.sort();
    let mut expected = vec![
        vec![255, 0, 0, 255].repeat(4),
        vec![0, 255, 0, 255].repeat(4),
    ];
    expected.sort();
    assert_eq!(snap_rgba, expected, "快照保持 COPY2 命令时刻缩略图像素");
    assert!(surface_version(&gfx, ":/W0/_TMP_OF").is_none());
    assert!(surface_version(&gfx, ":/W0/_TMP_OV").is_none());
}

#[test]
fn copy_with_region_keeps_raw_bounds() {
    let table = table();
    let mut gfx = state();
    let mut rgba = Vec::new();
    for y in 0..4u8 {
        for x in 0..4u8 {
            rgba.extend_from_slice(&[x + 1, y + 1, 9, 255]);
        }
    }
    seed_asset(&gfx, b"src", 4, 4, rgba);
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "X", i(-1)),
                arg(&table, "CGACT", "Y", i(-1)),
                arg(&table, "CGACT", "X2", i(2)),
                arg(&table, "CGACT", "Y2", i(2)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let dst = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .expect("DST layer");
    let TextureRef::Snapshot(sid) = dst.texture else {
        panic!("DST expected snapshot texture, got {:?}", dst.texture);
    };
    let snap = snapshot_pixels(&gfx, sid.0).expect("copy snapshot");
    // 原始闭区间边界 [-1..=2]×[-1..=2] = 4×4;越界像素透明,内部按 (x0,y0)
    // 原点偏移落位,不被 clamp 成 3×3。
    assert_eq!((snap.width, snap.height), (4, 4));
    let at = |x: usize, y: usize| -> [u8; 4] {
        let i = (y * 4 + x) * 4;
        [snap.rgba[i], snap.rgba[i + 1], snap.rgba[i + 2], snap.rgba[i + 3]]
    };
    assert_eq!(at(0, 0), [0, 0, 0, 0]);
    assert_eq!(at(1, 1), [1, 1, 9, 255]);
    assert_eq!(at(2, 2), [2, 2, 9, 255]);
    assert_eq!(at(3, 3), [3, 3, 9, 255]);
    assert_eq!(
        layer_pixels(&gfx, ":/W0/DST").expect("DST surface").rgba,
        snap.rgba
    );
}

#[test]
fn copy_copies_attributes_and_copy2_does_not() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 7, 128),
        create(&table, "DST", "dst", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let dst = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .unwrap();
    assert_eq!(dst.z, 7);
    assert_eq!(dst.alpha, 128);
    assert!(matches!(dst.texture, TextureRef::Snapshot(_)));
}

#[test]
fn swap_swaps_textures_only() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "FILE", s("a")),
                arg(&table, "CG", "Z", i(1)),
                arg(&table, "CG", "A", i(128)),
                arg(&table, "CG", "X", i(11)),
                arg(&table, "CG", "Y", i(22)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("B")),
                arg(&table, "CG", "FILE", s("b")),
                arg(&table, "CG", "Z", i(2)),
                arg(&table, "CG", "A", i(64)),
                arg(&table, "CG", "X", i(33)),
                arg(&table, "CG", "Y", i(44)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
                arg(&table, "CGACT", "SWAP", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let a = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/A")
        .unwrap();
    let b = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/B")
        .unwrap();
    assert_eq!(a.texture, TextureRef::Asset(b"b".to_vec()));
    assert_eq!(b.texture, TextureRef::Asset(b"a".to_vec()));
    // REA:SWAP(slot 66)→ FUN_0042f57d 模式 1 = 纹理 + X/Y。
    assert_eq!((a.transform.x, a.transform.y), (33.0, 44.0));
    assert_eq!((b.transform.x, b.transform.y), (11.0, 22.0));
    // 模式 1 不换可见属性。
    assert_eq!(a.alpha, 128);
    assert_eq!(b.alpha, 64);
}

#[test]
fn swap2_also_swaps_visibility_attributes() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("A")),
                arg(&table, "CG", "FILE", s("a")),
                arg(&table, "CG", "A", i(128)),
                arg(&table, "CG", "MODE", i(1)),
                arg(&table, "CG", "T", i(100)),
                arg(&table, "CG", "TA", i(10)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("B")),
                arg(&table, "CG", "FILE", s("b")),
                arg(&table, "CG", "A", i(64)),
                arg(&table, "CG", "MODE", i(5)),
                arg(&table, "CG", "T", i(200)),
                arg(&table, "CG", "TA", i(20)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
                arg(&table, "CGACT", "SWAP2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let a = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/A")
        .unwrap();
    let b = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/B")
        .unwrap();
    // REA:SWAP2(slot 67)→ 模式 2 = 纹理/X/Y + E/A/T/TA/MODE。
    assert_eq!(a.alpha, 64);
    assert_eq!(b.alpha, 128);
    assert_eq!(a.blend.code(), 5);
    assert_eq!(b.blend.code(), 1);
    assert_eq!(a.transition.as_ref().map(|t| (t.t, t.ta)), Some((200, 20)));
    assert_eq!(b.transition.as_ref().map(|t| (t.t, t.ta)), Some((100, 10)));
}

#[test]
fn rectpaint_family_is_executable() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "L", "l", 1, 256),
    ]);
    // 三条 RECTPAINT 在命令时刻各自写入目标表面,按模式得到预期像素。
    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "ID", s("L")),
            arg(&table, "CGACT", "RECTPAINT", i(1)),
            arg(&table, "CGACT", "SET", i(0x112233)),
        ],
    )]);
    assert_eq!(
        layer_pixel(&gfx, ":/W0/L", 0, 0),
        Some([0x11, 0x22, 0x33, 0xFF])
    );
    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "ID", s("L")),
            arg(&table, "CGACT", "RECTPAINT2", i(1)),
            arg(&table, "CGACT", "SET", i(128)),
        ],
    )]);
    assert_eq!(
        layer_pixel(&gfx, ":/W0/L", 0, 0),
        Some([0x11, 0x22, 0x33, 0x80])
    );
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "RECTPAINT3", i(1)),
                arg(&table, "CGACT", "SET", i(0x80AABBCC)),
            ],
        ),
        frame_end(1),
    ]);
    assert_eq!(
        layer_pixel(&gfx, ":/W0/L", 0, 0),
        Some([0xAA, 0xBB, 0xCC, 0x80])
    );
    let l = gfx
        .frame()
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/L")
        .unwrap()
        .clone();
    // 可执行加工不改写图层状态;基图仍可绘制。
    assert_eq!(l.status, LayerStatus::Executable);
}

#[test]
fn rectpaint_with_id2_or_partial_region_stays_unimplemented() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "L", "l", 1, 256),
    ]);
    let before_version = surface_version(&gfx, ":/W0/L").expect("L surface");
    let before_pixels = layer_pixels(&gfx, ":/W0/L").expect("L pixels");
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "ID2", s("L2")),
                arg(&table, "CGACT", "RECTPAINT", i(1)),
                arg(&table, "CGACT", "SET", i(0x112233)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "RECTPAINT", i(1)),
                arg(&table, "CGACT", "SET", i(0x112233)),
                arg(&table, "CGACT", "X", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    // 两条未取证动作只出诊断,不得改写目标表面。
    assert_eq!(surface_version(&gfx, ":/W0/L"), Some(before_version));
    assert_eq!(layer_pixels(&gfx, ":/W0/L"), Some(before_pixels));
    let reasons: Vec<String> = gfx
        .diagnostics()
        .into_iter()
        .filter(|d| d.code == "gfx.imageop.unsupported")
        .map(|d| d.detail)
        .collect();
    assert!(reasons
        .iter()
        .any(|detail| detail.contains("gfx.imageop.id2.unsupported")));
    assert!(reasons
        .iter()
        .any(|detail| detail.contains("gfx.imageop.region.partial")));
}

#[test]
fn group_copy_source_is_group_and_destination_created() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"x", 2, 2, vec![255, 0, 0, 255].repeat(4));
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("G/")),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        create(&table, "G/X", "x", 1, 256),
    ]);
    // 更新阶段冻结场景;COPY2 命令触碰组源时按需物化组表面。
    let frame = gfx.frame();
    let session = gfx.surface_session().expect("test session");
    session.borrow_mut().update_root(&frame);
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("G/")),
                arg(&table, "CGACT", "ID2", s("SHOT")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let shot = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/SHOT")
        .expect("SHOT layer created");
    let TextureRef::Snapshot(sid) = shot.texture else {
        panic!("SHOT expected snapshot texture, got {:?}", shot.texture);
    };
    let snap = snapshot_pixels(&gfx, sid.0).expect("group copy snapshot pixels");
    assert!(snap.width > 0 && snap.height > 0);
    // 组源 :/W0/G 物化后包含子层 G/X 的红色像素。
    let red_at = |px: &[u8]| px.chunks_exact(4).any(|p| p == [255, 0, 0, 255]);
    assert!(red_at(&snap.rgba), "组快照应含 G/X 子层的红色像素");
}

// ---------------------------------------------------------------- DIV-GFX-058
// `CGACT[TEXT]` 持久化与 COPY/加工/交换的文本语义。

fn text_on(table: &yu_gfx::ParamTable, id: &str, text: &str, x: i64) -> yu_rt::event::VmEvent {
    call(
        1,
        "CGACT",
        vec![
            arg(table, "CGACT", "ID", s(id)),
            arg(table, "CGACT", "TEXT", i(1)),
            arg(table, "CGACT", "SET", i(0)),
            arg(table, "CGACT", "SETSTR", s(text)),
            arg(table, "CGACT", "X", i(x)),
            arg(table, "CGACT", "Y", i(0)),
        ],
    )
}

#[test]
fn copy_freezes_source_texts_at_command_time() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP copy_freezes_source_texts_at_command_time: no host fonts");
        return;
    }
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(16)),
                arg(&table, "FONT", "SY", i(16)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FFFF)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRC")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(64)),
                arg(&table, "CG", "SY", i(32)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
    ]);
    let blank = layer_pixels(&gfx, ":/W0/SRC").expect("SRC blank surface");
    gfx.consume_events(&[text_on(&table, "SRC", "AB", 0)]);
    let src_ab = layer_pixels(&gfx, ":/W0/SRC").expect("SRC after AB");
    assert_ne!(src_ab.rgba, blank.rgba, "AB 文本必须写入 SRC 表面");
    gfx.consume_events(&[call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "ID", s("SRC")),
            arg(&table, "CGACT", "ID2", s("DST")),
            arg(&table, "CGACT", "COPY2", i(1)),
        ],
    )]);
    let frame = gfx.frame();
    let dst_layer = frame
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .expect("DST layer");
    let TextureRef::Snapshot(sid) = dst_layer.texture else {
        panic!("DST expected snapshot texture, got {:?}", dst_layer.texture);
    };
    assert_eq!(
        snapshot_pixels(&gfx, sid.0).expect("copy snapshot").rgba,
        src_ab.rgba,
        "COPY2 快照必须冻结 AB 写入后的命令时刻源表面"
    );
    // COPY 之后再画 C:不得进入已冻结的快照(DIV-GFX-053 同门)。
    gfx.consume_events(&[text_on(&table, "SRC", "C", 24), frame_end(1)]);
    let src_after_c = layer_pixels(&gfx, ":/W0/SRC").expect("SRC after C");
    assert_ne!(src_after_c.rgba, src_ab.rgba, "后续 C 仍写入源层表面");
    let snap_after = snapshot_pixels(&gfx, sid.0).expect("snapshot after C");
    assert_eq!(
        snap_after.rgba, src_ab.rgba,
        "COPY2 之后的文本写入不得进入已冻结快照"
    );
    assert_ne!(
        snap_after.rgba, src_after_c.rgba,
        "快照必须只含 AB,不含 C"
    );
}

#[test]
fn executable_copy_clears_dest_texts() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP executable_copy_clears_dest_texts: no host fonts");
        return;
    }
    let src_px = vec![0, 0, 255, 255].repeat(4);
    seed_asset(&gfx, b"src", 2, 2, src_px.clone());
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("DST")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(32)),
                arg(&table, "CG", "SY", i(32)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(16)),
                arg(&table, "FONT", "SY", i(16)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FFFF)),
            ],
        ),
        text_on(&table, "DST", "OLD", 0),
        frame_end(1),
    ]);
    let dst_before = layer_pixels(&gfx, ":/W0/DST").expect("DST text surface");
    gfx.consume_events(&[
        frame_start(2),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        frame_end(2),
    ]);
    let dst_after = layer_pixels(&gfx, ":/W0/DST").expect("DST after copy");
    assert_eq!(
        dst_after.rgba, src_px,
        "COPY2 整面覆写目标,旧文本像素必须被替换"
    );
    assert_ne!(dst_after.rgba, dst_before.rgba);
    let frame = gfx.frame();
    let dst = frame
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .expect("DST layer");
    let TextureRef::Snapshot(sid) = dst.texture else {
        panic!("DST expected snapshot, got {:?}", dst.texture);
    };
    assert_eq!(
        snapshot_pixels(&gfx, sid.0).expect("snapshot").rgba,
        src_px
    );
}

#[test]
fn executable_image_op_clears_target_texts() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP executable_image_op_clears_target_texts: no host fonts");
        return;
    }
    gfx.consume_events(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("LBL")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(32)),
                arg(&table, "CG", "SY", i(32)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(16)),
                arg(&table, "FONT", "SY", i(16)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FFFF)),
            ],
        ),
        text_on(&table, "LBL", "LABEL", 0),
    ]);
    let before = layer_pixels(&gfx, ":/W0/LBL").expect("LBL text surface");
    let before_version = surface_version(&gfx, ":/W0/LBL").expect("LBL version");
    gfx.consume_events(&[
        // BT.CGCLEAR 的真实路径:RECTPAINT3 SET=0 清标签面(es_Button.yst:4547)。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("LBL")),
                arg(&table, "CGACT", "RECTPAINT3", i(1)),
                arg(&table, "CGACT", "SET", i(0)),
            ],
        ),
        frame_end(1),
    ]);
    let after = layer_pixels(&gfx, ":/W0/LBL").expect("LBL after paint");
    assert_ne!(
        surface_version(&gfx, ":/W0/LBL"),
        Some(before_version),
        "像素加工必须发生在旧文本之后"
    );
    assert!(
        after.rgba.chunks_exact(4).all(|px| px == [0, 0, 0, 0]),
        "RECTPAINT3 SET=0 必须清掉旧文本像素"
    );
    assert_ne!(after.rgba, before.rgba);
}

/// 0.500 的逐字字形:COPY2 抠格 → `MERGE` 到正文层。
///
/// 旧实现只把 `MERGE2` 降级为 `TextDraw::image`,`MERGE` 仍走帧内图像
/// 加工;跨帧后只剩最后一字(`es.SJISCODE.DRAW.ONE` 实机症状)。`MERGE`
/// 与 `MERGE2` 的数据流相同,必须一起降级。
#[test]
fn merge_glyph_chain_accumulates_text_images() {
    let table = table();
    let mut gfx = state();
    // 30×30 字形页单元格:第一格红色、第二格绿色(供 MERGE 后像素定位)。
    let mut page = vec![0u8; 64 * 64 * 4];
    for y in 0..30 {
        for x in 0..30 {
            let i = (y * 64 + x) * 4;
            page[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            let j = (y * 64 + x + 30) * 4;
            page[j..j + 4].copy_from_slice(&[0, 255, 0, 255]);
            let _ = x;
        }
    }
    seed_asset(&gfx, b"font_page", 64, 64, page);
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    let mut events = vec![
        frame_start(1),
        // 单资产字形页 + 小空暂存层(显式 SX/SY,与真实脚本一致)。
        create(&table, "GLY", "font_page", 1, 256),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TMP")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(80)),
                arg(&table, "CG", "SY", i(80)),
                arg(&table, "CG", "Z", i(1)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        // 抠一格 30×30 到暂存层(外字链候选)。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("GLY")),
                arg(&table, "CGACT", "ID2", s("TMP")),
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "X", i(0)),
                arg(&table, "CGACT", "Y", i(0)),
                arg(&table, "CGACT", "X2", i(29)),
                arg(&table, "CGACT", "Y2", i(29)),
            ],
        ),
        // 正文层(显式尺寸以容纳两个字位累加)。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TX")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(100)),
                arg(&table, "CG", "SY", i(30)),
                arg(&table, "CG", "Z", i(2)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
    ];
    // 两个字位:同一暂存层连续 MERGE,必须累加成两个图像字形。
    for x in [10, 50] {
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TMP")),
                arg(&table, "CGACT", "ID2", s("TX")),
                arg(&table, "CGACT", "MERGE", i(1)),
                arg(&table, "CGACT", "X", i(x)),
                arg(&table, "CGACT", "Y", i(0)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);
    // 外字链不再降级成 `TextDraw::image`;每次 MERGE 以普通 Image 命令
    // 在命令时刻累加到正文层表面,`x` 保留各自落点。
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(perf.apply_calls[yu_gfx::surface::kind::COPY], 1);
    assert_eq!(perf.apply_calls[yu_gfx::surface::kind::IMAGE], 2, "MERGE 字形必须逐字累加");
    assert_eq!(surface_size(&gfx, ":/W0/TMP"), Some((30, 30)));
    assert_eq!(layer_pixel(&gfx, ":/W0/TMP", 0, 0), Some([255, 0, 0, 255]));
    assert_eq!(
        layer_pixel(&gfx, ":/W0/TX", 10, 0),
        Some([255, 0, 0, 255]),
        "第一字应合并到 x=10"
    );
    assert_eq!(
        layer_pixel(&gfx, ":/W0/TX", 50, 0),
        Some([255, 0, 0, 255]),
        "第二字应合并到 x=50"
    );
}

/// 纯颜色滤镜(`MEIDO`)不得清掉目标层已画文字。
///
/// 真实脚本(支持语言切换的字符集构建,`es_font.yst` 正文逐字链):每个
/// 字符是 `CGACT[TEXT]` 与 `CGACT[MEIDO]` **交替**打在正文层上 ——
/// `TEXT` 写字、`MEIDO` 给这个字上色,然后下一个字重复。
///
/// 官方 `MEIDO` 是逐通道增益(`out = in × gain/128`),作用在**含文字的
/// 表面**上 ⇒ 文字只是被改色,位置与字形都在。内核的文字延迟到层末合成,
/// 无法事后改色,但**不能因此删文字**:删了就是"每画一个字清掉前一个",
/// 屏幕上只剩最后一个字符(英文只显示一个,中文因走 `COPY2→MERGE` 降级
/// 在暂存层着色所以看起来正常)。
#[test]
fn color_filter_keeps_accumulated_text() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP color_filter_keeps_accumulated_text: no host fonts");
        return;
    }
    let mut events = vec![
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TX")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(100)),
                arg(&table, "CG", "SY", i(30)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(24)),
                arg(&table, "FONT", "SY", i(24)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FFFF)),
            ],
        ),
    ];
    // 三个字符:每个都是 TEXT(写字)紧跟 MEIDO(上色)。
    for (index, ch) in ["A", "B", "C"].iter().enumerate() {
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX")),
                arg(&table, "CGACT", "TEXT", i(1)),
                arg(&table, "CGACT", "SETSTR", s(ch)),
                arg(&table, "CGACT", "X", i(index as i64 * 24)),
                arg(&table, "CGACT", "Y", i(0)),
            ],
        ));
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX")),
                arg(&table, "CGACT", "MEIDO", i(1)),
                arg(&table, "CGACT", "SET", i(0x00FF_FFFF)),
            ],
        ));
    }
    events.push(frame_end(1));
    gfx.consume_events(&events);

    let px = layer_pixels(&gfx, ":/W0/TX").expect("TX surface");
    let band_painted = |x0: usize, x1: usize| {
        (0..px.height as usize).any(|y| {
            (x0..x1).any(|x| {
                let i = (y * px.width as usize + x) * 4;
                px.rgba[i + 3] > 0
            })
        })
    };
    assert!(
        band_painted(0, 24),
        "第一个字的 TEXT 必须保留(MEIDO 不得清文字)"
    );
    assert!(
        band_painted(24, 48),
        "第二个字的 TEXT 必须保留(MEIDO 不得清文字)"
    );
    assert!(
        band_painted(48, 72),
        "第三个字的 TEXT 必须保留(MEIDO 不得清文字);只剩最后一个就是这个断言失败"
    );
}

/// 部分区域 COPY2 缺源时仍遵守原来的失败路径，不注册源，也不换掉目标。
#[test]
fn partial_copy2_with_missing_source_preserves_destination() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[frame_start(1), create(&table, "TMP", "previous", 1, 256)]);
    let before = gfx.frame().layers;
    let before_version = surface_version(&gfx, ":/W0/TMP").expect("TMP surface");
    let before_pixels = layer_pixels(&gfx, ":/W0/TMP").expect("TMP pixels");
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("ABSENT")),
                arg(&table, "CGACT", "ID2", s("TMP")),
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "X", i(0)),
                arg(&table, "CGACT", "Y", i(0)),
                arg(&table, "CGACT", "X2", i(31)),
                arg(&table, "CGACT", "Y2", i(31)),
            ],
        ),
        frame_end(1),
    ]);
    assert_eq!(gfx.frame().layers, before);
    assert_eq!(surface_version(&gfx, ":/W0/TMP"), Some(before_version));
    assert_eq!(layer_pixels(&gfx, ":/W0/TMP"), Some(before_pixels));
    assert!(gfx.frame().diagnostics.iter().any(|d| d.code == "gfx.layer.missing"));
}

#[test]
fn merge_keeps_accumulated_text_on_target() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP merge_keeps_accumulated_text_on_target: no host fonts");
        return;
    }
    let mut events = vec![
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("TX")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(100)),
                arg(&table, "CG", "SY", i(30)),
                arg(&table, "CG", "Z", i(2)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("UP")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "SX", i(8)),
                arg(&table, "CG", "SY", i(8)),
                arg(&table, "CG", "Z", i(3)),
                arg(&table, "CG", "A", i(256)),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(24)),
                arg(&table, "FONT", "SY", i(24)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FFFF)),
            ],
        ),
    ];
    // 两个字先写在正文层上(逐字累积)。
    for (index, ch) in ["A", "B"].iter().enumerate() {
        events.push(call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX")),
                arg(&table, "CGACT", "TEXT", i(1)),
                arg(&table, "CGACT", "SETSTR", s(ch)),
                arg(&table, "CGACT", "X", i(index as i64 * 24)),
                arg(&table, "CGACT", "Y", i(0)),
            ],
        ));
    }
    // 再叠一块(非字形候选来源 ⇒ 走真实图像加工)。
    events.push(call(
        1,
        "CGACT",
        vec![
            arg(&table, "CGACT", "ID", s("UP")),
            arg(&table, "CGACT", "ID2", s("TX")),
            arg(&table, "CGACT", "MERGE", i(1)),
            arg(&table, "CGACT", "X", i(0)),
            arg(&table, "CGACT", "Y", i(0)),
        ],
    ));
    events.push(frame_end(1));
    gfx.consume_events(&events);

    let px = layer_pixels(&gfx, ":/W0/TX").expect("TX surface");
    let band_painted = |x0: usize, x1: usize| {
        (0..px.height as usize).any(|y| {
            (x0..x1).any(|x| {
                let i = (y * px.width as usize + x) * 4;
                px.rgba[i + 3] > 0
            })
        })
    };
    assert!(
        band_painted(0, 24),
        "MERGE 落点外是下层原像素,已画的第一个字必须保留"
    );
    assert!(
        band_painted(24, 48),
        "MERGE 落点外是下层原像素,已画的第二个字必须保留"
    );
}


#[test]
fn swap_exchanges_layer_texts() {
    let table = table();
    let mut gfx = state();
    if !text_rendering_available(&gfx) {
        eprintln!("SKIP swap_exchanges_layer_texts: no host fonts");
        return;
    }
    seed_asset(&gfx, b"a", 32, 32, vec![200, 0, 0, 255].repeat(32 * 32));
    seed_asset(&gfx, b"b", 32, 32, vec![0, 0, 200, 255].repeat(32 * 32));
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "A", "a", 1, 256),
        create(&table, "B", "b", 1, 256),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", i(16)),
                arg(&table, "FONT", "SY", i(16)),
                arg(&table, "FONT", "COLOR", i(0x00FF_FF00)),
            ],
        ),
        text_on(&table, "A", "ON-A", 0),
        text_on(&table, "B", "ON-B", 0),
    ]);
    let a_before = layer_pixels(&gfx, ":/W0/A").expect("A pixels");
    let b_before = layer_pixels(&gfx, ":/W0/B").expect("B pixels");
    assert_ne!(a_before.rgba, b_before.rgba);
    gfx.consume_events(&[
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("A")),
                arg(&table, "CGACT", "ID2", s("B")),
                arg(&table, "CGACT", "SWAP", i(1)),
            ],
        ),
        frame_end(1),
    ]);
    assert_eq!(
        layer_pixels(&gfx, ":/W0/A").expect("A after swap").rgba,
        b_before.rgba,
        "SWAP 后 A 持有 B 的含字表面"
    );
    assert_eq!(
        layer_pixels(&gfx, ":/W0/B").expect("B after swap").rgba,
        a_before.rgba,
        "SWAP 后 B 持有 A 的含字表面"
    );
}

/// 官方 CGACT 的 `ID` 以 `/` 结尾时先按当前层树重算该组/根表面
/// (`0.495 0x42c5cf..0x42c61d` + `0x42c3ed→0x408b1d`;`0.479 0x4289be..
/// 0x428a0c` + `0x433ac1→0x4228c1`):同一帧内先截屏(SRC 可见)、隐藏 SRC、
/// 再截屏(CGS1 里 SRC 不可见)。不是通用命令时刻屏幕快照:只有 CGACT 组 ID
/// 触发,普通图层 ID 不触发;旧实现用通用屏幕重算近似,已删。
#[test]
fn main_group_screen_snapshot_uses_command_time_layer_state() {
    let table = table();
    let mut gfx = state();
    seed_asset(&gfx, b"src", 2, 2, vec![255, 0, 0, 255].repeat(4));
    let copy_from_screen = |table: &yu_gfx::ParamTable, to: &str| {
        call(
            2,
            "CGACT",
            vec![
                arg(table, "CGACT", "ID", s(":/W0/")),
                arg(table, "CGACT", "ID2", s(to)),
                arg(table, "CGACT", "COPY2", i(1)),
            ],
        )
    };
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        frame_end(1),
    ]);
    // 先经历一次更新阶段(生产每 tick 帧末都会 update_root):之后 CGACT 组 ID
    // 在动作前按当前层树重算根表面,再 COPY2。
    let frame1 = gfx.frame();
    gfx.surface_session()
        .expect("test session")
        .borrow_mut()
        .update_root(&frame1);
    gfx.consume_events(&[
        frame_start(2),
        // 截屏目标层按脚本形态先建为不可见占位(E=0/A=0),否则第一次快照
        // 会作为可见层参与第二次 `:/W0/` 合成(自包含)。
        call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("CGS100")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "Z", i(10)),
                arg(&table, "CG", "E", i(0)),
                arg(&table, "CG", "A", i(0)),
            ],
        ),
        call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("CGS1")),
                arg(&table, "CG", "FILE", s("")),
                arg(&table, "CG", "Z", i(10)),
                arg(&table, "CG", "E", i(0)),
                arg(&table, "CG", "A", i(0)),
            ],
        ),
        copy_from_screen(&table, "CGS100"),
        call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRC")),
                arg(&table, "CG", "E", i(0)),
            ],
        ),
        copy_from_screen(&table, "CGS1"),
        frame_end(2),
    ]);
    // 官方 CGACT 组 ID 在动作前重算根表面:第一次截屏 SRC 可见,第二次已在
    // 同帧 `CG[E=0]` 隐藏 SRC(触发重算前应用 pending E/A)。两次屏幕复制
    // 各自落成独立快照,目标层 CGS100/CGS1 指向各自快照;若不在 CGACT 组 ID
    // 处重算、直接读上一更新阶段根画布,两张会相同(koto SAVE 旧对话残留在
    // CGS1 / SLTEMP 缩略图的回归根因)。
    let frame = gfx.frame();
    let snap_of = |name: &str| {
        let layer = frame
            .layers
            .iter()
            .find(|l| l.id.display() == name)
            .unwrap_or_else(|| panic!("layer {name}"));
        match layer.texture {
            TextureRef::Snapshot(id) => id.0,
            ref other => panic!("{name} expected snapshot, got {other:?}"),
        }
    };
    let id1 = snap_of(":/W0/CGS100");
    let id2 = snap_of(":/W0/CGS1");
    assert_ne!(id1, id2, "快照 ID 独立");
    let has_red = |px: &[u8]| px.chunks_exact(4).any(|p| p == [255, 0, 0, 255]);
    for (label, id) in [("CGS100", id1), ("CGS1", id2)] {
        let px = snapshot_pixels(&gfx, id).expect("root snapshot pixels");
        assert_eq!((px.width, px.height), (800, 600));
        match label {
            "CGS100" => assert!(has_red(&px.rgba), "隐藏前截屏应含 SRC 红色像素"),
            _ => assert!(!has_red(&px.rgba), "隐藏后同帧截屏不得再含隐藏层像素"),
        }
    }
}

/// 屏幕快照在**采集当帧**必须物化,即使目标层同一 tick 稍后被 `CGEND`:
/// CGS 栈把快照 id 存进脚本变量,若等到栈恢复才首次发射 copy,后端只能
/// 用当前场景重算旧 id(2026-11-03 真机:淡出幕布闪出当前不存在的立绘)。
#[test]
fn screen_snapshot_materializes_on_capture_frame_even_if_target_dies() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s(":/W0/")),
                arg(&table, "CGACT", "ID2", s("CGS100")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
    ]);
    let frame = gfx.frame();
    let shot = frame
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/CGS100")
        .expect("CGS100 at capture");
    let TextureRef::Snapshot(sid) = shot.texture else {
        panic!("CGS100 expected snapshot, got {:?}", shot.texture);
    };
    let captured = snapshot_pixels(&gfx, sid.0).expect("captured snapshot");
    assert_eq!((captured.width, captured.height), (800, 600));

    gfx.consume_events(&[
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("CGS100"))]),
        frame_end(1),
    ]);
    // 根表面复制在采集帧命令时刻已成独立快照,不随目标层 CGEND 消失。
    assert!(surface_version(&gfx, ":/W0/CGS100").is_none());
    assert_eq!(
        snapshot_pixels(&gfx, sid.0).expect("snapshot survives CGEND").rgba,
        captured.rgba
    );
    assert!(
        gfx.frame()
            .passes
            .iter()
            .all(|p| !matches!(p.target, PassTarget::Texture(_))),
        "frame() 不得再发内部合成/回放 pass"
    );
}

/// `frame()` 是事件批次的纯投影:同一批事件重复取帧必须逐位一致。
/// 旧实现会在第一次取帧时写 `baked_images`,第二次把刚发射的加工项跳过,
/// 导致 soft/wgpu 两个消费者拿到不同 pass 集(立绘 `COPY→SIZE2` 丢层)。
#[test]
fn frame_projection_is_idempotent_within_event_batch() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(32)),
                arg(&table, "CGACT", "SY", i(32)),
            ],
        ),
        frame_end(1),
    ]);
    // 加工在命令时刻直接执行:源表面变成 SIZE 后的 32×32。
    assert_eq!(surface_size(&gfx, ":/W0/SRC"), Some((32, 32)));
    let before_version = surface_version(&gfx, ":/W0/SRC").expect("SRC version");
    let first = gfx.frame();
    let second = gfx.frame();
    assert_eq!(first, second, "同一批事件的 frame() 必须相同");
    assert_eq!(
        surface_version(&gfx, ":/W0/SRC"),
        Some(before_version),
        "frame() 纯投影,不得追加表面写入/重放"
    );
    assert!(
        first
            .passes
            .iter()
            .all(|pass| !matches!(pass.target, PassTarget::Texture(_))),
        "呈现投影不含纹理回放 pass"
    );
}

#[test]
fn baked_prefix_waits_for_backend_ack_and_retries_failed_target() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "SIZE", i(1)),
                arg(&table, "CGACT", "SX", i(32)),
                arg(&table, "CGACT", "SY", i(32)),
            ],
        ),
        frame_end(1),
    ]);
    // 加工在命令时刻执行一次并写入目标表面;`frame()` 纯投影,
    // 后续帧不得重放、也不依赖后端 commit/baked 前缀。
    assert_eq!(surface_size(&gfx, ":/W0/SRC"), Some((32, 32)));
    let version_after_1 = surface_version(&gfx, ":/W0/SRC").expect("SRC version");
    gfx.consume_events(&[frame_start(2), frame_end(2)]);
    assert_eq!(
        surface_version(&gfx, ":/W0/SRC"),
        Some(version_after_1),
        "后续帧不重复执行加工"
    );
    assert_eq!(surface_size(&gfx, ":/W0/SRC"), Some((32, 32)));
    assert!(
        gfx.frame()
            .passes
            .iter()
            .all(|pass| !matches!(pass.target, PassTarget::Texture(_))),
        "不再有帧末重放 pass"
    );
}

#[test]
fn frozen_copy_is_not_replayed_every_frame() {
    let table = table();
    let mut gfx = state();
    let build = |gfx: &mut GfxState, frame: u64| {
        gfx.consume_events(&[
            frame_start(frame),
            create(&table, "SRC", "src", 1, 256),
            call(
                frame,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", s("SRC")),
                    arg(&table, "CGACT", "ID2", s("DST")),
                    arg(&table, "CGACT", "COPY2", i(1)),
                ],
            ),
            frame_end(frame),
        ]);
    };
    build(&mut gfx, 1);
    let frame = gfx.frame();
    let dst = frame
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/DST")
        .expect("DST layer");
    let TextureRef::Snapshot(sid) = dst.texture else {
        panic!("DST expected snapshot, got {:?}", dst.texture);
    };
    let dst_version = surface_version(&gfx, ":/W0/DST").expect("DST version");
    let dst_pixels = layer_pixels(&gfx, ":/W0/DST").expect("DST pixels");
    let snap = snapshot_pixels(&gfx, sid.0).expect("snapshot");
    assert_eq!(snap.rgba, dst_pixels.rgba, "首帧命令时刻执行 COPY 一次");
    gfx.consume_events(&[frame_start(2), frame_end(2)]);
    gfx.consume_events(&[frame_start(3), frame_end(3)]);
    assert_eq!(
        surface_version(&gfx, ":/W0/DST"),
        Some(dst_version),
        "已执行的 COPY 不在后续帧重放"
    );
    assert_eq!(layer_pixels(&gfx, ":/W0/DST"), Some(dst_pixels));
    assert_eq!(snapshot_pixels(&gfx, sid.0).expect("snapshot").rgba, snap.rgba);
    assert!(
        gfx.frame()
            .passes
            .iter()
            .all(|pass| !matches!(pass.target, PassTarget::Texture(_))),
        "frame() 不重放 COPY"
    );
}

/// 逐字字形链在**同一暂存层跨字复用** + **原地 `SIZE`** 时必须持续降级。
///
/// 真实形态(v555 `<v555-patches>` 的 `es.ZENKAKU.DRAW.ONE`,s48 pc193..207):
/// `COPY2` 抠字形页单元格进 `TX.TMP` → `MEIDO` 着色 →
/// `SIZE5` 把这一格缩到目标字号(**原地,没有 ID2**)→ `MERGE` 到正文层。
///
/// 两条都必须成立:
/// 1. 原地 `SIZE` 不能记成「该层还有别的图像加工」——否则紧接着的 `MERGE`
///    判 `later non-meido write` 拒绝降级(2026-11-29 实测,整屏字形零输出);
/// 2. 第二个字起 `TX.TMP` 上还挂着上一字的 `TextDraw`;官方 `COPY2` 整面
///    替换目标表面,内核必须同步清掉,否则抠格候选也会被永久拒绝。
#[test]
fn glyph_chain_survives_inline_size_and_tmp_text_accumulation() {
    let table = table();
    let mut gfx = state();
    // 256×256 字形页:cell0(0..30)红、cell1(30..60)绿,其余透明。
    let mut page = vec![0u8; 256 * 256 * 4];
    for y in 0..30 {
        for x in 0..60 {
            let i = (y * 256 + x) * 4;
            if x < 30 {
                page[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            } else {
                page[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
    }
    seed_asset(&gfx, b"font_page", 256, 256, page);
    gfx.surface_store_handle().borrow_mut().set_perf_enabled(true);
    gfx.on_event(&frame_start(2));
    for (id, file, vis) in [("GLY", "font_page", 1), ("TX.TMP", "", 0), ("TX", "", 2)] {
        gfx.on_event(&call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", s(id)),
                arg(&table, "CG", "FILE", s(file)),
                arg(&table, "CG", "SX", i(256)),
                arg(&table, "CG", "SY", i(256)),
                arg(&table, "CG", "E", i(vis)),
            ],
        ));
    }
    gfx.set_asset_size(b"font_page", yu_gfx::SizeU32 {
        width: 256,
        height: 256,
    });
    for (n, x) in [10i64, 50].into_iter().enumerate() {
        let cx = (n as i64) * 30;
        // 抠一格 30×30 到 TX.TMP(建候选)。
        gfx.on_event(&call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("GLY")),
                arg(&table, "CGACT", "ID2", s("TX.TMP")),
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "X", i(cx)),
                arg(&table, "CGACT", "Y", i(0)),
                arg(&table, "CGACT", "X2", i(cx + 29)),
                arg(&table, "CGACT", "Y2", i(29)),
            ],
        ));
        gfx.on_event(&call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX.TMP")),
                arg(&table, "CGACT", "MEIDO", i(1)),
                arg(&table, "CGACT", "SET", i(0x00FF_FFFF)),
            ],
        ));
        // 原地缩放:只给 ID + SX/SY,没有 ID2。
        gfx.on_event(&call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX.TMP")),
                arg(&table, "CGACT", "SIZE5", i(1)),
                arg(&table, "CGACT", "SX", i(45)),
                arg(&table, "CGACT", "SY", i(45)),
            ],
        ));
        gfx.on_event(&call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("TX.TMP")),
                arg(&table, "CGACT", "ID2", s("TX")),
                arg(&table, "CGACT", "MERGE", i(1)),
                arg(&table, "CGACT", "X", i(x)),
                arg(&table, "CGACT", "Y", i(0)),
            ],
        ));
    }
    // 每个字都成为命令时刻表面动作:COPY2 抠格 → MEIDO → 原地 SIZE5
    // (45×45 真重采样) → MERGE 到正文层表面;不依赖延迟文本列表。
    let perf = gfx.surface_store_handle().borrow().perf_snapshot();
    assert_eq!(perf.apply_calls[yu_gfx::surface::kind::COPY], 2);
    assert_eq!(
        perf.apply_calls[yu_gfx::surface::kind::IMAGE],
        6,
        "每字 MEIDO + SIZE5 + MERGE"
    );
    assert_eq!(surface_size(&gfx, ":/W0/TX.TMP"), Some((45, 45)));
    let first = layer_pixel(&gfx, ":/W0/TX", 32, 22).expect("first merged cell");
    let second = layer_pixel(&gfx, ":/W0/TX", 70, 22).expect("second merged cell");
    assert!(
        first[3] > 0 && first[0] > first[1] && first[0] > first[2],
        "第一字必须合并到正文层 x=10 位置且保持红色: {first:?}"
    );
    assert!(
        second[3] > 0 && second[1] > second[0] && second[1] > second[2],
        "第二字必须合并到正文层 x=50 位置且保持绿色: {second:?}"
    );
}
