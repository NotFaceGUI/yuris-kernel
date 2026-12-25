//! 表面模型 GPU 呈现回归:命令时刻表面 → wgpu 上传/合成 → 读回。
//!
//! 官方 0.495 的 CG/COPY/MERGE/TRANSITION 在命令处理体内同步执行;本文件
//! 用 `SurfaceSession` 驱动 `GfxState` 的 直接表面命令,把命令时刻结果
//! 与同帧 CPU 参考合成(`compose_screen`)逐像素比对,验证 GPU 呈现只做
//! 可见层/组/过渡合成且不重放旧命令日志。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, Rgba, RgbaImage};
use yu_backend_wgpu::device::code;
use yu_backend_wgpu::{WgpuRenderOutput, WgpuRenderer};
use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{Clear, CompositorFrame, GfxConfig, GfxState, ImageFormat, ParamTable, Viewport};
use yu_render_core::surface_session::SurfaceSession;
use yu_render_core::{RenderTuning, TextureStore};
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;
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
                flag: if matches!(*param, "ID" | "ID2" | "ID3" | "ID4" | "FILE" | "SETSTR") {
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
                &["ID", "FILE", "E", "A", "X", "Y", "Z", "SX", "SY"],
            ),
            command(
                "CGACT",
                &[
                    "ID", "ID2", "ID3", "ID4", "COPY2", "SET", "SET2", "X", "Y", "X2", "Y2",
                    "RECTPAINT", "RECTPAINT2", "RECTPAINT3", "MERGE", "MERGE2", "TRANSITION",
                    "TRANSITION2", "MEIDO", "SIZE", "SIZE2", "SX", "SY",
                ],
            ),
            command("CGEND", &["ID"]),
            command("YMV", &["ID", "FILE", "FRAME"]),
        ],
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn slot(table: &ParamTable, command: &str, name: &str) -> u8 {
    table
        .params(command)
        .expect("command")
        .iter()
        .position(|p| p.name == name)
        .map(|i| u8::try_from(i).expect("slot"))
        .expect("param")
}

fn arg(table: &ParamTable, command: &str, name: &str, value: Value) -> ArgValue {
    ArgValue::new(slot(table, command, name), value)
}

fn cg_arg(table: &ParamTable, name: &str, value: Value) -> ArgValue {
    arg(table, "CG", name, value)
}

