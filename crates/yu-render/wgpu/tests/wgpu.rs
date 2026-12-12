//! wgpu 后端端到端:合成命令表 → GfxState → CompositorFrame → GPU → RGBA8。
//!
//! 与软后端测试分开:这里验证 GPU 路径、readback 行对齐、纹理缓存与
//! “计数与软后端一致”。夹具不依赖真实游戏数据。

use std::sync::atomic::{AtomicUsize, Ordering};

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use yu_backend_soft::{SoftRenderer, TextureStore};
use yu_backend_wgpu::device::code;
use yu_backend_wgpu::{DeviceOptions, ScaleFilter, WgpuRenderOutput, WgpuRenderer};
use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{Clear, GfxConfig, GfxState, ImageFormat, ParamTable, Viewport};
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;
use yu_vfs::{Codec, MemSource};

static SKIPPED: AtomicUsize = AtomicUsize::new(0);

fn command(name: &str, params: &[&str]) -> FmtCommand {
    FmtCommand {
        name: name.into(),
        argc: params.len() as u8,
        args: params
            .iter()
            .map(|param| FmtArg {
                name: (*param).into(),
                flag: if matches!(*param, "ID" | "ID2" | "FILE" | "TID" | "NAME" | "SETSTR") {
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
            command(
                "CG",
                &[
                    "ID", "FILE", "E", "A", "X", "Y", "Z", "SX", "SY", "MODE", "T", "TA", "TID",
                    "FBX", "FBY", "MID",
                ],
            ),
            command(
                "CGACT",
                &[
                    "ID",
                    "ID2",
                    "ID3",
                    "TRANSITION",
                    "COPY2",
                    "SET",
                    "X",
                    "Y",
                    "X2",
                    "Y2",
                    "RECTPAINT",
                    "RECTPAINT2",
                    "RECTPAINT3",
                    "REVERSE",
                    "HORIZONTAL",
                    "TEXT",
                    "SETSTR",
                    "BNO",
                    "MERGE",
                    "MERGE2",
                    "SIZE",
                    "SIZE2",
                    "SX",
                    "SY",
                    "BLUR",
                    "BLUR2",
                    "BLUR3",
                    "BLUR4",
                    "BLUR5",
                    "BLUR6",
                    "SET2",
                    "SAIDO",
                    "AKARUSA",
                    "SEPIA",
                    "DIFFUSION",
                    "WHIRLPOOL",
                    "RASTER",
                    "RASTER2",
                    "RASTER3",
                ],
            ),
            command(
                "FONT",
                &[
                    "BNO",
                    "NO",
                    "NAME",
                    "ANTIALIASING",
                    "COLOR",
                    "COLOR2",
                    "GRADATION",
                    "ROTATION",
                    "DRAWMODE",
                    "SX",
                    "SY",
                    "BOLD",
                ],
            ),
            command("CGEND", &["ID", "IDNO"]),
        ],
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn slot(table: &ParamTable, command: &str, name: &str) -> u8 {
    table
        .params(command)
        .expect("command exists")
        .iter()
        .position(|param| param.name == name)
        .map(|index| u8::try_from(index).expect("slot fits"))
        .expect("param exists")
}

fn arg(table: &ParamTable, command: &str, name: &str, value: Value) -> ArgValue {
    ArgValue::new(slot(table, command, name), value)
}

fn call(frame: u64, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Graphics,
        name: name.to_string(),
        args,
        script: None,
        pc: None,
    }
}

fn state(viewport: Viewport, clear: [u8; 4]) -> GfxState {
    let mut config = GfxConfig::new(viewport);
    config.clear = Clear::explicit(clear);
    config.image_probe_order = vec![ImageFormat::Png];
    GfxState::new(table(), config)
}

fn png_bytes_for(width: u32, height: u32, color: Rgba<u8>) -> Vec<u8> {
    let image = RgbaImage::from_pixel(width, height, color);
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .expect("encode fixture");
    out
}

fn store(entries: &[(&[u8], Vec<u8>)]) -> TextureStore {
    let mut source = MemSource::new(Codec::Cp932);
    for (path, bytes) in entries {
        source.insert(path, bytes.clone()).expect("insert");
    }
    TextureStore::new(Box::new(source), Codec::Cp932, vec![ImageFormat::Png])
}

fn renderer_or_skip(store: TextureStore) -> Option<WgpuRenderer> {
    match WgpuRenderer::new(store) {
        Ok(renderer) => Some(renderer),
        Err(diag) if diag.code == code::ADAPTER_UNAVAILABLE => {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            println!(
                "SKIP yu-backend-wgpu: 无适配器 [{}] {}",
                diag.code, diag.detail
            );
            None
        }
        Err(diag) => panic!("GPU 初始化失败 [{}]: {}", diag.code, diag.detail),
    }
}

fn pixel(output: &WgpuRenderOutput, x: u32, y: u32) -> [u8; 4] {
    let i = ((y as usize) * (output.surface.width as usize) + x as usize) * 4;
    let rgba = &output.surface.rgba;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

fn assert_close(actual: [u8; 4], expected: [u8; 4], tolerance: u8, what: &str) {
    for channel in 0..4 {
        let diff = actual[channel].abs_diff(expected[channel]);
        assert!(
            diff <= tolerance,
            "{what}: channel {channel} actual={:?} expected={:?} (tol {tolerance})",
            actual,
            expected
        );
    }
}

#[test]
fn device_initializes_or_skips() {
    let Some(renderer) = renderer_or_skip(store(&[])) else {
        return;
    };
    let adapter = renderer.adapter();
    assert!(!adapter.name.is_empty());
    assert!(matches!(
        adapter.backend.as_str(),
        "vulkan" | "dx12" | "gl" | "metal" | "noop" | "browser_webgpu"
    ));
    println!(
        "adapter: {} [{}] {} (skipped renderers so far: {})",
        adapter.name,
        adapter.backend,
        adapter.device_type,
        SKIPPED.load(Ordering::Relaxed)
    );
}

#[test]
fn missing_adapter_is_explicit_error() {
    let options = DeviceOptions {
        adapter_name: Some("__yu-backend-wgpu-no-such-adapter__".to_string()),
        ..DeviceOptions::default()
    };
    let err = match WgpuRenderer::new_with_options(store(&[]), &options) {
        Ok(_) => panic!("bogus adapter name must fail"),
        Err(diag) => diag,
    };
    assert_eq!(err.code, code::ADAPTER_UNAVAILABLE);
    assert!(
        err.detail.contains("__yu-backend-wgpu-no-such-adapter__"),
        "detail should name the filter: {}",
        err.detail
    );
}

#[test]
fn clear_only_frame_matches_explicit_clear() {
    let mut gfx = state(Viewport::new(3, 2), [10, 20, 30, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut renderer) = renderer_or_skip(store(&[])) else {
        return;
    };
    let out = renderer.render_frame(&frame).expect("render");
    assert_eq!((out.surface.width, out.surface.height), (3, 2));
    for y in 0..2 {
        for x in 0..3 {
            assert_eq!(pixel(&out, x, y), [10, 20, 30, 255], "pixel {x},{y}");
        }
    }
    assert_eq!(out.report.ops_total, 0);
    assert_eq!(out.stats.draw_calls, 0);
}

#[test]
fn asset_layer_composites_with_padded_rows() {
    let table = table();
    let mut gfx = state(Viewport::new(3, 2), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"A".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut renderer) = renderer_or_skip(store(&[(
        b"red.png",
        png_bytes_for(2, 2, Rgba([255, 0, 0, 255])),
    )])) else {
        return;
    };
    let out = renderer.render_frame(&frame).expect("render");

    assert_eq!((out.surface.width, out.surface.height), (3, 2));
    assert_close(pixel(&out, 0, 0), [255, 0, 0, 255], 1, "red 0,0");
    assert_close(pixel(&out, 1, 1), [255, 0, 0, 255], 1, "red 1,1");
    assert_close(
        pixel(&out, 2, 1),
        [255, 255, 255, 255],
        1,
        "uncovered clear",
    );
    // 主组直绘:只有 asset 图层 op 与 1 次 draw(DIV-GFX-008/041)。
    assert_eq!(out.report.ops_drawn, 1);
    assert_eq!(out.stats.draw_calls, 1);
    assert_eq!(out.stats.readback_bytes, 3 * 2 * 4);
}

/// 0.495 `FUN_00414ba4`:普通图层宽度 = `(FBX/10000) * 自然宽`
/// (同 y/FBY)。2×2 图缩到 50% 后只覆盖 1×1;GPU 与 soft 同像素。
#[test]
fn affine_scale_matches_soft() {
    let table = table();
    let mut gfx = state(Viewport::new(8, 8), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"S".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
                arg(&table, "CG", "X", Value::Int(2)),
                arg(&table, "CG", "Y", Value::Int(2)),
                arg(&table, "CG", "FBX", Value::Int(5000)),
                arg(&table, "CG", "FBY", Value::Int(5000)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let assets: [(&[u8], Vec<u8>); 1] = [(
        b"red.png".as_slice(),
        png_bytes_for(2, 2, Rgba([255, 0, 0, 255])),
    )];
    let Some(mut renderer) = renderer_or_skip(store(&assets)) else {
        return;
    };
    let out = renderer.render_frame(&frame).expect("render");

    assert_close(pixel(&out, 2, 2), [255, 0, 0, 255], 1, "scaled red 2,2");
    assert_close(
        pixel(&out, 3, 3),
        [255, 255, 255, 255],
        1,
        "scaled does not cover 3,3",
    );
    let soft = SoftRenderer::new(store(&assets)).render_frame(&frame);
    for y in 0..8 {
        for x in 0..8 {
            assert_eq!(
                pixel(&out, x, y),
                pixel_of_surface(&soft.surface, x, y),
                "gpu/soft mismatch at {x},{y}"
            );
        }
    }
}

#[test]
fn repeated_asset_uploads_once_and_cache_survives_frames() {
    let table = table();
    let mut gfx = state(Viewport::new(4, 4), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"A".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
                arg(&table, "CG", "X", Value::Int(2)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut renderer) = renderer_or_skip(store(&[(
        b"red.png",
        png_bytes_for(2, 2, Rgba([255, 0, 0, 255])),
    )])) else {
        return;
    };
    let first = renderer.render_frame(&frame).expect("render");
    // 同一资产被两层引用:只上传一次;draw = 2 个直绘图层。
    assert_eq!(first.stats.texture_uploads, 1);
    assert_eq!(first.stats.upload_bytes, 2 * 2 * 4);
    assert_eq!(first.report.ops_drawn, 2);
    assert_eq!(first.stats.draw_calls, 2);

    let second = renderer.render_frame(&frame).expect("render again");
    assert_eq!(second.stats.texture_uploads, 0, "second frame must reuse");
    assert_eq!(second.stats.total_texture_uploads, 1);
    assert_eq!(second.surface.rgba, first.surface.rgba);
    assert_eq!(second.stats.pipelines, 1, "only MODE 0 pipeline");
}

#[test]
fn unsupported_blend_counts_match_soft_backend() {
    let table = table();
    let mut gfx = state(Viewport::new(4, 4), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"M".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
                arg(&table, "CG", "MODE", Value::Int(4)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();

    let Some(mut gpu) = renderer_or_skip(store(&[(
        b"red.png",
        png_bytes_for(1, 1, Rgba([255, 0, 0, 255])),
    )])) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&[(
        b"red.png",
        png_bytes_for(1, 1, Rgba([255, 0, 0, 255])),
    )]));
    let soft_out = soft.render_frame(&frame);

    assert_eq!(gpu_out.report.passes, soft_out.report.passes);
    assert_eq!(gpu_out.report.ops_total, soft_out.report.ops_total);
    assert_eq!(gpu_out.report.ops_drawn, soft_out.report.ops_drawn);
    assert_eq!(
        gpu_out.report.skipped_ops_total,
        soft_out.report.skipped_ops_total
    );
    assert_eq!(gpu_out.report.skipped, soft_out.report.skipped);
    assert_eq!(gpu_out.report.layers, soft_out.report.layers);
    assert_eq!(
        gpu_out.report.visible_layers,
        soft_out.report.visible_layers
    );
    assert_eq!(
        gpu_out.report.offscreen_passes,
        soft_out.report.offscreen_passes
    );
    // 不做跨后端逐像素门禁(任务书 §0/§3):这里只对账计数与跳过原因。
}

#[test]
fn group_alpha_is_applied_once() {
    let table = table();
    let mut gfx = state(Viewport::new(4, 4), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b":/W0/G/".to_vec())),
                arg(&table, "CG", "A", Value::Int(128)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b":/W0/G/L".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut renderer) = renderer_or_skip(store(&[(
        b"red.png",
        png_bytes_for(4, 4, Rgba([255, 0, 0, 255])),
    )])) else {
        return;
    };
    let out = renderer.render_frame(&frame).expect("render");
    // 主组 G 的离屏内容是不透明红 (255,0,0);G 以 A=128 直接合成到白屏
    // (DIV-GFX-008/041 主组直绘:主窗口组没有自己的 RT,不存在“再乘一次
    // 组 alpha”):
    //   R = 255·a + 255·(1−a) = 255(a=128/255)
    //   G/B = 0·a + 255·(1−a) = 127
    // 屏幕是 opaque 窗口,最终读回 alpha 归一为 255(见 render_frame)。
    assert_close(pixel(&out, 0, 0), [255, 127, 127, 255], 2, "group alpha");
    assert_close(pixel(&out, 3, 3), [255, 127, 127, 255], 2, "group alpha");
}

/// Phase B 验收(EVID-J-02..05):RECTPAINT/2/3 在 soft 与 wgpu 上逐像素一致。
///
/// 同一帧:不透明红(RECTPAINT)、绿+alpha 0x80(RECTPAINT + RECTPAINT2);
/// 16 个像素中一半是半透明。填充是精确的 u8 运算,两后端应逐字节一致。
#[test]
fn rectpaint_family_matches_soft_backend() {
    let table = table();
    let mut gfx = state(Viewport::new(8, 4), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"R".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
                arg(&table, "CG", "SX", Value::Int(4)),
                arg(&table, "CG", "SY", Value::Int(4)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"R".to_vec())),
                arg(&table, "CGACT", "RECTPAINT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0x00FF0000)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"G".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
                arg(&table, "CG", "X", Value::Int(4)),
                arg(&table, "CG", "SX", Value::Int(4)),
                arg(&table, "CG", "SY", Value::Int(4)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"G".to_vec())),
                arg(&table, "CGACT", "RECTPAINT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0x0000FF00)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"G".to_vec())),
                arg(&table, "CGACT", "RECTPAINT2", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0x80)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();

    let Some(mut gpu) = renderer_or_skip(store(&[])) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("gpu render");
    let mut soft = SoftRenderer::new(store(&[]));
    let soft_out = soft.render_frame(&frame);

    let mut diff_pixels = 0usize;
    let mut max_diff = 0u8;
    for (gpu_px, soft_px) in gpu_out
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft_out.surface.rgba.chunks_exact(4))
    {
        let d = (0..4)
            .map(|i| gpu_px[i].abs_diff(soft_px[i]))
            .max()
            .unwrap();
        if d > 0 {
            diff_pixels += 1;
        }
        max_diff = max_diff.max(d);
    }
    println!(
        "rectpaint parity: diff_pixels={diff_pixels}/{} max_channel_diff={max_diff}",
        gpu_out.surface.rgba.len() / 4
    );
    assert_eq!(max_diff, 0, "RECTPAINT 像素应逐字节一致");
    assert_eq!(
        gpu_out.report, soft_out.report,
        "双后端 RenderReport 必须逐字段一致"
    );
}

/// `CGACT[TRANSITION]`:GPU 整数 lerp 必须与 soft `blend_transition` 逐字节一致。
///
/// 两个源都是资产(稳定 GPU 纹理)、目标层没有 CPU 消费者 ⇒ 走 GPU 合成;
/// 结果层直接绘制。逐像素断言覆盖 `SET=0/128/256` 三个端点/中点。
#[test]
fn cgact_transition_gpu_matches_soft_exactly() {
    let table = table();
    for (blend, label) in [(0i64, "f=0"), (128, "f=128"), (256, "f=256")] {
        let mut gfx = state(Viewport::new(4, 4), [0, 0, 0, 255]);
        gfx.consume_events(&[
            VmEvent::FrameStart { frame: 1 },
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"FROM".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"from".to_vec())),
                ],
            ),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"TO".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"to".to_vec())),
                ],
            ),
            call(
                1,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", Value::Str(b"FROM".to_vec())),
                    arg(&table, "CGACT", "ID2", Value::Str(b"TO".to_vec())),
                    arg(&table, "CGACT", "ID3", Value::Str(b"OUT".to_vec())),
                    arg(&table, "CGACT", "TRANSITION", Value::Int(1)),
                    arg(&table, "CGACT", "SET", Value::Int(blend)),
                ],
            ),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"OUT".to_vec())),
                    arg(&table, "CG", "SX", Value::Int(4)),
                    arg(&table, "CG", "SY", Value::Int(4)),
                ],
            ),
            VmEvent::FrameEnd { frame: 1 },
        ]);
        let frame = gfx.frame();
        let make_store = || {
            store(&[
                (b"from.png", png_bytes_for(4, 4, Rgba([200, 40, 10, 180]))),
                (b"to.png", png_bytes_for(4, 4, Rgba([20, 90, 240, 255]))),
            ])
        };
        let Some(mut gpu) = renderer_or_skip(make_store()) else {
            return;
        };
        let gpu_out = gpu.render_frame(&frame).expect("gpu render");
        let soft_out = SoftRenderer::new(make_store()).render_frame(&frame);

        let mut max_diff = 0u8;
        for (gpu_px, soft_px) in gpu_out
            .surface
            .rgba
            .chunks_exact(4)
            .zip(soft_out.surface.rgba.chunks_exact(4))
        {
            let d = (0..4)
                .map(|i| gpu_px[i].abs_diff(soft_px[i]))
                .max()
                .unwrap();
            max_diff = max_diff.max(d);
        }
        if max_diff != 0 {
            println!("--- {label} gpu vs soft ---");
            for (i, (g, s)) in gpu_out
                .surface
                .rgba
                .chunks_exact(4)
                .zip(soft_out.surface.rgba.chunks_exact(4))
                .enumerate()
            {
                if g != s {
                    println!("  px{} gpu={:?} soft={:?}", i, g, s);
                }
            }
        }
        assert_eq!(max_diff, 0, "{label}: GPU lerp 必须与 soft 逐字节一致");
        assert_eq!(
            gpu_out.report, soft_out.report,
            "{label}: 双后端 RenderReport 必须逐字段一致"
        );
        if blend < 256 {
            assert!(
                gpu_out.stats.layer_composites >= 1,
                "{label}: 应走 GPU 合成目标(实际 {})",
                gpu_out.stats.layer_composites
            );
        }
        // SET=255/256 的结果逐位等于 `to`,允许走别名快路径(0 次 lerp);
        // 像素与 RenderReport 的断言在上面已经覆盖。
    }
}

