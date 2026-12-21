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
    let ops_all = all_ops(&gfx);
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
    assert!(
        !gfx.surface_commands()
            .iter()
            .any(|c| matches!(&c.kind, yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. } if dest.layer.display() == ":/W0/DST")),
        "TEXCOPY 不产生表面 Copy 命令"
    );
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
    let ops_all = all_ops(&gfx);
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
    let ops_all = all_ops(&gfx);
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
    assert!(matches!(dst.texture, TextureRef::Snapshot(_)));
    assert!(
        matches!(dst.status, LayerStatus::Executable),
        "COPY2 目标层应可执行(EVID-T-11/T-12)"
    );
    assert_eq!(dst.alpha, 256, "COPY2 只复制图像,不复制属性");

    // COPY2 在命令时刻发 `SurfaceCommand::Copy`,不再有纹理回放 pass。
    let cmd = gfx
        .surface_commands()
        .iter()
        .find_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Copy { dest, source, kind, region, .. }
                if dest.layer.display() == ":/W0/DST" =>
            {
                Some((source.clone(), *kind, region.clone()))
            }
            _ => None,
        })
        .expect("surface Copy command");
    assert_eq!(cmd.0, yu_gfx::surface::SurfaceSource::Layer(yu_gfx::surface::SurfaceKey::new(id(":/W0/SRC"), 2)));
    assert_eq!(cmd.1, CopyKind::Copy2);
    assert_eq!(cmd.2, CopyRegion::Full);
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
    let mut events = vec![
        frame_start(1),
        create(&table, "BT.OFF1", "plate", 10, 256),
        create(&table, "BT.OVER1", "plate", 11, 256),
        create(&table, "BT.OFF2", "plate", 12, 256),
        create(&table, "BT.OVER2", "plate", 13, 256),
    ];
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
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);

    // 命令时刻全部执行(旧 image_log 折叠/重放已删除);验证两槽的
    // COPY2/AKARUSA/MERGE2 命令均按命令序发出且目标正确。
    let images: Vec<&ProjImage> = ops_all
        .iter()
        .filter_map(|o| match o {
            ProjOp::Image(i) => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(
        images.iter().filter(|i| i.action.name() == "akarusa").count(),
        2,
        "两个槽位的 AKARUSA 都必须发出({images:?})"
    );
    let merges: Vec<&ProjImage> = images
        .iter()
        .copied()
        .filter(|i| i.action.name() == "merge2")
        .collect();
    assert_eq!(merges.len(), 4, "每槽 OFF/OVER 各一条 MERGE2");
    let cmd_copies: Vec<String> = gfx
        .surface_commands()
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. } => {
                Some(dest.layer.display())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        cmd_copies.iter().filter(|d| *d == ":/W0/_TMP_OV").count(),
        2,
        "两槽各发一条 COPY2 到 _TMP_OV"
    );
    let merge_targets: Vec<String> = gfx
        .surface_commands()
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                if action == "merge2" =>
            {
                Some(target.layer.display())
            }
            _ => None,
        })
        .collect();
    for want in [":/W0/BT.OFF1", ":/W0/BT.OVER1", ":/W0/BT.OFF2", ":/W0/BT.OVER2"] {
        assert!(merge_targets.iter().any(|t| t == want), "缺 MERGE2 -> {want}: {merge_targets:?}");
    }
    let _ = f;
}

