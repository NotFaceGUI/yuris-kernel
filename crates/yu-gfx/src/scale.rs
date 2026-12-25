//! 图像缩放(最近邻/双线性)精确实现。
//!
//! GPU 后端只负责在「CPU 参考确实需要缩放」的路径上使用本实现
//! (`docs/architecture/backends.md` §4);这里同时是 CPU 表面命令
//! (`CGACT[SIZE/SIZE2]`)的权威像素来源。
//!
//! 性能要点:逐像素预计算源坐标/权重(只做一次除法),按行直接访问源
//! 缓冲;大输出按行切分到作用域线程(纯像素并行,结果逐位确定);浮点
//! 运算顺序与旧实现逐项一致(不改变舍入/边界语义)。

use crate::texture::Texture;

#[derive(Clone, Copy)]
struct XSample {
    ix: i64,
    tx: f64,
    tx1: f64,
}

#[derive(Clone, Copy)]
struct YSample {
    iy: i64,
    ty: f64,
    ty1: f64,
}

/// 双线性结果取整:`f64::round()` 对非负值等价于 `trunc(x + 0.5)`,
/// 但 `f64::round` 在 MSVC x86-64 基线目标上会走 libm 调用(每像素 4 次);
/// 像素加权和恒为非负且 ≤255,`(v + 0.5) as u8` 用单条 `cvttsd2si` 完成
/// 同值取整+饱和(255.x → 255,与 `.round().clamp(0,255)` 逐位一致)。
#[inline]
fn round_clamp_u8(v: f64) -> u8 {
    // 不能用 `(v + 0.5) as u8`:0.49999999999999994 + 0.5 在 f64 下进位成
    // 1.0,会与 `round()` 的向下取整结果差 1 LSB。先截断取整数部分,再比较
    // 精确余数是否 >= 0.5,对非负有限值逐位等价于 `round().clamp(0,255)`。
    let whole = v as u32;
    let frac = v - f64::from(whole);
    let rounded = whole + u32::from(frac >= 0.5);
    rounded.min(255) as u8
}

#[inline]
fn texel_bounds(src: &Texture, sw: i64, sh: i64, x: i64, y: i64) -> [u8; 4] {
    if x < 0 || y < 0 || x >= sw || y >= sh {
        return [0, 0, 0, 0];
    }
    let i = ((y as usize) * (src.width as usize) + x as usize) * 4;
    [
        src.rgba[i],
        src.rgba[i + 1],
        src.rgba[i + 2],
        src.rgba[i + 3],
    ]
}

