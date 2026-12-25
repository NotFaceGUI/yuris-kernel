//! PNG 解码:官方 libpng(C 库)。
//!
//! # 为什么用 libpng 而不是纯 Rust 实现
//!
//! 差分图(RGBA8, bpp=4)的反滤波是整个解码里最贵的一段,而 `Paeth` /
//! `Average` 有**逐字节的数据依赖**(每个字节依赖左邻居的已还原值),
//! 纯 Rust 循环在 arm64 上无法向量化 —— LLVM 只对 x86_64 的这类模式
//! 做自动向量化。
//!
//! libpng 自带手写 NEON 实现(`vendor/arm/filter_neon_intrinsics.c`):
//! `png_read_filter_row_{up,sub3,sub4,avg3,avg4,paeth3,paeth4}_neon`,
//! 运行期由 `png_init_filter_functions_neon` 按 CPU 能力挂到函数指针上。
//! `libpng-sys` 的 `build_static` 在 `CARGO_CFG_TARGET_ARCH` 为
//! `arm`/`aarch64` 时自动编译这些文件。
//!
//! # 错误处理
//!
//! libpng 通过 `longjmp` 报错,没有活着的 `setjmp` 帧时 `png_longjmp` 会
//! `abort()`。本模块经由 `csrc/png_shim.c` 一次性完成全部 libpng 调用:
//! shim 在 C 栈帧内建立 `setjmp(png_jmpbuf(...))`,longjmp 不会跨过任何
//! Rust 栈帧,损坏/截断 PNG 返回 `Err`,由调用方回落 `image` crate。
//!
//! # 覆盖面
//!
//! 用 `png_read_info` + 一组 transform 让 libpng 统一吐出 **8 位 RGBA**:
//! 全部位深(1/2/4/8/16)、全部颜色类型(灰度/RGB/调色板/灰度+α/RGBA)、
//! Adam7 隔行、`tRNS` 透明、`PLTE` 调色板都由库内部处理。
//!
//! 尺寸上限与官方 0.495 一致:`0x2000`(8192)。超限/畸形尺寸在调用 libpng
//! 前拒绝;分配使用 `try_reserve_exact`,失败返回 `Err`。

use std::ffi::{c_char, c_int, CStr};

use crate::texture::{Texture, MAX_SURFACE_DIM};

extern "C" {
    fn yu_png_decode_into(
        data: *const u8,
        len: usize,
        width: u32,
        height: u32,
        rows: *mut *mut u8,
        errbuf: *mut c_char,
        errcap: usize,
    ) -> c_int;
}

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// 在调用 libpng 前解析 PNG 签名 + 首块 IHDR，避免畸形尺寸触发巨量分配。
fn preflight_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    if bytes.len() < 33 || bytes[..8] != PNG_SIGNATURE {
        return Err("PNG 签名缺失或 IHDR 截断".to_string());
    }
    if &bytes[12..16] != b"IHDR" {
        return Err("PNG 首块不是 IHDR".to_string());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err(format!("PNG 尺寸为 0: {width}x{height}"));
    }
    if width > MAX_SURFACE_DIM || height > MAX_SURFACE_DIM {
        return Err(format!(
            "PNG 尺寸 {width}x{height} 超过官方上限 {MAX_SURFACE_DIM}x{MAX_SURFACE_DIM}"
        ));
    }
    Ok((width, height))
}

/// 解一张 PNG 到 RGBA8。
pub fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let (width, height) = preflight_dimensions(bytes)?;
    let len = crate::texture::checked_rgba_len(width, height)
        .map_err(|diag| format!("{}: {}", diag.code, diag.detail))?;
    let mut rgba: Vec<u8> = Vec::new();
    rgba.try_reserve_exact(len)
        .map_err(|_| format!("PNG 像素缓冲分配失败: {len} 字节"))?;
    rgba.resize(len, 0);

    let stride = width as usize * 4;
    let mut rows: Vec<*mut u8> = Vec::new();
    rows.try_reserve_exact(height as usize)
        .map_err(|_| format!("PNG 行指针分配失败: {height} 行"))?;
    let base = rgba.as_mut_ptr();
    for y in 0..height as usize {
        // SAFETY: rgba 长度已按 width*height*4 校验并固定，不会被 realloc。
        rows.push(unsafe { base.add(y * stride) });
    }

    let mut errbuf = [0u8; 256];
    // SAFETY: 所有输入缓冲/行指针在调用期间有效；shim 内部持有 setjmp 帧，
    // 任何 libpng 错误都在 C 内 longjmp 并返回 -1，不会跨入 Rust 栈帧。
    let rc = unsafe {
        yu_png_decode_into(
            bytes.as_ptr(),
            bytes.len(),
            width,
            height,
            rows.as_mut_ptr(),
            errbuf.as_mut_ptr().cast::<c_char>(),
            errbuf.len(),
        )
    };
    if rc == 0 {
        Ok((width, height, rgba))
    } else {
        let msg = CStr::from_bytes_until_nul(&errbuf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("libpng 解码失败");
        Err(msg.to_string())
    }
}

/// 解成渲染器用的 [`Texture`]。
pub fn decode_texture(bytes: &[u8]) -> Result<Texture, String> {
    let (width, height, rgba) = decode(bytes)?;
    Ok(Texture {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_ihdr(width: u32, height: u32) -> Vec<u8> {
        let mut out = PNG_SIGNATURE.to_vec();
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]); // CRC (libpng also validates CRC, but
                                        // preflight rejects oversized/truncated)
        out
    }

    #[test]
    fn oversized_dimensions_rejected_before_libpng() {
        let bytes = png_ihdr(MAX_SURFACE_DIM + 1, 10);
        let err = decode(&bytes).unwrap_err();
        assert!(err.contains("超过官方上限"), "{err}");
    }

    #[test]
    fn truncated_png_returns_error_without_abort() {
        // Valid IHDR dims, then an incomplete IDAT stream: libpng raises
        // png_error -> longjmp back into the C shim and returns Err.
        let mut bytes = png_ihdr(4, 4);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(b"IDAT");
        bytes.extend_from_slice(&[0u8; 2]); // truncated chunk
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn valid_png_roundtrip_rgba() {
        use image::codecs::png::PngEncoder;
        use image::{ExtendedColorType, ImageEncoder};
        let pixels = [
            10u8, 20, 30, 255, 40, 50, 60, 128, 70, 80, 90, 0, 100, 110, 120, 255,
        ];
        let mut encoded = Vec::new();
        PngEncoder::new(&mut encoded)
            .write_image(&pixels, 2, 2, ExtendedColorType::Rgba8)
            .expect("encode test png");
        let (w, h, rgba) = decode(&encoded).expect("decode test png");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba, pixels);
    }
}