fn act_arg(table: &ParamTable, name: &str, value: Value) -> ArgValue {
    arg(table, "CGACT", name, value)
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

fn frame_start(frame: u64) -> VmEvent {
    VmEvent::FrameStart { frame }
}

fn frame_end(frame: u64) -> VmEvent {
    VmEvent::FrameEnd { frame }
}

fn png_bytes(width: u32, height: u32, color: Rgba<u8>) -> Vec<u8> {
    let image = RgbaImage::from_pixel(width, height, color);
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .expect("encode");
    out
}

fn texture_store(entries: &[(&[u8], Vec<u8>)]) -> TextureStore {
    let mut source = MemSource::new(Codec::Cp932);
    for (path, bytes) in entries {
        source.insert(path, bytes.clone()).expect("insert");
    }
    TextureStore::new(Box::new(source), Codec::Cp932, vec![ImageFormat::Png])
}

fn renderer_or_skip(entries: &[(&[u8], Vec<u8>)]) -> Option<WgpuRenderer> {
    match WgpuRenderer::new(texture_store(entries), freetype_factory()) {
        Ok(renderer) => Some(renderer),
        Err(diag) if diag.code == code::ADAPTER_UNAVAILABLE => {
            SKIPPED.fetch_add(1, Ordering::Relaxed);
            println!("SKIP yu-backend-wgpu v2_surfaces: 无适配器 [{}] {}", diag.code, diag.detail);
            None
        }
        Err(diag) => panic!("GPU 初始化失败 [{}]: {}", diag.code, diag.detail),
    }
}

struct Harness {
    gfx: GfxState,
    session: Rc<RefCell<SurfaceSession>>,
}

impl Harness {
    fn new(entries: &[(&[u8], Vec<u8>)], viewport: Viewport, clear: [u8; 4]) -> Self {
        let mut source = MemSource::new(Codec::Cp932);
        for (path, bytes) in entries {
            source.insert(path, bytes.clone()).expect("insert");
        }
        let mut cfg = GfxConfig::new(viewport);
        cfg.clear = Clear::explicit(clear);
        let mut gfx = GfxState::new(table(), cfg);
        let session = Rc::new(RefCell::new(SurfaceSession::with_store(
            gfx.surface_store_handle(),
            Box::new(source),
            Codec::Cp932,
            vec![ImageFormat::Png],
            RenderTuning::default(),
            viewport,
            Clear::explicit(clear),
            freetype_factory(),
        )));
        gfx.set_surface_session(Rc::clone(&session));
        Self { gfx, session }
    }

    fn sync(&mut self) {
        let frame = self.gfx.frame();
        self.session.borrow_mut().update_root(&frame);
    }

    fn consume(&mut self, events: &[VmEvent]) {
        self.gfx.consume_events(events);
        self.sync();
    }

    fn frame(&self) -> CompositorFrame {
        self.gfx.frame()
    }

    fn cpu_rgba(&mut self, frame: &CompositorFrame) -> Vec<u8> {
        self.session
            .borrow_mut()
            .compose_screen_now(frame)
            .expect("cpu reference compose")
            .rgba
    }
}

fn attach(renderer: &mut WgpuRenderer, harness: &Harness) {
    renderer.set_surface_store(harness.session.borrow().store_handle());
}

fn pixel(output: &WgpuRenderOutput, x: u32, y: u32) -> [u8; 4] {
    let i = ((y as usize) * output.surface.width as usize + x as usize) * 4;
    [
        output.surface.rgba[i],
        output.surface.rgba[i + 1],
        output.surface.rgba[i + 2],
        output.surface.rgba[i + 3],
    ]
}

fn max_diff(a: &[u8], b: &[u8]) -> u8 {
    assert_eq!(a.len(), b.len(), "pixel buffers same size");
    // 呈现读回强制屏幕 alpha=255(不透明窗口);参考合成保留表面 alpha,
    // 因此按可见 RGB 通道比对。
    a.chunks_exact(4)
        .zip(b.chunks_exact(4))
        .map(|(x, y)| (0..3).map(|i| x[i].abs_diff(y[i])).max().unwrap())
        .max()
        .unwrap_or(0)
}

#[test]
fn asset_layer_and_rectpaint_match_cpu_reference_on_gpu() {
    let entries = [(b"bg.png".as_slice(), png_bytes(8, 8, Rgba([20, 40, 60, 255])))];
    let Some(mut gpu) = renderer_or_skip(&entries) else { return };
    let mut h = Harness::new(&entries, Viewport::new(8, 8), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"OUT".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"bg".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"OUT".to_vec())),
                act_arg(&table(), "RECTPAINT3", Value::Int(1)),
                act_arg(&table(), "SET", Value::Int(0xFF00_FF00)),
            ],
        ),
        frame_end(1),
    ]);
    let frame = h.frame();
    let expected = h.cpu_rgba(&frame);
    let out = gpu.render_frame(&frame).expect("render");
    assert_eq!(pixel(&out, 0, 0), [0, 255, 0, 255]);
    assert!(max_diff(&out.surface.rgba, &expected) <= 1, "GPU 与 CPU 参考不一致");
}

#[test]
fn copy2_region_and_merge2_match_cpu_reference_on_gpu() {
    let entries = [
        (b"plate.png".as_slice(), png_bytes(8, 8, Rgba([10, 20, 30, 255]))),
        (b"ink.png".as_slice(), png_bytes(4, 4, Rgba([210, 0, 28, 128]))),
    ];
    let Some(mut gpu) = renderer_or_skip(&entries) else { return };
    let mut h = Harness::new(&entries, Viewport::new(8, 8), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"BG".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"plate".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"INK".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"ink".to_vec())),
                cg_arg(&table(), "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"DST".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "X", Value::Int(2)),
                cg_arg(&table(), "Y", Value::Int(2)),
                cg_arg(&table(), "SX", Value::Int(4)),
                cg_arg(&table(), "SY", Value::Int(4)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"INK".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"DST".to_vec())),
                act_arg(&table(), "MERGE2", Value::Int(1)),
            ],
        ),
        frame_end(1),
    ]);
    let frame = h.frame();
    let expected = h.cpu_rgba(&frame);
    let out = gpu.render_frame(&frame).expect("render");
    assert!(max_diff(&out.surface.rgba, &expected) <= 2, "GPU 与 CPU 参考不一致");
    // DST 位于 (2,2),MERGE2 使用源 alpha=128 覆盖在白底 BG 上。
    let px = pixel(&out, 2, 2);
    assert!(px[0] > 100 && px[2] < 100, "merge2 pixel={px:?}");
}

