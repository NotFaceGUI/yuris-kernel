//! `yu-render-core` · 产品表面/文本/资产设施与渲染契约。
//!
//! # 为什么存在
//!
//! `yu-backend-soft` 是 tests-only 参考与对拍基线，产品渲染走
//! `yu-backend-wgpu` + 命令时刻 `SurfaceStore`（见
//! `docs/architecture/backends.md`）。本 crate 提供两者共享的契约与平台设施：
//!
//! - [`surface`]/[`surface_store`]/[`surface_session`]/[`compose`]：命令时刻
//!   CPU 表面、组/根更新阶段合成、外部表面与读回；
//! - [`report`]:`RenderReport`、`SkippedOp`、`RenderPhases`；
//! - [`texture`]:`TextureStore`（资产解码）、`Texture`、`AssetIssue`；
//! - [`text`]:`TextComposer`（字体解析/缓存、命令时刻文本贴合绘制）；
//! - [`scale`]/[`png`]：共享重采样原语与 RGBA8 → PNG 确定性编码；
//! - [`tuning`]:`RenderTuning` 运行参数。
//!
//! 这里**不放**任何后端行为：wgpu 的管线/目标管理与 tests-only soft 的帧参考
//! 执行各自留在本 crate 之外。

pub mod compose;
pub mod imagefilters;
pub mod imageop;
pub mod png;
/// PNG 解码(官方 libpng;**仅 Android**,arm64 上启用 NEON 反滤波)。
#[cfg(target_os = "android")]
pub mod png_libpng;
pub mod report;
pub mod scale;
pub mod surface;
pub mod surface_session;
pub mod surface_store;
pub mod text;
pub mod texture;
pub mod tuning;

pub use compose::ComposeStats;
pub use tuning::{PngBackend, RenderTuning};
pub use report::{RenderPhases, RenderReport, SkippedOp};
pub use scale::scale_region;
pub use surface::{blit, blit_rgba, Surface};
pub use surface_session::{SurfacePerfSnapshot, SURFACE_KIND_NAMES};
pub use surface_store::SurfaceStorePerf;

pub use text::{TextCacheStats, TextComposer, TextPaintStats};
pub use texture::{AssetIssue, Texture, TextureStore, SOLID_BLACK_PX, SOLID_EMPTY};