/// `CGACT[MERGE]`:GPU 整数合成(含链式 ping-pong)必须与 soft 逐字节一致。
#[test]
fn cgact_merge_gpu_matches_soft_exactly() {
    let table = table();
    let mut gfx = state(Viewport::new(4, 4), [0, 0, 0, 255]);
    let cg = |id: &[u8], file: &[u8], visible: bool| {
        let mut args = vec![
            arg(&table, "CG", "ID", Value::Str(id.to_vec())),
            arg(&table, "CG", "FILE", Value::Str(file.to_vec())),
        ];
        if !visible {
            args.push(arg(&table, "CG", "E", Value::Int(0)));
        }
        call(1, "CG", args)
    };
    let merge = |upper: &[u8], lower: &[u8]| {
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(upper.to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(lower.to_vec())),
                arg(&table, "CGACT", "MERGE", Value::Int(1)),
            ],
        )
    };
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        cg(b"L", b"base", true),
        cg(b"U1", b"top1", false),
        cg(b"U2", b"top2", false),
        merge(b"U1", b"L"),
        merge(b"U2", b"L"),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let make_store = || {
        store(&[
            (b"base.png", png_bytes_for(4, 4, Rgba([40, 120, 200, 255]))),
            (b"top1.png", png_bytes_for(4, 4, Rgba([220, 30, 20, 160]))),
            (b"top2.png", png_bytes_for(4, 4, Rgba([20, 230, 60, 90]))),
        ])
    };
    let Some(mut gpu) = renderer_or_skip(make_store()) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("gpu render");
    let soft_out = SoftRenderer::new(make_store()).render_frame(&frame);
    let mut max_diff = 0u8;
    for (gpu_px, soft_px) in gpu_out
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft_out.surface.rgba.chunks_exact(4))
    {
        let d = (0..4)
            .map(|i| gpu_px[i].abs_diff(soft_px[i]))
            .max()
            .unwrap();
        max_diff = max_diff.max(d);
    }
    assert_eq!(max_diff, 0, "GPU MERGE 必须与 soft 逐字节一致");
    assert_eq!(
        gpu_out.report, soft_out.report,
        "双后端 RenderReport 必须逐字段一致"
    );
    assert!(
        gpu_out.stats.layer_composites >= 1,
        "应走 GPU 合成目标(实际 {})",
        gpu_out.stats.layer_composites
    );
}

/// Phase A 验收(EVID-J-01):同一半透明帧,soft 与 wgpu 逐通道差 ≤1。
///
/// 组 A=128 的 4×4 红层覆盖整屏(内部合成半透明);最终屏幕是 opaque,
/// 读回 alpha 归一 255。控制断言改为检查帧里确实有 A<256 的组,避免拿
/// 全不透明帧做 0 差冒烟。
#[test]
fn semi_transparent_pixels_match_soft_within_one() {
    let table = table();
    let mut gfx = state(Viewport::new(4, 4), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b":/W0/G/".to_vec())),
                arg(&table, "CG", "A", Value::Int(128)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b":/W0/G/L".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let fixture = [(
        b"red.png".as_slice(),
        png_bytes_for(4, 4, Rgba([255, 0, 0, 255])),
    )];
    let Some(mut gpu) = renderer_or_skip(store(&fixture)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("gpu render");
    let mut soft = SoftRenderer::new(store(&fixture));
    let soft_out = soft.render_frame(&frame);

    let mut diff_pixels = 0usize;
    let mut max_diff = 0u8;
    for (gpu_px, soft_px) in gpu_out
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft_out.surface.rgba.chunks_exact(4))
    {
        let d = (0..4)
            .map(|i| gpu_px[i].abs_diff(soft_px[i]))
            .max()
            .unwrap();
        if d > 0 {
            diff_pixels += 1;
        }
        max_diff = max_diff.max(d);
    }
    println!(
        "semi-transparent parity: diff_pixels={diff_pixels}/{} max_channel_diff={max_diff}",
        gpu_out.surface.rgba.len() / 4
    );
    assert!(
        frame
            .layers
            .iter()
            .any(|layer| layer.is_group() && layer.alpha < 256),
        "controle: 必须有半透明组,否则测试无意义"
    );
    assert!(
        max_diff <= 1,
        "soft/wgpu 半透明像素逐通道差 {max_diff} > 1 (diff_pixels={diff_pixels})"
    );
    assert_eq!(
        gpu_out.report, soft_out.report,
        "双后端 RenderReport 必须逐字段一致"
    );
}

