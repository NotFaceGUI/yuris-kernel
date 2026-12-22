mod support;

use support::*;
use yu_gfx::{CopyKind, GfxState, TextureRef};
use yu_rt::event::VmEvent;

fn layer(id: &str, file: &str) -> VmEvent {
    let t = table();
    call(
        1,
        "CG",
        vec![arg(&t, "CG", "ID", s(id)), arg(&t, "CG", "FILE", s(file))],
    )
}

fn clear(id: &str) -> VmEvent {
    let t = table();
    call(
        1,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s(id)),
            arg(&t, "CGACT", "RECTPAINT3", i(1)),
            arg(&t, "CGACT", "SET", i(0)),
        ],
    )
}

fn copy(source: &str, dest: &str, action: &str) -> VmEvent {
    let t = table();
    call(
        1,
        "CGACT",
        vec![
            arg(&t, "CGACT", "ID", s(source)),
            arg(&t, "CGACT", "ID2", s(dest)),
            arg(&t, "CGACT", action, i(1)),
        ],
    )
}

fn exists(gfx: &GfxState, id: &str) -> i64 {
    let t = table();
    gfx.query_info(
        "CGINFO",
        &[
            arg(&t, "CGINFO", "ID", s(id)),
            arg(&t, "CGINFO", "EXIST", i(1)),
        ],
    )
    .expect("exist query")
    .as_int()
    .expect("integer")
}

#[test]
fn missing_copy_source_does_not_create_nodes_or_parents() {
    let mut gfx = state();
    gfx.consume_events(&[frame_start(1), layer("TMP", ""), clear("TMP")]);
    let count = gfx.frame().layers.len();
    for n in 0..32 {
        let source = format!("ABSENT{n}/SOURCE");
        gfx.consume_events(&[clear("TMP")]);
        let cleared = layer_pixels(&gfx, ":/W0/TMP").expect("cleared TMP surface");
        assert!(cleared.rgba.chunks_exact(4).all(|px| px[3] == 0));
        let before = surface_version(&gfx, ":/W0/TMP").expect("TMP version");
        gfx.consume_events(&[copy(&source, "TMP", "COPY2")]);
        assert_eq!(
            surface_version(&gfx, ":/W0/TMP"),
            Some(before),
            "缺源空复制保持已清空目标的透明结果"
        );
        let after = layer_pixels(&gfx, ":/W0/TMP").expect("TMP surface after copy");
        assert_eq!(after.rgba, cleared.rgba);
        assert_eq!(exists(&gfx, &source), 0, "a read must not create its source");
        assert_eq!(exists(&gfx, &format!("ABSENT{n}/")), 0);
        assert_eq!(
            gfx.frame().layers.len(),
            count,
            "missing names must not accumulate nodes"
        );
        let diag = gfx
            .diagnostics()
            .into_iter()
            .rev()
            .find(|d| d.code == "gfx.layer.missing")
            .expect("missing-source diagnostic");
        assert!(
            diag.detail.contains("保留已清空目标"),
            "目标清空且缺源时走显式兼容规则: {}",
            diag.detail
        );
        assert!(matches!(CopyKind::Copy2, CopyKind::Copy2));
    }
}

#[test]
fn uncleared_missing_copy_is_rejected_without_mutating_layers() {
    for kind in ["COPY", "COPY2", "TEXCOPY", "TEXSSCOPY"] {
        let mut gfx = state();
        gfx.consume_events(&[frame_start(1), layer("TMP", "image")]);
        let before_layers = gfx.frame().layers;
        let before_version = surface_version(&gfx, ":/W0/TMP");
        let before_pixels = layer_pixels(&gfx, ":/W0/TMP");
        gfx.consume_events(&[copy("ABSENT/SOURCE", "TMP", kind)]);
        assert_eq!(
            gfx.frame().layers, before_layers,
            "{kind} must not invent source attributes"
        );
        assert_eq!(
            surface_version(&gfx, ":/W0/TMP"),
            before_version,
            "{kind} must not publish an unreadable replacement"
        );
        assert_eq!(layer_pixels(&gfx, ":/W0/TMP"), before_pixels);
        gfx.consume_events(&[copy("ABSENT/SOURCE", "ABSENT/DEST", kind)]);
        assert_eq!(
            exists(&gfx, "ABSENT/DEST"),
            0,
            "invalid reads must not create their destination"
        );
        assert!(surface_version(&gfx, ":/W0/ABSENT/DEST").is_none());
    }
}

#[test]
fn text_after_clear_disqualifies_blank_copy() {
    let t = table();
    let mut gfx = state();
    gfx.consume_events(&[
        frame_start(1),
        layer("TMP", ""),
        clear("TMP"),
        call(
            1,
            "CGACT",
            vec![
                arg(&t, "CGACT", "ID", s("TMP")),
                arg(&t, "CGACT", "TEXT", i(1)),
                arg(&t, "CGACT", "SETSTR", s("A")),
            ],
        ),
    ]);
    let before = surface_version(&gfx, ":/W0/TMP").expect("text TMP version");
    let pixels = layer_pixels(&gfx, ":/W0/TMP").expect("text TMP pixels");
    gfx.consume_events(&[copy("SRC", "TMP", "COPY2")]);
    // 清面后有文本写入:缺源 COPY2 不得走「保留已清空目标」的空白捷径,
    // 目标表面必须保持文本写入后的版本/像素,并报普通缺源诊断。
    assert_eq!(surface_version(&gfx, ":/W0/TMP"), Some(before));
    assert_eq!(layer_pixels(&gfx, ":/W0/TMP"), Some(pixels));
    let diag = gfx
        .diagnostics()
        .into_iter()
        .rev()
        .find(|d| d.code == "gfx.layer.missing")
        .expect("missing-source diagnostic");
    assert!(
        diag.detail.contains("复制源") && !diag.detail.contains("保留已清空目标"),
        "the most recent image op is a clear, but the surface now contains text: {}",
        diag.detail
    );
}
