//! `SAVE[ID]` 命令时刻表面读回回归(表面模型)。
//!
//! 官方 `SAVE[ID]` 直接读目标层当前 `+0x90` 表面(`0x44db7c`);`COPY/COPY2`
//! 在命令时刻把源像素复制成独立表面;`COPY2 :/W0/` 读根层 W0 的 CPU 合成
//! 画布(脚本执行期 = 上次更新阶段结果,首帧更新前为全零透明)。本文件用
//! 真实 `SurfaceSession` 驱动 `GfxState` 发出的 直接表面命令,验证:
//! - 同 tick `COPY2 → SAVE` 不需要渲染即可拿到命令时刻像素;
//! - 历史 `:/W0/` 缩略图取旧游戏画面而不是当前存档 UI;
//! - 首帧更新前 `:/W0/` 复制为全零;无表面时显式返回 None(不猜假像素)。

use std::cell::RefCell;
use std::rc::Rc;

use yu_engine::capture::GfxCapture;
use yu_render_core::surface_session::SurfaceSession;
use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::{
    Clear, CopyId, GfxConfig, GfxHost, GfxState, LayerCapture, LayerId, ParamTable, Viewport,
};
use yu_render_core::{png, RenderTuning, Surface};
use yu_rt::event::{ArgValue, Domain, GraphicsHost, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;
use yu_vfs::{Codec, MemSource, SharedMem};

fn command(name: &str, params: &[&str]) -> FmtCommand {
    FmtCommand {
        name: name.into(),
        argc: params.len() as u8,
        args: params
            .iter()
            .map(|p| FmtArg {
                name: (*p).into(),
                flag: u8::from(matches!(*p, "ID" | "ID2" | "FILE")),
                kind: 0,
            })
            .collect(),
    }
}

fn table() -> ParamTable {
    let fmt = CommandTable {
        version: 495,
        commands: vec![
            command("CG", &["ID", "IDNO", "FILE", "Z", "A", "SX", "SY", "E"]),
            command("CGACT", &["ID", "ID2", "COPY", "COPY2"]),
        ],
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn slot(table: &ParamTable, cmd: &str, name: &str) -> u8 {
    table
        .params(cmd)
        .expect("command")
        .iter()
        .position(|p| p.name == name)
        .map(|i| u8::try_from(i).expect("slot"))
        .expect("param")
}

fn arg(table: &ParamTable, cmd: &str, name: &str, value: Value) -> ArgValue {
    ArgValue::new(slot(table, cmd, name), value)
}

fn call(frame: u64, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Graphics,
        name: name.into(),
        args,
        script: None,
        pc: None,
    }
}

fn png_asset(rgba: [u8; 4], size: u32) -> Vec<u8> {
    png::png_bytes(&Surface::new(size, size, rgba)).expect("fixture png")
}

fn freetype_factory() -> yu_render_core::text::RasterizerFactory {
    Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new()))
}

fn make_session(gfx: &mut GfxState, source: MemSource) -> Rc<RefCell<SurfaceSession>> {
    let viewport = gfx.config().viewport;
    let clear = gfx.config().clear;
    let session = Rc::new(RefCell::new(SurfaceSession::with_store(
        gfx.surface_store_handle(),
        Box::new(source),
        Codec::Cp932,
        vec![yu_gfx::ImageFormat::Png],
        RenderTuning::default(),
        viewport,
        clear,
        freetype_factory(),
    )));
    gfx.set_surface_session(Rc::clone(&session));
    session
}

fn capture_with(session: Rc<RefCell<SurfaceSession>>) -> GfxCapture {
    let mut capture = GfxCapture::new(SharedMem::new(Codec::Cp932));
    capture.set_session(session);
    capture
}

#[test]
fn next_frame_save_reads_frozen_snapshot_once() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"src.png", png_asset([1, 2, 3, 255], 2))
        .expect("insert src");
    let mut config = GfxConfig::new(Viewport::new(800, 600));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    let session = make_session(&mut gfx, source);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"src".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"DST".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let mut capture = capture_with(Rc::clone(&session));

    let image = capture
        .capture(&gfx, b"DST")
        .expect("capture")
        .expect("snapshot pixels");
    assert_eq!((image.width, image.height), (2, 2));
    assert_eq!(image.rgba, Surface::new(2, 2, [1, 2, 3, 255]).rgba);
    assert_eq!(capture.missing_pixels, 0);

    let again = capture
        .capture(&gfx, b"DST")
        .expect("capture")
        .expect("cached");
    assert_eq!(again.rgba, image.rgba);
}