#[test]
fn transition_and_root_copy_match_cpu_reference_on_gpu() {
    let entries = [
        (b"red.png".as_slice(), png_bytes(8, 8, Rgba([255, 0, 0, 255]))),
        (b"blue.png".as_slice(), png_bytes(8, 8, Rgba([0, 0, 255, 255]))),
    ];
    let Some(mut gpu) = renderer_or_skip(&entries) else { return };
    let mut h = Harness::new(&entries, Viewport::new(8, 8), [0, 0, 0, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"A".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"red".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"B".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"blue".to_vec())),
                cg_arg(&table(), "E", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"DST".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "X", Value::Int(0)),
                cg_arg(&table(), "Y", Value::Int(0)),
                cg_arg(&table(), "SX", Value::Int(8)),
                cg_arg(&table(), "SY", Value::Int(8)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"A".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"B".to_vec())),
                act_arg(&table(), "ID3", Value::Str(b"DST".to_vec())),
                act_arg(&table(), "TRANSITION", Value::Int(1)),
                act_arg(&table(), "SET", Value::Int(128)),
            ],
        ),
        frame_end(1),
    ]);
    // frame 1:更新阶段根画布 = A(红)。
    let frame1 = h.frame();
    let expected1 = h.cpu_rgba(&frame1);
    let out1 = gpu.render_frame(&frame1).expect("render frame 1");
    assert!(max_diff(&out1.surface.rgba, &expected1) <= 2);
    // 红色 A 被蓝色渐变 DST 覆盖在 (0,0) 附近(按层序/位置);只验证过渡像素混合。
    let px = pixel(&out1, 7, 7);
    assert!(px[0] > 80 && px[2] > 80, "transition should blend red/blue: {px:?}");

    // frame 2:COPY2 :/W0/ 读上一更新阶段的根画布(含 frame1 的合成结果)。
    h.consume(&[
        frame_start(2),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"SHOT".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(0)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "SX", Value::Int(8)),
                cg_arg(&table(), "SY", Value::Int(8)),
            ],
        ),
        // 官方 `CGACT` 的 `ID` 以 `/` 结尾(根/组)会在动作前立即
        // `0x408b1d(W0,1)` 重算根表面(DIV-GFX-110)。SHOT 此时 E=0 不参与
        // 合成,根只含当前的 A/DST 过渡结果,COPY2 读到它(而非旧根缓存)。
        call(
            2,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b":/W0/".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"SHOT".to_vec())),
                act_arg(&table(), "COPY2", Value::Int(1)),
            ],
        ),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"SHOT".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            2,
            "CGEND",
            vec![arg(&table(), "CGEND", "ID", Value::Str(b"A".to_vec()))],
        ),
        call(
            2,
            "CGEND",
            vec![arg(&table(), "CGEND", "ID", Value::Str(b"B".to_vec()))],
        ),
        call(
            2,
            "CGEND",
            vec![arg(&table(), "CGEND", "ID", Value::Str(b"DST".to_vec()))],
        ),
        frame_end(2),
    ]);
    let frame2 = h.frame();
    let expected2 = h.cpu_rgba(&frame2);
    let out2 = gpu.render_frame(&frame2).expect("render frame 2");
    assert!(max_diff(&out2.surface.rgba, &expected2) <= 2);
    let want = [
        expected2[(1 * 8 + 1) * 4],
        expected2[(1 * 8 + 1) * 4 + 1],
        expected2[(1 * 8 + 1) * 4 + 2],
        expected2[(1 * 8 + 1) * 4 + 3],
    ];
    assert_eq!(pixel(&out2, 1, 1), want, "root copy reads previous update stage");
    assert!(want[0] > 80 && want[2] > 80, "root copy pixel should be blended: {want:?}");
}