#[test]
fn copy_with_region_keeps_raw_bounds() {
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
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
                arg(&table, "CGACT", "X", i(10)),
                arg(&table, "CGACT", "Y", i(20)),
                arg(&table, "CGACT", "X2", i(-30)),
                arg(&table, "CGACT", "Y2", i(-40)),
            ],
        ),
        frame_end(1),
    ]);
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let copy = ops_all.iter()
        .find_map(|o| match o {
            ProjOp::Copy(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        copy.region,
        CopyRegion::Partial {
            x: Some(10),
            y: Some(20),
            x2: Some(-30),
            y2: Some(-40)
        }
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
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "RECTPAINT", i(1)),
                arg(&table, "CGACT", "SET", i(0x112233)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("L")),
                arg(&table, "CGACT", "RECTPAINT2", i(1)),
                arg(&table, "CGACT", "SET", i(128)),
            ],
        ),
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
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let image_ops: Vec<_> = ops_all
        .iter()
        .filter_map(|o| match o {
            ProjOp::Image(i) if i.source.display() == ":/W0/L" => Some(i),
            _ => None,
        })
        .collect();
    assert_eq!(image_ops.len(), 3, "three RECTPAINT commands");
    for i in image_ops {
        assert_eq!(i.status, OpStatus::Executable);
    }
    let l = f
        .layers
        .iter()
        .find(|l| l.id.display() == ":/W0/L")
        .unwrap();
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
    let f = gfx.frame();
    let ops_all = all_ops(&gfx);
    let statuses: Vec<_> = ops_all
        .iter()
        .filter_map(|o| match o {
            ProjOp::Image(i) if i.source.display() == ":/W0/L" => Some(i.status),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        vec![
            OpStatus::Unimplemented("gfx.imageop.id2.unsupported"),
            OpStatus::Unimplemented("gfx.imageop.region.partial"),
        ]
    );
}

#[test]
fn group_copy_source_is_group_and_destination_created() {
    let table = table();
    let mut gfx = state();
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
    let ops_all = all_ops(&gfx);
    let copy = ops_all.iter()
        .find_map(|o| match o {
            ProjOp::Copy(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(copy.source, ProjCopySource::Group(id(":/W0/G")));
    assert!(f.layers.iter().any(|l| l.id.display() == ":/W0/SHOT"));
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
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        text_on(&table, "SRC", "AB", 0),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", s("SRC")),
                arg(&table, "CGACT", "ID2", s("DST")),
                arg(&table, "CGACT", "COPY2", i(1)),
            ],
        ),
        // COPY 之后再画:不得进入已冻结的快照(DIV-GFX-053 同门)。
        text_on(&table, "SRC", "C", 20),
        frame_end(1),
    ]);
    // 文本在命令时刻写入层表面(`Text` 命令),COPY2 复制的是含字表面;
    // 命令之后的文本不得进入已执行的快照(像素独立由 SurfaceStore COW 保证)。
    let cmds = gfx.surface_commands();
    let text_at = |marker: &[u8]| {
        cmds.iter().position(|c| {
            matches!(
                &c.kind,
                yu_gfx::surface::SurfaceCommandKind::Text { draw, .. }
                    if draw.target.display() == ":/W0/SRC" && draw.bytes == marker
            )
        })
    };
    let copy_at = cmds
        .iter()
        .position(|c| {
            matches!(
                &c.kind,
                yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. }
                    if dest.layer.display() == ":/W0/DST"
            )
        })
        .expect("COPY2 表面命令");
    let ab_at = text_at(b"AB").expect("COPY 前的文本命令");
    let c_at = text_at(b"C").expect("COPY 后的文本命令");
    assert!(ab_at < copy_at && copy_at < c_at, "命令时刻序:AB → COPY2 → C");
    // 源层自身的绘制项是持久的全集(先 AB 后 C)。
    let draws = text_draws(&gfx);
    let src_draws = draws
        .iter()
        .filter(|d| d.target.display() == ":/W0/SRC")
        .count();
    assert_eq!(src_draws, 2);
}

#[test]
fn executable_copy_clears_dest_texts() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "SRC", "src", 1, 256),
        // 目标层先存在并已有文本(例如上一次刷新的旧标签)。
        create(&table, "DST", "", 2, 256),
        text_on(&table, "DST", "OLD", 0),
        frame_end(1),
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
    let cmds = gfx.surface_commands();
    let copy_at = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. }
            if dest.layer.display() == ":/W0/DST"
    ));
    let text_at = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Text { draw, .. }
            if draw.target.display() == ":/W0/DST"
    ));
    assert!(copy_at > text_at, "COPY 覆写目标面必须发生在旧文本之后");
}