/// 转场始终走官方 effect Pass1(psC),与 `_DXMODE` 无关。
///
/// `FUN_00414ba4` `0x414dfa` 的门控只看“配对 + `TA>=1`”;
/// `_DXMODE` 只是脚本变量,不是渲染开关。
#[test]
fn transition_always_uses_engine_psc() {
    let build = |dx_mode: u32| {
        let table = table();
        let mut config = GfxConfig::new(Viewport::new(4, 4));
        config.clear = Clear::explicit([0, 0, 0, 255]);
        config.image_probe_order = vec![ImageFormat::Png];
        config.dx_mode = dx_mode;
        // 主窗口直接指向图像层,避免 W0 组离屏对 alpha 再做一次合成
        // (DIV-GFX-008/041 的已知契约差异);本测试只验证转场模型。
        config.main_layer_set = yu_gfx::LayerId::new(b":/W0/A".to_vec());
        let mut gfx = GfxState::new(table.clone(), config);
        gfx.consume_events(&[
            VmEvent::FrameStart { frame: 1 },
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"A".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"from".to_vec())),
                    arg(&table, "CG", "Z", Value::Int(10)),
                    arg(&table, "CG", "T", Value::Int(128)),
                    arg(&table, "CG", "TA", Value::Int(256)),
                    arg(&table, "CG", "TID", Value::Str(b"B".to_vec())),
                ],
            ),
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"B".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"mask".to_vec())),
                    arg(&table, "CG", "E", Value::Int(0)),
                ],
            ),
            VmEvent::FrameEnd { frame: 1 },
        ]);
        gfx.frame()
    };
    let assets = [
        (
            b"from.png".as_slice(),
            png_bytes_for(4, 4, Rgba([200, 100, 50, 255])),
        ),
        (
            b"mask.png".as_slice(),
            png_bytes_for(4, 4, Rgba([127, 0, 0, 255])),
        ),
    ];
    let Some(mut wgpu) = renderer_or_skip(store(&assets)) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&assets));

    let frame1 = build(1);
    let gpu1 = wgpu.render_frame(&frame1).expect("render dx1");
    let soft1 = soft.render_frame(&frame1);
    for (gpu_px, soft_px) in gpu1
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft1.surface.rgba.chunks_exact(4))
    {
        for i in 0..4 {
            assert!(
                gpu_px[i].abs_diff(soft_px[i]) <= 2,
                "dx1 soft/wgpu mismatch: {gpu_px:?} vs {soft_px:?}"
            );
        }
    }
    // psC 公式(TA=256,A=256,mask texel=127):
    // fade = 128/(256/(256/256+128))/256 ≈ 0.251953;
    // mask = (127+1)/256 = 0.5;
    // coverage = (0.251953 - 0.5*0.5)*256 = 0.5。
    // 源色 = from * 0.5 => [100,50,25]。
    let center = pixel(&gpu1, 2, 2);
    assert!(
        (96..=104).contains(&center[0])
            && (46..=54).contains(&center[1])
            && (21..=29).contains(&center[2]),
        "psC center {center:?} not in expected band"
    );

    // `_DXMODE=0` 也必须走同一条 psC 路径(`_DXMODE` 不是渲染开关)。
    let frame0 = build(0);
    let gpu0 = wgpu.render_frame(&frame0).expect("render dx0");
    let soft0 = soft.render_frame(&frame0);
    for (gpu_px, soft_px) in gpu0
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft0.surface.rgba.chunks_exact(4))
    {
        for i in 0..4 {
            assert!(
                gpu_px[i].abs_diff(soft_px[i]) <= 2,
                "dx0 soft/wgpu mismatch: {gpu_px:?} vs {soft_px:?}"
            );
        }
    }
    let center0 = pixel(&gpu0, 2, 2);
    assert!(
        (96..=104).contains(&center0[0])
            && (46..=54).contains(&center0[1])
            && (21..=29).contains(&center0[2]),
        "psC center at dx0 {center0:?} not in expected band"
    );
}

/// psC 的顶点 UV 必须使用本层内容的采样窗,不能直接 0..1 采整张共享纹理。
///
/// 立绘转场(`SP.TR(11)` 百叶窗)的层表面是共享缓冲上的子矩形;若 psC 忽略
/// `Content.uv`,整张缓冲会被压进立绘四边形(立绘高度/比例被压扁)。
#[test]
fn psc_transition_respects_source_uv_window() {
    let table = table();
    let assets = [
        (b"from.png".as_slice(), pattern_png(8, 8)),
        (
            b"mask.png".as_slice(),
            png_bytes_for(8, 8, Rgba([0, 0, 0, 255])),
        ),
    ];
    let Some(mut wgpu) = renderer_or_skip(store(&assets)) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&assets));
    let mut gfx = state(Viewport::new(8, 8), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"from".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"M".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"mask".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        // 水平镜像 = 纯采样修饰:内容 UV 窗变成 [1,0,0,1],层尺寸不变。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CGACT", "HORIZONTAL", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CG", "TID", Value::Str(b"M".to_vec())),
                arg(&table, "CG", "T", Value::Int(128)),
                arg(&table, "CG", "TA", Value::Int(256)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let gpu = wgpu.render_frame(&frame).expect("render psC uv");
    let soft_out = soft.render_frame(&frame);
    for (gpu_px, soft_px) in gpu
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft_out.surface.rgba.chunks_exact(4))
    {
        for i in 0..4 {
            assert!(
                gpu_px[i].abs_diff(soft_px[i]) <= 1,
                "psC 镜像内容 soft/wgpu mismatch: {gpu_px:?} vs {soft_px:?}"
            );
        }
    }
    // 水平镜像后 (0,0) 应取源右端 (7,0):(7*37)%251 = 8;
    // 若忽略 UV 窗会取到源 (0,0)=0。
    let out = pixel(&gpu, 0, 0);
    assert_eq!(out[0], 8, "psC 必须使用内容 UV 窗,实得 {out:?}");
}

/// MODE 3/5/6/7/9:soft 与 wgpu 的 blend 因子/两阶段归约逐像素一致。
/// 主窗口直接指向图像层,避免 W0 组离屏的二次 alpha 合成(DIV-GFX-008/041)。
#[test]
fn fixed_pipeline_modes_3_5_6_7_9_match_soft() {
    let expected: [(u32, [u8; 3]); 5] = [
        (3, [31, 24, 16]),
        (5, [209, 136, 114]),
        (6, [200, 100, 80]),
        (7, [40, 60, 50]),
        (9, [177, 113, 99]),
    ];
    let assets = [(
        b"src.png".as_slice(),
        png_bytes_for(2, 2, Rgba([200, 100, 50, 255])),
    )];
    let Some(mut wgpu) = renderer_or_skip(store(&assets)) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&assets));
    for (mode, rgb) in expected {
        let table = table();
        let mut config = GfxConfig::new(Viewport::new(2, 2));
        config.clear = Clear::explicit([40, 60, 80, 255]);
        config.image_probe_order = vec![ImageFormat::Png];
        config.main_layer_set = yu_gfx::LayerId::new(b":/W0/A".to_vec());
        let mut gfx = GfxState::new(table.clone(), config);
        gfx.consume_events(&[
            VmEvent::FrameStart { frame: 1 },
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"A".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"src".to_vec())),
                    arg(&table, "CG", "A", Value::Int(256)),
                    arg(&table, "CG", "MODE", Value::Int(i64::from(mode))),
                ],
            ),
            VmEvent::FrameEnd { frame: 1 },
        ]);
        let frame = gfx.frame();
        let gpu = wgpu.render_frame(&frame).expect("render mode");
        let soft_out = soft.render_frame(&frame);
        for (gpu_px, soft_px) in gpu
            .surface
            .rgba
            .chunks_exact(4)
            .zip(soft_out.surface.rgba.chunks_exact(4))
        {
            for i in 0..4 {
                assert!(
                    gpu_px[i].abs_diff(soft_px[i]) <= 1,
                    "MODE {mode}: {gpu_px:?} vs {soft_px:?}"
                );
            }
        }
        let center = pixel(&gpu, 1, 1);
        assert_eq!(&center[..3], &rgb[..], "MODE {mode} center {center:?}");
    }
}

// ---- 引擎显示缩放 effect Pass2/Pass3 -------------------------------------

/// 确定性 RGB 图案(alpha 全 255,避免层 alpha 干扰滤镜对拍)。
fn pattern_png(width: u32, height: u32) -> Vec<u8> {
    let image = RgbaImage::from_fn(width, height, |x, y| {
        Rgba([
            ((x * 37 + y * 11) % 251) as u8,
            ((x * 13 + y * 47) % 241) as u8,
            ((x * 71 + y * 29) % 239) as u8,
            255,
        ])
    });
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .expect("encode pattern");
    out
}

