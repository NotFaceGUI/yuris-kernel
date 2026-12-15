//! 宿主外部画面(`TextureRef::Asset` = `.psb`)在 soft 后端的合成语义:
//! 普通图层路径的 z 序、alpha、transform、可见性与缺失诊断。

use std::sync::Arc;

use yu_backend_soft::{ExternalImages, SoftRenderer, TextureStore};
use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{
    Clear, CompositorFrame, GfxConfig, GfxState, ImageFormat, LayerId, Op, ParamTable, TextureRef,
    Viewport,
};
use yu_render_core::Surface;
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;
use yu_vfs::{Codec, MemSource};

fn command(name: &str, params: &[&str]) -> FmtCommand {
    FmtCommand {
        name: name.into(),
        argc: params.len() as u8,
        args: params
            .iter()
            .map(|param| FmtArg {
                name: (*param).into(),
                flag: if matches!(*param, "ID" | "FILE") {
                    1
                } else {
                    0
                },
                kind: 0,
            })
            .collect(),
    }
}

fn table() -> ParamTable {
    let fmt = CommandTable {
        version: 495,
        commands: vec![
            command("CG", &["ID", "FILE", "E", "A", "X", "Y", "Z", "SX", "SY"]),
            command("CGACT", &["ID", "ID2", "COPY", "COPY2"]),
        ],
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn slot_for(table: &ParamTable, command: &str, name: &str) -> u8 {
    table
        .params(command)
        .expect("command exists")
        .iter()
        .position(|param| param.name == name)
        .map(|index| u8::try_from(index).expect("slot fits"))
        .expect("param exists")
}

fn arg_for(table: &ParamTable, command: &str, name: &str, value: Value) -> ArgValue {
    ArgValue::new(slot_for(table, command, name), value)
}

fn arg(table: &ParamTable, name: &str, value: Value) -> ArgValue {
    arg_for(table, "CG", name, value)
}

fn call_named(frame: u64, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Graphics,
        name: name.to_string(),
        args,
        script: None,
        pc: None,
    }
}

fn call(frame: u64, args: Vec<ArgValue>) -> VmEvent {
    call_named(frame, "CG", args)
}

/// 一个 E-mote 图层描述:ID、X/Y、alpha、可见性。
struct Item<'a> {
    id: &'a str,
    x: i64,
    y: i64,
    alpha: i64,
    visible: bool,
}

