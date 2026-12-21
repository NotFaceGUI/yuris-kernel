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

#[inline]
fn bilinear_pixel(
    row0: &[u8],
    row1: &[u8],
    i0: usize,
    i1: usize,
    tx: f64,
    tx1: f64,
    ty: f64,
    ty1: f64,
    out: &mut [u8],
) {
    // 与旧实现同序:`top = p00*(1-tx) + p10*tx; bot = p01*(1-tx)+p11*tx;
    // out = round(top*(1-ty)+bot*ty)`。权重 1-tx/1-ty 预先算好(同一
    // IEEE 值),避免每像素重复减法。
    for c in 0..4 {
        let top = f64::from(row0[i0 + c]) * tx1 + f64::from(row0[i1 + c]) * tx;
        let bot = f64::from(row1[i0 + c]) * tx1 + f64::from(row1[i1 + c]) * tx;
        out[c] = (top * ty1 + bot * ty).round().clamp(0.0, 255.0) as u8;
    }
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
        let iy1 = iy + 1;
        let row1 = (iy1 >= 0 && iy1 < sh).then(|| {
            let start = iy1 as usize * src_stride;
            &src.rgba[start..start + src_stride]
        });
        match (row0, row1) {
            (Some(row0), Some(row1)) if x_all_in => {
                for (dx, xs) in xs.iter().enumerate() {
                    let i0 = xs.ix as usize * 4;
                    let i1 = i0 + 4;
                    let di = dx * 4;
                    bilinear_pixel(
                        row0,
                        row1,
                        i0,
                        i1,
                        xs.tx,
                        xs.tx1,
                        ys.ty,
                        ys.ty1,
                        &mut dst_row[di..di + 4],
                    );
                }
            }
            (row0, row1) if x_all_left => {
                // 整行落在源外:输出全透明(保留旧实现越界=0)。
                let _ = (row0, row1);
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
                        dst_row[di + c] =
                            (top * ys.ty1 + bot * ys.ty).round().clamp(0.0, 255.0) as u8;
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
) -> Texture {
    let mut rgba = Vec::new();
    scale_region_into(src, dst_w, dst_h, region, bilinear, &mut rgba);
    Texture {
        width: dst_w,
        height: dst_h,
        rgba,
    }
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
) {
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        out.clear();
        return;
    }
    let (x0, y0, x1, y1) = match region {
        Some((x, y, x2, y2)) => (x, y, x2, y2),
        None => (0, 0, i64::from(src.width) - 1, i64::from(src.height) - 1),
    };
    let cw = (x1 - x0 + 1).max(1);
    let ch = (y1 - y0 + 1).max(1);
    let out_len = (dst_w as usize) * (dst_h as usize) * 4;
    out.clear();
    out.resize(out_len, 0);
    let out = out.as_mut_slice();
    let sw = i64::from(src.width);
    let sh = i64::from(src.height);
    let src_stride = src.width as usize * 4;
    let dst_stride = dst_w as usize * 4;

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
        return;
    }

    // 1:1 无偏移:u=dx, v=dy, tx=ty=0 → 结果逐位等于源像素拷贝。
    if cw == i64::from(dst_w)
        && ch == i64::from(dst_h)
        && x0 == 0
        && y0 == 0
        && dst_w == src.width
        && dst_h == src.height
    {
        out.copy_from_slice(&src.rgba[..out_len]);
        return;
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
}

/// 大输出按行切分到作用域线程(纯像素并行,逐行独立、结果确定)。
fn maybe_parallel_rows<T: Sync>(
    ys: &[T],
    out: &mut [u8],
    dst_stride: usize,
    render: impl Fn(&[T], &mut [u8]) + Sync,
) {
    let rows = ys.len();
    let pixels = rows.saturating_mul(dst_stride / 4);
    let threads = if pixels >= 300_000 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(rows.max(1))
    } else {
        1
    };
    if threads <= 1 {
        render(ys, out);
        return;
    }
    let rows_per = rows.div_ceil(threads);
    std::thread::scope(|scope| {
        let mut y_start = 0usize;
        for chunk in out.chunks_mut(rows_per * dst_stride) {
            let chunk_rows = chunk.len() / dst_stride;
            if chunk_rows == 0 {
                continue;
            }
            let ys_chunk = &ys[y_start..y_start + chunk_rows];
            let render = &render;
            scope.spawn(move || render(ys_chunk, chunk));
            y_start += chunk_rows;
        }
    });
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
        ];
        for &(w, h, region, bilinear) in cases {
            let got = scale_region(&src, w, h, region, bilinear);
            let want = reference(&src, w, h, region, bilinear);
            assert_eq!(
                got.rgba, want.rgba,
                "mismatch at {w}x{h} region={region:?} bilinear={bilinear}"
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
        let got = scale_region(&src, 640, 480, None, true);
        let want = reference(&src, 640, 480, None, true);
        assert_eq!(got.rgba, want.rgba);
    }
}
