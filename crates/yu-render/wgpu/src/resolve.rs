//! 纹理引用 → GPU 纹理解析(资产/影片/1×1/快照/组离屏/宿主外部画面)。
//!
//! 用于图层/过渡/组绘制时的纹理解析;像素加工已在命令时刻由
//! `SurfaceStore` 执行。

use std::collections::BTreeMap;
use std::rc::Rc;

use yu_gfx::{LayerId, TextureRef};
use yu_render_core::TextureStore;

use crate::device::GpuContext;
use crate::surfaces::TexRef;
use crate::textures::{TargetSet, TextureCache};

pub(crate) fn resolve_ref(
    ctx: &GpuContext,
    textures: &mut TextureStore,
    gpu: &mut TextureCache,
    targets: &TargetSet,
    id: &LayerId,
    texture: &TextureRef,
    fill: Option<[u8; 4]>,
    // `blank`:`SolidBlack1x1` 且没有 `fill` 时使用的像素。
    //
    // 官方 `CG[FILE=""]` 的 1×1 表面**四个字节全 0**(REA `0x40c5f8`),
    // 因此像素运算(`CGACT[SIZE]/COPY/MERGE` 的源)看到的是**透明**;
    // 而同一张 1×1 在**直接绘制/过渡取样**时按手册呈现为黑
    // (`cg.html`:「FILE="" で1x1サイズの黒画像生成」)。两者不是同一个
    // 用途,不能共用一个默认像素:统一给黑会让 `SIZE` 把空白缓冲放大成
    // 不透明黑(单帧闪黑,2026-11-15 实测),统一给透明会让黑幕/转场消失。
    blank: [u8; 4],
    bases: &mut BTreeMap<(LayerId, u64), Rc<TexRef>>,
    externals: Option<&crate::ExternalTextures>,
) -> Result<Rc<TexRef>, String> {
    // 空白像素也是基面身份的一部分:同一个 `fill=None` 的 1×1 在像素运算
    // (透明)与直接绘制/过渡(黑)下是两张不同的纹理,缓存键必须分开。
    let key = (
        id.clone(),
        texref_token(texture) ^ fill_token(fill) ^ fill_token(Some(blank)).rotate_left(17),
    );
    if let Some(hit) = bases.get(&key) {
        return Ok(hit.clone());
    }
    // 宿主外部画面(E-mote):资产键仍是 `.psb`,采样走宿主 view;
    // `TexRef.texture` 用进程级 1×1 占位句柄(所有权在播放器)。
    if let Some(external) = externals.and_then(|externals| externals.resolve(Some(id), texture)) {
        let tex = Rc::new(TexRef {
            id: crate::EXTERNAL_TEXTURE_BASE | external.id,
            width: external.width,
            height: external.height,
            texture: ctx.external_stub(),
            view: external.view.clone(),
        });
        bases.insert(key, tex.clone());
        return Ok(tex);
    }
    let tex: Rc<TexRef> = match texture {
        TextureRef::Movie { asset, frame } => {
            let gpu_id = gpu
                .ensure_movie(ctx, textures, asset, *frame)
                .map_err(|diag| diag.code.to_string())?;
            let uploaded = gpu
                .get(gpu_id)
                .ok_or_else(|| "gpu.asset_missing".to_string())?;
            Rc::new(TexRef {
                id: uploaded.id,
                width: uploaded.width,
                height: uploaded.height,
                texture: uploaded.texture.clone(),
                view: uploaded.view.clone(),
            })
        }
        TextureRef::Asset(key) => {
            let gpu_id = gpu
                .ensure_asset(ctx, textures, key)
                .map_err(|diag| diag.code.to_string())?;
            let uploaded = gpu
                .get(gpu_id)
                .ok_or_else(|| "gpu.asset_missing".to_string())?;
            Rc::new(TexRef {
                id: uploaded.id,
                width: uploaded.width,
                height: uploaded.height,
                texture: uploaded.texture.clone(),
                view: uploaded.view.clone(),
            })
        }
        TextureRef::SolidBlack1x1 => {
            let gpu_id = gpu
                .ensure_solid_color(ctx, fill.unwrap_or(blank))
                .map_err(|diag| diag.code.to_string())?;
            let uploaded = gpu
                .get(gpu_id)
                .ok_or_else(|| "gpu.solid_missing".to_string())?;
            Rc::new(TexRef {
                id: uploaded.id,
                width: uploaded.width,
                height: uploaded.height,
                texture: uploaded.texture.clone(),
                view: uploaded.view.clone(),
            })
        }
        TextureRef::Snapshot(copy_id) => targets
            .snapshot(*copy_id)
            .cloned()
            .ok_or_else(|| "gfx.copy.source.snapshot_missing".to_string())?,
        TextureRef::Offscreen(group) => targets
            .offscreen(group)
            .map(TexRef::from_target)
            .map(Rc::new)
            .ok_or_else(|| "gfx.copy.source.offscreen_missing".to_string())?,
        TextureRef::None => return Err("gfx.copy.source.texture_none".to_string()),
    };
    bases.insert(key, tex.clone());
    Ok(tex)
}

/// `Layer.fill` 的身份 token(与 `texref_token` 一起组成基面缓存键)。
fn fill_token(fill: Option<[u8; 4]>) -> u64 {
    let Some(px) = fill else { return 0 };
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in px {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// 纹理引用的身份(基面缓存键的一部分;同一层可在同一帧内被 `CG[FILE]`
/// 换成不同资产,只按图层 id 缓存会串图)。
fn texref_token(texture: &TextureRef) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    match texture {
        TextureRef::Movie { asset, frame } => {
            fnv_mix(&mut hash, 6);
            fnv_bytes(&mut hash, asset);
            fnv_mix(&mut hash, u64::from(*frame));
        }
        TextureRef::Asset(key) => {
            fnv_mix(&mut hash, 1);
            fnv_bytes(&mut hash, key);
        }
        TextureRef::SolidBlack1x1 => fnv_mix(&mut hash, 2),
        TextureRef::Snapshot(id) => {
            fnv_mix(&mut hash, 3);
            fnv_mix(&mut hash, id.0);
        }
        TextureRef::Offscreen(id) => {
            fnv_mix(&mut hash, 4);
            fnv_bytes(&mut hash, id.as_bytes());
        }
        TextureRef::None => fnv_mix(&mut hash, 5),
    }
    hash
}


fn fnv_mix(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x100_0000_01b3);
}

fn fnv_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        fnv_mix(hash, u64::from(*byte));
    }
}