#[allow(clippy::too_many_arguments)]
fn render_bilinear_rows(
    src: &Texture,
    sw: i64,
    sh: i64,
    src_stride: usize,
    xs: &[XSample],
    x_all_in: bool,
    x_all_left: bool,
    ys: &[YSample],
    dst_stride: usize,
    out: &mut [u8],
) {
    for (dy, ys) in ys.iter().enumerate() {
        let dst_row = &mut out[dy * dst_stride..(dy + 1) * dst_stride];
        let iy = ys.iy;
        let row0 = (iy >= 0 && iy < sh).then(|| {
            let start = iy as usize * src_stride;
            &src.rgba[start..start + src_stride]
        });
        let iy1 = iy.saturating_add(1);
        let row1 = (iy1 >= 0 && iy1 < sh).then(|| {
            let start = iy1 as usize * src_stride;
            &src.rgba[start..start + src_stride]
        });
        match (row0, row1) {
            (Some(row0), Some(row1)) if x_all_in => {
                for (dst_px, xs) in dst_row.chunks_exact_mut(4).zip(xs.iter()) {
                    let i0 = xs.ix as usize * 4;
                    let p00: [u8; 4] = row0[i0..i0 + 4].try_into().expect("4 bytes");
                    let p10: [u8; 4] = row0[i0 + 4..i0 + 8].try_into().expect("4 bytes");
                    let p01: [u8; 4] = row1[i0..i0 + 4].try_into().expect("4 bytes");
                    let p11: [u8; 4] = row1[i0 + 4..i0 + 8].try_into().expect("4 bytes");
                    let mut out = [0u8; 4];
                    for c in 0..4 {
                        let top = f64::from(p00[c]) * xs.tx1 + f64::from(p10[c]) * xs.tx;
                        let bot = f64::from(p01[c]) * xs.tx1 + f64::from(p11[c]) * xs.tx;
                        out[c] = round_clamp_u8(top * ys.ty1 + bot * ys.ty);
                    }
                    dst_px.copy_from_slice(&out);
                }
            }
            (row0, row1) if x_all_left => {
                // 整行落在源外:输出全透明(保留旧实现越界=0)。
                // 调用方可能复用未清零的输出缓冲,必须显式写满整行。
                let _ = (row0, row1);
                dst_row.fill(0);
            }
            (row0, row1) => {
                for (dx, xs) in xs.iter().enumerate() {
                    let p00 = row0
                        .and_then(|row| {
                            (xs.ix >= 0 && xs.ix < sw).then(|| {
                                let i = xs.ix as usize * 4;
                                [row[i], row[i + 1], row[i + 2], row[i + 3]]
                            })
                        })
                        .unwrap_or([0, 0, 0, 0]);
                    let ix1 = xs.ix + 1;
                    let p10 = row0
                        .and_then(|row| {
                            (ix1 >= 0 && ix1 < sw).then(|| {
                                let i = ix1 as usize * 4;
                                [row[i], row[i + 1], row[i + 2], row[i + 3]]
                            })
                        })
                        .unwrap_or([0, 0, 0, 0]);
                    let p01 = row1
                        .and_then(|row| {
                            (xs.ix >= 0 && xs.ix < sw).then(|| {
                                let i = xs.ix as usize * 4;
                                [row[i], row[i + 1], row[i + 2], row[i + 3]]
                            })
                        })
                        .unwrap_or([0, 0, 0, 0]);
                    let p11 = row1
                        .and_then(|row| {
                            (ix1 >= 0 && ix1 < sw).then(|| {
                                let i = ix1 as usize * 4;
                                [row[i], row[i + 1], row[i + 2], row[i + 3]]
                            })
                        })
                        .unwrap_or([0, 0, 0, 0]);
                    let di = dx * 4;
                    for c in 0..4 {
                        let top = f64::from(p00[c]) * xs.tx1 + f64::from(p10[c]) * xs.tx;
                        let bot = f64::from(p01[c]) * xs.tx1 + f64::from(p11[c]) * xs.tx;
                        dst_row[di + c] = round_clamp_u8(top * ys.ty1 + bot * ys.ty);
                    }
                }
            }
        }
    }
}

pub fn scale_region(
    src: &Texture,
    dst_w: u32,
    dst_h: u32,
    region: Option<(i64, i64, i64, i64)>,
    bilinear: bool,
) -> Result<Texture, &'static str> {
    let mut rgba = Vec::new();
    scale_region_into(src, dst_w, dst_h, region, bilinear, &mut rgba)?;
    Ok(Texture {
        width: dst_w,
        height: dst_h,
        rgba,
    })
}