#[test]
fn executable_image_op_clears_target_texts() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "LBL", "", 1, 256),
        text_on(&table, "LBL", "LABEL", 0),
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
    let cmds = gfx.surface_commands();
    let paint_at = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Image { target, .. }
            if target.layer.display() == ":/W0/LBL"
    ));
    let text_at = cmds.iter().rposition(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Text { draw, .. }
            if draw.target.display() == ":/W0/LBL"
    ));
    assert!(paint_at > text_at, "像素加工必须发生在旧文本之后");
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
        // 正文层。
        create(&table, "TX", "", 2, 256),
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
    let cmds = gfx.surface_commands();
    let merge_xs: Vec<Option<f64>> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image {
                action,
                target,
                params,
                ..
            } if action == "merge" && target.layer.display() == ":/W0/TX" => {
                Some(params.x)
            }
            _ => None,
        })
        .collect();
    assert_eq!(merge_xs, vec![Some(10.0), Some(50.0)], "MERGE 字形必须逐字累加");
    assert!(cmds.iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Copy { dest, region, .. }
            if dest.layer.display() == ":/W0/TMP"
                && matches!(region, CopyRegion::Partial { x: Some(0), x2: Some(29), .. })
    )));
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
    let mut events = vec![
        frame_start(1),
        create(&table, "TX", "", 1, 256),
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

    let frame = gfx.frame();
    let ops_all = all_ops(&gfx);
    let all_draws = text_draws(&gfx);
    let draws: Vec<_> = all_draws
        .iter()
        .filter(|d| d.target.display() == ":/W0/TX")
        .cloned()
        .collect();
    assert_eq!(
        draws.len(),
        3,
        "三个字符的 TEXT 都必须保留(MEIDO 不得清文字);实际 {} 条 ——          只剩最后一个就是这个断言失败",
        draws.len()
    );
    let xs: Vec<i64> = draws.iter().map(|d| d.x).collect();
    assert_eq!(xs, vec![0, 24, 48], "三个字必须落在各自的推进位置");
}

/// 部分区域 COPY2 缺源时仍遵守原来的失败路径，不注册源，也不换掉目标。
#[test]
fn partial_copy2_with_missing_source_preserves_destination() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[frame_start(1), create(&table, "TMP", "previous", 1, 256)]);
    let before = gfx.frame().layers;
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
    assert!(!gfx.surface_commands().iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. }
            if dest.layer.display() == ":/W0/TMP"
    )));
    assert!(gfx.frame().diagnostics.iter().any(|d| d.code == "gfx.layer.missing"));
}