#[test]
fn surface_version_change_reuploads_and_replaces_pixels_on_gpu() {
    let entries = [
        (b"a.png".as_slice(), png_bytes(8, 8, Rgba([15, 45, 67, 255]))),
        (b"b.png".as_slice(), png_bytes(8, 8, Rgba([90, 30, 200, 255]))),
    ];
    let Some(mut gpu) = renderer_or_skip(&entries) else { return };
    let mut h = Harness::new(&entries, Viewport::new(8, 8), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    let cg_l = |file: &str| {
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"L".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(file.as_bytes().to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        )
    };
    h.consume(&[frame_start(1), cg_l("a"), frame_end(1)]);
    let frame1 = h.frame();
    let expected1 = h.cpu_rgba(&frame1);
    let out1 = gpu.render_frame(&frame1).expect("render 1");
    assert!(max_diff(&out1.surface.rgba, &expected1) <= 1);
    assert_eq!(pixel(&out1, 0, 0), [15, 45, 67, 255]);

    h.consume(&[frame_start(2), cg_l("b"), frame_end(2)]);
    let frame2 = h.frame();
    let expected2 = h.cpu_rgba(&frame2);
    let out2 = gpu.render_frame(&frame2).expect("render 2");
    assert!(max_diff(&out2.surface.rgba, &expected2) <= 1);
    assert_eq!(pixel(&out2, 0, 0), [90, 30, 200, 255]);
}

#[test]
fn cgact_root_id_copy_recomposes_current_root() {
    let entries = [
        (b"red.png".as_slice(), png_bytes(4, 4, Rgba([220, 10, 10, 255]))),
        (b"green.png".as_slice(), png_bytes(4, 4, Rgba([10, 200, 10, 255]))),
    ];
    let mut h = Harness::new(&entries, Viewport::new(4, 4), [0, 0, 0, 255]);
    let root = yu_gfx::LayerId::new(b":/W0".to_vec());
    // 首帧更新阶段之前:根 W0 已存在且为清零透明面(`0x42bfc4`)。
    let initial = h.session.borrow_mut().read_layer_pixels(&root).expect("initial root surface");
    assert_eq!((initial.width, initial.height), (4, 4));
    assert!(initial.rgba.iter().all(|b| *b == 0), "initial root must be cleared");

    // frame 1 更新阶段:根 = 红。
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"A".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"red".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        frame_end(1),
    ]);
    let root1 = h.session.borrow_mut().read_layer_pixels(&root).expect("root after frame1");
    assert_eq!(&root1.rgba[..4], &[220, 10, 10, 255], "update stage committed root");

    // frame 2:先新建绿色层 C 并隐藏 A,再 `COPY2 :/W0/ → SHOT`。官方
    // `CGACT` 的 `/` 结尾 `ID` 在动作前立即重算根(`0x42c400→0x408b1d`,
    // DIV-GFX-110),所以复制读到本帧当前层树合成的绿根;本帧末更新阶段
    // 根同样为绿。
    h.consume(&[
        frame_start(2),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"C".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"green".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            2,
            "CGEND",
            vec![arg(&table(), "CGEND", "ID", Value::Str(b"A".to_vec()))],
        ),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"SHOT".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(0)),
                cg_arg(&table(), "SX", Value::Int(4)),
                cg_arg(&table(), "SY", Value::Int(4)),
            ],
        ),
        call(
            2,
            "CGACT",
            vec![
                act_arg(&table(), "COPY2", Value::Int(1)),
                act_arg(&table(), "ID", Value::Str(b":/W0/".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"SHOT".to_vec())),
            ],
        ),
        frame_end(2),
    ]);
    let shot = h
        .session.borrow_mut().read_layer_pixels(&yu_gfx::LayerId::new(b":/W0/SHOT".to_vec()))
        .expect("SHOT copy surface");
    assert_eq!(
        &shot.rgba[..4],
        &[10, 200, 10, 255],
        "CGACT ID=:/W0/ COPY2 pre-recomputes current root (DIV-GFX-110)"
    );
    let root2 = h.session.borrow_mut().read_layer_pixels(&root).expect("root after frame2");
    assert_eq!(
        &root2.rgba[..4],
        &[10, 200, 10, 255],
        "frame2 update stage recomposes root with C"
    );
}