fn fullscreen_pattern_frame(
    table: &ParamTable,
    width: u32,
    height: u32,
) -> yu_gfx::CompositorFrame {
    let mut gfx = state(Viewport::new(width, height), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(table, "CG", "ID", Value::Str(b"A".to_vec())),
                arg(table, "CG", "FILE", Value::Str(b"pat".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    gfx.frame()
}

fn ref_texel(src: &[u8], width: u32, height: u32, x: i64, y: i64) -> [f32; 4] {
    let x = x.clamp(0, i64::from(width) - 1) as u32;
    let y = y.clamp(0, i64::from(height) - 1) as u32;
    let i = ((y as usize) * (width as usize) + x as usize) * 4;
    [
        f32::from(src[i]) / 255.0,
        f32::from(src[i + 1]) / 255.0,
        f32::from(src[i + 2]) / 255.0,
        f32::from(src[i + 3]) / 255.0,
    ]
}

fn ref_mix(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    let mut out = [0.0; 4];
    for i in 0..4 {
        out[i] = a[i] * (1.0 - t) + b[i] * t;
    }
    out
}

fn ref_encode(color: [f32; 4]) -> [u8; 4] {
    let mut out = [0u8; 4];
    for i in 0..4 {
        out[i] = (color[i].clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    out
}

/// psA 的三次权重(与 ps_2_0 常量 c2..c5 同式)。
fn cubic_weights(f: f32) -> [f32; 4] {
    let f2 = f * f;
    let f3 = f2 * f;
    [
        -f3 + 2.0 * f2 - f,
        f3 - 2.0 * f2 + 1.0,
        -f3 + f2 + f,
        f3 - f2,
    ]
}

/// 与 WGSL 同式的 CPU 参考:输出像素中心减半 texel → point tap → u8。
fn reference_scale(
    src: &[u8],
    width: u32,
    height: u32,
    output_width: u32,
    output_height: u32,
    filter: ScaleFilter,
) -> Vec<u8> {
    let mut out = vec![0u8; (output_width as usize) * (output_height as usize) * 4];
    for y in 0..output_height {
        for x in 0..output_width {
            let qx = (f64::from(x) + 0.5) * f64::from(width) / f64::from(output_width) - 0.5;
            let qy = (f64::from(y) + 0.5) * f64::from(height) / f64::from(output_height) - 0.5;
            let fx = (qx - qx.floor()) as f32;
            let fy = (qy - qy.floor()) as f32;
            let ix = qx.floor() as i64;
            let iy = qy.floor() as i64;
            let color = match filter {
                ScaleFilter::Sharp => {
                    let wx = ((fx - 0.5) * 1.25 + 0.5).clamp(0.0, 1.0);
                    let wy = ((fy - 0.5) * 1.25 + 0.5).clamp(0.0, 1.0);
                    let top = ref_mix(
                        ref_texel(src, width, height, ix, iy),
                        ref_texel(src, width, height, ix + 1, iy),
                        wx,
                    );
                    let bottom = ref_mix(
                        ref_texel(src, width, height, ix, iy + 1),
                        ref_texel(src, width, height, ix + 1, iy + 1),
                        wx,
                    );
                    ref_mix(top, bottom, wy)
                }
                ScaleFilter::Bicubic => {
                    let wx = cubic_weights(fx);
                    let wy = cubic_weights(fy);
                    let mut sum = [0.0f32; 4];
                    for (r, wy_r) in wy.iter().enumerate() {
                        for (c, wx_c) in wx.iter().enumerate() {
                            let tap =
                                ref_texel(src, width, height, ix - 1 + c as i64, iy - 1 + r as i64);
                            let weight = wx_c * wy_r;
                            for ch in 0..4 {
                                sum[ch] += tap[ch] * weight;
                            }
                        }
                    }
                    sum
                }
            };
            let encoded = ref_encode(color);
            let i = ((y as usize) * (output_width as usize) + x as usize) * 4;
            out[i..i + 4].copy_from_slice(&encoded);
        }
    }
    out
}

fn assert_scale_matches_reference(filter: ScaleFilter, output_width: u32, output_height: u32) {
    let table = table();
    let (width, height) = (8u32, 6u32);
    let frame = fullscreen_pattern_frame(&table, width, height);
    let assets = [(b"pat.png".as_slice(), pattern_png(width, height))];
    let Some(mut renderer) = renderer_or_skip(store(&assets)) else {
        return;
    };
    // 屏幕纹理 = 1:1 合成结果,作为滤镜参考的输入。
    let screen = renderer.render_frame(&frame).expect("screen render");
    let expected = reference_scale(
        &screen.surface.rgba,
        width,
        height,
        output_width,
        output_height,
        filter,
    );
    let out = renderer
        .render_frame_scaled(&frame, Viewport::new(output_width, output_height), filter)
        .expect("scaled render");
    assert_eq!(
        (out.surface.width, out.surface.height),
        (output_width, output_height)
    );
    assert_eq!(out.surface.rgba.len(), expected.len());
    for (index, (actual, want)) in out
        .surface
        .rgba
        .chunks_exact(4)
        .zip(expected.chunks_exact(4))
        .enumerate()
    {
        for channel in 0..4 {
            assert!(
                actual[channel].abs_diff(want[channel]) <= 1,
                "{filter:?} {output_width}x{output_height} pixel {index} \
                 actual={actual:?} expected={want:?}"
            );
        }
    }
}

#[test]
fn display_scale_1to1_reproduces_composited_screen() {
    // 8×6(2 的幂)与 7×5(非 2 的幂;覆盖 base*W 的 f32 舍入)。
    for (width, height) in [(8u32, 6u32), (7, 5)] {
        let table = table();
        let frame = fullscreen_pattern_frame(&table, width, height);
        let assets = [(b"pat.png".as_slice(), pattern_png(width, height))];
        let Some(mut renderer) = renderer_or_skip(store(&assets)) else {
            return;
        };
        let base = renderer.render_frame(&frame).expect("base render");
        assert_eq!(base.stats.draw_calls, 1);
        for filter in [ScaleFilter::Sharp, ScaleFilter::Bicubic] {
            let scaled = renderer
                .render_frame_scaled(&frame, Viewport::new(width, height), filter)
                .expect("scaled render");
            for (actual, want) in scaled
                .surface
                .rgba
                .chunks_exact(4)
                .zip(base.surface.rgba.chunks_exact(4))
            {
                for channel in 0..4 {
                    assert!(
                        actual[channel].abs_diff(want[channel]) <= 1,
                        "{width}x{height} {filter:?} 1:1 actual={actual:?} expected={want:?}"
                    );
                }
            }
            // 合成 1 次 draw + 缩放 1 次内部 draw。
            assert_eq!(scaled.stats.draw_calls, 2, "{filter:?}");
        }
    }
}

#[test]
fn display_scale_psb_matches_reference_upscale_and_downscale() {
    assert_scale_matches_reference(ScaleFilter::Sharp, 16, 12);
    assert_scale_matches_reference(ScaleFilter::Sharp, 5, 4);
}

#[test]
fn display_scale_psa_matches_reference_upscale_and_downscale() {
    assert_scale_matches_reference(ScaleFilter::Bicubic, 16, 12);
    assert_scale_matches_reference(ScaleFilter::Bicubic, 5, 4);
}

/// `DIV-GFX-052`:同层先 `RECTPAINT3` 再 `REVERSE`,两端必须逐像素一致。
///
/// 证据:脚本对 `SPLTRBUF` 先涂色再反色(`es_Sprite.yst:4233/6106` 的
/// `CGACT[REVERSE=1]`);引擎按命令顺序立即作用在同一纹理上(EVID-T-15)。
#[test]
fn reverse_after_rectpaint_matches_soft() {
    let table = table();
    let mut gfx = state(Viewport::new(2, 2), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"".to_vec())),
                arg(&table, "CG", "SX", Value::Int(2)),
                arg(&table, "CG", "SY", Value::Int(2)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CGACT", "RECTPAINT3", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0xFF102030)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CGACT", "REVERSE", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();

    let Some(mut gpu) = renderer_or_skip(store(&[])) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&[]));
    let soft_out = soft.render_frame(&frame);

    assert_eq!(gpu_out.report.ops_total, soft_out.report.ops_total);
    assert_eq!(gpu_out.report.ops_drawn, soft_out.report.ops_drawn);
    assert_eq!(gpu_out.report.skipped, soft_out.report.skipped);
    let soft_surface = soft_out_surface(&soft_out);
    assert_eq!(pixel(&gpu_out, 0, 0), pixel_of_surface(&soft_surface, 0, 0));
    // 0x10,0x20,0x30 反色 = 0xEF,0xDF,0xCF;alpha 保持 0xFF。
    assert_eq!(pixel(&gpu_out, 0, 0), [0xEF, 0xDF, 0xCF, 0xFF]);
}

fn soft_out_surface(out: &yu_backend_soft::RenderOutput) -> yu_backend_soft::Surface {
    (*out.surface).clone()
}

/// `text.font_init` 是各后端首刷必发的一次性耗时诊断(两后端独立加载,
/// 毫秒数必然不同):跨端比较时剔除该信息项,其余诊断仍逐字对齐。
fn comparable_text_diags(diags: &[String]) -> Vec<&String> {
    diags
        .iter()
        .filter(|d| !d.starts_with("text.font_init: "))
        .collect()
}

fn pixel_of_surface(surface: &yu_backend_soft::Surface, x: u32, y: u32) -> [u8; 4] {
    surface.pixel(x, y).expect("pixel inside surface")
}

#[test]
fn text_layout_frames_match_soft_exactly() {
    let Some(mut gpu) = renderer_or_skip(store(&[])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP text_layout_frames_match_soft_exactly: no system font");
        return;
    }
    let table = table();
    let mut gfx = state(Viewport::new(64, 32), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", yu_rt::value::Value::Str(b"TX".to_vec())),
                arg(&table, "CG", "FILE", yu_rt::value::Value::Str(Vec::new())),
                arg(&table, "CG", "SX", yu_rt::value::Value::Int(64)),
                arg(&table, "CG", "SY", yu_rt::value::Value::Int(32)),
            ],
        ),
    ]);
    let glyph = |bytes: &[u8], x: i64, full: bool| {
        yu_rt::text::TextStep::Glyph(yu_rt::text::TextGlyphDraw {
            codec: yu_rt::Codec::Cp932,
            bytes: bytes.iter().copied().collect(),
            full,
            x,
            y: 0,
            width: 20,
            height: 20,
            style: yu_rt::text::TextGlyphStyle {
                fg: 0x00FF_FFFF,
                bg: 0x00FF_FFFF,
                antialias: true,
                gradation: 0,
                bold: false,
            },
            draw_mode: 0,
            bno: 1,
        })
    };
    let mut text_frame = yu_rt::text::TextFrame {
        layer_id: b"TX".to_vec(),
        output_mode: 1,
        page_clear_seq: 0,
        cursor_x: 20,
        cursor_y: 0,
        click: false,
        bytes: b"A\x82\xB1B".to_vec(),
        flags: b"121".to_vec(),
        font: Default::default(),
        first_step: 0,
        total_steps: 1,
        steps: vec![glyph(b"A", 0, false)],
    };
    gfx.apply_text_frame(&text_frame);
    let frame = gfx.frame();
    assert_eq!(frame.text_layout.as_ref().map_or(0, |l| l.glyphs.len()), 1);
    let soft_out = soft.render_frame(&frame);
    let gpu_out = gpu.render_frame(&frame).expect("render");
    assert_eq!(soft_out.report.text_glyphs, 1);
    assert_eq!(gpu_out.report.text_glyphs, 1);
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "text frame must be pixel-identical across backends"
    );

    // 增量追加(官方逐字吐字):只补画尾部,两端仍逐字节一致。
    text_frame.first_step = 1;
    text_frame.total_steps = 3;
    text_frame.steps = vec![glyph(b"\x82\xB1", 10, true), glyph(b"B", 30, false)];
    gfx.apply_text_frame(&text_frame);
    let frame = gfx.frame();
    assert_eq!(frame.text_layout.as_ref().map_or(0, |l| l.glyphs.len()), 3);
    let soft_out = soft.render_frame(&frame);
    let gpu_out = gpu.render_frame(&frame).expect("render");
    assert_eq!(soft_out.report.text_glyphs, 3);
    assert_eq!(gpu_out.report.text_glyphs, 3);
    assert_eq!(
        comparable_text_diags(&soft_out.report.text_diags),
        comparable_text_diags(&gpu_out.report.text_diags)
    );
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "incremental text frames must stay pixel-identical"
    );
}

#[test]
fn cgact_text_layer_frames_match_soft_exactly() {
    let table = table();
    let Some(mut gpu) = renderer_or_skip(store(&[(
        b"dark.png",
        png_bytes_for(32, 32, Rgba([0, 0, 0, 255])),
    )])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[(
        b"dark.png",
        png_bytes_for(32, 32, Rgba([0, 0, 0, 255])),
    )]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP cgact_text_layer_frames_match_soft_exactly: no system font");
        return;
    }
    let mut gfx = state(Viewport::new(32, 32), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"TX".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"dark".to_vec())),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", Value::Int(16)),
                arg(&table, "FONT", "SY", Value::Int(16)),
                arg(&table, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"TX".to_vec())),
                arg(&table, "CGACT", "TEXT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0)),
                arg(&table, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    assert_eq!(frame.text_draws.len(), 1);

    let soft_out = soft.render_frame(&frame);
    let gpu_out = gpu.render_frame(&frame).expect("render");
    assert_eq!(soft_out.report.text_draws, 1);
    assert_eq!(gpu_out.report.text_draws, 1);
    assert_eq!(soft_out.report.text_glyphs, 1);
    assert_eq!(gpu_out.report.text_glyphs, 1);
    assert_eq!(
        comparable_text_diags(&soft_out.report.text_diags),
        comparable_text_diags(&gpu_out.report.text_diags)
    );
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "CGACT[TEXT] layer frame must be pixel-identical across backends"
    );
}

// ---------------------------------------------------------------- DIV-GFX-058
// 按钮快照与文本时序的跨端微场景(soft/wgpu 同帧逐像素一致)。

fn micro_green_pixels(surface: &yu_backend_soft::Surface) -> usize {
    surface
        .rgba
        .chunks_exact(4)
        .filter(|px| px[1] > 0 && px[1] >= px[0] && px[1] >= px[2])
        .count()
}