#[test]
fn unavailable_surface_is_reported_none_not_guessed() {
    let table = table();
    let mut config = GfxConfig::new(Viewport::new(800, 600));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"DST".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let mut capture = GfxCapture::new(SharedMem::new(Codec::Cp932));
    assert!(capture
        .capture(&gfx, b"DST")
        .expect("capture")
        .is_none());
    assert_eq!(capture.missing_pixels, 1, "缺像素必须显式计数");
    assert!(capture
        .capture(&gfx, b"NOPE")
        .expect("capture")
        .is_none());
}

/// 官方存档脚本同 tick `CG[FILE=""] → COPY2 → SAVE[ID]`:
/// 渲染还没发生,命令时刻表面会话必须已产出快照。
#[test]
fn same_tick_copy_then_save_uses_source_chain() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"base.png", png_asset([20, 40, 60, 255], 8))
        .expect("insert asset");
    let mut config = GfxConfig::new(Viewport::new(800, 600));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    let session = make_session(&mut gfx, source);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"SLTEMP2".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
                arg(&table, "CG", "SX", Value::Int(1)),
                arg(&table, "CG", "SY", Value::Int(1)),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"base".to_vec())),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b"SRC".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"SLTEMP2".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let mut capture = capture_with(Rc::clone(&session));
    let image = capture
        .capture(&gfx, b"SLTEMP2")
        .expect("capture")
        .expect("命令时刻复制必须产出快照");
    assert_eq!((image.width, image.height), (8, 8));
    assert_eq!(&image.rgba[..4], [20, 40, 60, 255]);
    assert_eq!(capture.missing_pixels, 0);
    let again = capture
        .capture(&gfx, b"SLTEMP2")
        .expect("capture")
        .expect("repeat");
    assert_eq!(again.rgba, image.rgba);
}

/// 官方 `CGACT` 的 `ID=":/W0/"`(组/根,0.495 `0x42c5cf..0x42c61d` /
/// 0.479 `0x4289be..0x428a0c`)在执行 COPY2 前先按当前层树重算根表面;
/// 同 tick 的屏幕复制不读上一更新阶段的旧根画布。
#[test]
fn cgact_root_copy_refreshes_root_from_current_layers() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"bg.png", png_asset([9, 8, 7, 255], 4))
        .expect("insert bg");
    let mut config = GfxConfig::new(Viewport::new(4, 4));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    let session = make_session(&mut gfx, source);

    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"BG".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"bg".to_vec())),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let frame1 = gfx.frame();
    session.borrow_mut().update_root(&frame1);

    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        call(
            2,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"THUMB".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
                arg(&table, "CG", "SX", Value::Int(4)),
                arg(&table, "CG", "SY", Value::Int(4)),
                arg(&table, "CG", "E", Value::Int(0)),
                arg(&table, "CG", "A", Value::Int(0)),
            ],
        ),
        call(
            2,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b":/W0/".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"THUMB".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    let mut capture = capture_with(Rc::clone(&session));
    let image = capture
        .capture(&gfx, b"THUMB")
        .expect("capture")
        .expect("root copy snapshot");
    assert_eq!((image.width, image.height), (4, 4));
    assert_eq!(&image.rgba[..4], [9, 8, 7, 255]);
}

