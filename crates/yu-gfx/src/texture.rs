//! CPU 图像像素类型(层表面/资产/合成共用)。

/// 一张已解码的 RGBA8 纹理(非预乘 alpha,原始字节)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` 字节。
    pub rgba: Vec<u8>,
}

/// 官方 `CG[FILE]` 成功装载后的透明灰归一化(0.495 `FUN_0040c748`;
/// 0.479 同形 `0x428468`):把 alpha==0 像素的 RGB 原地写为 `0x808080`,
/// alpha 保持不变。解码进缓存/装载表面时只做一次,避免每次 `CG[FILE]`
/// 对整图扫描、克隆再写回。
pub(crate) fn normalize_transparent_alpha_zero(rgba: &mut [u8]) {
    const GRAY: [u8; 3] = [0x80, 0x80, 0x80];
    let normalize = |slice: &mut [u8]| {
        for px in slice.chunks_exact_mut(4) {
            if px[3] == 0 {
                px[..3].copy_from_slice(&GRAY);
            }
        }
    };
    // 大图(1332×3351 约 17.8MB)解码后一次归一化也按块并行;
    // 每像素只依赖自身 alpha,分块与顺序结果逐字节一致。
    const CHUNK_BYTES: usize = 64 * 1024;
    if rgba.len() >= 1_000_000 {
        use rayon::prelude::*;
        rgba.par_chunks_mut(CHUNK_BYTES).for_each(normalize);
    } else {
        normalize(rgba);
    }
}

/// `CG[FILE=""]` 的 1×1 空白面**直接绘制/像素读取**口径是黑。
///
/// 对透明灰 `[0x80,0x80,0x80,0]` 的直接绘制会显示为黑(屏幕/按钮底),
/// 所以空白面在直接绘制口径返回 `[0,0,0,255]`,而像素操作口径为透明灰。
pub const SOLID_BLACK_PX: [u8; 4] = [0, 0, 0, 255];

/// 目录形 `FILE`/失败加载后的空白面像素:全 0(全 alpha=0)。
pub const SOLID_EMPTY: [u8; 4] = [0, 0, 0, 0];

use yu_log::Diag;

use crate::error;

/// 官方 0.495 表面/图像尺寸上限：`0x2000`（8192）。
///
/// 证据：
/// - `FUN_0040c680` / `FUN_0042bfc4` / `FUN_0042f809` / `FUN_0043772c` /
///   `FUN_0043c971` / `FUN_0043c539` 均在分配表面缓冲前比较 `0x2000`；
/// - `FUN_0040dd44`(YCG) / `FUN_0040fb54` / `FUN_0040e2fc` / `FUN_0040ff14` /
///   `FUN_0040f434` 等解码器对宽高都检查 `0x2000`。
///
/// 官方超限时返回错误并保留旧表面。通用分配器按官方只检查宽度；
/// 解码器路径另行按官方对宽高双检。`width * height * 4` 用 checked 乘法，
/// 分配失败走 `try_reserve_exact`，不设额外任意上限。
pub const MAX_SURFACE_DIM: u32 = 0x2000;

pub fn checked_rgba_len(width: u32, height: u32) -> Result<usize, Diag> {
    if width == 0 || height == 0 || width > MAX_SURFACE_DIM {
        return Err(error::recoverable(
            error::code::SURFACE_TOO_LARGE,
            format!("表面宽度 {width} 无效或超过官方上限 {MAX_SURFACE_DIM}"),
        ));
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            error::recoverable(
                error::code::SURFACE_TOO_LARGE,
                format!("表面尺寸 {width}x{height} 字节数溢出"),
            )
        })
}

/// 按官方上限校验尺寸并用 `try_reserve_exact` 分配 RGBA8 缓冲。
pub fn alloc_texture(
    width: u32,
    height: u32,
    rgba: [u8; 4],
) -> Result<Texture, Diag> {
    let len = checked_rgba_len(width, height)?;
    let mut data = Vec::new();
    data.try_reserve_exact(len).map_err(|_| {
        error::recoverable(
            error::code::SURFACE_ALLOC_FAILED,
            format!("分配表面 {width}x{height}（{len} 字节）失败"),
        )
    })?;
    data.resize(len, 0);
    if rgba != [0, 0, 0, 0] {
        crate::imageop::fill_rgba_pattern(&mut data, rgba);
    }
    Ok(Texture {
        width,
        height,
        rgba: data,
    })
}

impl Texture {
    /// 用单一 RGBA 颜色填满(行优先 RGBA8)。
    pub fn new(width: u32, height: u32, rgba: [u8; 4]) -> Self {
        let pixels = (width as usize).saturating_mul(height as usize);
        let mut bytes = Vec::with_capacity(pixels.saturating_mul(4));
        for _ in 0..pixels {
            bytes.extend_from_slice(&rgba);
        }
        Self {
            width,
            height,
            rgba: bytes,
        }
    }

    /// 写单个像素(调用方保证 `x < width && y < height`)。
    pub fn set_pixel(&mut self, x: u32, y: u32, px: [u8; 4]) {
        let i = ((y as usize) * (self.width as usize) + x as usize) * 4;
        self.rgba[i..i + 4].copy_from_slice(&px);
    }

    /// `CG[FILE=""]` 生成的 1×1 透明面(直接绘制黑,见 [`SOLID_BLACK_PX`])。
    pub fn solid_black_1x1() -> Self {
        Self {
            width: 1,
            height: 1,
            rgba: SOLID_BLACK_PX.to_vec(),
        }
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 4]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let i = ((y as usize) * (self.width as usize) + x as usize) * 4;
        Some([
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ])
    }
}