fn micro_events(table: &ParamTable, text_first: bool) -> Vec<VmEvent> {
    let font = || {
        call(
            1,
            "FONT",
            vec![
                arg(table, "FONT", "SX", Value::Int(16)),
                arg(table, "FONT", "SY", Value::Int(16)),
                arg(table, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        )
    };
    let text = || {
        call(
            1,
            "CGACT",
            vec![
                arg(table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg(table, "CGACT", "TEXT", Value::Int(1)),
                arg(table, "CGACT", "SET", Value::Int(0)),
                arg(table, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(table, "CGACT", "X", Value::Int(0)),
                arg(table, "CGACT", "Y", Value::Int(0)),
            ],
        )
    };
    let copy = || {
        call(
            1,
            "CGACT",
            vec![
                arg(table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg(table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(table, "CGACT", "COPY2", Value::Int(1)),
            ],
        )
    };
    let mut events = vec![
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(table, "CG", "ID", Value::Str(b"SRC".to_vec())),
                arg(table, "CG", "FILE", Value::Str(b"dark".to_vec())),
                arg(table, "CG", "E", Value::Int(0)),
                arg(table, "CG", "SX", Value::Int(16)),
                arg(table, "CG", "SY", Value::Int(16)),
            ],
        ),
        font(),
    ];
    if text_first {
        events.extend([text(), copy()]);
    } else {
        events.extend([copy(), text()]);
    }
    events.push(VmEvent::FrameEnd { frame: 1 });
    events
}

#[test]
fn snapshot_text_timing_matches_soft() {
    // 两个时序各渲染两帧,soft/wgpu 逐像素一致 + 方向性断言:
    // 先文本后 COPY ⇒ 快照带字;先 COPY 后文本 ⇒ 快照无字。
    for (text_first, name) in [(true, "text-then-copy"), (false, "copy-then-text")] {
        let table = table();
        let mut gfx = state(Viewport::new(16, 16), [255, 255, 255, 255]);
        gfx.consume_events(&micro_events(&table, text_first));
        let Some(mut gpu) = renderer_or_skip(store(&[(
            b"dark.png",
            png_bytes_for(16, 16, Rgba([0, 0, 0, 255])),
        )])) else {
            return;
        };
        let mut soft = SoftRenderer::new(store(&[(
            b"dark.png",
            png_bytes_for(16, 16, Rgba([0, 0, 0, 255])),
        )]));
        if !soft.text_composer().available() {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            println!("SKIP snapshot_text_timing_matches_soft({name}): no system font");
            return;
        }
        let soft_out = soft.render_frame(&gfx.frame());
        let gpu_out = gpu.render_frame(&gfx.frame()).expect("render");
        assert_eq!(
            soft_out.surface.rgba, gpu_out.surface.rgba,
            "{name}: frame 1 must be pixel-identical"
        );
        gfx.consume_events(&[
            VmEvent::FrameStart { frame: 2 },
            VmEvent::FrameEnd { frame: 2 },
        ]);
        let soft_out2 = soft.render_frame(&gfx.frame());
        let gpu_out2 = gpu.render_frame(&gfx.frame()).expect("render");
        assert_eq!(
            soft_out2.surface.rgba, gpu_out2.surface.rgba,
            "{name}: frame 2 must be pixel-identical"
        );
        let green = micro_green_pixels(&soft_out.surface);
        if text_first {
            assert!(green > 0, "{name}: snapshot must carry frozen glyphs");
            assert!(
                micro_green_pixels(&soft_out2.surface) > 0,
                "{name}: snapshot frozen across frames"
            );
        } else {
            assert_eq!(green, 0, "{name}: post-copy text must not enter snapshot");
            assert_eq!(
                micro_green_pixels(&soft_out2.surface),
                0,
                "{name}: snapshot stays frozen"
            );
        }
    }
}

#[test]
fn text_on_snapshot_layer_matches_soft() {
    // S4 标签形状:文本画在快照精灵层上,画一次、跨帧常驻;两端逐像素一致。
    let table = table();
    let mut gfx = state(Viewport::new(16, 16), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"BTN".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"dark".to_vec())),
                arg(&table, "CG", "SX", Value::Int(16)),
                arg(&table, "CG", "SY", Value::Int(16)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"BTN".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"LBL".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", Value::Int(16)),
                arg(&table, "FONT", "SY", Value::Int(16)),
                arg(&table, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"LBL".to_vec())),
                arg(&table, "CGACT", "TEXT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0)),
                arg(&table, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let Some(mut gpu) = renderer_or_skip(store(&[(
        b"dark.png",
        png_bytes_for(16, 16, Rgba([0, 0, 0, 255])),
    )])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[(
        b"dark.png",
        png_bytes_for(16, 16, Rgba([0, 0, 0, 255])),
    )]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP text_on_snapshot_layer_matches_soft: no system font");
        return;
    }
    let soft_out = soft.render_frame(&gfx.frame());
    let gpu_out = gpu.render_frame(&gfx.frame()).expect("render");
    assert!(
        micro_green_pixels(&soft_out.surface) > 0,
        "snapshot-layer label must render"
    );
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "frame 1 must be pixel-identical"
    );
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        VmEvent::FrameEnd { frame: 2 },
    ]);
    let soft_out2 = soft.render_frame(&gfx.frame());
    let gpu_out2 = gpu.render_frame(&gfx.frame()).expect("render");
    assert!(
        micro_green_pixels(&soft_out2.surface) > 0,
        "label persists across frames"
    );
    assert_eq!(
        soft_out2.surface.rgba, gpu_out2.surface.rgba,
        "frame 2 must be pixel-identical"
    );
}

/// `CGACT[MERGE]/[MERGE2]` 走 GPU 合成,与 soft 逐像素一致。
///
/// 合并模型:上层**表面**画到目标表面(一次带纹理 quad,不是逐像素循环)。
/// **勘误(2026-10-31)**:此处曾把这个模型归给 `FUN_004405a4`(0x4405a4),
/// 那是 `EMOTE` 域处理体(依赖 YSEmote.dll),不是 CGACT 的 MERGE;CGACT
/// 合并族的真实执行体尚未取证,当前依据是像素实测 + 手册文字。
/// `es_SPExec.yst:341` 的
/// `CGACT[ID=UP ID2=<快照层> MERGE=1]` 的 GPU 整数合成必须与 soft **逐字节**一致。
///
/// 半透明上下层(160/128)覆盖完整公式;断言 `layer_composites≥1` 证明走的是
/// 「blit 快照 → 临时槽 → 整数 shader 写回快照」的 GPU 路径。
#[test]
fn merge_on_snapshot_gpu_is_bit_exact() {
    let table = table();
    let mut gfx = state(Viewport::new(16, 16), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"low".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"UP".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"up".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"UP".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "MERGE", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let make_store = || {
        store(&[
            (b"low.png", png_bytes_for(16, 16, Rgba([0, 255, 0, 128]))),
            (b"up.png", png_bytes_for(16, 16, Rgba([200, 40, 60, 160]))),
        ])
    };
    let Some(mut gpu) = renderer_or_skip(make_store()) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("gpu render");
    let soft_out = SoftRenderer::new(make_store()).render_frame(&frame);
    let mut max_diff = 0u8;
    for (gpu_px, soft_px) in gpu_out
        .surface
        .rgba
        .chunks_exact(4)
        .zip(soft_out.surface.rgba.chunks_exact(4))
    {
        let d = (0..4)
            .map(|i| gpu_px[i].abs_diff(soft_px[i]))
            .max()
            .unwrap();
        max_diff = max_diff.max(d);
    }
    assert_eq!(max_diff, 0, "快照目标上的 GPU MERGE 必须与 soft 逐字节一致");
    assert_eq!(
        gpu_out.report, soft_out.report,
        "RenderReport 必须逐字段一致"
    );
    assert!(
        gpu_out.stats.layer_composites >= 1,
        "应走 GPU 合成目标(实际 {})",
        gpu_out.stats.layer_composites
    );
}

/// `CGACT[ID="sp.tmpB" ID2=<快照层> MERGE=1 X=@MGX Y=@MGY]` 每帧一条,
/// 走 CPU 会让 render 出现 30ms 级尖峰(实测 p95 39.6→11.1ms)。
///
/// 语义差异必须保住:`MERGE` 只写 RGB(目标 alpha 保持),`MERGE2` 连 alpha
/// 一起写。
#[test]
fn merge_on_snapshot_layer_matches_soft() {
    for (merge2, name) in [(false, "merge"), (true, "merge2")] {
        let table = table();
        let mut gfx = state(Viewport::new(16, 16), [255, 255, 255, 255]);
        let flag = if merge2 { "MERGE2" } else { "MERGE" };
        let mut events = vec![
            VmEvent::FrameStart { frame: 1 },
            // 下层:半透明绿(alpha=128),作为快照目标(COPY2 生成快照)。
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"low".to_vec())),
                ],
            ),
            call(
                1,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", Value::Str(b"LOW".to_vec())),
                    arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                    arg(&table, "CGACT", "COPY2", Value::Int(1)),
                ],
            ),
            // 快照层的 alpha 来自源的像素;确保源层不被视图 alpha 影响。
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                    arg(&table, "CG", "E", Value::Int(0)),
                ],
            ),
            // 上层:不透明红。
            call(
                1,
                "CG",
                vec![
                    arg(&table, "CG", "ID", Value::Str(b"UP".to_vec())),
                    arg(&table, "CG", "FILE", Value::Str(b"up".to_vec())),
                ],
            ),
            call(
                1,
                "CGACT",
                vec![
                    arg(&table, "CGACT", "ID", Value::Str(b"UP".to_vec())),
                    arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                    arg(&table, "CGACT", flag, Value::Int(1)),
                ],
            ),
        ];
        events.push(VmEvent::FrameEnd { frame: 1 });
        gfx.consume_events(&events);

        let entries: &[(&[u8], Vec<u8>)] = &[
            (b"low.png", png_bytes_for(16, 16, Rgba([0, 255, 0, 128]))),
            (b"up.png", png_bytes_for(16, 16, Rgba([255, 0, 0, 255]))),
        ];
        let Some(mut gpu) = renderer_or_skip(store(entries)) else {
            return;
        };
        let mut soft = SoftRenderer::new(store(entries));
        let soft_out = soft.render_frame(&gfx.frame());
        let gpu_out = gpu.render_frame(&gfx.frame()).expect("render");

        // 屏幕呈现会把整帧 alpha 规范成不透明(`force_opaque`),所以 alpha
        // 只在**快照层面**有意义:这里断言 RGB 被上层覆盖,并逐像素与
        // soft 对齐 —— soft 的 `apply_merge` 就是官方语义的参考实现
        // (`merge2=false` 只写 RGB)。
        let actual = pixel(&gpu_out, 8, 8);
        assert!(
            actual[0] >= 250 && actual[1] <= 5,
            "{name}: RGB 必须被上层红色覆盖,得到 {actual:?}"
        );
        let soft_rgba = &soft_out.surface.rgba;
        let soft_px = [
            soft_rgba[(8 * soft_out.surface.width as usize + 8) * 4],
            soft_rgba[(8 * soft_out.surface.width as usize + 8) * 4 + 1],
            soft_rgba[(8 * soft_out.surface.width as usize + 8) * 4 + 2],
            soft_rgba[(8 * soft_out.surface.width as usize + 8) * 4 + 3],
        ];
        assert_close(actual, soft_px, 2, name);
    }
}

/// 同一帧「先 `COPY` 建快照、再 `SIZE2` 采样该快照」:快照表面的尺寸在
/// **命令时刻**就已定稿(官方 `FUN_0042f809` 建表面并把区域尺寸写回层),
/// 后续加工不得因为 GPU 目标尚未创建而整层跳过。
///
/// 语料 `es_SPExec.yst` 的立绘归位正是这个形状
/// (`CGACT[COPY2=1 ID=SPLBUFa601 ID2=SPLBUF601]` → `SIZE2`),旧实现那一帧
/// 报 `gfx.imageop.source.snapshot_missing`,立绘整层消失一帧(2026-10-27
/// 逐帧像素实测)。
#[test]
fn size_after_copy_in_same_frame_keeps_snapshot_dims() {
    let table = table();
    let mut gfx = state(Viewport::new(16, 16), [0, 0, 0, 255]);
    let mut events = vec![
        VmEvent::FrameStart { frame: 1 },
        // 源层:8×8 纯红。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"src".to_vec())),
            ],
        ),
        // 复制到缓冲层(BUF 只有 `FILE=""` 的占位尺寸)。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"BUF".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        // 同一帧:把缓冲层的整块 8×8 采样铺到 OUT 的 16×16。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"OUT".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"out".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"BUF".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"OUT".to_vec())),
                arg(&table, "CGACT", "SIZE2", Value::Int(1)),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
                arg(&table, "CGACT", "X2", Value::Int(7)),
                arg(&table, "CGACT", "Y2", Value::Int(7)),
                arg(&table, "CGACT", "SX", Value::Int(16)),
                arg(&table, "CGACT", "SY", Value::Int(16)),
            ],
        ),
    ];
    events.push(VmEvent::FrameEnd { frame: 1 });
    gfx.consume_events(&events);

    let entries: &[(&[u8], Vec<u8>)] = &[
        (b"src.png", png_bytes_for(8, 8, Rgba([255, 0, 0, 255]))),
        (b"out.png", png_bytes_for(16, 16, Rgba([0, 0, 0, 0]))),
    ];
    let Some(mut gpu) = renderer_or_skip(store(entries)) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(entries));
    let soft_out = soft.render_frame(&gfx.frame());
    let gpu_out = gpu.render_frame(&gfx.frame()).expect("render");

    let reasons: Vec<&str> = gpu_out
        .report
        .skipped
        .iter()
        .map(|skip| skip.reason.as_str())
        .collect();
    assert!(
        !reasons.iter().any(|r| r.contains("snapshot_missing")),
        "同一帧 COPY→SIZE2 不得报快照缺失,得到 {reasons:?}"
    );
    let actual = pixel(&gpu_out, 8, 8);
    println!(
        "gpu px={:?} soft px={:?}",
        actual,
        pixel_of_surface(&soft_out_surface(&soft_out), 8, 8)
    );
    println!("gpu report={:?}", gpu_out.report);
    println!("soft report={:?}", soft_out.report);
    assert!(
        actual[0] >= 250 && actual[1] <= 5 && actual[2] <= 5,
        "快照内容必须被采样到 OUT,得到 {actual:?}"
    );
    let soft_px = pixel_of_surface(&soft_out.surface, 8, 8);
    assert_close(actual, soft_px, 2, "size_after_copy");
}