/// 即使尚未经历帧末更新阶段,`CGACT[ID=":/W0/"]` 也会先按当前层树合成根
/// 表面再 COPY2(官方 `0x408b1d(W0,1)`);因此当前可见层进入截屏,而不是
/// 一直读 `0x42bfc4` 的初始透明占位面。
#[test]
fn cgact_root_copy_before_first_update_composes_current_layers() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"bg.png", png_asset([9, 8, 7, 255], 4))
        .expect("insert bg");
    let mut config = GfxConfig::new(Viewport::new(4, 4));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    let session = make_session(&mut gfx, source);
    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 1 },
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"BG".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(b"bg".to_vec())),
            ],
        ),
        call(
            1,
            "CG",
            vec![
                arg(&table, "CG", "ID", Value::Str(b"THUMB".to_vec())),
                arg(&table, "CG", "FILE", Value::Str(Vec::new())),
                arg(&table, "CG", "SX", Value::Int(4)),
                arg(&table, "CG", "SY", Value::Int(4)),
                arg(&table, "CG", "E", Value::Int(0)),
                arg(&table, "CG", "A", Value::Int(0)),
            ],
        ),
        call(
            1,
            "CGACT",
            vec![
                arg(&table, "CGACT", "ID", Value::Str(b":/W0/".to_vec())),
                arg(&table, "CGACT", "ID2", Value::Str(b"THUMB".to_vec())),
                arg(&table, "CGACT", "COPY2", Value::Int(1)),
            ],
        ),
        VmEvent::FrameEnd { frame: 1 },
    ]);
    let mut capture = capture_with(Rc::clone(&session));
    let image = capture
        .capture(&gfx, b"THUMB")
        .expect("capture")
        .expect("first frame root copy");
    assert_eq!((image.width, image.height), (4, 4));
    assert_eq!(
        &image.rgba[..4],
        &[9, 8, 7, 255],
        "CGACT 组 ID 先按当前层树重算根,可见 BG 进入截屏"
    );
}

/// 历史屏幕复制(此前帧 `COPY2 :/W0/`)在存档页打开后必须取旧游戏画面,
/// 不能取当前存档 UI。根画布为更新阶段结果:`GAME` 更新后的下一帧
/// 复制得到红屏,随后 `SAVEUI` 更新成绿屏,缩略图仍为红。
#[test]
fn historical_screen_copy_thumbnail_uses_frozen_screen_snapshot() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"game.png", png_asset([200, 30, 40, 255], 8))
        .expect("insert game");
    source
        .insert(b"ui.png", png_asset([20, 220, 20, 255], 8))
        .expect("insert ui");
    let mut config = GfxConfig::new(Viewport::new(8, 8));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let mut gfx = GfxState::new(table.clone(), config);
    let session = make_session(&mut gfx, source);

    let cg = |id: &str, e: Option<i64>, file: &[u8], z: Option<i64>| {
        let mut args = vec![
            arg(&table, "CG", "ID", Value::Str(id.as_bytes().to_vec())),
            arg(&table, "CG", "FILE", Value::Str(file.to_vec())),
        ];
        if let Some(e) = e {
            args.push(arg(&table, "CG", "E", Value::Int(e)));
        }
        if let Some(z) = z {
            args.push(arg(&table, "CG", "Z", Value::Int(z)));
        }
        args
    };
    let copy2 = |src: &str, dst: &str| {
        vec![
            arg(&table, "CGACT", "ID", Value::Str(src.as_bytes().to_vec())),
            arg(&table, "CGACT", "ID2", Value::Str(dst.as_bytes().to_vec())),
            arg(&table, "CGACT", "COPY2", Value::Int(1)),
        ]
    };

    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 2 },
        call(2, "CG", cg("GAME", Some(1), b"game", None)),
        call(2, "CG", cg("SLTEMP", Some(0), b"", Some(1))),
        call(2, "CG", cg("SLTEMP_", Some(0), b"", Some(1))),
        VmEvent::FrameEnd { frame: 2 },
    ]);
    let frame2 = gfx.frame();
    session.borrow_mut().update_root(&frame2);

    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 3 },
        call(3, "CGACT", copy2(":/W0/", "SLTEMP_")),
        call(3, "CGACT", copy2("SLTEMP_", "SLTEMP")),
        call(3, "CG", cg("SAVEUI", Some(1), b"ui", Some(10))),
        VmEvent::FrameEnd { frame: 3 },
    ]);
    let frame3 = gfx.frame();
    session.borrow_mut().update_root(&frame3);

    gfx.consume_events(&[
        VmEvent::FrameStart { frame: 4 },
        call(4, "CG", cg("SLTEMP2", Some(0), b"", Some(1))),
        call(4, "CGACT", copy2("SLTEMP", "SLTEMP2")),
        VmEvent::FrameEnd { frame: 4 },
    ]);

    let mut capture = capture_with(Rc::clone(&session));
    let image = capture
        .capture(&gfx, b"SLTEMP2")
        .expect("capture")
        .expect("缩略图必须产出");
    assert_eq!((image.width, image.height), (8, 8));
    assert_eq!(
        &image.rgba[..4],
        &[200, 30, 40, 255],
        "缩略图必须是旧游戏画面(红),不能是当前存档 UI(绿)"
    );
}

