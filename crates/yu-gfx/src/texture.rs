//! CPU 图像像素类型(层表面/资产/合成共用)。

/// 一张已解码的 RGBA8 纹理(非预乘 alpha,原始字节)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Texture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` 字节。
    pub rgba: Vec<u8>,
}

/// `CG[FILE=""]` 的 1×1 空白面**直接绘制/像素读取**口径是黑。
///
/// 对透明灰 `[0x80,0x80,0x80,0]` 的直接绘制会显示为黑(屏幕/按钮底),
/// 所以空白面在直接绘制口径返回 `[0,0,0,255]`,而像素操作口径为透明灰。
pub const SOLID_BLACK_PX: [u8; 4] = [0, 0, 0, 255];

/// 目录形 `FILE`/失败加载后的空白面像素:全 0(全 alpha=0)。
pub const SOLID_EMPTY: [u8; 4] = [0, 0, 0, 0];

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
