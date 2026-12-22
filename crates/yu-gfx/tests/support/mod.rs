//! 合成命令表 + 事件构造器(不依赖真实语料)。
//!
//! 槽位顺序逐字取自 0.495 ERIS 的 `ysc.ybn`(`dump_yscm` 输出),
//! 但测试只通过**参数名**构造事件,避免在断言里写死槽号。

#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;

use yu_format::yscm::{Arg as FmtArg, Command as FmtCommand, CommandTable};
use yu_gfx::surface::{PixelSurface, SurfaceVersionId};
use yu_gfx::{GfxConfig, GfxState, LayerId, ParamTable, Viewport};
use yu_rt::event::{ArgValue, Domain, VmEvent};
use yu_rt::tables::YscmTable;
use yu_rt::value::Value;

fn cmd(name: &str, params: &[&str]) -> FmtCommand {
    FmtCommand {
        name: name.into(),
        argc: params.len() as u8,
        args: params
            .iter()
            .map(|p| FmtArg {
                name: (*p).into(),
                flag: 0,
                kind: 0,
            })
            .collect(),
    }
}

fn string_cmd(name: &str, params: &[&str]) -> FmtCommand {
    FmtCommand {
        name: name.into(),
        argc: params.len() as u8,
        args: params
            .iter()
            .map(|p| FmtArg {
                name: (*p).into(),
                flag: if matches!(
                    *p,
                    "ID" | "ID2" | "ID3" | "ID4" | "FILE" | "MID" | "TID" | "NAME" | "SETSTR"
                ) {
                    1
                } else {
                    0
                },
                kind: 0,
            })
            .collect(),
    }
}

/// 与 ERIS 0.495 同序的图形域命令表。
pub fn table() -> ParamTable {
    build_table(command_list())
}

/// 缺一条命令的变体(用于 fail-fast 回归)。
pub fn table_without(name: &str) -> ParamTable {
    let mut commands = command_list();
    commands.retain(|c| c.name.as_ref() != name);
    build_table(commands)
}

fn build_table(commands: Vec<FmtCommand>) -> ParamTable {
    let fmt = CommandTable {
        version: 495,
        commands,
        messages: Vec::new(),
        key_table: Box::new([0u8; 256]),
    };
    ParamTable::new(YscmTable::from_format(fmt).expect("synthetic yscm"))
}