#[test]
fn cgact_group_id_copy_recomposes_current_group() {
    let entries = [
        (b"red.png".as_slice(), png_bytes(4, 4, Rgba([220, 10, 10, 255]))),
        (b"green.png".as_slice(), png_bytes(4, 4, Rgba([10, 200, 10, 255]))),
    ];
    let mut h = Harness::new(&entries, Viewport::new(4, 4), [0, 0, 0, 255]);
    let group = yu_gfx::LayerId::new(b":/W0/G".to_vec());
    // frame1: 组 G 内有红子层 X。
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"G/".to_vec())),
                cg_arg(&table(), "A", Value::Int(256)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"G/X".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"red".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        frame_end(1),
    ]);
    let g1 = h.session.borrow_mut().read_layer_pixels(&group).expect("group surface frame1");
    assert_eq!(&g1.rgba[..4], &[220, 10, 10, 255], "update stage commits group G");

    // frame2:子层换绿,再 `CGACT COPY2 ID="G/"`;官方组 `ID` 前置重算
    // (`0x42c400→0x408b1d`,DIV-GFX-110)使复制读到当前绿组面;帧末更新阶段
    // 组同样为绿。
    h.consume(&[
        frame_start(2),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"G/X".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"green".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"SHOT".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(0)),
            ],
        ),
        call(
            2,
            "CGACT",
            vec![
                act_arg(&table(), "COPY2", Value::Int(1)),
                act_arg(&table(), "ID", Value::Str(b"G/".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"SHOT".to_vec())),
            ],
        ),
        frame_end(2),
    ]);
    let shot = h
        .session.borrow_mut().read_layer_pixels(&yu_gfx::LayerId::new(b":/W0/SHOT".to_vec()))
        .expect("group copy surface");
    assert_eq!(
        &shot.rgba[..4],
        &[10, 200, 10, 255],
        "CGACT ID=G/ COPY2 pre-recomputes current group (DIV-GFX-110)"
    );
    let g2 = h.session.borrow_mut().read_layer_pixels(&group).expect("group surface frame2");
    assert_eq!(
        &g2.rgba[..4],
        &[10, 200, 10, 255],
        "frame2 update stage recomposes group G"
    );
}

#[test]
fn blank_file_surface_stays_transparent_for_pixel_ops_but_draws_black() {
    let Some(mut gpu) = renderer_or_skip(&[]) else {
        return;
    };
    let mut h = Harness::new(&[], Viewport::new(4, 4), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"BLANK".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "SX", Value::Int(4)),
                cg_arg(&table(), "SY", Value::Int(4)),
            ],
        ),
        frame_end(1),
    ]);
    let blank_key = yu_gfx::LayerId::new(b":/W0/BLANK".to_vec());
    let blank = h.session.borrow_mut().read_layer_pixels(&blank_key).expect("blank surface");
    assert_eq!((blank.width, blank.height), (4, 4));
    assert_eq!(
        &blank.rgba[..4],
        &[0x80, 0x80, 0x80, 0x00],
        "pixel operations read the official transparent-gray empty surface"
    );
    let frame1 = h.frame();
    let cpu1 = h.cpu_rgba(&frame1);
    let out1 = gpu.render_frame(&frame1).expect("render blank direct draw");
    assert_eq!(pixel(&out1, 1, 1), [0, 0, 0, 255], "blank direct draw is black");
    assert!(max_diff(&out1.surface.rgba, &cpu1) <= 1);

    h.consume(&[
        frame_start(2),
        call(
            2,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"BLANK".to_vec())),
                act_arg(&table(), "SIZE", Value::Int(1)),
                act_arg(&table(), "SX", Value::Int(2)),
                act_arg(&table(), "SY", Value::Int(2)),
            ],
        ),
        frame_end(2),
    ]);
    let sized = h
        .session.borrow_mut().read_layer_pixels(&blank_key)
        .expect("sized blank surface");
    assert_eq!((sized.width, sized.height), (2, 2));
    assert_eq!(
        &sized.rgba[..4],
        &[0x80, 0x80, 0x80, 0x00],
        "SIZE resamples the transparent-gray blank surface, not opaque black"
    );
    let frame2 = h.frame();
    let cpu2 = h.cpu_rgba(&frame2);
    let out2 = gpu.render_frame(&frame2).expect("render sized blank");
    assert_eq!(
        pixel(&out2, 0, 0),
        [255, 255, 255, 255],
        "processed blank becomes transparent over white background"
    );
    assert!(max_diff(&out2.surface.rgba, &cpu2) <= 1);
}