/// 与 [`scale_region`] 逐位一致,但把输出写入可复用的 `out` 缓冲
/// (容量足够时零分配;官方保留缓冲/对象复用)。
pub fn scale_region_into(
    src: &Texture,
    dst_w: u32,
    dst_h: u32,
    region: Option<(i64, i64, i64, i64)>,
    bilinear: bool,
    out: &mut Vec<u8>,
) -> Result<(), &'static str> {
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        out.clear();
        return Ok(());
    }
    if dst_w > crate::texture::MAX_SURFACE_DIM {
        return Err("gfx.scale.too_large");
    }
    let (x0, y0, x1, y1) = match region {
        Some((x, y, x2, y2)) => (x, y, x2, y2),
        None => (0, 0, i64::from(src.width) - 1, i64::from(src.height) - 1),
    };
    let cw = (x1 - x0 + 1).max(1);
    let ch = (y1 - y0 + 1).max(1);
    let out_len = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or("gfx.scale.too_large")?;
    // 调用方可能从表面池拿到同长度、内容未清零的缓冲(整块覆写约定):
    // 仅长度不符时 resize;所有渲染路径都必须写满输出(含越界零边)。
    if out.len() != out_len {
        out.clear();
        out.try_reserve_exact(out_len)
            .map_err(|_| "gfx.scale.alloc")?;
        out.resize(out_len, 0);
    }
    let out = out.as_mut_slice();
    let sw = i64::from(src.width);
    let sh = i64::from(src.height);
    let src_stride = src.width as usize * 4;
    let dst_stride = dst_w as usize * 4;

    // 区域尺寸 == 输出尺寸:最近邻公式 `x0 + dx*cw/dw` 退化为 `x0 + dx`
    // (整数除法恒等);双线性在 `cw == dw` 时 `u = dx + x0`、`tx = 0`,逐位
    // 等于源像素。故两种情况都退化为按 `(x0, y0)` 平移的 1:1 行拷贝,越界
    // 部分保持 0(与逐像素越界取 0 一致)。
    if cw == i64::from(dst_w) && ch == i64::from(dst_h) {
        let bilinear_identity =
            !bilinear || (x0.abs() <= 1_000_000 && y0.abs() <= 1_000_000);
        if bilinear_identity {
            let sx0 = x0.max(0);
            let sy0 = y0.max(0);
            let sx1 = x0
                .saturating_add(i64::from(dst_w) - 1)
                .min(sw - 1);
            let sy1 = y0
                .saturating_add(i64::from(dst_h) - 1)
                .min(sh - 1);
            let full_cover =
                x0 == 0 && y0 == 0 && i64::from(dst_w) == sw && i64::from(dst_h) == sh;
            if !full_cover {
                out.fill(0);
            }
            if sx1 >= sx0 && sy1 >= sy0 {
                let row_bytes = (sx1 - sx0 + 1) as usize * 4;
                let dst_x = (sx0 - x0) as usize * 4;
                for sy in sy0..=sy1 {
                    let dy = (sy - y0) as usize;
                    let si = (sy as usize * src.width as usize + sx0 as usize) * 4;
                    let di = dy * dst_stride + dst_x;
                    out[di..di + row_bytes].copy_from_slice(&src.rgba[si..si + row_bytes]);
                }
            }
            return Ok(());
        }
    }

    if !bilinear {
        let xs: Vec<i64> = (0..dst_w as i64)
            .map(|dx| x0 + dx * cw / i64::from(dst_w))
            .collect();
        let ys: Vec<i64> = (0..dst_h as i64)
            .map(|dy| y0 + dy * ch / i64::from(dst_h))
            .collect();
        let x_in = xs.iter().all(|&sx| sx >= 0 && sx < sw);
        let y_in = ys.iter().all(|&sy| sy >= 0 && sy < sh);
        if x_in && y_in {
            let render = |ys: &[i64], out: &mut [u8]| {
                for (dy, &sy) in ys.iter().enumerate() {
                    let src_row = &src.rgba[sy as usize * src_stride..][..src_stride];
                    let dst_row = &mut out[dy * dst_stride..(dy + 1) * dst_stride];
                    for (dx, &sx) in xs.iter().enumerate() {
                        let si = sx as usize * 4;
                        let di = dx * 4;
                        dst_row[di..di + 4].copy_from_slice(&src_row[si..si + 4]);
                    }
                }
            };
            render(&ys, out);
        } else {
            let render = |ys: &[i64], out: &mut [u8]| {
                for (dy, &sy) in ys.iter().enumerate() {
                    let dst_row = &mut out[dy * dst_stride..(dy + 1) * dst_stride];
                    for (dx, &sx) in xs.iter().enumerate() {
                        let px = texel_bounds(src, sw, sh, sx, sy);
                        let di = dx * 4;
                        dst_row[di..di + 4].copy_from_slice(&px);
                    }
                }
            };
            render(&ys, out);
        }
        return Ok(());
    }

    let dw = f64::from(dst_w);
    let dh = f64::from(dst_h);
    let cwf = cw as f64;
    let chf = ch as f64;
    let x0f = x0 as f64;
    let y0f = y0 as f64;
    let xs: Vec<XSample> = (0..dst_w)
        .map(|dx| {
            let u = (dx as f64 + 0.5) * cwf / dw - 0.5 + x0f;
            let fx = u.floor();
            let tx = u - fx;
            XSample {
                ix: fx as i64,
                tx,
                tx1: 1.0 - tx,
            }
        })
        .collect();
    let ys: Vec<YSample> = (0..dst_h)
        .map(|dy| {
            let v = (dy as f64 + 0.5) * chf / dh - 0.5 + y0f;
            let fy = v.floor();
            let ty = v - fy;
            YSample {
                iy: fy as i64,
                ty,
                ty1: 1.0 - ty,
            }
        })
        .collect();
    let x_all_in = xs.iter().all(|s| s.ix >= 0 && s.ix + 1 < sw);
    let x_all_left = xs.iter().all(|s| s.ix + 1 < 0 || s.ix >= sw);

    let render = |ys: &[YSample], out: &mut [u8]| {
        render_bilinear_rows(
            src,
            sw,
            sh,
            src_stride,
            &xs,
            x_all_in,
            x_all_left,
            ys,
            dst_stride,
            out,
        );
    };
    maybe_parallel_rows(&ys, out, dst_stride, render);
    Ok(())
}

