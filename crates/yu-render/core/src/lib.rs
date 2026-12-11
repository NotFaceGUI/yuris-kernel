//! `yu-render-core` · 两个渲染后端共享的契约与平台设施。
//!
//! # 为什么存在
//!
//! `yu-backend-soft`(CPU 模式)与 `yu-backend-wgpu`(GPU 模式)是**两条独立
//! 实现**(`docs/architecture/backends.md`)。它们共享的只有**数据契约**与
//! **平台设施**,不共享渲染实现:
//!
//! - [`surface`]/[`report`]:`Surface`、`RenderReport`、`SkippedOp`、`blit`;
//! - [`texture`]:`TextureStore`(资产解码)、`Texture`、`AssetIssue`;
//! - [`cache`]:图像加工缓存键(与后端无关的纯数据);
//! - [`scale`]:共享区域重采样原语(GPU 后端只在 CPU 读回路径使用);
//! - [`png`]:RGBA8 → PNG(确定性编码);
//! - [`frame`]:帧级判断。
//!
//! 这里**不放**任何后端行为:软后端的 `apply_*` 像素算法、wgpu 后端的
//! 管线/目标管理各自留在本 crate 之外。

pub mod cache;
pub mod png;
/// PNG 解码(官方 libpng;**仅 Android**,arm64 上启用 NEON 反滤波)。
#[cfg(target_os = "android")]
pub mod png_libpng;
pub mod report;
pub mod scale;
pub mod surface;
pub mod text;
pub mod texture;
pub mod tuning;

pub use cache::{ImageCacheKey, ImageOpSig, ImageSource, SizeKey, SizeSource};
pub use tuning::{PngBackend, RenderTuning};
pub use report::{RenderPhases, RenderReport, SkippedOp};
pub use scale::scale_region;
pub use surface::{blit, blit_rgba, Surface};

/// 快照像素的按需来源(SAVE[ID] 命令时刻读回上一帧快照)。
///
/// 由后端实现;引擎把它注入 `GfxCapture`。不提供 `refresh` 等方法,
/// 后端可在内部维护快照句柄表。
pub trait SnapshotSource {
    fn read(&mut self, id: yu_gfx::CopyId) -> Option<Surface>;

    /// 读回后端保存的“上一呈现帧”屏幕(命令时刻的真实像素)。
    ///
    /// `COPY2 ID=:/W0/` 的命令时刻快照被省略时,存档缩略图仍必须拿到
    /// 真实画面;CPU 后端没有常驻 GPU 屏幕面,返回 `None`,由
    /// `GfxCapture` 退回 `last_screen`。
    fn read_screen(&mut self) -> Option<Surface> {
        None
    }
}
pub use text::{
    content_hash_rgba, text_base_key, texture_content_hash, ComposedLayer, GlyphPlacement,
    TextComposer, TextPaintStats,
};
pub use texture::{AssetIssue, Texture, TextureStore, SOLID_BLACK_PX, SOLID_EMPTY};