#[test]
fn blank_asset_blank_toggle_keeps_solid_texture_alive() {
    let entries = [(
        b"red.png".as_slice(),
        png_bytes(2, 2, Rgba([220, 10, 10, 255])),
    )];
    let Some(mut gpu) = renderer_or_skip(&entries) else {
        return;
    };
    let mut h = Harness::new(&entries, Viewport::new(2, 2), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    let cg = |frame: u64, file: &[u8]| {
        call(
            frame,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"L".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(file.to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "SX", Value::Int(2)),
                cg_arg(&table(), "SY", Value::Int(2)),
            ],
        )
    };
    for (frame, file, want) in [
        (1u64, b"".as_slice(), [0, 0, 0, 255]),
        (2, b"red".as_slice(), [220, 10, 10, 255]),
        (3, b"".as_slice(), [0, 0, 0, 255]),
    ] {
        h.consume(&[frame_start(frame), cg(frame, file), frame_end(frame)]);
        let out = gpu.render_frame(&h.frame()).expect("render");
        assert_eq!(pixel(&out, 0, 0), want, "frame {frame}");
    }
}

#[test]
fn failed_cg_file_reset_keeps_previous_surface_across_epoch() {
    let entries = [(
        b"red.png".as_slice(),
        png_bytes(2, 2, Rgba([220, 10, 10, 255])),
    )];
    let Some(mut gpu) = renderer_or_skip(&entries) else {
        return;
    };
    let mut h = Harness::new(&entries, Viewport::new(2, 2), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"L".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"red".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
            ],
        ),
        frame_end(1),
    ]);
    let key = yu_gfx::LayerId::new(b":/W0/L".to_vec());
    assert_eq!(
        &h.session.borrow_mut().read_layer_pixels(&key).expect("red surface").rgba[..4],
        &[220, 10, 10, 255]
    );

    // 换图到不存在的资产:命令失败,旧表面与旧 epoch 必须原样保留。
    h.consume(&[
        frame_start(2),
        call(
            2,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"L".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"missing".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        frame_end(2),
    ]);
    let kept = h
        .session.borrow_mut().read_layer_pixels(&key)
        .expect("old surface kept after failed reset");
    assert_eq!(&kept.rgba[..4], &[220, 10, 10, 255]);
    assert_eq!((kept.width, kept.height), (2, 2));
    let out = gpu.render_frame(&h.frame()).expect("render");
    assert_eq!(pixel(&out, 0, 0), [220, 10, 10, 255]);

    // 失败后继续对同名层发 CGACT:表面键已迁到新 epoch,必须正常命中。
    h.consume(&[
        frame_start(3),
        call(
            3,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"L".to_vec())),
                act_arg(&table(), "RECTPAINT3", Value::Int(1)),
                act_arg(&table(), "SET", Value::Int(0xFF00_FF00)),
            ],
        ),
        frame_end(3),
    ]);
    let painted = h.session.borrow_mut().read_layer_pixels(&key).expect("painted after reset");
    assert_eq!(&painted.rgba[..4], &[0, 255, 0, 255]);
}

#[test]
fn unimplemented_image_does_not_create_or_mutate_missing_target() {
    use yu_gfx::ImageParams;

    let mut store = yu_render_core::surface_store::SurfaceStore::new();
    let key = yu_gfx::LayerId::new(b":/W0/X".to_vec());
    let source = yu_gfx::surface::SurfaceSource::Layer(key.clone());
    store
        .image(
            1,
            &key,
            &source,
            None,
            None,
            "rectpaint",
            &ImageParams {
                set: Some(0x00ff0000),
                executable: false,
                reject_reason: Some("gfx.imageop.unsupported"),
                ..Default::default()
            },
        )
        .expect("unimplemented image is a no-op");
    assert!(store.pixels(&key).is_none(), "must not create missing target");
}