fn make_frame(items: &[Item<'_>]) -> CompositorFrame {
    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    let mut events = vec![VmEvent::FrameStart { frame: 1 }];
    for item in items {
        events.push(call(
            1,
            vec![
                arg(&table, "ID", Value::Str(item.id.as_bytes().to_vec())),
                arg(&table, "FILE", Value::Str(b"fake".to_vec())),
                arg(&table, "X", Value::Int(item.x)),
                arg(&table, "Y", Value::Int(item.y)),
                arg(&table, "A", Value::Int(item.alpha)),
                arg(&table, "E", Value::Int(i64::from(item.visible))),
                arg(&table, "SX", Value::Int(2)),
                arg(&table, "SY", Value::Int(2)),
            ],
        ));
    }
    events.push(VmEvent::FrameEnd { frame: 1 });
    gfx.consume_events(&events);
    let mut frame = gfx.frame();
    frame.clear = Clear::explicit([255, 255, 255, 255]);
    for item in items {
        let id = LayerId::new(format!(":/W0/{}", item.id).into_bytes());
        if let Some(layer) = frame.layers.iter_mut().find(|layer| layer.id == id) {
            Arc::make_mut(layer).emote = true;
        }
        for pass in &mut frame.passes {
            for op in &mut pass.ops {
                if let Op::Layer(layer) = op {
                    if layer.id == id {
                        Arc::make_mut(layer).emote = true;
                    }
                }
            }
        }
    }
    frame
}

fn backend() -> SoftRenderer {
    let source = MemSource::new(Codec::Cp932);
    SoftRenderer::new(TextureStore::new(
        Box::new(source),
        Codec::Cp932,
        vec![ImageFormat::Png],
    ))
}

fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Arc<Surface> {
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..width * height {
        pixels.extend_from_slice(&rgba);
    }
    Arc::new(Surface {
        width,
        height,
        rgba: pixels,
    })
}

fn layer(id: &str) -> Vec<u8> {
    format!(":/W0/{id}").into_bytes()
}

fn insert(externals: &mut ExternalImages, id: &str, image: Arc<Surface>) {
    externals.insert_layer(&layer(id), Arc::clone(&image));
    externals.insert_asset(b"fake", image);
}

#[test]
fn external_texture_uses_layer_transform_and_z_order() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    insert(&mut externals, "E1", solid(2, 2, [255, 0, 0, 255]));
    insert(&mut externals, "E2", solid(2, 2, [0, 255, 0, 255]));
    let frame = make_frame(&[
        Item {
            id: "E1",
            x: 2,
            y: 2,
            alpha: 256,
            visible: true,
        },
        Item {
            id: "E2",
            x: 2,
            y: 2,
            alpha: 256,
            visible: true,
        },
    ]);
    let out = backend.render_frame_with_externals(&frame, &externals);
    assert_eq!(out.report.skipped_ops_total, 0);
    assert_eq!(out.surface.pixel(2, 2), Some([0, 255, 0, 255]));
    assert_eq!(out.surface.pixel(3, 3), Some([0, 255, 0, 255]));
    assert_eq!(out.surface.pixel(1, 1), Some([255, 255, 255, 255]));
    assert_eq!(out.surface.pixel(4, 4), Some([255, 255, 255, 255]));
}

#[test]
fn screen_sized_emote_external_is_drawn_identity_full_viewport() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    insert(&mut externals, "E1", solid(8, 8, [255, 0, 0, 255]));
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: true,
    }]);
    let out = backend.render_frame_with_externals(&frame, &externals);
    // Official FUN_00414ba4 ignores kind-2 FX/FY and blits the screen-sized
    // target over the whole viewport.
    assert_eq!(out.surface.pixel(0, 0), Some([255, 0, 0, 255]));
    assert_eq!(out.surface.pixel(7, 7), Some([255, 0, 0, 255]));
}

#[test]
fn external_texture_honours_layer_alpha() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    insert(&mut externals, "E1", solid(2, 2, [255, 0, 0, 255]));
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 128,
        visible: true,
    }]);
    let out = backend.render_frame_with_externals(&frame, &externals);
    let pixel = out.surface.pixel(2, 2).expect("pixel in viewport");
    assert_eq!(pixel[0], 255);
    assert!((100..=160).contains(&pixel[1]), "alpha blend: {pixel:?}");
    assert!((100..=160).contains(&pixel[2]), "alpha blend: {pixel:?}");
}

#[test]
fn external_texture_honours_layer_scale() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    insert(&mut externals, "E1", solid(2, 2, [255, 0, 0, 255]));
    let mut frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: true,
    }]);
    for layer in &mut frame.layers {
        let layer = Arc::make_mut(layer);
        layer.transform.affine.bx = 20000.0;
        layer.transform.affine.by = 20000.0;
    }
    for pass in &mut frame.passes {
        for op in &mut pass.ops {
            if let Op::Layer(layer) = op {
                let layer = Arc::make_mut(layer);
                layer.transform.affine.bx = 20000.0;
                layer.transform.affine.by = 20000.0;
            }
        }
    }
    let out = backend.render_frame_with_externals(&frame, &externals);
    assert_eq!(out.surface.pixel(2, 2), Some([255, 0, 0, 255]));
    assert_eq!(out.surface.pixel(5, 5), Some([255, 0, 0, 255]));
    assert_eq!(out.surface.pixel(6, 6), Some([255, 255, 255, 255]));
}

