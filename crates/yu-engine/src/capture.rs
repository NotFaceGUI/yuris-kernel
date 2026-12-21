//! `SAVE[ID]` / `LOAD[ID]` 的图层像素通道(Engine 装配)。
//!
//! - **读取**(`SAVE[ID]`):官方 `0x44c45c→0x44d73d→0x44db7c` 在命令处理器
//!   里直接读目标层当前表面 `+0x90`;本实现由命令时刻 `SurfaceSession`
//!   提供同一份版本化 CPU 表面像素。
//! - **写入**(`LOAD[ID]`):把图像编码成 PNG 写入工程合成资产叠层
//!   ([`yu_vfs::SharedMem`],内容哈希命名),`GfxState::set_layer_asset` 更新层
//!   并同步发 `SurfaceCommand::Load`;表面会话按新资产重建层表面。

use std::cell::RefCell;
use std::rc::Rc;

use yu_gfx::{GfxState, LayerCapture};
use yu_log::Diag;
use yu_render_core::png;
use yu_rt::event::CapturedImage;
use yu_vfs::SharedMem;

/// 抓帧器:`SAVE[ID]` 从表面会话读命令时刻像素,`LOAD[ID]` 写合成资产叠层。
pub struct GfxCapture {
    /// 合成资产叠层(`LOAD[ID]` 写入点;渲染器与表面会话共享)。
    overlay: SharedMem,
    /// 表面会话(命令时刻 `+0x90` 像素读回)。
    session: Option<Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>>,
    /// 命令时刻表面像素缺失次数(显式计数,不静默)。
    pub missing_pixels: u64,
}

impl GfxCapture {
    pub fn new(overlay: SharedMem) -> Self {
        Self {
            overlay,
            session: None,
            missing_pixels: 0,
        }
    }

    /// 注入 表面会话(命令时刻表面像素读回)。
    pub fn set_session(
        &mut self,
        session: Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>,
    ) {
        self.session = Some(session);
    }
}

impl LayerCapture for GfxCapture {
    fn capture(&mut self, state: &GfxState, id: &[u8]) -> Result<Option<CapturedImage>, Diag> {
        let parsed = yu_gfx::path::normalize(id, None, false);
        let Some(layer) = state.layer(&parsed.path) else {
            return Ok(None);
        };
        let Some(session) = &self.session else {
            self.missing_pixels += 1;
            return Ok(None);
        };
        // 官方 SAVE 直接读目标层当前 `+0x90` 表面。
        if let Some(px) = session.borrow_mut().read_layer_pixels(&parsed.path) {
            return Ok(Some(CapturedImage {
                width: px.width,
                height: px.height,
                rgba: px.rgba,
            }));
        }
        // 兜底:目标层仍指向 COPY 快照时读快照表面(内容等价)。
        if let yu_gfx::TextureRef::Snapshot(copy_id) = &layer.texture {
            if let Some(px) = session.borrow_mut().read_snapshot_pixels(*copy_id) {
                return Ok(Some(CapturedImage {
                    width: px.width,
                    height: px.height,
                    rgba: px.rgba,
                }));
            }
        }
        self.missing_pixels += 1;
        Ok(None)
    }

    fn restore(
        &mut self,
        state: &mut GfxState,
        id: &[u8],
        image: &CapturedImage,
    ) -> Result<bool, Diag> {
        if image.rgba.len() != image.len_bytes() || image.len_bytes() == 0 {
            return Ok(false);
        }
        let surface = yu_render_core::Surface {
            width: image.width,
            height: image.height,
            rgba: image.rgba.clone(),
        };
        let png = png::png_bytes(&surface).map_err(|e| {
            yu_gfx::error::recoverable(
                yu_gfx::error::code::INFO_UNSUPPORTED,
                format!("LOAD[ID] 缩略图 PNG 编码失败: {e}"),
            )
        })?;
        let key = synthetic_key(&png);
        self.overlay.insert(&key, png).map_err(|d| {
            yu_gfx::error::recoverable(
                yu_gfx::error::code::INFO_UNSUPPORTED,
                format!("LOAD[ID] 缩略图写入合成资产叠层失败: {d}"),
            )
        })?;
        let parsed = yu_gfx::path::normalize(id, None, false);
        Ok(state.set_layer_asset(
            &parsed.path,
            key,
            yu_gfx::SizeU32 {
                width: image.width,
                height: image.height,
            },
        ))
    }
}

/// 离屏抓帧句柄(`Rc` 共享给 `GfxHost` 与 `Engine`)。
#[derive(Clone)]
pub struct SharedCapture(pub Rc<RefCell<GfxCapture>>);

impl SharedCapture {
    pub fn set_session(
        &mut self,
        session: Rc<RefCell<yu_render_core::surface_session::SurfaceSession>>,
    ) {
        self.0.borrow_mut().set_session(session);
    }
}

impl LayerCapture for SharedCapture {
    fn capture(&mut self, state: &GfxState, id: &[u8]) -> Result<Option<CapturedImage>, Diag> {
        self.0.borrow_mut().capture(state, id)
    }

    fn restore(
        &mut self,
        state: &mut GfxState,
        id: &[u8],
        image: &CapturedImage,
    ) -> Result<bool, Diag> {
        self.0.borrow_mut().restore(state, id, image)
    }
}

/// 内容哈希键:同名资产必然同字节,渲染器缓存无需失效。
fn synthetic_key(png: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(png);
    let mut key = b"__synth/thumb-".to_vec();
    for byte in &digest[..8] {
        key.extend_from_slice(format!("{byte:02x}").as_bytes());
    }
    key.extend_from_slice(b".png");
    key
}