#[test]
fn directory_shaped_cg_blank_stays_transparent_after_size_expansion() {
    let Some(mut gpu) = renderer_or_skip(&[]) else {
        return;
    };
    let mut h = Harness::new(&[], Viewport::new(2, 2), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"D".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"dir/".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "SX", Value::Int(2)),
                cg_arg(&table(), "SY", Value::Int(2)),
            ],
        ),
        frame_end(1),
    ]);
    let key = yu_gfx::LayerId::new(b":/W0/D".to_vec());
    let blank = h.session.borrow_mut().read_layer_pixels(&key).expect("directory blank");
    assert_eq!((blank.width, blank.height), (2, 2));
    assert_eq!(&blank.rgba[..4], &[0, 0, 0, 0]);
    let frame = h.frame();
    let cpu = h.cpu_rgba(&frame);
    let out = gpu.render_frame(&frame).expect("render directory blank");
    assert_eq!(pixel(&out, 0, 0), [255, 255, 255, 255]);
    assert!(max_diff(&out.surface.rgba, &cpu) <= 1);
}

#[test]
fn ymv_movie_frame_updates_command_time_surface_and_copy2() {
    use yu_gfx::MovieInfo;
    use yu_rt::event::Domain;

    fn ymv_fixture(frames: u32, color: [u8; 3], alpha: u8) -> Vec<u8> {
        use yu_format::ymv::{decrypt_in_place, MAGIC};
        let mut color_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut color_jpeg, 90)
            .encode(
                &image::RgbImage::from_pixel(3, 2, image::Rgb(color)).into_raw(),
                3,
                2,
                image::ExtendedColorType::Rgb8,
            )
            .expect("encode color jpeg");
        let mut alpha_jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut alpha_jpeg, 90)
            .encode(
                &image::GrayImage::from_pixel(3, 2, image::Luma([alpha])).into_raw(),
                3,
                2,
                image::ExtendedColorType::L8,
            )
            .expect("encode alpha jpeg");
        let n = frames as usize;
        let tables_end = 0x20 + n * 12;
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&frames.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&30u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut off = tables_end;
        for _ in 0..n {
            out.extend_from_slice(&(off as u32).to_le_bytes());
            off += color_jpeg.len() + alpha_jpeg.len();
        }
        for _ in 0..n {
            out.extend_from_slice(&(color_jpeg.len() as u32).to_le_bytes());
        }
        for _ in 0..n {
            out.extend_from_slice(&(alpha_jpeg.len() as u32).to_le_bytes());
        }
        for _ in 0..n {
            let mut c = color_jpeg.clone();
            let mut a = alpha_jpeg.clone();
            decrypt_in_place(&mut c);
            decrypt_in_place(&mut a);
            out.extend_from_slice(&c);
            out.extend_from_slice(&a);
        }
        out
    }

    let bytes = ymv_fixture(2, [10, 200, 30], 64);
    let entries = [(b"pac/sample2.ymv".as_slice(), bytes)];
    let mut h = Harness::new(&entries, Viewport::new(4, 4), [0, 0, 0, 255]);
    h.gfx.set_movie_meta(
        b"pac/sample2",
        MovieInfo {
            frames: 2,
            width: 3,
            height: 2,
            fps: 30,
            has_alpha: true,
        },
    );
    let movie_call = |frame: u64, name: &str, args: Vec<ArgValue>| VmEvent::DomainCall {
        frame,
        domain: Domain::Movie,
        name: name.to_string(),
        args,
        script: None,
        pc: None,
    };
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"M".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(1)),
                cg_arg(&table(), "A", Value::Int(256)),
                cg_arg(&table(), "SX", Value::Int(3)),
                cg_arg(&table(), "SY", Value::Int(2)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"CP".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(Vec::new())),
                cg_arg(&table(), "E", Value::Int(0)),
            ],
        ),
        movie_call(
            1,
            "YMV",
            vec![
                arg(&table(), "YMV", "ID", Value::Str(b"M".to_vec())),
                arg(&table(), "YMV", "FILE", Value::Str(b"pac/sample2".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"M".to_vec())),
                act_arg(&table(), "ID2", Value::Str(b"CP".to_vec())),
                act_arg(&table(), "COPY2", Value::Int(1)),
            ],
        ),
        frame_end(1),
    ]);
    let m = yu_gfx::LayerId::new(b":/W0/M".to_vec());
    let cp = yu_gfx::LayerId::new(b":/W0/CP".to_vec());
    let src = h.session.borrow_mut().read_layer_pixels(&m).expect("YMV layer surface");
    assert_eq!((src.width, src.height), (3, 2));
    assert_eq!(src.rgba[3], 64);
    let copied = h.session.borrow_mut().read_layer_pixels(&cp).expect("COPY2 from YMV");
    assert_eq!((copied.width, copied.height), (3, 2));
    assert_eq!(copied.rgba[3], 64);
    let frame = h.frame();
    let cpu = h.cpu_rgba(&frame);
    assert!(
        cpu.chunks_exact(4).any(|px| px != [0, 0, 0, 255]),
        "root compose includes movie frame"
    );
}