#[test]
fn invisible_external_layer_is_skipped_with_reason() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    insert(&mut externals, "E1", solid(2, 2, [255, 0, 0, 255]));
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: false,
    }]);
    let out = backend.render_frame_with_externals(&frame, &externals);
    assert_eq!(out.surface.pixel(2, 2), Some([255, 255, 255, 255]));
    assert_eq!(out.report.skipped_ops_total, 0);
}

#[test]
fn missing_external_texture_is_an_explicit_skip_not_a_panic() {
    let mut backend = backend();
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: true,
    }]);
    let out = backend.render_frame_with_externals(&frame, &ExternalImages::default());
    assert_eq!(out.surface.pixel(2, 2), Some([255, 255, 255, 255]));
    assert!(
        out.report
            .skipped
            .iter()
            .any(|skip| skip.reason == "external.missing"),
        "skipped={:?}",
        out.report.skipped
    );
}

/// E-mote 精灵链路:`SPLBUF`(外部画面,E=0)经 `CGACT[COPY2]` 复制到
/// 显示层 `SPL`。命令时刻记录的 `source_texture` 就是 `.psb` 资产键,
/// COPY 必须读到宿主本帧画布,不能回退到解不了的图片资产。
#[test]
fn copy_from_external_texture_uses_live_canvas() {
    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            vec![
                arg(&table, "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "FILE", Value::Str(b"fake".to_vec())),
                arg(&table, "E", Value::Int(0)),
                arg(&table, "SX", Value::Int(2)),
                arg(&table, "SY", Value::Int(2)),
            ],
        ),
        call(
            1,
            vec![
                arg(&table, "ID", Value::Str(b"DST".to_vec())),
                arg(&table, "FILE", Value::Str(Vec::new())),
                arg(&table, "E", Value::Int(1)),
                arg(&table, "A", Value::Int(256)),
                arg(&table, "X", Value::Int(2)),
                arg(&table, "Y", Value::Int(2)),
                arg(&table, "SX", Value::Int(2)),
                arg(&table, "SY", Value::Int(2)),
            ],
        ),
        call_named(
            1,
            "CGACT",
            vec![
                arg_for(&table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg_for(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg_for(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let mut frame = gfx.frame();
    frame.clear = Clear::explicit([255, 255, 255, 255]);
    let src = LayerId::new(b":/W0/SRC".to_vec());
    Arc::make_mut(
        frame
            .layers
            .iter_mut()
            .find(|layer| layer.id == src)
            .expect("SRC layer"),
    )
    .emote = true;

    let mut externals = ExternalImages::default();
    insert(&mut externals, "SRC", solid(2, 2, [255, 0, 0, 255]));
    let mut backend = backend();
    let out = backend.render_frame_with_externals(&frame, &externals);
    assert!(
        !out.report.skipped.iter().any(|skip| skip.kind == "copy"),
        "COPY 不应被跳过: {:?}",
        out.report.skipped
    );
    assert_eq!(out.surface.pixel(2, 2), Some([255, 0, 0, 255]));
    assert_eq!(out.surface.pixel(3, 3), Some([255, 0, 0, 255]));
    assert_eq!(out.surface.pixel(0, 0), Some([255, 255, 255, 255]));
}

#[test]
fn asset_key_without_layer_override_resolves() {
    let mut backend = backend();
    let mut externals = ExternalImages::default();
    externals.insert_asset(b"fake", solid(2, 2, [0, 0, 255, 255]));
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: true,
    }]);
    let out = backend.render_frame_with_externals(&frame, &externals);
    assert_eq!(out.surface.pixel(2, 2), Some([0, 0, 255, 255]));
}

#[test]
fn texture_ref_remains_asset_for_emote_layers() {
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
        visible: true,
    }]);
    let layer = frame
        .layers
        .iter()
        .find(|layer| layer.id.as_bytes() == b":/W0/E1")
        .expect("layer");
    assert!(layer.emote);
    assert_eq!(layer.texture, TextureRef::Asset(b"fake".to_vec()));
}