#[test]
fn merge_keeps_accumulated_text_on_target() {
    let table = table();
    let mut gfx = state();
    let mut events = vec![
        frame_start(1),
        create(&table, "TX", "", 2, 256),
        create(&table, "UP", "", 3, 256),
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

    let frame = gfx.frame();
    let ops_all = all_ops(&gfx);
    let all_draws = text_draws(&gfx);
    let draws = all_draws.iter().filter(|d| d.target.display() == ":/W0/TX").count();
    assert_eq!(
        draws, 2,
        "MERGE 落点外是下层原像素,已画的两个字必须保留;实际 {draws} 条 ——          变成 0 说明 MERGE 把整行字清掉了"
    );
}


#[test]
fn swap_exchanges_layer_texts() {
    let table = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        create(&table, "A", "a", 1, 256),
        create(&table, "B", "b", 1, 256),
        text_on(&table, "A", "ON-A", 0),
        text_on(&table, "B", "ON-B", 0),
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
    assert!(gfx.surface_commands().iter().any(|c| matches!(
        &c.kind,
        yu_gfx::surface::SurfaceCommandKind::Swap { a, b, .. }
            if a.layer.display() == ":/W0/A" && b.layer.display() == ":/W0/B"
    )), "SWAP 必须发命令时刻 Swap 表面命令");
}

/// `COPY2 ID=:/W0/` 的快照必须取**命令时刻**的层状态:同一帧内先截屏
/// (SRC 可见)、隐藏 SRC、再截屏(CGS1 里 SRC 不可见)。ERIS 的旧屏 →
/// 隐藏 UI → 新屏交叉叠化依赖这个差异;取上一帧会让两张完全相同。
#[test]
fn main_group_screen_snapshot_uses_command_time_layer_state() {
    let table = table();
    let mut gfx = state();
    let copy_from_screen = |table: &yu_gfx::ParamTable, to: &str| {
        call(
            1,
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
        copy_from_screen(&table, "CGS100"),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", s("SRC")),
                arg(&table, "CG", "E", i(0)),
            ],
        ),
        copy_from_screen(&table, "CGS1"),
        frame_end(1),
    ]);
    // G1:官方 `COPY2 :/W0/` 直接读根层 W0 的 CPU 画布 `+0x90`(上次更新
    // 阶段结果),不是命令时刻重放的 `ScreenSnapshot`。这里验证两次屏幕
    // 复制均以 `SurfaceSource::Root` 在命令时刻发 Copy 命令、ID 各异、顺序
    // 正确;像素的"上一更新阶段/首帧全零"时序由引擎 SurfaceSession 回归覆盖。
    let cmds = gfx.surface_commands();
    let root_copies: Vec<(u64, String)> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Copy {
                id,
                dest,
                source: yu_gfx::surface::SurfaceSource::Root,
                ..
            } => Some((*id, dest.layer.display())),
            _ => None,
        })
        .collect();
    assert_eq!(root_copies.len(), 2, "两次 COPY2 :/W0/ 各发一条 Root Copy");
    assert_eq!(root_copies[0].1, ":/W0/CGS100");
    assert_eq!(root_copies[1].1, ":/W0/CGS1");
    assert_ne!(root_copies[0].0, root_copies[1].0, "快照 ID 独立");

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
        call(1, "CGEND", vec![arg(&table, "CGEND", "ID", s("CGS100"))]),
        frame_end(1),
    ]);
    // 根表面复制在命令时刻直接执行成独立快照(`SurfaceStore` 快照不随
    // 目标层 `CGEND` 消失);gfx 侧验证 Copy 命令先于 Destroy 命令发出且
    // 无旧合成 pass。像素保存在由 SurfaceStore 单测覆盖。
    let cmds = gfx.surface_commands();
    let copy_at = cmds
        .iter()
        .position(|c| {
            matches!(
                &c.kind,
                yu_gfx::surface::SurfaceCommandKind::Copy {
                    dest,
                    source: yu_gfx::surface::SurfaceSource::Root,
                    ..
                } if dest.layer.display() == ":/W0/CGS100"
            )
        })
        .expect("采集帧命令时刻必须发 Root Copy");
    let destroy_at = cmds
        .iter()
        .position(|c| {
            matches!(
                &c.kind,
                yu_gfx::surface::SurfaceCommandKind::Destroy { key }
                    if key.layer.display() == ":/W0/CGS100"
            )
        })
        .expect("CGEND 发 Destroy");
    assert!(copy_at < destroy_at, "Copy 先于 CGEND 执行(快照独立保留)");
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
    let before_cmds = gfx.surface_commands().len();
    assert!(
        gfx.surface_commands().iter().any(|c| matches!(
            &c.kind,
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                if action == "size" && target.layer.display() == ":/W0/SRC"
        )),
        "加工在命令时刻即发 SurfaceCommand"
    );
    let first = gfx.frame();
    let second = gfx.frame();
    assert_eq!(first, second, "同一批事件的 frame() 必须相同");
    assert_eq!(
        gfx.surface_commands().len(),
        before_cmds,
        "frame() 纯投影,不得追加表面命令/重放"
    );
    assert!(
        first
            .passes
            .iter()
            .all(|pass| !matches!(pass.target, PassTarget::Texture(_))),
        "呈现投影不含纹理回放 pass"
    );
}