/// `es_SPExec.yst` 的立绘换差分形态:
/// `COPY(快照) → RECTPAINT3 SET=0(清成透明) → MERGE(把上层 sp.tmpB 叠上去)`。
///
/// 回归证据(2026-10-28):GPU 快照 MERGE 把**已被 `RECTPAINT3` 清空**的表面
/// 当「下层」,而 `MERGE` 只写 RGB、保留目标 alpha(`merge.wgsl` 的
/// `out.a = lower.a`)⇒ 结果为 alpha 全 0。`SPLBUF` 层以该快照为源时整层在
/// `SRCALPHA` 混合里被抹掉,立绘在眨眼/换差分的过渡帧消失 8 帧
/// (`dir1-real` 实测 engine f=2651..2658、2894..2900)。
///
/// CPU 参考路径的「下层」是 COPY 时刻冻结的像素(`snapshot_pixels`),所以
/// 这种「同帧先改写表面」的形态必须回退 CPU:GPU 用当前(已清空)纹理替换
/// 不了它。
///
/// **基准是回归前的 wgpu 行为**(`dfa7b0b`/HEAD),不是 soft:`MERGE` 保留
/// 下层 alpha 时,soft 的快照下层就是被清空的那张表面 ⇒ alpha=0 ⇒ 该像素
/// 纯黑,soft 在这个形态下本来就丢图层(既有分歧,
/// `DIV-GFX-063` §2.4「MERGE/MERGE2 的 alpha 公式缺 REA 级验证」)。
/// 本测试只守本次回归:快照必须以 COPY 时刻像素为基面合成,结果可见。
#[test]
fn merge_after_rectpaint_clear_on_snapshot_writes_alpha() {
    let table = table();
    let mut gfx = state(Viewport::new(16, 16), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        // 下层源层:LOW(取其像素做快照)。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"low".to_vec())),
            ],
        ),
        // COPY2:LOW → DST 快照。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        // 同帧:DST 表面被 RECTPAINT3 SET=0 清成 (0,0,0,0)。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "RECTPAINT3", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0)),
            ],
        ),
        // 上层:不透明红。
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"UP".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"up".to_vec())),
            ],
        ),
        // MERGE:UP 叠到 DST。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"UP".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "MERGE", Value::Int(1)),
            ],
        ),
        // 只留快照层可见:上下层都隐藏,屏幕像素只能来自 DST 的表面。
        // (否则 UP 自己就画成红,断言对「快照被清成空」不敏感。)
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"LOW".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"UP".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let entries: &[(&[u8], Vec<u8>)] = &[
        (b"low.png", png_bytes_for(16, 16, Rgba([0, 255, 0, 200]))),
        (b"up.png", png_bytes_for(16, 16, Rgba([255, 0, 0, 255]))),
    ];
    let Some(mut gpu) = renderer_or_skip(store(entries)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(entries));
    let soft_out = soft.render_frame(&frame);

    assert_eq!(gpu_out.report.ops_total, soft_out.report.ops_total);
    assert_eq!(gpu_out.report.ops_drawn, soft_out.report.ops_drawn);
    assert_eq!(gpu_out.report.skipped, soft_out.report.skipped);

    // 归一口径(见 `merge.wgsl` 头注;依据像素实测,非 RE):
    //   COPY2 → RECTPAINT3 SET=0(目标 alpha=0) → MERGE(上层不透明红)
    // ⇒ out.a = a + la·(1−a) = 255、RGB = 红,**整层可见**。
    // 旧实现「MERGE 保留目标 alpha」会让清空后的整层 alpha=0,经 SRCALPHA
    // 混合整层消失 —— 实机表现就是眨眼/换差分闪屏(skipped=0、只有 alpha 全零)。
    let actual = pixel(&gpu_out, 8, 8);
    let expected = pixel_of_surface(&soft_out_surface(&soft_out), 8, 8);
    assert_eq!(
        actual, expected,
        "MERGE 写 alpha 后的结果必须与 soft 逐像素一致(两后端同一语义)"
    );
    assert!(
        actual[0] >= 245 && actual[1] <= 5 && actual[2] <= 5,
        "MERGE 必须写 alpha(清空后仍可见,不闪),得到 {actual:?}"
    );
}

/// 同一层换文本(基面不变)时不得再做同步 GPU 读回。
/// 语料角色出场帧实测 2 次全屏读回 = 69ms;此测试盯住回归。
/// 有 GPU 文本 pass 时直接写常驻表面;不支持时回退到 CPU 基面缓存。
#[test]
fn cgact_text_reuses_cached_cpu_base_across_text_changes() {
    let table = table();
    let Some(mut gpu) = renderer_or_skip(store(&[(
        b"dark.png",
        png_bytes_for(32, 32, Rgba([0, 0, 0, 255])),
    )])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[(
        b"dark.png",
        png_bytes_for(32, 32, Rgba([0, 0, 0, 255])),
    )]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP cgact_text_reuses_cached_cpu_base_across_text_changes: no system font");
        return;
    }
    gpu.text_composer().set_base_cache_enabled(true);
    let mut gfx = state(Viewport::new(32, 32), [255, 255, 255, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"TX".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"dark".to_vec())),
            ],
        ),
        call(
            1,
            "FONT",
            vec![
                arg(&table, "FONT", "SX", Value::Int(16)),
                arg(&table, "FONT", "SY", Value::Int(16)),
                arg(&table, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"TX".to_vec())),
                arg(&table, "CGACT", "TEXT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0)),
                arg(&table, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame1 = gfx.frame();
    let _ = gpu.render_frame(&frame1).expect("render frame 1");
    let first = gpu.render_phases();

    // 只改文本(基面 identity 不变):第二帧应命中基面缓存。
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"TX".to_vec())),
                arg(&table, "CGACT", "TEXT", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(0)),
                arg(&table, "CGACT", "SETSTR", Value::Str(b"B".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
            ],
        ),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    let frame2 = gfx.frame();
    let gpu_out = gpu.render_frame(&frame2).expect("render frame 2");
    let second = gpu.render_phases();
    let soft_out = soft.render_frame(&frame2);
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "cached-base text frame must stay pixel-identical across backends"
    );
    assert_eq!(
        first.text_cpu_readbacks, 0,
        "资产层首次文本应走资产 CPU 纹理快路径,不得读回(first rb={} asset={}us)",
        first.text_cpu_readbacks, first.text_cpu_asset_us
    );
    assert!(
        second.text_cpu_readbacks == 0,
        "换文本不得再同步 GPU 读回(first={:?} second rb={} cached={})",
        first.text_cpu_readbacks,
        second.text_cpu_readbacks,
        second.text_cpu_cached
    );
    if second.text_gpu_layers > 0 {
        assert!(
            second.text_gpu_draws >= 1,
            "GPU 文本路径应至少编码一次字形写(gpu draws={})",
            second.text_gpu_draws
        );
    } else {
        assert!(
            second.text_cpu_cached >= 1,
            "无 GPU 文本路径时第二帧应命中文本基面缓存(second cached={})",
            second.text_cpu_cached
        );
    }
}

/// `CGACT[BLUR/BLUR2..6]`:两遍盒式模糊,两后端逐像素一致。
///
/// 期望值手算(官方 0.495 `FUN_00431d28` / `FUN_00434b7c` 的算法):
/// 3×1 的层,R 通道自左向右 = [0, 100, 200],`SET=1` ⇒ 半径 1。
/// 水平遍(窗口在边界收缩,除数 = 实际像素数):
///   x0:(0+100)/2=50;x1:(0+100+200)/3=100;x2:(100+200)/2=150;
/// 垂直遍(只有一行)⇒ 不变。alpha 不参与平均 ⇒ 三列都保持 255。
#[test]
fn blur_is_two_pass_box_and_matches_soft() {
    let table = table();
    let mut gfx = state(Viewport::new(3, 1), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"grad.png".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CGACT", "BLUR", Value::Int(1)),
                arg(&table, "CGACT", "SET", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();

    let grad = RgbaImage::from_fn(3, 1, |x, _| Rgba([(x as u8) * 100, 0, 0, 255]));
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(grad.as_raw(), 3, 1, ExtendedColorType::Rgba8)
        .expect("encode fixture");

    let Some(mut gpu) = renderer_or_skip(store(&[(b"grad.png", png.clone())])) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&[(b"grad.png", png)]));
    let soft_out = soft.render_frame(&frame);
    assert!(
        gpu_out.report.skipped.is_empty(),
        "BLUR 不得被跳过: {:?}",
        gpu_out.report.skipped
    );
    let soft_surface = soft_out_surface(&soft_out);
    for x in 0..3u32 {
        assert_eq!(
            pixel(&gpu_out, x, 0),
            pixel_of_surface(&soft_surface, x, 0),
            "x={x} 两后端不一致"
        );
    }
    let got: Vec<u8> = (0..3).map(|x| pixel(&gpu_out, x, 0)[0]).collect();
    assert_eq!(got, vec![50, 100, 150], "盒式模糊手算值");
    for x in 0..3 {
        assert_eq!(pixel(&gpu_out, x, 0)[3], 0xFF, "alpha 必须保持");
    }
}

// 滤镜族跨后端对拍用例(追加到 tests/wgpu.rs 末尾)。
//
// 这一组把「与 soft 逐像素一致」作为唯一判据:滤镜族全是整数运算,
// 取证见 `docs/divergences/DIV-GFX-063`。

/// 唯一色夹具:`R = x*10`、`G = y*10`、`B = 7`、`A = 255`。
fn grid_png(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::from_fn(w, h, |x, y| Rgba([(x * 10) as u8, (y * 10) as u8, 7, 255]));
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(img.as_raw(), w, h, ExtendedColorType::Rgba8)
        .expect("encode grid fixture");
    png
}

/// 在 w×h 夹具上跑一个 `CGACT` 动作,返回 (wgpu 输出, soft 输出)。
fn run_filter_parity_sized(
    action: &str,
    extra: Vec<(&str, Value)>,
    w: u32,
    h: u32,
) -> Option<(WgpuRenderOutput, yu_backend_soft::RenderOutput)> {
    let table = table();
    let mut gfx = state(Viewport::new(w, h), [0, 0, 0, 255]);
    let mut params = vec![
        arg(&table, "CGACT", "ID", Value::Str(b"T".to_vec())),
        arg(&table, "CGACT", action, Value::Int(1)),
    ];
    for (name, value) in extra {
        params.push(arg(&table, "CGACT", name, value));
    }
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"T".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"grid5.png".to_vec())),
            ],
        ),
        call(1, "CGACT", params),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let png = grid_png(w, h);
    let mut gpu = renderer_or_skip(store(&[(b"grid5.png", png.clone())]))?;
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&[(b"grid5.png", png)]));
    let soft_out = soft.render_frame(&frame);
    Some((gpu_out, soft_out))
}

fn run_filter_parity(
    action: &str,
    extra: Vec<(&str, Value)>,
) -> Option<(WgpuRenderOutput, yu_backend_soft::RenderOutput)> {
    run_filter_parity_sized(action, extra, 5, 5)
}

/// 逐像素对拍,并断言动作没有被跳过。
fn assert_filter_parity(
    action: &str,
    gpu_out: &WgpuRenderOutput,
    soft_out: &yu_backend_soft::RenderOutput,
) {
    assert!(
        gpu_out.report.skipped.is_empty(),
        "{action} 不得被跳过: {:?}",
        gpu_out.report.skipped
    );
    let soft_surface = soft_out_surface(soft_out);
    let (w, h) = (gpu_out.surface.width, gpu_out.surface.height);
    for y in 0..h {
        for x in 0..w {
            assert_eq!(
                pixel(gpu_out, x, y),
                pixel_of_surface(&soft_surface, x, y),
                "{action} ({x},{y}) 两后端不一致"
            );
        }
    }
}

/// `RASTER` 族:`SET` 是**幅度**、`SET2` 是**相位(度)**;
/// 位移与角度表全部**向零截断**(官方 `fistp` + 控制字 `0xC00`)。
///
/// `SET=2 SET2=60` ⇒ `trunc(sin60°·2) = 1` ⇒ 每行右移 1;
/// 水平下标夹到 `x1-1`(官方原样,末列复用倒数第二列)。
#[test]
fn raster_shifts_rows_by_sin_on_gpu_and_matches_soft() {
    let Some((gpu_out, soft_out)) = run_filter_parity(
        "RASTER",
        vec![("SET", Value::Int(2)), ("SET2", Value::Int(60))],
    ) else {
        return;
    };
    assert_filter_parity("RASTER", &gpu_out, &soft_out);
    assert_eq!(pixel(&gpu_out, 0, 0), [10, 0, 7, 255]);
    assert_eq!(pixel(&gpu_out, 1, 2), [20, 20, 7, 255]);
    assert_eq!(pixel(&gpu_out, 4, 2), [30, 20, 7, 255], "末列夹到 x1-1");
}

/// `RASTER2`:只有垂直位移(`SET=3 SET2=60` ⇒ 列相位 `trunc(cos·3)` 恒为 1)。
#[test]
fn raster2_shifts_columns_by_cos_on_gpu_and_matches_soft() {
    let Some((gpu_out, soft_out)) = run_filter_parity(
        "RASTER2",
        vec![("SET", Value::Int(3)), ("SET2", Value::Int(60))],
    ) else {
        return;
    };
    assert_filter_parity("RASTER2", &gpu_out, &soft_out);
    assert_eq!(pixel(&gpu_out, 0, 0), [0, 10, 7, 255]);
    assert_eq!(pixel(&gpu_out, 2, 3), [20, 40, 7, 255]);
    assert_eq!(pixel(&gpu_out, 2, 4), [20, 40, 7, 255], "末行夹到 y1");
}

