//! `GraphicsHost`:把 `GfxState` 接成 `yu-rt` 的同步图形宿主。
//!
//! 安装到 `Vm` 后,图形/窗口/文本/帧事件在**产生时**同步进入 `GfxState`,
//! `CGINFO/FONTINFO/WINDOWINFO` 因此能在脚本执行期读到同一帧的最新状态
//! (`LET` 写回)。调用方**不得**再把同一批事件 drain 后喂给该状态。
//!
//! 用法:
//!
//! ```no_run
//! # use std::cell::RefCell;
//! # use std::rc::Rc;
//! # use yu_gfx::{GfxConfig, GfxHost, GfxState, Viewport};
//! # fn demo(tables: &yu_rt::TableSet, vm: &mut yu_rt::Vm) {
//! let state = Rc::new(RefCell::new(
//!     GfxState::from_tables(tables, GfxConfig::new(Viewport::new(800, 600)))
//!         .expect("gfx"),
//! ));
//! vm.set_graphics_host(Box::new(GfxHost::new(state.clone())));
//! // tick 之后:
//! let frame = state.borrow().frame();
//! # let _ = frame;
//! # }
//! ```

use std::cell::RefCell;
use std::rc::Rc;

use yu_log::Diag;
use yu_rt::event::{ArgValue, CapturedImage, Domain, GraphicsHost, VmEvent};
use yu_rt::value::Value;

use crate::state::{GfxState, TextureSampler};

/// `SAVE[ID]` / `LOAD[ID]` 的图层像素通道(Engine 注入)。
///
/// 官方 `SAVE` 的 ID 分支在命令处理器里直接读图层表面;`LOAD` 的 ID 分支
/// 把图像块装回图层表面(`0x4477c0`)。像素的取得/落回依赖渲染器,故由装配
/// 层(持有 `GfxState` + 渲染器的 `yu-engine`)实现;未注入时 VM 按
/// Unimplemented 挂号,不猜内容。
pub trait LayerCapture {
    /// 取图层表面像素(命令时刻语义)。
    fn capture(&mut self, state: &GfxState, id: &[u8]) -> Result<Option<CapturedImage>, Diag>;

    /// 把图像装回图层表面;`false` = 目标层不存在。
    fn restore(
        &mut self,
        state: &mut GfxState,
        id: &[u8],
        image: &CapturedImage,
    ) -> Result<bool, Diag>;
}

/// `CG[FILE]` 的 `.psb` 探测(宿主能力)。
///
/// gfx 不做文件 I/O;E-mote 层必须在**命令时刻**被识别,否则同一 tick
/// 紧随的 `CGINFO[TEX]`(脚本用 `==2` 判 E-mote 层)会返回普通图像层的 1,
/// 脚本就不会发 `EMOTE` 驱动命令。宿主实现负责探测资产格式,并在需要时
/// 建立/复用 E-mote 玩家。
pub trait PsbProbe {
    /// 返回 `Some(canvas)` = 该资产是 `.psb`(尺寸 = 模型画布);
    /// `None` = 非 E-mote。`size` 是图层当前 `SX/SY`(可能为 `None`)。
    fn probe_layer(
        &mut self,
        layer: &crate::LayerId,
        seq: u64,
        asset: &[u8],
        size: Option<crate::SizeU32>,
    ) -> Option<crate::SizeU32>;
}

/// 表面命令执行驱动(Engine 装配层注入)。
///
/// `GfxState` 在命令处理体内同步发 `SurfaceCommand`;宿主在每次同步回调结束
/// 前按序驱动本端口执行,保证同一命令之后的 `CGINFO/ONMOUSE/COPY` 看到
/// 命令时刻像素(官方 `+0x90` 同步读写)。
pub trait SurfaceDriver {
    fn apply_surface(
        &mut self,
        cmd: &crate::surface::SurfaceCommand,
        state: &GfxState,
    ) -> Result<crate::surface::SurfaceAck, Diag>;

    /// 命令执行后的实际表面尺寸(目前用于 `TRIM` 等会改变表面宽高的动作,
    /// 让 GfxState 的层矩形 `+0x78/+0x7c` 与官方命令内同步更新)。
    fn applied_surface_size(
        &mut self,
        cmd: &crate::surface::SurfaceCommand,
    ) -> Option<crate::SizeU32> {
        let _ = cmd;
        None
    }
}

