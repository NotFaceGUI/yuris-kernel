//! 宿主外部画面(`TextureRef::Asset` = `.psb`)在 wgpu 后端的真实 GPU 路径:
//! 宿主 view 直接采样,与普通图层同一套 z/alpha/transform。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use yu_backend_wgpu::device::code;
use yu_backend_wgpu::{
    ExternalTexture, ExternalTextures, TextureStore, WgpuRenderOutput, WgpuRenderer,
};
use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{
    Clear, CompositorFrame, GfxConfig, GfxState, ImageFormat, LayerId, Op, ParamTable, TextureRef,
    Viewport,
};
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;
use yu_render_core::surface_session::SurfaceSession;
use yu_vfs::{Codec, MemSource};

static SKIPPED: AtomicUsize = AtomicUsize::new(0);


fn freetype_factory() -> yu_render_core::text::RasterizerFactory {
    Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new()))
}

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

struct Item<'a> {
    id: &'a str,
    x: i64,
    y: i64,
    alpha: i64,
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
                arg(&table, "E", Value::Int(1)),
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

fn store() -> TextureStore {
    let source = MemSource::new(Codec::Cp932);
    TextureStore::new(Box::new(source), Codec::Cp932, vec![ImageFormat::Png])
}

fn session(
    renderer: &mut WgpuRenderer,
    gfx: &mut GfxState,
) -> Rc<RefCell<SurfaceSession>> {
    let source = MemSource::new(Codec::Cp932);
    let session = Rc::new(RefCell::new(SurfaceSession::with_store(
        gfx.surface_store_handle(),
        Box::new(source),
        Codec::Cp932,
        vec![ImageFormat::Png],
        yu_render_core::RenderTuning::default(),
        Viewport::new(8, 8),
        Clear::explicit([0, 0, 0, 255]),
        freetype_factory(),
    )));
    renderer.set_surface_store(session.borrow().store_handle());
    gfx.set_surface_session(Rc::clone(&session));
    session
}

fn drive(gfx: &mut GfxState) {
    let frame = gfx.frame();
    if let Some(session) = gfx.surface_session() {
        session.borrow_mut().update_root(&frame);
    }
}

fn renderer_or_skip() -> Option<WgpuRenderer> {
    match WgpuRenderer::new(store(), freetype_factory()) {
        Ok(renderer) => Some(renderer),
        Err(diag) if diag.code == code::ADAPTER_UNAVAILABLE => {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            println!(
                "SKIP yu-backend-wgpu external_texture: 无适配器 [{}] {}",
                diag.code, diag.detail
            );
            None
        }
        Err(diag) => panic!("GPU 初始化失败 [{}]: {}", diag.code, diag.detail),
    }
}

fn external(renderer: &WgpuRenderer, rgba: [u8; 4], id: u64) -> (wgpu::Texture, ExternalTexture) {
    let size = wgpu::Extent3d {
        width: 2,
        height: 2,
        depth_or_array_layers: 1,
    };
    let texture = renderer.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("yu-emote-test-external"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let mut pixels = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        pixels.extend_from_slice(&rgba);
    }
    renderer.queue().write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(2 * 4),
            rows_per_image: Some(2),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (
        texture,
        ExternalTexture {
            id,
            view,
            width: 2,
            height: 2,
        },
    )
}

fn insert(externals: &mut ExternalTextures, layer_id: &str, texture: ExternalTexture) {
    externals.insert_layer(format!(":/W0/{layer_id}").as_bytes(), texture.clone());
    externals.insert_asset(b"fake", texture);
}

fn pixel(output: &WgpuRenderOutput, x: u32, y: u32) -> [u8; 4] {
    let i = ((y as usize) * (output.surface.width as usize) + x as usize) * 4;
    let rgba = &output.surface.rgba;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

#[test]
fn external_texture_is_sampled_with_layer_z_and_transform() {
    let Some(mut renderer) = renderer_or_skip() else {
        return;
    };
    let (_red_tex, red) = external(&renderer, [255, 0, 0, 255], 1);
    let (_green_tex, green) = external(&renderer, [0, 255, 0, 255], 2);
    let mut externals = ExternalTextures::default();
    insert(&mut externals, "E1", red);
    insert(&mut externals, "E2", green);
    let frame = make_frame(&[
        Item {
            id: "E1",
            x: 2,
            y: 2,
            alpha: 256,
        },
        Item {
            id: "E2",
            x: 2,
            y: 2,
            alpha: 256,
        },
    ]);
    let out = renderer
        .render_frame_with_externals(&frame, &externals)
        .expect("render");
    assert_eq!(out.report.skipped_ops_total, 0);
    assert_eq!(pixel(&out, 2, 2), [0, 255, 0, 255]);
    assert_eq!(pixel(&out, 3, 3), [0, 255, 0, 255]);
    assert_eq!(pixel(&out, 1, 1), [255, 255, 255, 255]);
}

#[test]
fn external_texture_honours_layer_alpha_on_gpu() {
    let Some(mut renderer) = renderer_or_skip() else {
        return;
    };
    let (_tex, red) = external(&renderer, [255, 0, 0, 255], 1);
    let mut externals = ExternalTextures::default();
    insert(&mut externals, "E1", red);
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 128,
    }]);
    let out = renderer
        .render_frame_with_externals(&frame, &externals)
        .expect("render");
    let pixel = pixel(&out, 2, 2);
    assert_eq!(pixel[0], 255);
    assert!((100..=160).contains(&pixel[1]), "alpha blend: {pixel:?}");
    assert!((100..=160).contains(&pixel[2]), "alpha blend: {pixel:?}");
}