#[test]
fn direct_target_matches_headless_pixels_for_rgba_and_bgra_with_bars() {
    let entries = [(b"bg.png".as_slice(), png_bytes(8, 8, Rgba([20, 40, 60, 255])))];
    let Some(mut gpu) = renderer_or_skip(&entries) else { return };
    let mut h = Harness::new(&entries, Viewport::new(8, 8), [255, 255, 255, 255]);
    attach(&mut gpu, &h);
    h.consume(&[
        frame_start(1),
        call(
            1,
            "CG",
            vec![
                cg_arg(&table(), "ID", Value::Str(b"OUT".to_vec())),
                cg_arg(&table(), "FILE", Value::Str(b"bg".to_vec())),
                cg_arg(&table(), "E", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                act_arg(&table(), "ID", Value::Str(b"OUT".to_vec())),
                act_arg(&table(), "RECTPAINT3", Value::Int(1)),
                act_arg(&table(), "SET", Value::Int(0xFF00_FF00)),
            ],
        ),
        frame_end(1),
    ]);
    let frame = h.frame();
    let expected = gpu.render_frame(&frame).expect("headless render");

    let ctx = gpu.gpu().clone();
    // 同尺寸 Rgba8Unorm:直出像素必须与 headless 逐字节一致。
    let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("direct rgba target"),
        size: wgpu::Extent3d {
            width: 8,
            height: 8,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let target = yu_backend_wgpu::DirectRenderTarget {
        view: &view,
        format: wgpu::TextureFormat::Rgba8Unorm,
        width: 8,
        height: 8,
        content_rect: (0.0, 0.0, 8.0, 8.0),
    };
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("direct rgba encoder"),
        });
    let direct = gpu
        .render_frame_to_target(&frame, None, &target, &mut encoder)
        .expect("direct render");
    assert_eq!(direct.stats.readback_bytes, 0);
    assert_eq!(direct.report.ops_drawn, expected.report.ops_drawn);
    assert_eq!(direct.report.ops_total, expected.report.ops_total);
    let mut readback = yu_backend_wgpu::ReadbackCache::new();
    let direct_surface = readback
        .read_now(&ctx, &texture, 8, 8, encoder)
        .expect("readback direct");
    assert_eq!(
        direct_surface.rgba, expected.surface.rgba,
        "direct Rgba8Unorm pixels equal headless"
    );
    let _ = direct;

    // 更宽 Bgra8Unorm 目标 + 左侧 8x8 内容矩形:右侧黑边,内容通道按 BGRA 写入。
    let bgra = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("direct bgra target"),
        size: wgpu::Extent3d {
            width: 16,
            height: 8,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let bgra_view = bgra.create_view(&wgpu::TextureViewDescriptor::default());
    let bgra_target = yu_backend_wgpu::DirectRenderTarget {
        view: &bgra_view,
        format: wgpu::TextureFormat::Bgra8Unorm,
        width: 16,
        height: 8,
        content_rect: (0.0, 0.0, 8.0, 8.0),
    };
    let mut encoder = ctx
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("direct bgra encoder"),
        });
    gpu.render_frame_to_target(&frame, None, &bgra_target, &mut encoder)
        .expect("direct bgra render");
    let bgra_surface = readback
        .read_now(&ctx, &bgra, 16, 8, encoder)
        .expect("readback bgra");
    for y in 0..8u32 {
        for x in 0..8u32 {
            let di = ((y * 16 + x) * 4) as usize;
            let ei = ((y * 8 + x) * 4) as usize;
            let src = &expected.surface.rgba[ei..ei + 4];
            assert_eq!(
                &bgra_surface.rgba[di..di + 4],
                &[src[2], src[1], src[0], src[3]],
                "bgra content at ({x},{y})"
            );
            let bi = ((y * 16 + 8 + x) * 4) as usize;
            assert_eq!(
                &bgra_surface.rgba[bi..bi + 4],
                &[0, 0, 0, 255],
                "black bar at ({x},{y})"
            );
        }
    }
}