fn command_list() -> Vec<FmtCommand> {
    vec![
        string_cmd(
            "CG",
            &[
                "ID", "IDNO", "E", "A", "X", "Y", "Z", "SX", "SY", "TSX", "TSY", "MIPMAP", "TEX",
                "DXBUF", "DXDRAW", "FX", "FY", "FBX", "FBY", "FRX", "FRY", "FRZ", "FCX", "FCY",
                "FEX", "FEY", "FEZ", "FSD", "FMD", "FQU", "FID", "F", "REMALLOC", "FILE", "RID",
                "MID", "MFILE", "T", "TID", "TIDNO", "TA", "MODE", "CASH", "LINT", "LINT2",
            ],
        ),
        string_cmd(
            "CGACT",
            &[
                "ID",
                "ID2",
                "ID3",
                "ID4",
                "IDNO",
                "IDNO2",
                "IDNO3",
                "IDNO4",
                "Z2",
                "SET",
                "SET2",
                "SETSTR",
                "X",
                "Y",
                "X2",
                "Y2",
                "SX",
                "SY",
                "FX",
                "FY",
                "FX2",
                "FY2",
                "FSX",
                "FSY",
                "SIZE",
                "SIZE2",
                "SIZE3",
                "SIZE4",
                "SIZE5",
                "ROTATION",
                "ROTATION2",
                "SAIDO",
                "MEIDO",
                "SEPIA",
                "MERGE",
                "MERGE2",
                "TRANSITION",
                "TRANSITION2",
                "XOR",
                "AND",
                "TRIM",
                "RESIZE",
                "AKARUSA",
                "MONO",
                "VERTICAL",
                "HORIZONTAL",
                "MOSAIC",
                "BLUR",
                "BLUR2",
                "BLUR3",
                "BLUR4",
                "BLUR5",
                "BLUR6",
                "DIFFUSION",
                "RASTER",
                "RASTER2",
                "RASTER3",
                "REVERSE",
                "RECTPAINT",
                "RECTPAINT2",
                "RECTPAINT3",
                "WHIRLPOOL",
                "BNO",
                "TEXT",
                "COPY",
                "COPY2",
                "SWAP",
                "SWAP2",
                "TEXCOPY",
                "TEXSSCOPY",
                // 0.290 商业表在 SIZE 前多出的四边扩缩槽;0.495 表没有。
                // 追加在末尾不影响既有名字→槽号映射。
                "LEFT",
                "RIGHT",
                "TOP",
                "BOTTOM",
            ],
        ),
        string_cmd("CGEND", &["ID", "IDNO"]),
        // 影片族(0.495 ysc 声明序:YMV(ID,IDNO,FILE,FRAME)、
        // YMVEND(ID,IDNO)、YMVINFO(ID,IDNO,LET,NUM,SX,SY,FPS))。
        string_cmd("YMV", &["ID", "IDNO", "FILE", "FRAME"]),
        string_cmd("YMVEND", &["ID", "IDNO"]),
        string_cmd("YMVINFO", &["ID", "IDNO", "LET", "NUM", "SX", "SY", "FPS"]),
        // 槽序 = 工程 `ysc.ybn` 的 WINDOW 声明序(两个样本工程一致;
        // `cargo run -p yu-engine --example probe_cmd_params -- <root> WINDOW`)。
        string_cmd(
            "WINDOW",
            &[
                "NO",
                "CAPTION",
                "A",
                "E",
                "X",
                "Y",
                "Z",
                "SX",
                "SY",
                "WSX",
                "WSY",
                "ACTIVE",
                "FULLSCREENBUTTON",
                "FULLSCREEN",
                "MINIMIZE",
                "MAXIMIZE",
                "MAXMODE",
                "MINMODE",
                "CLOSEMODE",
                "FLASH",
                "FLASHTIME",
                "CGID",
                "MENUID",
                "REGIONID",
                "DRAGID",
                "RESIZE",
            ],
        ),
        string_cmd(
            "WINDOWINFO",
            &[
                "NO",
                "LET",
                "EXIST",
                "A",
                "E",
                "ACTIVE",
                "CAPTION",
                "X",
                "Y",
                "Z",
                "SX",
                "SY",
                "WSX",
                "WSY",
                "DISPLAYNO",
                "FULLSCREEN",
                "FULLSCREEN2",
                "MINIMIZE",
                "MAXMODE",
                "MINMODE",
                "CLOSEMODE",
            ],
        ),
        string_cmd("WINDOWEND", &["NO"]),
        string_cmd(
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
        string_cmd(
            "FONTINFO",
            &[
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
                "NUM",
                "PITCH",
                "LANG",
                "X",
                "Y",
                "SET",
                "SETSTR",
                "LET",
            ],
        ),
        string_cmd(
            "CGINFO",
            &[
                "ID", "IDNO", "EXIST", "E", "A", "X", "Y", "Z", "MFILE", "T", "TID", "TA", "MODE",
                "SX", "SY", "FX", "FY", "FBX", "FBY", "FEX", "FEY", "FEZ", "TEX", "ONMOUSE",
                "ONMOUSE2", "ONMOUSE3", "COLOR", "TRIM", "LINT", "LINT2", "LET", "SET", "SET2",
            ],
        ),
        cmd("TEXT", &["ID", "OUTPUTMODE"]),
    ]
}

/// 测试夹具:**显式**注入探测序(不是内置兜底;A5 只禁止“缺表时猜”)。
pub fn state() -> GfxState {
    let mut config = GfxConfig::new(Viewport::new(800, 600));
    config.image_probe_order = vec![
        yu_gfx::ImageFormat::Png,
        yu_gfx::ImageFormat::Bmp,
        yu_gfx::ImageFormat::Jpg,
        yu_gfx::ImageFormat::Gif,
    ];
    let clear = config.clear;
    let mut gfx = GfxState::new(table(), config);
    // 生产路径同构:安装共享同一 SurfaceStore 的具体 SurfaceSession,命令时刻
    // 直接执行资产解码/文本绘制/根组物化(不再有命令队列)。
    let source = yu_vfs::MemSource::new(yu_vfs::Codec::Cp932);
    let session = yu_gfx::surface_session::SurfaceSession::with_store(
        gfx.surface_store_handle(),
        Box::new(source),
        yu_vfs::Codec::Cp932,
        vec![
            yu_gfx::ImageFormat::Png,
            yu_gfx::ImageFormat::Bmp,
            yu_gfx::ImageFormat::Jpg,
            yu_gfx::ImageFormat::Gif,
        ],
        yu_gfx::RenderTuning::default(),
        Viewport::new(800, 600),
        clear,
        Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new())),
    );
    gfx.set_surface_session(Rc::new(RefCell::new(session)));
    gfx
}