#[test]
fn missing_external_texture_is_an_explicit_gpu_skip() {
    let Some(mut renderer) = renderer_or_skip() else {
        return;
    };
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
    }]);
    let out = renderer
        .render_frame_with_externals(&frame, &ExternalTextures::default())
        .expect("render");
    assert_eq!(pixel(&out, 2, 2), [255, 255, 255, 255]);
    assert!(
        out.report
            .skipped
            .iter()
            .any(|skip| skip.reason == "external.missing"),
        "skipped={:?}",
        out.report.skipped
    );
}

#[test]
fn skipped_counter_is_visible_to_the_harness() {
    let _ = SKIPPED.load(Ordering::Relaxed);
}

/// E-mote 精灵链路:`SPLBUF`(外部画面,E=0)经 `CGACT[COPY2]` 复制到
/// 显示层 `SPL`。COPY 必须读宿主本帧画布,不能回退到解不了的图片资产。
#[test]
fn copy_from_external_texture_uses_live_canvas() {
    let Some(mut renderer) = renderer_or_skip() else {
        return;
    };
    let (_red_tex, red) = external(&renderer, [255, 0, 0, 255], 1);
    let mut externals = ExternalTextures::default();
    insert(&mut externals, "SRC", red);

    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    let session = self::session(&mut renderer, &mut gfx);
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
    ]);
    drive(&mut gfx);
    // 外部画面按 epoch 注册为图层表面(红 2x2)。
    let src_id = LayerId::new(b":/W0/SRC".to_vec());
    assert!(session.borrow_mut().register_external_layer(&src_id, 2, 2, vec![255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255], 1));
    gfx.consume_events(&[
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
    drive(&mut gfx);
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

    let out = renderer
        .render_frame_with_externals(&frame, &externals)
        .expect("render");
    assert!(
        !out.report.skipped.iter().any(|skip| skip.kind == "copy"),
        "COPY 不应被跳过: {:?}",
        out.report.skipped
    );
    assert_eq!(pixel(&out, 2, 2), [255, 0, 0, 255]);
    assert_eq!(pixel(&out, 3, 3), [255, 0, 0, 255]);
    assert_eq!(pixel(&out, 0, 0), [255, 255, 255, 255]);
}

#[test]
fn texture_ref_remains_asset_for_emote_layers() {
    let frame = make_frame(&[Item {
        id: "E1",
        x: 2,
        y: 2,
        alpha: 256,
    }]);
    let layer = frame
        .layers
        .iter()
        .find(|layer| layer.id.as_bytes() == b":/W0/E1")
        .expect("layer");
    assert!(layer.emote);
    assert_eq!(layer.texture, TextureRef::Asset(b"fake".to_vec()));
}

/// 外部 E-mote 画面跨帧变化时，经图像/复制链路消费到显示层的结果必须跟着更新，
/// 不能停在首帧的常驻表面内容上。
#[test]
fn external_frame_changes_reach_copied_display_layer_across_frames() {
    let Some(mut renderer) = renderer_or_skip() else {
        return;
    };
    let (_red_tex, red) = external(&renderer, [255, 0, 0, 255], 1);
    let (_green_tex, green) = external(&renderer, [0, 255, 0, 255], 1);
    let mut red_maps = ExternalTextures::default();
    insert(&mut red_maps, "SRC", red);
    let mut green_maps = ExternalTextures::default();
    insert(&mut green_maps, "SRC", green);

    let table = table();
    let mut gfx = GfxState::new(table.clone(), GfxConfig::new(Viewport::new(8, 8)));
    let session = self::session(&mut renderer, &mut gfx);
    let src_cg = call(
        1,
        vec![
            arg(&table, "ID", Value::Str(b"SRC".to_vec())),
            arg(&table, "FILE", Value::Str(b"fake".to_vec())),
            arg(&table, "E", Value::Int(0)),
            arg(&table, "SX", Value::Int(2)),
            arg(&table, "SY", Value::Int(2)),
        ],
    );
    let dst_cg = call(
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
    );
    let copy2 = |frame: u64| {
        call_named(
            frame,
            "CGACT",
            vec![
                arg_for(&table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg_for(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg_for(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        )
    };
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        src_cg,
        dst_cg,
    ]);
    drive(&mut gfx);
    let src_id = LayerId::new(b":/W0/SRC".to_vec());
    assert!(session.borrow_mut().register_external_layer(&src_id, 2, 2, vec![255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255], 1));
    gfx.consume_events(&[
        copy2(1),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    drive(&mut gfx);
    let mut frame1 = gfx.frame();
    frame1.clear = Clear::explicit([255, 255, 255, 255]);
    Arc::make_mut(
        frame1
            .layers
            .iter_mut()
            .find(|layer| layer.id == src_id)
            .expect("SRC layer"),
    )
    .emote = true;
    let out1 = renderer
        .render_frame_with_externals(&frame1, &red_maps)
        .expect("render frame 1");
    assert_eq!(pixel(&out1, 2, 2), [255, 0, 0, 255]);

    assert!(session.borrow_mut().register_external_layer(&src_id, 2, 2, vec![0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255, 0, 255], 2));
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        copy2(2),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    drive(&mut gfx);
    let mut frame2 = gfx.frame();
    frame2.clear = Clear::explicit([255, 255, 255, 255]);
    Arc::make_mut(
        frame2
            .layers
            .iter_mut()
            .find(|layer| layer.id == src_id)
            .expect("SRC layer"),
    )
    .emote = true;
    let out2 = renderer
        .render_frame_with_externals(&frame2, &green_maps)
        .expect("render frame 2");
    assert_eq!(
        pixel(&out2, 2, 2),
        [0, 255, 0, 255],
        "第二帧必须显示新的外部画面，不能复用上一帧缓存的红色内容"
    );
}