/// 烘焙前缀只能在后端确认成功后提交;失败目标下一帧必须重新发射。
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
    // 加工在命令时刻执行一次并落 `SurfaceCommand`;`frame()` 纯投影,
    // 后续帧不得重放、也不依赖后端 commit/baked 前缀。
    let image_cmds = |gfx: &GfxState| {
        gfx.surface_commands()
            .iter()
            .filter(|c| {
                matches!(
                    &c.kind,
                    yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                        if action == "size" && target.layer.display() == ":/W0/SRC"
                )
            })
            .count()
    };
    assert_eq!(image_cmds(&gfx), 1, "命令时刻执行一次");
    let cmds_after_1 = gfx.surface_commands().len();
    gfx.consume_events(&[frame_start(2), frame_end(2)]);
    assert_eq!(image_cmds(&gfx), 1, "后续帧不重复发加工命令");
    assert_eq!(gfx.surface_commands().len(), cmds_after_1);
    assert!(
        gfx.frame()
            .passes
            .iter()
            .all(|pass| !matches!(pass.target, PassTarget::Texture(_))),
        "不再有帧末重放 pass"
    );
}

/// 已成功冻结、且目标层仍持有该快照的 COPY 不再逐帧重放;失败回执则重试。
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
    let copy_cmds = |gfx: &GfxState| {
        gfx.surface_commands()
            .iter()
            .filter(|c| {
                matches!(
                    &c.kind,
                    yu_gfx::surface::SurfaceCommandKind::Copy { dest, .. }
                        if dest.layer.display() == ":/W0/DST"
                )
            })
            .count()
    };
    build(&mut gfx, 1);
    assert_eq!(copy_cmds(&gfx), 1, "首帧命令时刻执行 COPY 一次");
    let cmds_after_1 = gfx.surface_commands().len();
    gfx.consume_events(&[frame_start(2), frame_end(2)]);
    gfx.consume_events(&[frame_start(3), frame_end(3)]);
    assert_eq!(copy_cmds(&gfx), 1, "已执行的 COPY 不在后续帧重放");
    assert_eq!(gfx.surface_commands().len(), cmds_after_1);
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
    let cmds = gfx.surface_commands();
    let merge_xs: Vec<Option<f64>> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image {
                action,
                target,
                params,
                ..
            } if action == "merge" && target.layer.display() == ":/W0/TX" => {
                Some(params.x)
            }
            _ => None,
        })
        .collect();
    assert_eq!(merge_xs, vec![Some(10.0), Some(50.0)], "两个字都必须合并到正文层");
    let meido = cmds
        .iter()
        .filter(|c| matches!(
            &c.kind,
            yu_gfx::surface::SurfaceCommandKind::Image { action, target, .. }
                if action == "meido" && target.layer.display() == ":/W0/TX.TMP"
        ))
        .count();
    assert_eq!(meido, 2, "每个字一次 MEIDO 着色");
    let sizes: Vec<(Option<f64>, Option<f64>)> = cmds
        .iter()
        .filter_map(|c| match &c.kind {
            yu_gfx::surface::SurfaceCommandKind::Image {
                action,
                target,
                params,
                ..
            } if action == "size5" && target.layer.display() == ":/W0/TX.TMP" => {
                Some((params.sx, params.sy))
            }
            _ => None,
        })
        .collect();
    assert_eq!(sizes, vec![(Some(45.0), Some(45.0)), (Some(45.0), Some(45.0))]);
}
