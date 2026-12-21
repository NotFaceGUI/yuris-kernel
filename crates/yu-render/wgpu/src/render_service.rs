//! `RenderService`:命令时刻表面执行 / 呈现 / 读回三段式门面。
//!
//! `command_exec` 按命令序调用 [`SurfaceStore`](crate::surface_store::SurfaceStore);
//! `present` 只做可见层呈现投影;`readback` 提供 `SAVE[ID]`/`ONMOUSE`/截图读回。

use yu_gfx::surface::{SurfaceAck, SurfaceCommand, SurfaceReadback, SurfaceSink, SurfaceView};
use yu_gfx::CompositorFrame;
use yu_gfx::SurfaceCommandKind;

use crate::surface_store::SurfaceStore;

/// 表面渲染服务(命令时刻执行 + 投影 + 读回)。
#[derive(Default)]
pub struct RenderService {
    store: SurfaceStore,
    presented_frames: u64,
}

impl RenderService {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 命令时刻执行一条表面命令(有序录制;不等到帧末重放)。
    pub fn command_exec(&mut self, cmd: &SurfaceCommand) -> Result<SurfaceAck, yu_log::Diag> {
        self.store.apply(cmd)
    }

    /// 呈现投影:只登记屏幕呈现视图,不重放历史命令。
    pub fn present(&mut self, frame: &CompositorFrame) -> Result<SurfaceView, yu_log::Diag> {
        let key = yu_gfx::surface::SurfaceKey::new(
            yu_gfx::LayerId::new(b":/W0/".to_vec()),
            self.presented_frames + 1,
        );
        let view = SurfaceView {
            key: key.clone(),
            version: yu_gfx::surface::SurfaceVersionId(self.presented_frames + 1),
            meta: yu_gfx::surface::SurfaceMeta {
                width: frame.viewport.width,
                height: frame.viewport.height,
                ..Default::default()
            },
        };
        self.store.apply(&SurfaceCommand {
            frame: frame.frame,
            seq: self.presented_frames,
            kind: SurfaceCommandKind::Present {
                screen: view.clone(),
            },
        })?;
        self.presented_frames += 1;
        Ok(view)
    }

    pub fn flush(&mut self) -> Result<(), yu_log::Diag> {
        self.store.flush()
    }

    pub fn readback(&mut self) -> &mut dyn SurfaceReadback {
        &mut self.store
    }

    pub fn store(&self) -> &SurfaceStore {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut SurfaceStore {
        &mut self.store
    }

    pub fn presented_frames(&self) -> u64 {
        self.presented_frames
    }
}