/// `RASTER3`:两个方向叠加(`FUN_00431658` 的 `variant=3`)。
#[test]
fn raster3_combines_both_axes_on_gpu_and_matches_soft() {
    let Some((gpu_out, soft_out)) = run_filter_parity(
        "RASTER3",
        vec![("SET", Value::Int(2)), ("SET2", Value::Int(45))],
    ) else {
        return;
    };
    assert_filter_parity("RASTER3", &gpu_out, &soft_out);
    assert_eq!(pixel(&gpu_out, 0, 0), [10, 10, 7, 255]);
    assert_eq!(pixel(&gpu_out, 2, 2), [30, 30, 7, 255]);
}

/// `WHIRLPOOL`:`FUN_00437368`,半径线性的旋涡 + 定点角度表。
#[test]
fn whirlpool_rotates_by_radius_on_gpu_and_matches_soft() {
    let Some((gpu_out, soft_out)) = run_filter_parity("WHIRLPOOL", vec![("SET", Value::Int(900))])
    else {
        return;
    };
    assert_filter_parity("WHIRLPOOL", &gpu_out, &soft_out);
    assert_eq!(pixel(&gpu_out, 2, 2), [20, 20, 7, 255], "圆心不动");
    assert_eq!(pixel(&gpu_out, 3, 2), [20, 20, 7, 255], "(3,2) ← (2,2)");
    // 半径向零截断:hypot(2,2)=2.83 ⇒ r=2(不是四舍五入的 3)。
    assert_eq!(pixel(&gpu_out, 0, 0), [20, 0, 7, 255], "(0,0) ← (2,0)");
}

/// `DIFFUSION`:`FUN_004358d4` 的 2×2 置换;每块消耗一个 CRT `rand()`。
#[test]
fn diffusion_permutes_blocks_on_gpu_and_matches_soft() {
    let Some((gpu_out, soft_out)) = run_filter_parity("DIFFUSION", vec![("SET", Value::Int(2))])
    else {
        return;
    };
    assert_filter_parity("DIFFUSION", &gpu_out, &soft_out);
    for y in 0..5 {
        for x in 0..5 {
            assert_eq!(pixel(&gpu_out, x, y)[3], 255, "({x},{y}) alpha 必须保留");
        }
    }
    let mut before: Vec<[u8; 3]> = (0..5u32)
        .flat_map(|y| (0..5u32).map(move |x| [(x * 10) as u8, (y * 10) as u8, 7]))
        .collect();
    let mut after: Vec<[u8; 3]> = Vec::new();
    for y in 0..5u32 {
        for x in 0..5u32 {
            let p = pixel(&gpu_out, x, y);
            after.push([p[0], p[1], p[2]]);
        }
    }
    before.sort_unstable();
    after.sort_unstable();
    assert_eq!(before, after, "DIFFUSION 只重排像素,不改变颜色集合");
}

/// `DIFFUSION` 的块网格随尺寸变化(奇偶边界、`SET/2` 多轮),逐尺寸对拍。
#[test]
fn diffusion_matches_soft_across_sizes() {
    for (w, h, set) in [
        (4u32, 4u32, 2i64),
        (6, 6, 2),
        (7, 5, 2),
        (5, 7, 2),
        (8, 3, 2),
        (3, 8, 2),
        (8, 8, 8),
        (9, 6, 4),
    ] {
        let Some((gpu_out, soft_out)) =
            run_filter_parity_sized("DIFFUSION", vec![("SET", Value::Int(set))], w, h)
        else {
            return;
        };
        assert!(
            gpu_out.report.skipped.is_empty(),
            "DIFFUSION {w}x{h} 不得被跳过: {:?}",
            gpu_out.report.skipped
        );
        let soft_surface = soft_out_surface(&soft_out);
        for y in 0..h {
            for x in 0..w {
                assert_eq!(
                    pixel(&gpu_out, x, y),
                    pixel_of_surface(&soft_surface, x, y),
                    "DIFFUSION {w}x{h} SET={set} ({x},{y}) 两后端不一致"
                );
            }
        }
    }
}

/// `SAIDO` / `AKARUSA` / `SEPIA` 三个颜色滤镜(官方全是整数公式)。
#[test]
fn saido_akarusa_sepia_match_soft() {
    for (action, set) in [
        ("SAIDO", Some(64i64)),
        ("SAIDO", Some(192)),
        ("SAIDO", Some(0)),
        ("AKARUSA", Some(192)),
        ("AKARUSA", Some(64)),
        ("SEPIA", None),
    ] {
        let extra = match set {
            Some(v) => vec![("SET", Value::Int(v))],
            None => vec![],
        };
        let Some((gpu_out, soft_out)) = run_filter_parity(action, extra) else {
            return;
        };
        assert_filter_parity(action, &gpu_out, &soft_out);
    }
    // 手算锚点:AKARUSA 是加法偏移 ⇒ (0,0) 原色 [0,0,7] 各通道 +64。
    let Some((gpu_out, _)) = run_filter_parity("AKARUSA", vec![("SET", Value::Int(192))]) else {
        return;
    };
    assert_eq!(pixel(&gpu_out, 0, 0), [64, 64, 71, 255]);
}

/// `CG[MID]`:target.a = mask.r。GPU 与 soft 逐像素一致,且 mask R=0 的
/// 像素被压成透明(只剩黑底),不是原图的红色。
#[test]
fn mid_mask_red_channel_matches_soft() {
    let table = table();
    let mut mask = RgbaImage::new(2, 2);
    mask.put_pixel(0, 0, Rgba([0, 9, 9, 255]));
    for y in 0..2 {
        for x in 0..2 {
            if (x, y) != (0, 0) {
                mask.put_pixel(x, y, Rgba([255, 9, 9, 255]));
            }
        }
    }
    let mut mask_png = Vec::new();
    PngEncoder::new(&mut mask_png)
        .write_image(mask.as_raw(), 2, 2, ExtendedColorType::Rgba8)
        .expect("encode mask");
    let entries = [
        (
            b"red.png".as_slice(),
            png_bytes_for(2, 2, Rgba([255, 0, 0, 255])),
        ),
        (b"mask.png".as_slice(), mask_png),
    ];
    let mut gfx = state(Viewport::new(2, 2), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"L".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
                arg(&table, "CG", "SX", Value::Int(2)),
                arg(&table, "CG", "SY", Value::Int(2)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"M".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"mask".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
                arg(&table, "CG", "SX", Value::Int(2)),
                arg(&table, "CG", "SY", Value::Int(2)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"L".to_vec())),
                arg(&table, "CG", "MID", Value::Str(b"M".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut gpu) = renderer_or_skip(store(&entries)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&entries));
    let soft_out = soft.render_frame(&frame);
    assert_eq!(gpu_out.surface.rgba, soft_out.surface.rgba);
    assert_eq!(gpu_out.surface.pixel(0, 0), Some([0, 0, 0, 255]));
    assert_eq!(gpu_out.surface.pixel(1, 0), Some([255, 0, 0, 255]));
}

/// `CG[MID]` 要求两层表面宽高相等(REA `0x42a862..0x42a88c`)。
/// 层声明尺寸未知时 gfx 不能提前判定,后端必须按实际纹理尺寸拒绝;
/// wgpu 不得把 3×3 mask 拉伸到 2×2 目标。两后端跳过口径与像素一致。
#[test]
fn mid_mask_size_mismatch_is_skipped_by_both_backends() {
    let table = table();
    let entries = [
        (
            b"red.png".as_slice(),
            png_bytes_for(2, 2, Rgba([255, 0, 0, 255])),
        ),
        (
            b"mask.png".as_slice(),
            png_bytes_for(3, 3, Rgba([0, 9, 9, 255])),
        ),
    ];
    let mut gfx = state(Viewport::new(2, 2), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"L".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"red".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"M".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"mask".to_vec())),
                arg(&table, "CG", "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"L".to_vec())),
                arg(&table, "CG", "MID", Value::Str(b"M".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let mask_op = frame
        .passes
        .iter()
        .flat_map(|p| p.ops.iter())
        .find_map(|op| match op {
            yu_gfx::Op::Image(i) if i.action.name() == "mask_alpha" => Some(i),
            _ => None,
        })
        .expect("MID 必须记录 mask_alpha 合成 op");
    assert_eq!(
        mask_op.status,
        yu_gfx::OpStatus::Executable,
        "声明尺寸未知时 gfx 不能提前判定;由后端按实际纹理拒绝"
    );
    let Some(mut gpu) = renderer_or_skip(store(&entries)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&entries));
    let soft_out = soft.render_frame(&frame);
    assert_eq!(
        gpu_out.report.skipped_ops_total, soft_out.report.skipped_ops_total,
        "两后端必须同样跳过尺寸不匹配的 MID"
    );
    assert_eq!(gpu_out.report.skipped_ops_total, 1);
    assert_eq!(gpu_out.surface.rgba, soft_out.surface.rgba);
    assert_eq!(
        gpu_out.surface.pixel(0, 0),
        Some([255, 0, 0, 255]),
        "MID 跳过时目标层基图仍绘制,不得被 mask 拉伸"
    );
}

/// EVID-J-08:子组 RT alpha 不参与父级合成;GPU 与 soft 的
/// `(0,128,0)` 必须逐字节一致。
#[test]
fn subgroup_rt_alpha_is_opaque_on_gpu_and_matches_soft() {
    let table = table();
    let entries = [(
        b"green.png".as_slice(),
        png_bytes_for(4, 4, Rgba([0, 255, 0, 255])),
    )];
    let mut gfx = state(Viewport::new(4, 4), [32, 64, 96, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"G/".to_vec())),
                arg(&table, "CG", "SX", Value::Int(4)),
                arg(&table, "CG", "SY", Value::Int(4)),
                arg(&table, "CG", "A", Value::Int(256)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"G/K".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"green".to_vec())),
                arg(&table, "CG", "A", Value::Int(128)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut gpu) = renderer_or_skip(store(&entries)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&entries));
    let soft_out = soft.render_frame(&frame);
    assert_eq!(gpu_out.surface.rgba, soft_out.surface.rgba);
    assert_eq!(gpu_out.surface.pixel(1, 1), Some([0, 128, 0, 255]));
}

/// `MERGE` 链的**命令时刻基面身份**:中间层在本帧更晚被 `CGEND` 时,
/// 生产者与消费者必须用同一份基面(命令时刻 `target_base` / `source_texture`),
/// 否则消费者会把刚合好的内容清掉、退回裸基图资产。
///
/// 语料(`<game-c>` `es_sprite_cgl.yst` s159):
/// `MERGE sp.tmpC→sp.tmpB` → `MERGE sp.tmpB→SPLBUF602` → `CGEND sp.tmpB`。
/// 旧口径生产者对已删目标按 `None` 算 token(hash 5),消费者按命令时刻
/// `Asset(_01)` 算(hash 1),`sync_base` 判基面变了 ⇒ 腮红合成被丢,
/// 耳朵动作切到 `602/603` 时露一帧「睁眼无腮红」。
#[test]
fn merge_chain_keeps_command_time_base_when_intermediate_is_deleted() {
    let table = table();
    let entries = [
        (b"b.png".as_slice(), png_bytes_for(8, 8, Rgba([0, 255, 0, 255]))),
        (b"c.png".as_slice(), png_bytes_for(8, 8, Rgba([255, 0, 0, 255]))),
        (b"d.png".as_slice(), png_bytes_for(8, 8, Rgba([0, 0, 255, 255]))),
    ];
    let mut gfx = state(Viewport::new(8, 8), [0, 0, 0, 255]);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"b".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"C".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"c".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"D".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"d".to_vec())),
            ],
        ),
        // B ← MERGE(上层 C, 下层 B);随后源临时层删除。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"C".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"B".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
                arg(&table, "CGACT", "MERGE", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CGEND",
            vec![arg(&table, "CGEND", "ID", Value::Str(b"C".to_vec()))],
        ),
        // D ← MERGE(上层 B, 下层 D);随后中间层删除。
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"B".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"D".to_vec())),
                arg(&table, "CGACT", "X", Value::Int(0)),
                arg(&table, "CGACT", "Y", Value::Int(0)),
                arg(&table, "CGACT", "MERGE", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CGEND",
            vec![arg(&table, "CGEND", "ID", Value::Str(b"B".to_vec()))],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame = gfx.frame();
    let Some(mut gpu) = renderer_or_skip(store(&entries)) else {
        return;
    };
    let gpu_out = gpu.render_frame(&frame).expect("render");
    let mut soft = SoftRenderer::new(store(&entries));
    let soft_out = soft.render_frame(&frame);
    let actual = pixel(&gpu_out, 4, 4);
    let soft_px = pixel_of_surface(&soft_out.surface, 4, 4);
    assert!(
        actual[0] >= 250 && actual[2] <= 5,
        "上层合成必须保留:期望红,得到 gpu={actual:?} soft={soft_px:?};skips={:?}",
        gpu_out.report.skipped
    );
    assert_close(actual, soft_px, 2, "merge-chain");
}