/// 向共享表面存储预注入资产像素(`CG[FILE]` 命令时刻可直接取到)。
pub fn seed_asset(gfx: &GfxState, key: &[u8], width: u32, height: u32, rgba: Vec<u8>) {
    gfx.surface_store_handle()
        .borrow_mut()
        .provide_asset(key.to_vec(), width, height, rgba);
}

/// 宿主字体是否可用(文本像素断言前提;缺字体时调用方显式 SKIP 并打印原因)。
pub fn text_rendering_available(gfx: &GfxState) -> bool {
    gfx.surface_session().is_some_and(|session| {
        session.borrow_mut().text_mut().available()
    })
}

/// 当前层表面像素(命令时刻真值)。
pub fn layer_pixels(gfx: &GfxState, id: &str) -> Option<PixelSurface> {
    gfx.surface_store_handle()
        .borrow_mut()
        .read_layer_by_id(&self::id(id))
}

/// 当前层表面版本(不存在 = `None`)。
pub fn surface_version(gfx: &GfxState, id: &str) -> Option<SurfaceVersionId> {
    let store = gfx.surface_store_handle();
    let store = store.borrow();
    let layer = self::id(id);
    store.layer_by_id(&layer).map(|view| view.version)
}

/// 当前层表面尺寸。
pub fn surface_size(gfx: &GfxState, id: &str) -> Option<(u32, u32)> {
    let store = gfx.surface_store_handle();
    let store = store.borrow();
    store.meta_by_id(&self::id(id)).map(|meta| (meta.width, meta.height))
}

/// 当前层表面某像素。
pub fn layer_pixel(gfx: &GfxState, id: &str, x: i64, y: i64) -> Option<[u8; 4]> {
    gfx.surface_store_handle()
        .borrow_mut()
        .sample_layer_by_id(&self::id(id), x, y)
}

/// 快照像素(命令时刻 COPY 结果)。
pub fn snapshot_pixels(gfx: &GfxState, id: u64) -> Option<PixelSurface> {
    let store = gfx.surface_store_handle();
    let store = store.borrow();
    let snap = store.snapshot(id)?;
    let px = snap.pixels.as_deref()?;
    Some(PixelSurface {
        width: px.width,
        height: px.height,
        rgba: px.rgba.clone(),
    })
}

pub fn slot(table: &ParamTable, cmd: &str, name: &str) -> u8 {
    table
        .params(cmd)
        .expect("command")
        .iter()
        .position(|p| p.name == name)
        .map(|i| u8::try_from(i).expect("slot fits"))
        .expect("param")
}

pub fn arg(table: &ParamTable, cmd: &str, name: &str, value: Value) -> ArgValue {
    ArgValue::new(slot(table, cmd, name), value)
}

pub fn s(v: &str) -> Value {
    Value::Str(v.as_bytes().to_vec())
}

pub fn i(v: i64) -> Value {
    Value::Int(v)
}

pub fn f(v: f64) -> Value {
    Value::Float(v)
}

pub fn call(frame: u64, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Graphics,
        name: name.to_string(),
        args,
        script: None,
        pc: None,
    }
}

/// 带脚本定位的域事件(todo-silent-handling S1:内核发出的域事件总有位置)。
pub fn call_at(frame: u64, script: u32, pc: u32, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Graphics,
        name: name.to_string(),
        args,
        script: Some(script),
        pc: Some(pc),
    }
}

pub fn window_call(frame: u64, name: &str, args: Vec<ArgValue>) -> VmEvent {
    VmEvent::DomainCall {
        frame,
        domain: Domain::Window,
        name: name.to_string(),
        args,
        script: None,
        pc: None,
    }
}

pub fn frame_start(frame: u64) -> VmEvent {
    VmEvent::FrameStart { frame }
}

pub fn frame_end(frame: u64) -> VmEvent {
    VmEvent::FrameEnd { frame }
}

