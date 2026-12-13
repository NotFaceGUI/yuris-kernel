//! 软件后端的**图层基面解析**(依赖本后端的快照表)。
//!
//! 文本栅格化/合成本身在两个后端之间共享,定义在 `yu_render_core::text`;
//! 这里保留同名再导出,`crate::text::TextComposer` 等既有路径不变。

pub use yu_render_core::text::*;

use yu_render_core::SOLID_EMPTY;

use crate::texture::Texture;

/// 解析图层的基图(文本合成的输入)。
///
/// 支持资产/1×1 黑/无纹理(透明)/快照(DIV-GFX-058:按钮标签等
/// `CGACT[TEXT]` 直接画在 COPY2 产生的快照精灵层上,基面 = 快照像素);
/// 离屏组仍显式拒绝(组合成的 CPU 面归渲染器,未接线,不猜)。
pub fn layer_base(
    textures: &mut crate::texture::TextureStore,
    snapshots: &crate::render::Snapshots,
    externals: &crate::ExternalImages,
    layer: &yu_gfx::Layer,
) -> Result<Texture, String> {
    match &layer.texture {
        yu_gfx::TextureRef::Movie { asset, frame } => textures
            .resolve_movie(asset, *frame)
            .cloned()
            .map_err(|d| d.code.to_string()),
        yu_gfx::TextureRef::Asset(key) => {
            if let Some(image) = externals.resolve(Some(&layer.id), &layer.texture) {
                return Ok(Texture {
                    width: image.width,
                    height: image.height,
                    rgba: image.rgba.clone(),
                });
            }
            textures
                .resolve(key)
                .cloned()
                .map_err(|d| d.code.to_string())
        }
        // `CG[FILE=""]` 的 1×1 符号表面可能是整层 `RECTPAINT*` 后的实色
        // (`Layer.fill`,EVID-J-02..04);没有填充时用官方空串分支写入的
        // **四字节全 0**(REA `0x40c5f8`)。文本合成的输入是层表面像素,
        // 不是直接绘制口径的黑(见 `solid_fill_texture` 的说明)。
        // 引擎按 `SX/SY` 把它铺成显式尺寸,文字也写在这块表面上;若拿
        // 1×1 基面,`x=50/y=50` 等字符会全部落到图外(字体预览空白)。
        yu_gfx::TextureRef::SolidBlack1x1 => {
            let px = layer.fill.unwrap_or(SOLID_EMPTY);
            match layer.image_size() {
                Some(size) if size.width > 0 && size.height > 0 => Ok(Texture {
                    width: size.width,
                    height: size.height,
                    rgba: px.repeat((size.width as usize) * (size.height as usize)),
                }),
                _ => Ok(Texture {
                    width: 1,
                    height: 1,
                    rgba: px.to_vec(),
                }),
            }
        }
        yu_gfx::TextureRef::None => {
            let size = layer
                .image_size()
                .ok_or_else(|| "text.layer_size_unknown".to_string())?;
            Ok(Texture {
                width: size.width,
                height: size.height,
                rgba: vec![0; (size.width as usize) * (size.height as usize) * 4],
            })
        }
        yu_gfx::TextureRef::Snapshot(copy_id) => snapshots
            .get(copy_id)
            .map(|surface| Texture {
                width: surface.width,
                height: surface.height,
                rgba: surface.rgba.clone(),
            })
            .ok_or_else(|| "text.layer_snapshot_missing".to_string()),
        yu_gfx::TextureRef::Offscreen(_) => Err("text.layer_source_unsupported".to_string()),
    }
}

/// 只窥视图层基图尺寸(**免克隆**)。
///
/// 与 [`layer_base`] 同一分支序;合成缓存命中/增量路径用它做尺寸校验,
/// 不再为校验整图复制一遍。
pub fn layer_base_dims(
    textures: &mut crate::texture::TextureStore,
    snapshots: &crate::render::Snapshots,
    externals: &crate::ExternalImages,
    layer: &yu_gfx::Layer,
) -> Result<(u32, u32), String> {
    match &layer.texture {
        yu_gfx::TextureRef::Movie { asset, frame } => textures
            .resolve_movie(asset, *frame)
            .map(|t| (t.width, t.height))
            .map_err(|d| d.code.to_string()),
        yu_gfx::TextureRef::Asset(key) => {
            if let Some(image) = externals.resolve(Some(&layer.id), &layer.texture) {
                return Ok((image.width, image.height));
            }
            textures
                .resolve(key)
                .map(|t| (t.width, t.height))
                .map_err(|d| d.code.to_string())
        }
        yu_gfx::TextureRef::SolidBlack1x1 => Ok(layer
            .image_size()
            .map(|size| (size.width, size.height))
            .unwrap_or((1, 1))),
        yu_gfx::TextureRef::None => layer
            .image_size()
            .map(|size| (size.width, size.height))
            .ok_or_else(|| "text.layer_size_unknown".to_string()),
        yu_gfx::TextureRef::Snapshot(copy_id) => snapshots
            .get(copy_id)
            .map(|surface| (surface.width, surface.height))
            .ok_or_else(|| "text.layer_snapshot_missing".to_string()),
        yu_gfx::TextureRef::Offscreen(_) => Err("text.layer_source_unsupported".to_string()),
    }
}