// ---------------------------------------------------------------- DIV-GFX-076 §8
// ERIS 文字精灵:字画进隐藏缓冲层,再跨层 `SIZE` 到显示层。
//
// 官方 `CGACT` 在命令处理体内读写层像素表面(`FUN_0042f809`),
// `CGACT[TEXT]` 写的是同一张表面 ⇒ 随后读该层的 `SIZE` 读到含字像素。
// `es.SP.LOADCGT` 用 `\FONT.DRAW` 把字一次性画进 `SPLBUF<n>`(`E=0`),
// `es.CGACT_SIZE` 再 `CGACT[ID=$LB1 ID2=$L1 SIZE=1 …]` 拷到显示层。
// 文本阶段只处理可见层,缓冲层的字必须由读侧按命令时刻快照补上。

fn text_sprite_events(t: &ParamTable) -> Vec<VmEvent> {
    let blank = |id: &[u8], visible: i64, x: i64, y: i64| {
        call(
            1,
            "CG",
            vec![
                arg(t, "CG", "ID", Value::Str(id.to_vec())),
                arg(t, "CG", "FILE", Value::Str(Vec::new())),
                arg(t, "CG", "E", Value::Int(visible)),
                arg(t, "CG", "X", Value::Int(x)),
                arg(t, "CG", "Y", Value::Int(y)),
                arg(t, "CG", "Z", Value::Int(1)),
                arg(t, "CG", "SX", Value::Int(64)),
                arg(t, "CG", "SY", Value::Int(24)),
            ],
        )
    };
    let clear = |id: &[u8]| {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(id.to_vec())),
                arg(t, "CGACT", "RECTPAINT3", Value::Int(1)),
                arg(t, "CGACT", "SET", Value::Int(0)),
            ],
        )
    };
    let text = |id: &[u8], x: i64| {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(id.to_vec())),
                arg(t, "CGACT", "TEXT", Value::Int(1)),
                arg(t, "CGACT", "SET", Value::Int(0)),
                arg(t, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(t, "CGACT", "X", Value::Int(x)),
                arg(t, "CGACT", "Y", Value::Int(4)),
            ],
        )
    };
    let size = |src: &[u8], dst: &[u8]| {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(src.to_vec())),
                arg(t, "CGACT", "ID2", Value::Str(dst.to_vec())),
                arg(t, "CGACT", "SIZE", Value::Int(1)),
                arg(t, "CGACT", "X", Value::Int(0)),
                arg(t, "CGACT", "Y", Value::Int(0)),
                arg(t, "CGACT", "X2", Value::Int(63)),
                arg(t, "CGACT", "Y2", Value::Int(23)),
                arg(t, "CGACT", "SX", Value::Int(64)),
                arg(t, "CGACT", "SY", Value::Int(24)),
            ],
        )
    };
    vec![
        // 两个隐藏缓冲层,各画一行字(位置不同)。
        blank(b"BUF1", 0, 0, 0),
        clear(b"BUF1"),
        blank(b"BUF2", 0, 0, 0),
        clear(b"BUF2"),
        call(
            1,
            "FONT",
            vec![
                arg(t, "FONT", "SX", Value::Int(16)),
                arg(t, "FONT", "SY", Value::Int(16)),
                arg(t, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        ),
        text(b"BUF1", 4),
        text(b"BUF2", 40),
        blank(b"SPL1", 1, 0, 0),
        clear(b"SPL1"),
        size(b"BUF1", b"SPL1"),
        blank(b"SPL2", 1, 0, 28),
        clear(b"SPL2"),
        size(b"BUF2", b"SPL2"),
        // 缓冲层清空后换位置重画,再拷到第三个显示层。
        clear(b"BUF1"),
        text(b"BUF1", 40),
        blank(b"SPL3", 1, 0, 56),
        clear(b"SPL3"),
        size(b"BUF1", b"SPL3"),
    ]
}

fn green_columns(surface: &yu_backend_soft::Surface, y0: usize) -> Vec<usize> {
    (y0..y0 + 24)
        .flat_map(|y| (0..96usize).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let i = (y * surface.width as usize + x) * 4;
            let px = &surface.rgba[i..i + 4];
            px[1] > 0 && px[1] >= px[0] && px[1] >= px[2] && px != [255, 255, 255, 255]
        })
        .map(|(x, _)| x)
        .collect()
}

#[test]
fn hidden_text_buffer_glyphs_reach_display_layer_via_size() {
    let table = table();
    let Some(mut gpu) = renderer_or_skip(store(&[])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP hidden_text_buffer_glyphs_reach_display_layer_via_size: no system font");
        return;
    }
    let mut gfx = state(Viewport::new(96, 80), [255, 255, 255, 255]);
    let mut events = vec![VmEvent::FrameStart { frame: 1 }];
    events.extend(text_sprite_events(&table));
    events.push(VmEvent::FrameEnd { frame: 1 });
    gfx.consume_events(&events);
    let frame = gfx.frame();
    let sizes: Vec<&yu_gfx::ImageOp> = frame
        .passes
        .iter()
        .flat_map(|pass| pass.ops.iter())
        .filter_map(|op| match op {
            yu_gfx::Op::Image(image) if image.action.is_scale() => Some(image),
            _ => None,
        })
        .collect();
    assert_eq!(sizes.len(), 3);
    let xs: Vec<i64> = sizes.iter().map(|op| op.texts[0].x).collect();
    assert_eq!(xs, vec![4, 40, 40], "每条 SIZE 带各自命令时刻的快照");

    let soft_out = soft.render_frame(&frame);
    let gpu_out = gpu.render_frame(&frame).expect("render");
    assert_eq!(soft_out.report.skipped_ops_total, 0);
    assert_eq!(gpu_out.report.skipped_ops_total, 0, "{:?}", gpu_out.report.skipped);
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "文字精灵帧两端必须逐像素一致"
    );
    for (y0, from, to, why) in [
        (0usize, 4usize, 20usize, "SPL1"),
        (28, 40, 56, "SPL2"),
        (56, 40, 56, "SPL3"),
    ] {
        let xs = green_columns(&gpu_out.surface, y0);
        assert!(!xs.is_empty(), "{why}: 必须画出字");
        assert!(
            xs.iter().all(|&x| (from..to).contains(&x)),
            "{why}: 字出现在 {xs:?},应在 {from}..{to}"
        );
    }
    // 精灵淡入/淡出期间脚本逐帧重发同一条 `SIZE`:合成/上传缓存命中,
    // 像素不变。
    let again = gpu.render_frame(&frame).expect("render");
    assert_eq!(again.surface.rgba, gpu_out.surface.rgba);
}

/// 源层**可见**且自带文字:该层显示面在文本阶段已含字,跨层 `SIZE` 不得把
/// 命令时刻快照再叠一遍(抗锯齿边缘会变深)。第二次渲染同一帧走稳态路径。
#[test]
fn visible_text_source_size_does_not_compose_text_twice() {
    let table = table();
    let Some(mut gpu) = renderer_or_skip(store(&[])) else {
        return;
    };
    let mut soft = SoftRenderer::new(store(&[]));
    if !soft.text_composer().available() {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        println!("SKIP visible_text_source_size_does_not_compose_text_twice: no system font");
        return;
    }
    let t = &table;
    let blank = |id: &[u8], x: i64, y: i64| {
        call(
            1,
            "CG",
            vec![
                arg(t, "CG", "ID", Value::Str(id.to_vec())),
                arg(t, "CG", "FILE", Value::Str(Vec::new())),
                arg(t, "CG", "E", Value::Int(1)),
                arg(t, "CG", "X", Value::Int(x)),
                arg(t, "CG", "Y", Value::Int(y)),
                arg(t, "CG", "Z", Value::Int(1)),
                arg(t, "CG", "SX", Value::Int(64)),
                arg(t, "CG", "SY", Value::Int(24)),
            ],
        )
    };
    let clear = |id: &[u8]| {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(id.to_vec())),
                arg(t, "CGACT", "RECTPAINT3", Value::Int(1)),
                arg(t, "CGACT", "SET", Value::Int(0)),
            ],
        )
    };
    let text = |id: &[u8]| {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(id.to_vec())),
                arg(t, "CGACT", "TEXT", Value::Int(1)),
                arg(t, "CGACT", "SET", Value::Int(0)),
                arg(t, "CGACT", "SETSTR", Value::Str(b"A".to_vec())),
                arg(t, "CGACT", "X", Value::Int(4)),
                arg(t, "CGACT", "Y", Value::Int(4)),
            ],
        )
    };
    let size = || {
        call(
            1,
            "CGACT",
            vec![
                arg(t, "CGACT", "ID", Value::Str(b"BUF".to_vec())),
                arg(t, "CGACT", "ID2", Value::Str(b"SPL".to_vec())),
                arg(t, "CGACT", "SIZE", Value::Int(1)),
                arg(t, "CGACT", "X", Value::Int(0)),
                arg(t, "CGACT", "Y", Value::Int(0)),
                arg(t, "CGACT", "X2", Value::Int(63)),
                arg(t, "CGACT", "Y2", Value::Int(23)),
                arg(t, "CGACT", "SX", Value::Int(64)),
                arg(t, "CGACT", "SY", Value::Int(24)),
            ],
        )
    };
    let mut gfx = state(Viewport::new(96, 80), [255, 255, 255, 255]);
    let mut events = vec![VmEvent::FrameStart { frame: 1 }];
    events.extend([
        call(
            1,
            "FONT",
            vec![
                arg(t, "FONT", "SX", Value::Int(16)),
                arg(t, "FONT", "SY", Value::Int(16)),
                arg(t, "FONT", "COLOR", Value::Int(0x00_FF00)),
            ],
        ),
        blank(b"BUF", 0, 0),
        clear(b"BUF"),
        text(b"BUF"),
        blank(b"SPL", 0, 28),
        clear(b"SPL"),
        size(),
        blank(b"SPLREF", 0, 56),
        clear(b"SPLREF"),
        text(b"SPLREF"),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    gfx.consume_events(&events);
    let frame = gfx.frame();

    let region = |surface: &yu_backend_soft::Surface, y0: usize| -> Vec<u8> {
        (y0..y0 + 24)
            .flat_map(|y| {
                let row = y * surface.width as usize;
                surface.rgba[(row * 4)..(row + 64) * 4].to_vec()
            })
            .collect()
    };
    let soft_out = soft.render_frame(&frame);
    let gpu_out = gpu.render_frame(&frame).expect("render");
    assert_eq!(gpu_out.report.skipped_ops_total, 0, "{:?}", gpu_out.report.skipped);
    assert_eq!(
        soft_out.surface.rgba, gpu_out.surface.rgba,
        "可见源层帧两端必须逐像素一致"
    );
    assert_eq!(
        region(&gpu_out.surface, 28),
        region(&gpu_out.surface, 56),
        "可见源层的 SIZE 结果必须等于直接画字"
    );
    let again = gpu.render_frame(&frame).expect("render");
    assert_eq!(
        again.surface.rgba, gpu_out.surface.rgba,
        "稳态(第二次渲染)不得把字叠第二遍"
    );
    // 下一帧:脚本逐帧重发 `SIZE`(`es.SP.DRAW`),此时源层显示面已经含字。
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        clear(b"SPL"),
        size(),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    let next = gpu.render_frame(&gfx.frame()).expect("render");
    assert_eq!(next.report.skipped_ops_total, 0, "{:?}", next.report.skipped);
    assert_eq!(
        region(&next.surface, 28),
        region(&next.surface, 56),
        "下一帧重发的 SIZE 仍只能读到一遍文字"
    );
}