/// 测试投影助手:把 `GfxState` 命令时刻 直接表面命令 投影成测试断言
/// 方便读取的 `ProjOp` 视图(像素动作由 直接表面命令/`SurfaceStore` 执行)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjCopySource {
    Layer(LayerId),
    Group(LayerId),
    Screen(LayerId),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjCopy {
    pub source: ProjCopySource,
    pub dest: LayerId,
    pub region: yu_gfx::CopyRegion,
    pub kind: yu_gfx::CopyKind,
    pub status: yu_gfx::OpStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjImage {
    pub source: LayerId,
    pub source2: Option<LayerId>,
    pub source3: Option<LayerId>,
    pub target: Option<LayerId>,
    pub action: yu_gfx::ImageAction,
    pub set: Option<yu_gfx::EngineValue>,
    pub set2: Option<yu_gfx::EngineValue>,
    pub sx: Option<f64>,
    pub sy: Option<f64>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    pub status: yu_gfx::OpStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProjOp {
    Layer(std::sync::Arc<yu_gfx::Layer>),
    Group(yu_gfx::GroupDraw),
    Transition(yu_gfx::TransitionDraw),
    Copy(ProjCopy),
    Image(ProjImage),
}

impl ProjOp {
    pub fn status(&self) -> yu_gfx::OpStatus {
        match self {
            ProjOp::Layer(layer) => match layer.status {
                yu_gfx::LayerStatus::Executable => yu_gfx::OpStatus::Executable,
                yu_gfx::LayerStatus::Unimplemented(why) => yu_gfx::OpStatus::Unimplemented(why),
            },
            ProjOp::Group(group) => match group.layer.status {
                yu_gfx::LayerStatus::Executable => yu_gfx::OpStatus::Executable,
                yu_gfx::LayerStatus::Unimplemented(why) => yu_gfx::OpStatus::Unimplemented(why),
            },
            ProjOp::Transition(transition) => match transition.layer.status {
                yu_gfx::LayerStatus::Executable => yu_gfx::OpStatus::Executable,
                yu_gfx::LayerStatus::Unimplemented(why) => yu_gfx::OpStatus::Unimplemented(why),
            },
            ProjOp::Copy(copy) => copy.status,
            ProjOp::Image(image) => image.status,
        }
    }
}

fn parse_action(name: &str) -> yu_gfx::ImageAction {
    use yu_gfx::ImageAction as A;
    match name {
        "rectpaint" => A::RectPaint,
        "rectpaint2" => A::RectPaint2,
        "rectpaint3" => A::RectPaint3,
        "text" => A::Text,
        "size" => A::SizeNearest,
        "size2" => A::SizeBilinear,
        "rotation" => A::Rotation,
        "resize" => A::Resize,
        "trim" => A::Trim,
        "merge" => A::Merge,
        "merge2" => A::Merge2,
        "reverse" => A::Reverse,
        "horizontal" => A::Horizontal,
        "vertical" => A::Vertical,
        "size3" => A::Other("size3"),
        "size4" => A::Other("size4"),
        "size5" => A::Other("size5"),
        "rotation2" => A::Other("rotation2"),
        "transition" => A::Other("transition"),
        "transition2" => A::Other("transition2"),
        "xor" => A::Other("xor"),
        "and" => A::Other("and"),
        "mask_alpha" => A::Other("mask_alpha"),
        "saido" => A::Other("saido"),
        "meido" => A::Other("meido"),
        "sepia" => A::Other("sepia"),
        "akarusa" => A::Other("akarusa"),
        "mono" => A::Other("mono"),
        "mosaic" => A::Other("mosaic"),
        "blur" => A::Other("blur"),
        "blur2" => A::Other("blur2"),
        "blur3" => A::Other("blur3"),
        "blur4" => A::Other("blur4"),
        "blur5" => A::Other("blur5"),
        "blur6" => A::Other("blur6"),
        "diffusion" => A::Other("diffusion"),
        "whirlpool" => A::Other("whirlpool"),
        "raster" => A::Other("raster"),
        "raster2" => A::Other("raster2"),
        "raster3" => A::Other("raster3"),
        _ => A::Other("unknown"),
    }
}

pub fn all_ops(gfx: &yu_gfx::GfxState) -> Vec<ProjOp> {
    let mut ops: Vec<ProjOp> = Vec::new();
    // 呈现投影只含 Layer/Group/Transition;命令时刻表面动作(Copy/Image)
    // 已直接执行,不再经 DTO 历史观察。
    for pass in &gfx.frame().passes {
        ops.extend(pass.ops.iter().cloned().map(|op| match op {
            yu_gfx::Op::Layer(layer) => ProjOp::Layer(layer),
            yu_gfx::Op::Group(group) => ProjOp::Group(group),
            yu_gfx::Op::Transition(transition) => ProjOp::Transition(transition),
        }));
    }
    ops
}

pub fn id(v: &str) -> LayerId {
    LayerId::new(v.as_bytes().to_vec())
}
