//! `yu-backend-soft` · tests-only 确定性软件参考后端。
//!
//! 本 crate 只消费 `yu-gfx` 的公开呈现契约,把一帧 [`CompositorFrame`]
//! 合成为 RGBA8,并编码成 PNG。它是确定性参考实现，**不进入产品依赖树**；
//! 产品渲染走 `yu-backend-wgpu` + 命令时刻 `SurfaceStore`。
//!
//! # 定位：测试/黄金对拍
//!
//! - 这里的像素算法(`apply_*`、`blend_transition`、`scale_region`、`blit`)
//!   **不得**被 GPU 后端在运行期调用；GPU 模式的像素工作由 GPU 与命令时刻
//!   CPU 表面路径完成。
//! - `Surface`/`RenderReport`/`SkippedOp`/`AssetIssue`、`TextureStore`(资产
//!   解码)、`TextComposer`(字形栅格化)、`scale_region` 定义在
//!   `yu-render-core`；本 crate 仅为测试保留路径再导出。
//!
//! 判定规则见 `docs/architecture/backends.md`。
//!
//! # 执行契约(与 `docs/render-parity.md` §12 一致)
//!
//! 1. 严格按 `CompositorFrame.passes` 顺序执行,不重排、不合并;
//! 2. `PassTarget::Texture`:像素动作已由命令时刻 `SurfaceStore` 执行,帧投影
//!    不再生成纹理 pass;若出现旧投影则显式计入跳过项;
//! 3. `PassTarget::Offscreen`:分配组离屏表面(组 `SX/SY`,未给时用视口),
//!    用 pass 的 `clear`(透明黑)清屏,再按 pass 内顺序绘制;
//! 4. `PassTarget::Screen`:用 `frame.clear` 清屏,ops = 主窗口组;
//! 5. 组的 `A/MODE` 只在把离屏结果作为 `Op::Group` 画进父目标时作用一次;
//! 6. `A` 走固定管线:`min(max(A,0),255)/255`;纹理 alpha × 层 alpha 在混合
//!    方程里完成,不预乘;
//! 7. 只执行 `MODE 0/1/2`;其余模式或 `OpStatus::Unimplemented` 的操作跳过并
//!    计数,不近似;
//! 8. 双纹理过渡 = 官方 effect Pass1(psC):配对基图 R 通道为 mask,
//!    覆盖度 `sat((YS_FadeVal - 0.5*mask/256) * TA)`(DIV-GFX-065);
//! 9. 文本像素由命令时刻 `SurfaceSession`/`SurfaceStore` 写入层表面；
//!    soft 帧执行只投影层/组/过渡，不再重放文本；没有 `_TEXT_FLAG` 的
//!    `TextRun` 计入 `skipped_text`;
//! 10. 颜色空间按存储值混合(`gamma_encoded_srgb8`),不做线性化;
//! 11. 过滤用 `frame.filter`:`Point` 最近邻,`Linear/Anisotropic` 双线性;
//!     `source=placeholder` 时报告里明确标注未取证。
//!
//! # 纹理
//!
//! [`texture::TextureStore`] 用 `yu-vfs` 的 [`yu_vfs::DataSource`] 取字节,
//! 按 `frame.image_probe_order` 探测扩展名,再用 `image` crate 解码成 RGBA8。
//! 结果按原始资产 key 缓存;缺失/解码失败产生 `asset.*` 诊断并进入缺失清单。
//!
//! # 确定性
//!
//! 渲染路径无墙钟、无线程、无散列迭代序;PNG 编码参数固定。同一帧渲染两次
//! 得到逐字节相同的 PNG(见 `tests/render.rs`)。
//!
//! # 最小用法
//!
//! ```no_run
//! # use yu_backend_soft::{png, SoftRenderer, TextureStore};
//! # use yu_gfx::CompositorFrame;
//! # use yu_vfs::{Codec, Mount};
//! # fn demo(frame: &CompositorFrame, mount: Mount) {
//! let store = TextureStore::new(
//!     Box::new(mount),
//!     Codec::Cp932,
//!     frame.image_probe_order.clone(),
//! );
//! let mut backend = SoftRenderer::new(store);
//! let out = backend.render_frame(frame);
//! let bytes = png::png_bytes(&out.surface).expect("encode");
//! # let _ = bytes;
//! # }
//! ```

#![forbid(unsafe_code)]
#![allow(clippy::result_large_err)]

pub use yu_render_core::imagefilters;
pub use yu_render_core::imageop;
pub mod render;

// 共享契约/设施再导出:定义在 `yu-render-core`。
/// 一帧宿主外部画面(E-mote 等实时子系统)的 CPU 图像。
///
/// 只由 soft 后端/测试/golden 使用;wgpu 路径直接采样宿主
/// `TextureView`,不做 CPU readback。键 = 图层 ID 字节(同一帧内
/// `TextureRef::Asset` 仍是 `.psb` 资产键,画面由这里替换)。
#[derive(Clone, Default)]
pub struct ExternalImages {
    /// 按 gfx 图层 ID。
    pub layers: std::collections::BTreeMap<Vec<u8>, std::sync::Arc<Surface>>,
    /// 按资产键(转场等只有 `TextureRef` 的路径的回退表)。
    pub assets: std::collections::BTreeMap<Vec<u8>, std::sync::Arc<Surface>>,
}

impl ExternalImages {
    /// 注册一个图层的实时画面。
    pub fn insert_layer(
        &mut self,
        layer: &[u8],
        image: std::sync::Arc<Surface>,
    ) -> Option<std::sync::Arc<Surface>> {
        self.layers.insert(layer.to_vec(), image)
    }

    /// 按资产键登记(同一资产被多个图层复用时只保留第一个)。
    pub fn insert_asset(
        &mut self,
        asset: &[u8],
        image: std::sync::Arc<Surface>,
    ) -> Option<std::sync::Arc<Surface>> {
        self.assets.insert(asset.to_vec(), image)
    }

    pub fn is_empty(&self) -> bool {
        self.layers.is_empty() && self.assets.is_empty()
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// 解析一个图层/纹理引用的实时画面。
    pub fn resolve(
        &self,
        layer: Option<&yu_gfx::LayerId>,
        texture: &yu_gfx::TextureRef,
    ) -> Option<&std::sync::Arc<Surface>> {
        if let Some(layer) = layer {
            if let Some(image) = self.layers.get(layer.as_bytes()) {
                return Some(image);
            }
        }
        if let yu_gfx::TextureRef::Asset(key) = texture {
            return self.assets.get(key);
        }
        None
    }
}

pub mod png {
    pub use yu_render_core::png::*;
}
pub mod texture {
    pub use yu_render_core::texture::*;
}

pub use imageop::{
    apply_horizontal, apply_meido, apply_rect_paint, apply_resize, apply_reverse, apply_trim,
    apply_vertical, blend_transition,
};
#[allow(unused_imports)]
pub use imagefilters::{
    apply_akarusa, apply_bitwise, apply_blur, apply_diffusion, apply_merge, apply_mono,
    apply_mosaic, apply_raster, apply_rotation, apply_saido, apply_sepia, apply_whirlpool,
};
pub use render::{frame_has_drawable_output, RenderOutput, SoftRenderer};
pub use yu_render_core::{blit, scale_region, RenderReport, SkippedOp, Surface};
pub use yu_render_core::text::{TextComposer, TextPaintStats};
pub use texture::{AssetIssue, Texture, TextureStore};