/// 生产路径(`GfxState` 直接驱动共享表面存储 + `SurfaceSession` 服务):
/// 命令时刻同步写入同一份存储,不保留命令队列;根层物化/快照读回与兼容
/// 队列路径逐像素一致。
#[test]
fn direct_surface_services_apply_at_command_time_with_shared_store() {
    let table = table();
    let mut source = MemSource::new(Codec::Cp932);
    source
        .insert(b"game.png", png_asset([200, 30, 40, 255], 8))
        .expect("insert game");
    source
        .insert(b"ui.png", png_asset([20, 220, 20, 255], 8))
        .expect("insert ui");
    let mut config = GfxConfig::new(Viewport::new(8, 8));
    config.image_probe_order = vec![yu_gfx::ImageFormat::Png];
    let clear = config.clear;
    let state = Rc::new(RefCell::new(GfxState::new(table.clone(), config)));
    let store = state.borrow().surface_store_handle();
    let session = Rc::new(RefCell::new(SurfaceSession::with_store(
        Rc::clone(&store),
        Box::new(source),
        Codec::Cp932,
        vec![yu_gfx::ImageFormat::Png],
        RenderTuning::default(),
        Viewport::new(8, 8),
        clear,
        freetype_factory(),
    )));
    let mut host = GfxHost::new(Rc::clone(&state));
    host.set_surface_session(Rc::clone(&session));

    let cg = |id: &str, e: Option<i64>, file: &[u8], z: Option<i64>| {
        let mut args = vec![
            arg(&table, "CG", "ID", Value::Str(id.as_bytes().to_vec())),
            arg(&table, "CG", "FILE", Value::Str(file.to_vec())),
        ];
        if let Some(e) = e {
            args.push(arg(&table, "CG", "E", Value::Int(e)));
        }
        if let Some(z) = z {
            args.push(arg(&table, "CG", "Z", Value::Int(z)));
        }
        args
    };
    let copy2 = |src: &str, dst: &str| {
        vec![
            arg(&table, "CGACT", "ID", Value::Str(src.as_bytes().to_vec())),
            arg(&table, "CGACT", "ID2", Value::Str(dst.as_bytes().to_vec())),
            arg(&table, "CGACT", "COPY2", Value::Int(1)),
        ]
    };

    host.apply_event(&VmEvent::FrameStart { frame: 2 });
    host.apply_event(&call(2, "CG", cg("GAME", Some(1), b"game", None)));
    host.apply_event(&call(2, "CG", cg("SLTEMP", Some(0), b"", Some(1))));
    host.apply_event(&call(2, "CG", cg("SLTEMP_", Some(0), b"", Some(1))));
    host.apply_event(&VmEvent::FrameEnd { frame: 2 });
    let frame2 = state.borrow().frame();
    session.borrow_mut().update_root(&frame2);

    host.apply_event(&VmEvent::FrameStart { frame: 3 });
    host.apply_event(&call(3, "CGACT", copy2(":/W0/", "SLTEMP_")));
    host.apply_event(&call(3, "CGACT", copy2("SLTEMP_", "SLTEMP")));
    host.apply_event(&call(3, "CG", cg("SAVEUI", Some(1), b"ui", Some(10))));
    host.apply_event(&VmEvent::FrameEnd { frame: 3 });

    assert!(
        state.borrow().surface_session().is_some(),
        "直接路径应已安装共享存储的表面会话"
    );
    // 命令时刻共享存储已写入复制结果(无需 tick 末 drain)。
    let (_, pixels, _) = store
        .borrow()
        .pixels_by_id(&LayerId::new(b":/W0/SLTEMP".to_vec()))
        .expect("SLTEMP surface");
    assert_eq!((pixels.width, pixels.height), (8, 8));
    assert_eq!(&pixels.rgba[..4], &[200, 30, 40, 255]);

    let mut capture = GfxCapture::new(SharedMem::new(Codec::Cp932));
    capture.set_session(Rc::clone(&session));
    let image = capture
        .capture(&state.borrow(), b"SLTEMP")
        .expect("capture")
        .expect("direct copy snapshot");
    assert_eq!((image.width, image.height), (8, 8));
    assert_eq!(&image.rgba[..4], &[200, 30, 40, 255]);
}