/// `GfxState` 的共享句柄(宿主与调用方共用同一状态)。
pub struct GfxHost {
    state: Rc<RefCell<GfxState>>,
    /// `CGINFO[ONMOUSE*]` 的像素采样面;未注入时查询返回 Unimplemented。
    sampler: Option<Box<dyn TextureSampler>>,
    /// `SAVE[ID]/LOAD[ID]` 的像素通道;未注入时两条命令按 Unimplemented。
    capture: Option<Box<dyn LayerCapture>>,
    /// 表面命令执行驱动(Engine 注入;独立 GfxState 测试为 `None`)。
    surface: Option<Box<dyn SurfaceDriver>>,
}

impl GfxHost {
    pub fn new(state: Rc<RefCell<GfxState>>) -> Self {
        Self {
            state,
            sampler: None,
            capture: None,
            surface: None,
        }
    }

    /// 注入表面命令执行驱动(产品路径)。
    pub fn set_surface_driver(&mut self, driver: Box<dyn SurfaceDriver>) {
        self.surface = Some(driver);
    }

    fn drain_surface_commands(&mut self) {
        if self.surface.is_none() {
            return;
        }
        let GfxHost { state, surface, .. } = self;
        let cmds = state.borrow_mut().drain_surface_commands();
        if cmds.is_empty() {
            return;
        }
        let driver = surface.as_mut().expect("checked above");
        let mut state = state.borrow_mut();
        for cmd in &cmds {
            match driver.apply_surface(cmd, &state) {
                Ok(_) => {
                    if let Some(size) = driver.applied_surface_size(cmd) {
                        state.note_surface_size(cmd, size);
                    }
                }
                Err(diag) => state.push_surface_error(diag),
            }
        }
    }

    /// 注入纹理采样器(soft/wgpu 共用 `TextureStore`;由宿主装配)。
    pub fn set_texture_sampler(&mut self, sampler: Box<dyn TextureSampler>) {
        self.sampler = Some(sampler);
    }

    /// 注入图层像素通道(`SAVE[ID]/LOAD[ID]`;由装配层实现)。
    pub fn set_layer_capture(&mut self, capture: Box<dyn LayerCapture>) {
        self.capture = Some(capture);
    }

    /// 取回共享状态,便于 tick 后构建 `CompositorFrame`。
    pub fn state(&self) -> Rc<RefCell<GfxState>> {
        self.state.clone()
    }
}

impl GraphicsHost for GfxHost {
    fn apply_event(&mut self, ev: &VmEvent) {
        self.state.borrow_mut().on_event(ev);
        self.drain_surface_commands();
    }

    /// 零拷贝消费借用参数(C-02):`emit_domain_borrowed` 传进来的
    /// name/args 直接分派,不再构造 owned `DomainCall` 事件。
    /// 与默认实现的唯一差别是省掉 `name.to_string()` + `args.to_vec()`。
    fn apply_domain(
        &mut self,
        domain: Domain,
        name: &str,
        args: &[ArgValue],
        frame: u64,
        script: Option<u32>,
        pc: Option<u32>,
    ) {
        self.state
            .borrow_mut()
            .on_domain(domain, name, args, frame, script, pc);
        self.drain_surface_commands();
    }

    fn query(&mut self, command: &str, args: &[ArgValue]) -> Result<Value, Diag> {
        let GfxHost { state, sampler, .. } = self;
        let sampler = sampler
            .as_mut()
            .map(|boxed| boxed.as_mut() as &mut dyn TextureSampler);
        state.borrow().query_info_with(command, args, sampler)
    }

    fn note_asset_size(&mut self, key: &[u8], width: u32, height: u32) {
        self.state
            .borrow_mut()
            .set_asset_size(key, crate::layer::SizeU32 { width, height });
    }

    fn note_movie(&mut self, key: &[u8], info: yu_rt::event::MovieInfo) {
        self.state.borrow_mut().set_movie_meta(key, info);
    }

    fn set_pointer(&mut self, x: i64, y: i64) {
        self.state.borrow_mut().set_pointer(x, y);
    }

    fn capture_layer(&mut self, id: &[u8]) -> Result<Option<CapturedImage>, Diag> {
        let GfxHost { state, capture, .. } = self;
        match capture {
            Some(capture) => {
                let state = state.borrow();
                capture.capture(&state, id)
            }
            None => Ok(None),
        }
    }

    fn restore_layer(&mut self, id: &[u8], image: &CapturedImage) -> Result<bool, Diag> {
        let restored = {
            let GfxHost { state, capture, .. } = self;
            match capture {
                Some(capture) => {
                    let mut state = state.borrow_mut();
                    capture.restore(&mut state, id, image)
                }
                None => Ok(false),
            }
        };
        self.drain_surface_commands();
        restored
    }
}