/// 大输出按行并行(纯像素并行,逐行独立、结果确定)。
///
/// 走 rayon 常驻线程池而不是每次 `std::thread::scope` 现建 OS 线程:
/// 本机实测 8 线程 scope 单次空任务开销 1.26ms,而 `SIZE2` 本身约 2.7ms,
/// 旧实现近一半时间耗在线程创建/回收;常驻池按行切分保持逐位一致。
fn maybe_parallel_rows<T: Sync>(
    ys: &[T],
    out: &mut [u8],
    dst_stride: usize,
    render: impl Fn(&[T], &mut [u8]) + Sync,
) {
    let rows = ys.len();
    let pixels = rows.saturating_mul(dst_stride / 4);
    if pixels < 300_000 || rows == 0 {
        render(ys, out);
        return;
    }
    use rayon::prelude::*;
    out.par_chunks_mut(dst_stride)
        .zip(ys.par_iter())
        .for_each(|(chunk, y)| render(std::slice::from_ref(y), chunk));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(
        src: &Texture,
        dst_w: u32,
        dst_h: u32,
        region: Option<(i64, i64, i64, i64)>,
        bilinear: bool,
    ) -> Texture {
        if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
            return Texture {
                width: dst_w,
                height: dst_h,
                rgba: Vec::new(),
            };
        }
        let (x0, y0, x1, y1) = match region {
            Some((x, y, x2, y2)) => (x, y, x2, y2),
            None => (0, 0, i64::from(src.width) - 1, i64::from(src.height) - 1),
        };
        let cw = (x1 - x0 + 1).max(1);
        let ch = (y1 - y0 + 1).max(1);
        let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
        let sw = i64::from(src.width);
        let sh = i64::from(src.height);
        let texel = |x: i64, y: i64| -> [u8; 4] {
            if x < 0 || y < 0 || x >= sw || y >= sh {
                return [0, 0, 0, 0];
            }
            let i = ((y as usize) * (src.width as usize) + x as usize) * 4;
            [
                src.rgba[i],
                src.rgba[i + 1],
                src.rgba[i + 2],
                src.rgba[i + 3],
            ]
        };
        for dy in 0..dst_h as i64 {
            for dx in 0..dst_w as i64 {
                let d = ((dy as usize) * (dst_w as usize) + dx as usize) * 4;
                if !bilinear {
                    let sx = x0 + dx * cw / i64::from(dst_w);
                    let sy = y0 + dy * ch / i64::from(dst_h);
                    out[d..d + 4].copy_from_slice(&texel(sx, sy));
                } else {
                    let u = (dx as f64 + 0.5) * (cw as f64) / (dst_w as f64) - 0.5 + x0 as f64;
                    let v = (dy as f64 + 0.5) * (ch as f64) / (dst_h as f64) - 0.5 + y0 as f64;
                    let fx = u.floor();
                    let fy = v.floor();
                    let tx = u - fx;
                    let ty = v - fy;
                    let (ix, iy) = (fx as i64, fy as i64);
                    let p00 = texel(ix, iy);
                    let p10 = texel(ix + 1, iy);
                    let p01 = texel(ix, iy + 1);
                    let p11 = texel(ix + 1, iy + 1);
                    for c in 0..4 {
                        let top = f64::from(p00[c]) * (1.0 - tx) + f64::from(p10[c]) * tx;
                        let bot = f64::from(p01[c]) * (1.0 - tx) + f64::from(p11[c]) * tx;
                        out[d + c] =
                            (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        Texture {
            width: dst_w,
            height: dst_h,
            rgba: out,
        }
    }

    #[test]
    fn optimized_scale_matches_reference_bitwise() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let mut rgba = Vec::new();
        for _ in 0..(7 * 5 * 4) {
            rgba.push(next() as u8);
        }
        let src = Texture {
            width: 7,
            height: 5,
            rgba,
        };
        let cases: &[(u32, u32, Option<(i64, i64, i64, i64)>, bool)] = &[
            (13, 9, None, false),
            (13, 9, None, true),
            (3, 2, None, false),
            (3, 2, None, true),
            (11, 7, Some((1, 1, 5, 3)), false),
            (11, 7, Some((1, 1, 5, 3)), true),
            (11, 7, Some((-2, -1, 8, 6)), false),
            (11, 7, Some((-2, -1, 8, 6)), true),
            (7, 5, None, true),
            (5, 3, Some((6, 4, 6, 4)), true),
            // 区域尺寸 == 输出尺寸:平移拷贝(含越界零边)。
            (7, 5, Some((2, 1, 8, 5)), false),
            (7, 5, Some((2, 1, 8, 5)), true),
            (5, 4, Some((-2, -1, 2, 2)), false),
            (5, 4, Some((-2, -1, 2, 2)), true),
        ];
        for &(w, h, region, bilinear) in cases {
            let got = scale_region(&src, w, h, region, bilinear).unwrap();
            let want = reference(&src, w, h, region, bilinear);
            assert_eq!(
                got.rgba, want.rgba,
                "mismatch at {w}x{h} region={region:?} bilinear={bilinear}"
            );
        }
    }

    #[test]
    fn nonnegative_round_clamp_matches_f64_round() {
        for v in [
            0.0,
            0.25,
            0.499_999_999_999_999_94,
            0.5,
            0.500_000_000_000_000_1,
            1.499_999_999_999_999_8,
            1.5,
            2.5,
            127.5,
            254.499_999_999_999_97,
            254.5,
            255.0,
            255.499_999_999_999_97,
            255.5,
            255.9,
        ] {
            assert_eq!(
                round_clamp_u8(v),
                v.round().clamp(0.0, 255.0) as u8,
                "value {v}"
            );
        }
    }

    #[test]
    fn scale_region_into_overwrites_stale_buffer() {
        let mut seed = 0x2468_ace0u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let mut rgba = Vec::new();
        for _ in 0..(7 * 5 * 4) {
            rgba.push(next() as u8);
        }
        let src = Texture {
            width: 7,
            height: 5,
            rgba,
        };
        let cases: &[(u32, u32, Option<(i64, i64, i64, i64)>, bool)] = &[
            (13, 9, None, false),
            (13, 9, None, true),
            (5, 4, Some((-2, -1, 2, 2)), false),
            (5, 4, Some((-2, -1, 2, 2)), true),
            (20, 16, Some((10, 10, 12, 12)), true),
            (20, 3, Some((10, 1, 12, 3)), true),
            (20, 3, Some((10, 1, 12, 3)), false),
            (7, 5, Some((2, 1, 8, 5)), true),
            (7, 5, None, true),
        ];
        for &(w, h, region, bilinear) in cases {
            let want = reference(&src, w, h, region, bilinear);
            let mut out = vec![0xAAu8; (w as usize) * (h as usize) * 4];
            scale_region_into(&src, w, h, region, bilinear, &mut out).unwrap();
            assert_eq!(
                out, want.rgba,
                "stale buffer mismatch {w}x{h} region={region:?} bilinear={bilinear}"
            );
        }
    }

    #[test]
    fn parallel_scale_matches_sequential_bitwise() {
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let mut rgba = Vec::with_capacity(97 * 83 * 4);
        for _ in 0..(97 * 83 * 4) {
            rgba.push(next() as u8);
        }
        let src = Texture {
            width: 97,
            height: 83,
            rgba,
        };
        // 输出 ≥ 300k 像素触发并行行切分。
        let got = scale_region(&src, 640, 480, None, true).unwrap();
        let want = reference(&src, 640, 480, None, true);
        assert_eq!(got.rgba, want.rgba);
    }
}
