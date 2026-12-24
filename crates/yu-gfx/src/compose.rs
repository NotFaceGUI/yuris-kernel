//! 命令时刻/更新阶段的 CPU 场景合成(官方 kind0 CPU 合成参考)。
//!
//! 官方 0.495 `0x408a1c→0x408b1d` 每帧把 kind=0 子层 CPU 合成到父/组/根
//! `+0x90`,GDI `0x4178c4` 呈现;本模块提供同一份确定性 RGBA8 合成,
//! 服务 `COPY2 :/W0/` 根画布、组源复制以及存档缩略图读回。
//!
//! 像素混合/采样公式与仓库内 tests-only 软件参考(`yu-backend-soft`)同源,
//! 不依赖任何软件后端产品路径。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use yu_gfx::{
    BlendMode, Clear, CompositorFrame, FilterMode, Layer, LayerId, MaskTransform, Op, PassTarget,
    TextureRef, TransitionDraw,
};
use yu_log::Diag;

use crate::texture::{Texture, SOLID_BLACK_PX};

/// 更新阶段 CPU 合成统计(性能探针;`enabled=false` 时零额外计时)。
#[derive(Clone, Copy, Debug, Default)]
pub struct ComposeStats {
    pub enabled: bool,
    pub offscreen_us: u64,
    pub screen_us: u64,
    pub offscreen_passes: u64,
    pub offscreen_bytes: u64,
    pub root_bytes: u64,
    pub layer_ops: u64,
    pub group_ops: u64,
    pub transition_ops: u64,
    pub layer_us: u64,
    pub group_us: u64,
    pub transition_us: u64,
    pub fast_ops: u64,
    pub general_ops: u64,
}

/// 合成时的像素来源(层当前表面优先,资产/快照/外部画面按需解析)。
pub trait ComposeLookup {
    fn layer(&mut self, id: &LayerId) -> Option<Arc<Texture>>;
    fn snapshot(&mut self, id: yu_gfx::CopyId) -> Option<Arc<Texture>> {
        let _ = id;
        None
    }
    fn asset(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        let _ = key;
        None
    }
    fn movie(&mut self, asset: &[u8], frame: u32) -> Option<Arc<Texture>> {
        let _ = (asset, frame);
        None
    }
    fn external(&mut self, id: &LayerId, texture: &TextureRef) -> Option<Arc<Texture>> {
        let _ = (id, texture);
        None
    }
}

fn group_surface_size(frame: &CompositorFrame, id: &LayerId) -> (u32, u32) {
    frame
        .layers
        .iter()
        .find(|layer| &layer.id == id)
        .and_then(|layer| layer.group_size())
        .map_or((frame.viewport.width, frame.viewport.height), |size| {
            (size.width, size.height)
        })
}

fn status_reason(op: &Op) -> Option<&'static str> {
    match op.status() {
        yu_gfx::OpStatus::Executable => None,
        yu_gfx::OpStatus::Unimplemented(why) => Some(why),
    }
}

fn layer_alpha(alpha: i16) -> u8 {
    alpha.clamp(0, 255) as u8
}

fn pick_filter(
    frame: &CompositorFrame,
    source_width: u32,
    source_height: u32,
    dest_width: u32,
    dest_height: u32,
) -> FilterMode {
    if dest_width > source_width || dest_height > source_height {
        frame.filter.mag
    } else {
        frame.filter.min
    }
}

#[derive(Clone, Copy)]
struct ImageRef<'a> {
    width: u32,
    height: u32,
    rgba: &'a [u8],
}

impl<'a> ImageRef<'a> {
    fn from_texture(texture: &'a Texture) -> Self {
        Self {
            width: texture.width,
            height: texture.height,
            rgba: &texture.rgba,
        }
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        if self.width == 0 || self.height == 0 {
            return [0, 0, 0, 0];
        }
        let x = x.min(self.width - 1) as usize;
        let y = y.min(self.height - 1) as usize;
        let i = (y * self.width as usize + x) * 4;
        if i + 4 <= self.rgba.len() {
            [
                self.rgba[i],
                self.rgba[i + 1],
                self.rgba[i + 2],
                self.rgba[i + 3],
            ]
        } else {
            [0, 0, 0, 0]
        }
    }
}

#[derive(Clone, Copy)]
struct TransitionMask<'a> {
    image: ImageRef<'a>,
    fade: f64,
    fade2: f64,
    transform: MaskTransform,
}

fn scaled_dims(layer: &Layer, width: u32, height: u32) -> (f64, f64) {
    let (sx, sy) = layer.affine_scale();
    (f64::from(width) * sx, f64::from(height) * sy)
}

fn mul255(value: u8, alpha: u8) -> u8 {
    ((u32::from(value) * u32::from(alpha) + 127) / 255) as u8
}

fn axis_sample(d: u32, dest_len: u32, source_len: u32) -> (u32, u32) {
    let t16 = (i64::from(d) * 2 + 1)
        .saturating_mul(i64::from(source_len))
        .saturating_mul(32768)
        / i64::from(dest_len)
        - 32768;
    let t16 = t16.max(0);
    let index = (t16 >> 16) as u32;
    if index >= source_len {
        (source_len.saturating_sub(1), 0)
    } else {
        (index, (t16 & 0xffff) as u32)
    }
}

fn sample(
    image: ImageRef<'_>,
    dx: u32,
    dy: u32,
    dest_width: u32,
    dest_height: u32,
    filter: FilterMode,
) -> [u8; 4] {
    match filter {
        FilterMode::Point => {
            let sx = (i64::from(dx) * 2 + 1).saturating_mul(i64::from(image.width))
                / (i64::from(dest_width) * 2);
            let sy = (i64::from(dy) * 2 + 1).saturating_mul(i64::from(image.height))
                / (i64::from(dest_height) * 2);
            image.pixel(
                (sx as u32).min(image.width.saturating_sub(1)),
                (sy as u32).min(image.height.saturating_sub(1)),
            )
        }
        FilterMode::Linear | FilterMode::Anisotropic => {
            let (x0, fx) = axis_sample(dx, dest_width, image.width);
            let (y0, fy) = axis_sample(dy, dest_height, image.height);
            let x1 = (x0 + 1).min(image.width.saturating_sub(1));
            let y1 = (y0 + 1).min(image.height.saturating_sub(1));
            let c00 = image.pixel(x0, y0);
            let c10 = image.pixel(x1, y0);
            let c01 = image.pixel(x0, y1);
            let c11 = image.pixel(x1, y1);
            let fx = u64::from(fx);
            let fy = u64::from(fy);
            let w00 = (65536 - fx) * (65536 - fy);
            let w10 = fx * (65536 - fy);
            let w01 = (65536 - fx) * fy;
            let w11 = fx * fy;
            let mix = |a: u8, b: u8, c: u8, d: u8| -> u8 {
                let sum = u64::from(a) * w00
                    + u64::from(b) * w10
                    + u64::from(c) * w01
                    + u64::from(d) * w11
                    + (1 << 31);
                (sum >> 32).min(255) as u8
            };
            [
                mix(c00[0], c10[0], c01[0], c11[0]),
                mix(c00[1], c10[1], c01[1], c11[1]),
                mix(c00[2], c10[2], c01[2], c11[2]),
                mix(c00[3], c10[3], c01[3], c11[3]),
            ]
        }
    }
}

fn sample_subpixel(
    image: ImageRef<'_>,
    dxf: f64,
    dyf: f64,
    dest_width: f64,
    dest_height: f64,
    filter: FilterMode,
) -> [u8; 4] {
    if image.width == 0 || image.height == 0 || dest_width <= 0.0 || dest_height <= 0.0 {
        return [0, 0, 0, 0];
    }
    let sx = dxf * f64::from(image.width) / dest_width - 0.5;
    let sy = dyf * f64::from(image.height) / dest_height - 0.5;
    let max_x = (image.width - 1) as f64;
    let max_y = (image.height - 1) as f64;
    match filter {
        FilterMode::Point => {
            let x = sx.round().clamp(0.0, max_x) as u32;
            let y = sy.round().clamp(0.0, max_y) as u32;
            image.pixel(x, y)
        }
        FilterMode::Linear | FilterMode::Anisotropic => {
            let xf = sx.clamp(0.0, max_x);
            let yf = sy.clamp(0.0, max_y);
            let x0f = xf.floor();
            let y0f = yf.floor();
            let fx = xf - x0f;
            let fy = yf - y0f;
            let x0 = x0f as u32;
            let y0 = y0f as u32;
            let x1 = (x0 + 1).min(image.width - 1);
            let y1 = (y0 + 1).min(image.height - 1);
            let c00 = image.pixel(x0, y0);
            let c10 = image.pixel(x1, y0);
            let c01 = image.pixel(x0, y1);
            let c11 = image.pixel(x1, y1);
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let mut out = [0u8; 4];
            for c in 0..4 {
                let v = f64::from(c00[c]) * w00
                    + f64::from(c10[c]) * w10
                    + f64::from(c01[c]) * w01
                    + f64::from(c11[c]) * w11;
                out[c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out
        }
    }
}

fn stage_reduce(
    src: [u8; 4],
    layer: f64,
    a: f64,
    mode: BlendMode,
    shader_stage: bool,
) -> (f64, f64, f64) {
    let tex = |i: usize| f64::from(src[i]) / 255.0;
    if shader_stage {
        return (tex(0), tex(1), tex(2));
    }
    match mode.engine_effective() {
        BlendMode::Normal | BlendMode::Add => (tex(0), tex(1), tex(2)),
        BlendMode::Screen => (tex(0) * a * layer, tex(1) * a * layer, tex(2) * a * layer),
        BlendMode::Multiply | BlendMode::Darken => (
            tex(0) * layer * a + (1.0 - a),
            tex(1) * layer * a + (1.0 - a),
            tex(2) * layer * a + (1.0 - a),
        ),
        _ => (tex(0) * layer, tex(1) * layer, tex(2) * layer),
    }
}

fn blend_pixel_with_stage(
    dst: [u8; 4],
    src: [u8; 4],
    layer_alpha: u8,
    src_alpha: u8,
    mode: BlendMode,
    shader_stage: bool,
) -> [u8; 4] {
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    let mode = mode.engine_effective();
    let a = f64::from(src_alpha) / 255.0;
    let inv = 1.0 - a;
    let layer = f64::from(layer_alpha) / 255.0;
    let (s0, s1, s2) = stage_reduce(src, layer, a, mode, shader_stage);
    let s = [
        f64::from(q(s0 * 255.0)),
        f64::from(q(s1 * 255.0)),
        f64::from(q(s2 * 255.0)),
    ];
    let d = |i: usize| f64::from(dst[i]);
    match mode {
        BlendMode::Normal => [
            q(s[0] * a + d(0) * inv),
            q(s[1] * a + d(1) * inv),
            q(s[2] * a + d(2) * inv),
            q(a * a * 255.0 + d(3) * inv),
        ],
        BlendMode::Add => [
            q(s[0] * a + d(0)),
            q(s[1] * a + d(1)),
            q(s[2] * a + d(2)),
            q(a * a * 255.0 + d(3)),
        ],
        BlendMode::Subtract => [
            q(d(0) - s[0] * a),
            q(d(1) - s[1] * a),
            q(d(2) - s[2] * a),
            q(d(3) - a * a * 255.0),
        ],
        BlendMode::Multiply => [
            q(d(0) * s[0] / 255.0),
            q(d(1) * s[1] / 255.0),
            q(d(2) * s[2] / 255.0),
            q(d(3) * a),
        ],
        BlendMode::Screen => [
            q(s[0] + d(0) - s[0] * d(0) / 255.0),
            q(s[1] + d(1) - s[1] * d(1) / 255.0),
            q(s[2] + d(2) - s[2] * d(2) / 255.0),
            q(a * (1.0 - d(3) / 255.0) * 255.0 + d(3)),
        ],
        BlendMode::Lighten => [
            q(s[0].max(d(0))),
            q(s[1].max(d(1))),
            q(s[2].max(d(2))),
            q((a * 255.0).max(d(3))),
        ],
        BlendMode::Darken => [
            q(s[0].min(d(0))),
            q(s[1].min(d(1))),
            q(s[2].min(d(2))),
            q((a * 255.0).min(d(3))),
        ],
        BlendMode::Exclusion => [
            q(s[0] + d(0) - 2.0 * s[0] * d(0) / 255.0),
            q(s[1] + d(1) - 2.0 * s[1] * d(1) / 255.0),
            q(s[2] + d(2) - 2.0 * s[2] * d(2) / 255.0),
            q(a * 255.0 * (1.0 - d(3) / 255.0) + d(3) * (1.0 - a)),
        ],
        _ => dst,
    }
}

/// 直接整数位置、原尺寸、Normal 混合的逐行快路径。
///
/// 与下方通用 f64 路径逐像素等价(Normal 的 `layer_a` 不参与;round 的
/// 分母 255 为奇数,不存在恰好 .5 的中间值,整数四舍五入与 f64 一致)。
fn draw_image_direct_normal(
    dst: &mut Texture,
    image: ImageRef<'_>,
    left: i64,
    top: i64,
    alpha: u8,
) {
    let img_w = image.width as i64;
    let img_h = image.height as i64;
    let dst_w = dst.width as i64;
    let dst_h = dst.height as i64;
    let x0 = left.max(0);
    let y0 = top.max(0);
    let x1 = (left + img_w).min(dst_w);
    let y1 = (top + img_h).min(dst_h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let src_stride = image.width as usize * 4;
    let dst_stride = dst.width as usize * 4;
    let src_x0 = (x0 - left) as usize;
    let count = (x1 - x0) as usize;
    let full_alpha = alpha == 255;
    for py in y0..y1 {
        let sy = (py - top) as usize;
        let src_row = &image.rgba[sy * src_stride + src_x0 * 4
            ..sy * src_stride + (src_x0 + count) * 4];
        let dst_base = py as usize * dst_stride + x0 as usize * 4;
        let dst_row = &mut dst.rgba[dst_base..dst_base + count * 4];
        if full_alpha && src_row.chunks_exact(4).all(|p| p[3] == 255) {
            dst_row.copy_from_slice(src_row);
            continue;
        }
        for (src, out) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            let sa = if full_alpha {
                u32::from(src[3])
            } else {
                u32::from(mul255(src[3], alpha))
            };
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                out.copy_from_slice(src);
                continue;
            }
            let inv = 255 - sa;
            let dst_a = u32::from(out[3]);
            for c in 0..3 {
                out[c] = ((u32::from(src[c]) * sa + u32::from(out[c]) * inv + 127) / 255) as u8;
            }
            out[3] = ((sa * sa + dst_a * inv + 127) / 255) as u8;
        }
    }
}

/// 一维采样表项:源字节偏移与定点权重(fx/fy 为 0..65535,直接/点采样为 0)。
#[derive(Clone, Copy)]
struct AxisEntry {
    off0: usize,
    off1: usize,
    weight: u32,
}

/// 按 `sample` / `axis_sample` 的同一整数规则生成一维采样表。
///
/// `start_dest` 为首个目标坐标,`unit` 为源相邻元素字节跨度(X 轴 4、Y 轴
/// 源行字节数)。`direct` 为真时源与目标在该轴等长,采样退化为直读。
fn build_axis_entries(
    start_dest: usize,
    count: usize,
    dest_len: u32,
    src_len: u32,
    unit: usize,
    filter: FilterMode,
    direct: bool,
) -> Vec<AxisEntry> {
    let mut entries = Vec::with_capacity(count);
    if count == 0 || src_len == 0 {
        return entries;
    }
    let src_last = src_len - 1;
    if direct {
        for i in 0..count {
            let off = (start_dest + i) * unit;
            entries.push(AxisEntry {
                off0: off,
                off1: off,
                weight: 0,
            });
        }
        return entries;
    }
    if src_len == 1 {
        for _ in 0..count {
            entries.push(AxisEntry {
                off0: 0,
                off1: 0,
                weight: 0,
            });
        }
        return entries;
    }
    match filter {
        FilterMode::Point => {
            for i in 0..count {
                let d = (start_dest + i) as u32;
                let s = ((i64::from(d) * 2 + 1)
                    .saturating_mul(i64::from(src_len))
                    / (i64::from(dest_len) * 2)) as u32;
                let off = s.min(src_last) as usize * unit;
                entries.push(AxisEntry {
                    off0: off,
                    off1: off,
                    weight: 0,
                });
            }
        }
        FilterMode::Linear | FilterMode::Anisotropic => {
            for i in 0..count {
                let d = (start_dest + i) as u32;
                let (idx, fx) = axis_sample(d, dest_len, src_len);
                let x0 = idx as usize;
                let x1 = (x0 + 1).min(src_len as usize - 1);
                entries.push(AxisEntry {
                    off0: x0 * unit,
                    off1: x1 * unit,
                    weight: fx,
                });
            }
        }
    }
    entries
}

/// 双线性混合单通道(与 `sample` 的 16.16 权重和单次舍入逐位一致)。
#[inline]
fn sample_mix(a: u8, b: u8, c: u8, d: u8, w00: u64, w10: u64, w01: u64, w11: u64) -> u8 {
    let sum = u64::from(a) * w00
        + u64::from(b) * w10
        + u64::from(c) * w01
        + u64::from(d) * w11
        + (1 << 31);
    (sum >> 32).min(255) as u8
}

#[inline]
fn bilinear_weights(fx: u32, fy: u32) -> (u64, u64, u64, u64) {
    let fx = u64::from(fx);
    let fy = u64::from(fy);
    let ifx = 65_536 - fx;
    let ify = 65_536 - fy;
    (ifx * ify, fx * ify, ifx * fy, fx * fy)
}

/// 整数落点、整数目标尺寸、无翻转、Normal 的过渡快路径。
///
/// 源图与配对 mask 由定点采样表驱动;采样/混合公式与通用路径逐位一致,
/// mask 只需 R 通道并可预先按 256 项表查覆盖度 alpha。
#[allow(clippy::too_many_arguments)]
fn draw_transition_integral_normal(
    dst: &mut Texture,
    image: ImageRef<'_>,
    mask: TransitionMask<'_>,
    left: i64,
    top: i64,
    dest_w: u32,
    dest_h: u32,
    alpha: u8,
    filter: FilterMode,
) {
    let dst_w = dst.width as i64;
    let dst_h = dst.height as i64;
    let x0 = left.max(0);
    let y0 = top.max(0);
    let x1 = (left + i64::from(dest_w)).min(dst_w);
    let y1 = (top + i64::from(dest_h)).min(dst_h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let mut alpha_by_mask = [0u8; 256];
    for (r, slot) in alpha_by_mask.iter_mut().enumerate() {
        let mask_r = if mask.transform.reverse {
            255 - r as u8
        } else {
            r as u8
        };
        let mask_value = (f64::from(mask_r) + 1.0) / 256.0;
        let coverage = (mask.fade - 0.5 * mask_value)
            .mul_add(mask.fade2, 0.0)
            .clamp(0.0, 1.0);
        let coverage = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
        *slot = mul255(alpha, coverage);
    }
    let dest_x0 = (x0 - left) as usize;
    let dest_y0 = (y0 - top) as usize;
    let count_x = (x1 - x0) as usize;
    let count_y = (y1 - y0) as usize;
    let src_stride = image.width as usize * 4;
    let mask_stride = mask.image.width as usize * 4;
    let dst_stride = dst.width as usize * 4;
    let src_xs = build_axis_entries(
        dest_x0,
        count_x,
        dest_w,
        image.width,
        4,
        filter,
        image.width == dest_w,
    );
    let src_ys = build_axis_entries(
        dest_y0,
        count_y,
        dest_h,
        image.height,
        src_stride,
        filter,
        image.height == dest_h,
    );
    let mask_xs = build_axis_entries(
        dest_x0,
        count_x,
        dest_w,
        mask.image.width,
        4,
        filter,
        mask.image.width == dest_w,
    );
    let mask_ys = build_axis_entries(
        dest_y0,
        count_y,
        dest_h,
        mask.image.height,
        mask_stride,
        filter,
        mask.image.height == dest_h,
    );
    let src_point = src_xs.iter().all(|e| e.weight == 0)
        && src_ys.iter().all(|e| e.weight == 0);
    let mask_point = mask_xs.iter().all(|e| e.weight == 0)
        && mask_ys.iter().all(|e| e.weight == 0);
    for (ri, ye) in src_ys.iter().enumerate() {
        let py = (y0 + ri as i64) as usize;
        let dst_base = py * dst_stride;
        let mye = mask_ys[ri];
        let fy0_off = ye.off0;
        let fy1_off = ye.off1;
        let mfy0_off = mye.off0;
        let mfy1_off = mye.off1;
        for (ci, xe) in src_xs.iter().enumerate() {
            let px = (x0 + ci as i64) as usize;
            let i00 = fy0_off + xe.off0;
            let src = if src_point {
                [
                    image.rgba[i00],
                    image.rgba[i00 + 1],
                    image.rgba[i00 + 2],
                    image.rgba[i00 + 3],
                ]
            } else {
                let (w00, w10, w01, w11) = bilinear_weights(xe.weight, ye.weight);
                let i10 = fy0_off + xe.off1;
                let i01 = fy1_off + xe.off0;
                let i11 = fy1_off + xe.off1;
                [
                    sample_mix(
                        image.rgba[i00],
                        image.rgba[i10],
                        image.rgba[i01],
                        image.rgba[i11],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 1],
                        image.rgba[i10 + 1],
                        image.rgba[i01 + 1],
                        image.rgba[i11 + 1],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 2],
                        image.rgba[i10 + 2],
                        image.rgba[i01 + 2],
                        image.rgba[i11 + 2],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 3],
                        image.rgba[i10 + 3],
                        image.rgba[i01 + 3],
                        image.rgba[i11 + 3],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                ]
            };
            let mxe = mask_xs[ci];
            let r = if mask_point {
                mask.image.rgba[mfy0_off + mxe.off0]
            } else {
                let (mw00, mw10, mw01, mw11) = bilinear_weights(mxe.weight, mye.weight);
                sample_mix(
                    mask.image.rgba[mfy0_off + mxe.off0],
                    mask.image.rgba[mfy0_off + mxe.off1],
                    mask.image.rgba[mfy1_off + mxe.off0],
                    mask.image.rgba[mfy1_off + mxe.off1],
                    mw00,
                    mw10,
                    mw01,
                    mw11,
                )
            };
            let di = dst_base + px * 4;
            blend_normal_pixel(&mut dst.rgba[di..di + 4], src, alpha_by_mask[r as usize]);
        }
    }
}

/// 整数落点、整数目标尺寸、无翻转、Normal 的普通图层定点采样快路径。
#[allow(clippy::too_many_arguments)]
fn draw_integral_scaled_normal(
    dst: &mut Texture,
    image: ImageRef<'_>,
    left: i64,
    top: i64,
    dest_w: u32,
    dest_h: u32,
    alpha: u8,
    filter: FilterMode,
) {
    let dst_w = dst.width as i64;
    let dst_h = dst.height as i64;
    let x0 = left.max(0);
    let y0 = top.max(0);
    let x1 = (left + i64::from(dest_w)).min(dst_w);
    let y1 = (top + i64::from(dest_h)).min(dst_h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let dest_x0 = (x0 - left) as usize;
    let dest_y0 = (y0 - top) as usize;
    let count_x = (x1 - x0) as usize;
    let count_y = (y1 - y0) as usize;
    let src_stride = image.width as usize * 4;
    let dst_stride = dst.width as usize * 4;
    let src_xs = build_axis_entries(
        dest_x0,
        count_x,
        dest_w,
        image.width,
        4,
        filter,
        image.width == dest_w,
    );
    let src_ys = build_axis_entries(
        dest_y0,
        count_y,
        dest_h,
        image.height,
        src_stride,
        filter,
        image.height == dest_h,
    );
    let src_point =
        src_xs.iter().all(|e| e.weight == 0) && src_ys.iter().all(|e| e.weight == 0);
    for (ri, ye) in src_ys.iter().enumerate() {
        let py = (y0 + ri as i64) as usize;
        let dst_base = py * dst_stride;
        let y0_off = ye.off0;
        let y1_off = ye.off1;
        for (ci, xe) in src_xs.iter().enumerate() {
            let px = (x0 + ci as i64) as usize;
            let i00 = y0_off + xe.off0;
            let src = if src_point {
                [
                    image.rgba[i00],
                    image.rgba[i00 + 1],
                    image.rgba[i00 + 2],
                    image.rgba[i00 + 3],
                ]
            } else {
                let (w00, w10, w01, w11) = bilinear_weights(xe.weight, ye.weight);
                let i10 = y0_off + xe.off1;
                let i01 = y1_off + xe.off0;
                let i11 = y1_off + xe.off1;
                [
                    sample_mix(
                        image.rgba[i00],
                        image.rgba[i10],
                        image.rgba[i01],
                        image.rgba[i11],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 1],
                        image.rgba[i10 + 1],
                        image.rgba[i01 + 1],
                        image.rgba[i11 + 1],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 2],
                        image.rgba[i10 + 2],
                        image.rgba[i01 + 2],
                        image.rgba[i11 + 2],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                    sample_mix(
                        image.rgba[i00 + 3],
                        image.rgba[i10 + 3],
                        image.rgba[i01 + 3],
                        image.rgba[i11 + 3],
                        w00,
                        w10,
                        w01,
                        w11,
                    ),
                ]
            };
            let di = dst_base + px * 4;
            blend_normal_pixel(&mut dst.rgba[di..di + 4], src, alpha);
        }
    }
}

/// Normal 混合写一个像素;整数公式与通用 f64 `blend_pixel_with_stage`
/// 逐位一致(分母 255 为奇数,不存在恰好 .5 的舍入分界)。
#[inline]
fn blend_normal_pixel(dst_px: &mut [u8], src: [u8; 4], alpha: u8) {
    let sa = mul255(src[3], alpha) as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst_px.copy_from_slice(&src);
        return;
    }
    let inv = 255 - sa;
    let d0 = u32::from(dst_px[0]);
    let d1 = u32::from(dst_px[1]);
    let d2 = u32::from(dst_px[2]);
    let d3 = u32::from(dst_px[3]);
    dst_px[0] = ((u32::from(src[0]) * sa + d0 * inv + 127) / 255) as u8;
    dst_px[1] = ((u32::from(src[1]) * sa + d1 * inv + 127) / 255) as u8;
    dst_px[2] = ((u32::from(src[2]) * sa + d2 * inv + 127) / 255) as u8;
    dst_px[3] = ((sa * sa + d3 * inv + 127) / 255) as u8;
}

/// 精确可表示的 k/256 权重(常见 0/0.25/0.5/0.75 等亚像素坐标)。
fn fixed_weight_256(v: f64) -> Option<u32> {
    let scaled = v * 256.0;
    if !scaled.is_finite() || scaled.fract() != 0.0 {
        return None;
    }
    let n = scaled as i64;
    (0..=256).contains(&n).then_some(n as u32)
}

/// 原尺寸、Normal、无翻转但落点为小数的快路径(整数落点已由
/// [`draw_image_direct_normal`] 处理)。
///
/// 与通用 f64 路径保持逐位一致:先按 `sample_subpixel` 的同一公式算
/// 每列/每行采样坐标;fx/fy 可精确表示成 k/256 时,用整数定点复刻同一
/// f64 结果(乘积和<=24bit,无舍入误差),否则回退原 f64 插值。混合统一
/// 用与 f64 等价的整数公式,消除 907k 像素逐点闭包/浮点路径。
fn draw_image_subpixel_normal(
    dst: &mut Texture,
    image: ImageRef<'_>,
    x: f64,
    y: f64,
    alpha: u8,
    filter: FilterMode,
    clip_x0: i64,
    clip_y0: i64,
    clip_x1: i64,
    clip_y1: i64,
) {
    let src_w = image.width as usize;
    let src_h = image.height as usize;
    let src_stride = src_w * 4;
    let dst_stride = dst.width as usize * 4;
    let max_x = (image.width - 1) as f64;
    let max_y = (image.height - 1) as f64;
    let dest_w = f64::from(image.width);
    let dest_h = f64::from(image.height);
    let point = matches!(filter, FilterMode::Point);
    // (行/列 x 偏移字节, 第二采样偏移字节, f64 权重, k/256 权重)
    let cols = (clip_x0..clip_x1)
        .map(|px| {
            let dxf = (px as f64 + 0.5) - x;
            let sx = dxf * dest_w / dest_w - 0.5;
            if point {
                let x0 = sx.round().clamp(0.0, max_x) as usize * 4;
                (x0, x0, 0.0, Some(0))
            } else {
                let xf = sx.clamp(0.0, max_x);
                let x0f = xf.floor();
                let fx = xf - x0f;
                let x0 = x0f as u32;
                let x1 = (x0 + 1).min(image.width - 1);
                (
                    x0 as usize * 4,
                    x1 as usize * 4,
                    fx,
                    fixed_weight_256(fx),
                )
            }
        })
        .collect::<Vec<_>>();
    let rows = (clip_y0..clip_y1)
        .map(|py| {
            let dyf = (py as f64 + 0.5) - y;
            let sy = dyf * dest_h / dest_h - 0.5;
            if point {
                let y0 = sy.round().clamp(0.0, max_y) as usize * src_stride;
                (y0, y0, 0.0, Some(0))
            } else {
                let yf = sy.clamp(0.0, max_y);
                let y0f = yf.floor();
                let fy = yf - y0f;
                let y0 = (y0f as u32 as usize).min(src_h - 1) * src_stride;
                let y1 = ((y0f as u32 + 1).min(image.height - 1) as usize) * src_stride;
                (y0, y1, fy, fixed_weight_256(fy))
            }
        })
        .collect::<Vec<_>>();
    if point {
        for (ri, &(y0, _, _, _)) in rows.iter().enumerate() {
            let py = (clip_y0 + ri as i64) as usize;
            let dst_base = py * dst_stride;
            for (ci, &(x0, _, _, _)) in cols.iter().enumerate() {
                let px = (clip_x0 + ci as i64) as usize;
                let i = y0 + x0;
                let src = [
                    image.rgba[i],
                    image.rgba[i + 1],
                    image.rgba[i + 2],
                    image.rgba[i + 3],
                ];
                let di = dst_base + px * 4;
                blend_normal_pixel(&mut dst.rgba[di..di + 4], src, alpha);
            }
        }
        return;
    }
    let all_dyadic = cols.iter().all(|c| c.3.is_some()) && rows.iter().all(|r| r.3.is_some());
    if all_dyadic {
        let vertical_only = cols.iter().all(|c| c.3 == Some(0));
        let horizontal_only = rows.iter().all(|r| r.3 == Some(0));
        for (ri, &(y0, y1, _, fy_fixed)) in rows.iter().enumerate() {
            let py = (clip_y0 + ri as i64) as usize;
            let dst_base = py * dst_stride;
            let fy = fy_fixed.expect("dyadic checked");
            let inv_fy = 256 - fy;
            for (ci, &(x0, x1, _, fx_fixed)) in cols.iter().enumerate() {
                let px = (clip_x0 + ci as i64) as usize;
                let mut src = [0u8; 4];
                if vertical_only {
                    let i0 = y0 + x0;
                    let i1 = y1 + x0;
                    for c in 0..4 {
                        let v = u32::from(image.rgba[i0 + c]) * inv_fy
                            + u32::from(image.rgba[i1 + c]) * fy;
                        src[c] = ((v + 128) >> 8) as u8;
                    }
                } else if horizontal_only {
                    let fx = fx_fixed.expect("dyadic checked");
                    let inv_fx = 256 - fx;
                    let i0 = y0 + x0;
                    let i1 = y0 + x1;
                    for c in 0..4 {
                        let v = u32::from(image.rgba[i0 + c]) * inv_fx
                            + u32::from(image.rgba[i1 + c]) * fx;
                        src[c] = ((v + 128) >> 8) as u8;
                    }
                } else {
                    let fx = fx_fixed.expect("dyadic checked");
                    let w00 = (256 - fx) * inv_fy;
                    let w10 = fx * inv_fy;
                    let w01 = (256 - fx) * fy;
                    let w11 = fx * fy;
                    let i00 = y0 + x0;
                    let i10 = y0 + x1;
                    let i01 = y1 + x0;
                    let i11 = y1 + x1;
                    for c in 0..4 {
                        let v = u32::from(image.rgba[i00 + c]) * w00
                            + u32::from(image.rgba[i10 + c]) * w10
                            + u32::from(image.rgba[i01 + c]) * w01
                            + u32::from(image.rgba[i11 + c]) * w11;
                        src[c] = ((v + 32_768) >> 16) as u8;
                    }
                }
                let di = dst_base + px * 4;
                blend_normal_pixel(&mut dst.rgba[di..di + 4], src, alpha);
            }
        }
        return;
    }
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    for (ri, &(y0, y1, fy, _)) in rows.iter().enumerate() {
        let py = (clip_y0 + ri as i64) as usize;
        let dst_base = py * dst_stride;
        for (ci, &(x0, x1, fx, _)) in cols.iter().enumerate() {
            let px = (clip_x0 + ci as i64) as usize;
            let i00 = y0 + x0;
            let i10 = y0 + x1;
            let i01 = y1 + x0;
            let i11 = y1 + x1;
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let mut src = [0u8; 4];
            for c in 0..4 {
                let v = f64::from(image.rgba[i00 + c]) * w00
                    + f64::from(image.rgba[i10 + c]) * w10
                    + f64::from(image.rgba[i01 + c]) * w01
                    + f64::from(image.rgba[i11 + c]) * w11;
                src[c] = q(v);
            }
            let di = dst_base + px * 4;
            blend_normal_pixel(&mut dst.rgba[di..di + 4], src, alpha);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_image(
    dst: &mut Texture,
    image: ImageRef<'_>,
    x: f64,
    y: f64,
    dest_width: f64,
    dest_height: f64,
    alpha: u8,
    blend: BlendMode,
    filter: FilterMode,
    transition: Option<TransitionMask<'_>>,
    stats: &mut ComposeStats,
) {
    if dest_width == 0.0
        || dest_height == 0.0
        || image.width == 0
        || image.height == 0
        || dst.width == 0
        || dst.height == 0
    {
        return;
    }
    if alpha == 0 && transition.is_none() && blend.engine_effective() == BlendMode::Normal {
        return;
    }
    let flip_x = dest_width < 0.0;
    let flip_y = dest_height < 0.0;
    let (left, top) = if flip_x { (x + dest_width, y) } else { (x, y) };
    let (left, top) = if flip_y {
        (left, top + dest_height)
    } else {
        (left, top)
    };
    let width = dest_width.abs();
    let height = dest_height.abs();
    // 常见精灵路径:整数位置 + 原尺寸 + 无翻转 + Normal。
    let integral_fast = !flip_x
        && !flip_y
        && transition.is_none()
        && blend.engine_effective() == BlendMode::Normal
        && x.fract() == 0.0
        && y.fract() == 0.0
        && width == dest_width
        && height == dest_height
        && width.fract() == 0.0
        && height.fract() == 0.0
        && width as u32 == image.width
        && height as u32 == image.height
        && image.rgba.len() >= image.width as usize * image.height as usize * 4
        && dst.rgba.len() >= dst.width as usize * dst.height as usize * 4;
    if integral_fast {
        if stats.enabled {
            stats.fast_ops += 1;
        }
        draw_image_direct_normal(dst, image, left as i64, top as i64, alpha);
        return;
    }
    if stats.enabled {
        stats.general_ops += 1;
    }
    let clip_x0 = (left.floor() as i64).max(0);
    let clip_y0 = (top.floor() as i64).max(0);
    let clip_x1 = ((left + width).ceil() as i64).min(i64::from(dst.width));
    let clip_y1 = ((top + height).ceil() as i64).min(i64::from(dst.height));
    if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
        return;
    }
    if let Some(mask) = transition {
        if !flip_x
            && !flip_y
            && blend.engine_effective() == BlendMode::Normal
            && x.is_finite()
            && y.is_finite()
            && x.fract() == 0.0
            && y.fract() == 0.0
            && width.fract() == 0.0
            && height.fract() == 0.0
            && width > 0.0
            && height > 0.0
            && width <= f64::from(u32::MAX)
            && height <= f64::from(u32::MAX)
            && !mask.transform.flip_h
            && !mask.transform.flip_v
            && mask.image.width > 0
            && mask.image.height > 0
            && image.rgba.len() >= image.width as usize * image.height as usize * 4
            && mask.image.rgba.len() >= mask.image.width as usize * mask.image.height as usize * 4
            && dst.rgba.len() >= dst.width as usize * dst.height as usize * 4
        {
            draw_transition_integral_normal(
                dst,
                image,
                mask,
                left as i64,
                top as i64,
                width as u32,
                height as u32,
                alpha,
                filter,
            );
            return;
        }
    }
    // 常见立绘路径:原尺寸、无翻转、Normal,但坐标带亚像素(如 Y=0.5)。
    // 统计仍记 general_ops(口径不变),内部按行/列复刻 sample_subpixel。
    if !flip_x
        && !flip_y
        && transition.is_none()
        && blend.engine_effective() == BlendMode::Normal
        && left.is_finite()
        && top.is_finite()
        && width == f64::from(image.width)
        && height == f64::from(image.height)
        && image.rgba.len() >= image.width as usize * image.height as usize * 4
        && dst.rgba.len() >= dst.width as usize * dst.height as usize * 4
    {
        draw_image_subpixel_normal(
            dst, image, x, y, alpha, filter, clip_x0, clip_y0, clip_x1, clip_y1,
        );
        return;
    }
    // 整数落点、整数目标尺寸但被缩放(如组/过渡表面 800→801)的 Normal 路径:
    // 按 `sample` 的同一固定点采样表绘制,与通用 f64 路径逐位一致。
    if !flip_x
        && !flip_y
        && transition.is_none()
        && blend.engine_effective() == BlendMode::Normal
        && x.is_finite()
        && y.is_finite()
        && x.fract() == 0.0
        && y.fract() == 0.0
        && width.fract() == 0.0
        && height.fract() == 0.0
        && width > 0.0
        && height > 0.0
        && width <= f64::from(u32::MAX)
        && height <= f64::from(u32::MAX)
        && image.rgba.len() >= image.width as usize * image.height as usize * 4
        && dst.rgba.len() >= dst.width as usize * dst.height as usize * 4
    {
        draw_integral_scaled_normal(
            dst,
            image,
            left as i64,
            top as i64,
            width as u32,
            height as u32,
            alpha,
            filter,
        );
        return;
    }
    let integral =
        left.fract() == 0.0 && top.fract() == 0.0 && width.fract() == 0.0 && height.fract() == 0.0;
    let dest_w_u = width as u32;
    let dest_h_u = height as u32;
    let direct = integral && dest_w_u == image.width && dest_h_u == image.height;
    let shader_stage = transition.is_some();
    for py in clip_y0..clip_y1 {
        for px in clip_x0..clip_x1 {
            let dxf = if flip_x {
                x - (px as f64 + 0.5)
            } else {
                (px as f64 + 0.5) - x
            };
            let dyf = if flip_y {
                y - (py as f64 + 0.5)
            } else {
                (py as f64 + 0.5) - y
            };
            let src = if direct {
                let sx = (dxf.max(0.0) as u32).min(image.width - 1);
                let sy = (dyf.max(0.0) as u32).min(image.height - 1);
                image.pixel(sx, sy)
            } else if integral {
                sample(
                    image,
                    dxf.max(0.0) as u32,
                    dyf.max(0.0) as u32,
                    dest_w_u,
                    dest_h_u,
                    filter,
                )
            } else {
                sample_subpixel(image, dxf, dyf, dest_width, dest_height, filter)
            };
            let layer_a = alpha;
            let alpha = match transition {
                Some(mask) => {
                    let (mask_dxf, mask_dyf) =
                        if mask.transform.flip_h || mask.transform.flip_v {
                            if integral {
                                (
                                    if mask.transform.flip_h {
                                        f64::from(dest_w_u) - 1.0 - dxf
                                    } else {
                                        dxf
                                    },
                                    if mask.transform.flip_v {
                                        f64::from(dest_h_u) - 1.0 - dyf
                                    } else {
                                        dyf
                                    },
                                )
                            } else {
                                (
                                    if mask.transform.flip_h {
                                        dest_width - dxf
                                    } else {
                                        dxf
                                    },
                                    if mask.transform.flip_v {
                                        dest_height - dyf
                                    } else {
                                        dyf
                                    },
                                )
                            }
                        } else {
                            (dxf, dyf)
                        };
                    let mut mask_px = if integral
                        && dest_w_u == mask.image.width
                        && dest_h_u == mask.image.height
                    {
                        let mx = (mask_dxf.max(0.0) as u32).min(mask.image.width - 1);
                        let my = (mask_dyf.max(0.0) as u32).min(mask.image.height - 1);
                        mask.image.pixel(mx, my)
                    } else if integral {
                        sample(
                            mask.image,
                            mask_dxf.max(0.0) as u32,
                            mask_dyf.max(0.0) as u32,
                            dest_w_u,
                            dest_h_u,
                            filter,
                        )
                    } else {
                        sample_subpixel(
                            mask.image,
                            mask_dxf,
                            mask_dyf,
                            dest_width,
                            dest_height,
                            filter,
                        )
                    };
                    if mask.transform.reverse {
                        mask_px[0] = 255 - mask_px[0];
                    }
                    let mask_value = (f64::from(mask_px[0]) + 1.0) / 256.0;
                    let coverage = (mask.fade - 0.5 * mask_value)
                        .mul_add(mask.fade2, 0.0)
                        .clamp(0.0, 1.0);
                    let coverage = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                    mul255(alpha, coverage)
                }
                None => alpha,
            };
            let src_alpha = mul255(src[3], alpha);
            let dst_x = px as u32;
            let dst_y = py as u32;
            let dst_px = dst.pixel(dst_x, dst_y).unwrap_or([0, 0, 0, 0]);
            let out = blend_pixel_with_stage(dst_px, src, layer_a, src_alpha, blend, shader_stage);
            let di = ((dst_y as usize) * (dst.width as usize) + dst_x as usize) * 4;
            if di + 4 <= dst.rgba.len() {
                dst.rgba[di..di + 4].copy_from_slice(&out);
            }
        }
    }
}

fn source_fallback(
    _frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    layer: Option<&Layer>,
    texture: &TextureRef,
) -> Option<Arc<Texture>> {
    if let Some(layer) = layer {
        if let Some(ext) = lookup.external(&layer.id, &layer.texture) {
            return Some(ext);
        }
    }
    match texture {
        TextureRef::Asset(key) => lookup.asset(key),
        TextureRef::Movie { asset, frame } => lookup.movie(asset, *frame),
        TextureRef::SolidBlack1x1 => {
            let px = layer.and_then(|l| l.fill).unwrap_or(SOLID_BLACK_PX);
            Some(Arc::new(Texture {
                width: 1,
                height: 1,
                rgba: px.to_vec(),
            }))
        }
        TextureRef::Snapshot(id) => lookup.snapshot(*id),
        TextureRef::Offscreen(id) => offscreens.get(id).cloned(),
        TextureRef::None => None,
    }
}

fn resolve_layer_texture(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    layer: &Layer,
) -> Option<Arc<Texture>> {
    // 命令时刻输出:层表面即最终像素(文本/COPY/加工均已写入)。
    if let Some(pixels) = lookup.layer(&layer.id) {
        return Some(pixels);
    }
    if let Some(fill) = layer.fill {
        let (w, h) = layer
            .image_size()
            .map(|s| (s.width.max(1), s.height.max(1)))
            .unwrap_or((1, 1));
        return Some(Arc::new(Texture {
            width: w,
            height: h,
            rgba: fill.repeat(w as usize * h as usize),
        }));
    }
    source_fallback(frame, lookup, offscreens, Some(layer), &layer.texture)
}

fn draw_layer_op(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    op: &Op,
    layer: &Layer,
    dst: &mut Texture,
    stats: &mut ComposeStats,
) {
    if !layer.visible {
        return;
    }
    if status_reason(op).is_some() || !layer.parts.is_empty() {
        return;
    }
    let Some(tex) = resolve_layer_texture(frame, lookup, offscreens, layer) else {
        return;
    };
    let image = ImageRef::from_texture(&tex);
    let (width, height) = match layer.image_size() {
        Some(size) => (size.width, size.height),
        None => (image.width, image.height),
    };
    let filter = pick_filter(frame, image.width, image.height, width, height);
    let (x, y) = (layer.transform.x, layer.transform.y);
    let (draw_w, draw_h) = scaled_dims(layer, width, height);
    draw_image(
        dst,
        image,
        x,
        y,
        draw_w,
        draw_h,
        layer_alpha(layer.alpha),
        layer.blend,
        filter,
        None,
        stats,
    );
}

fn draw_transition_op(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    transition: &TransitionDraw,
    dst: &mut Texture,
    stats: &mut ComposeStats,
) {
    let layer = &transition.layer;
    if !layer.visible {
        return;
    }
    let Some(to_ref) = transition.to.as_ref() else {
        draw_layer_op(
            frame,
            lookup,
            offscreens,
            &Op::Layer(layer.clone()),
            layer,
            dst,
            stats,
        );
        return;
    };
    let from = transition
        .from_layer
        .as_ref()
        .and_then(|id| lookup.layer(id))
        .or_else(|| {
            source_fallback(
                frame,
                lookup,
                offscreens,
                transition
                    .from_layer
                    .as_ref()
                    .and_then(|id| frame.layers.iter().find(|l| &l.id == id))
                    .map(|l| l.as_ref()),
                &transition.from,
            )
        });
    let Some(from) = from else {
        return;
    };
    let mask_layer = transition
        .to_layer
        .as_ref()
        .and_then(|id| frame.layers.iter().find(|l| &l.id == id))
        .map(|l| l.as_ref());
    let mask = match transition.to_base.as_ref() {
        Some(base) => source_fallback(frame, lookup, offscreens, mask_layer, base),
        None => transition
            .to_layer
            .as_ref()
            .and_then(|id| lookup.layer(id))
            .or_else(|| {
                source_fallback(
                    frame,
                    lookup,
                    offscreens,
                    mask_layer,
                    to_ref,
                )
            }),
    };
    let Some(mask) = mask else {
        return;
    };
    let (width, height) = match layer.image_size() {
        Some(size) => (size.width, size.height),
        None => (from.width, from.height),
    };
    let filter = pick_filter(frame, from.width, from.height, width, height);
    let alpha = ((f64::from(layer.alpha.clamp(0, 256)) * 255.0) / 256.0).round() as u8;
    let (x, y) = (layer.transform.x, layer.transform.y);
    let (draw_w, draw_h) = scaled_dims(layer, width, height);
    let from_ref = ImageRef::from_texture(&from);
    let mask_ref = ImageRef::from_texture(&mask);
    draw_image(
        dst,
        from_ref,
        x,
        y,
        draw_w,
        draw_h,
        alpha,
        layer.blend,
        filter,
        Some(TransitionMask {
            image: mask_ref,
            fade: transition.fade,
            fade2: f64::from(transition.ta),
            transform: transition.mask_transform,
        }),
        stats,
    );
}

fn draw_op(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    op: &Op,
    dst: &mut Texture,
    stats: &mut ComposeStats,
) {
    let kind = match op {
        Op::Layer(_) => 0u8,
        Op::Group(_) => 1u8,
        Op::Transition(_) => 2u8,
    };
    if stats.enabled {
        match kind {
            0 => stats.layer_ops += 1,
            1 => stats.group_ops += 1,
            _ => stats.transition_ops += 1,
        }
    }
    let started = stats.enabled.then(Instant::now);
    draw_op_inner(frame, lookup, offscreens, op, dst, stats);
    if let Some(started) = started {
        let us = started.elapsed().as_micros() as u64;
        match kind {
            0 => stats.layer_us += us,
            1 => stats.group_us += us,
            _ => stats.transition_us += us,
        }
    }
}

fn draw_op_inner(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    offscreens: &BTreeMap<LayerId, Arc<Texture>>,
    op: &Op,
    dst: &mut Texture,
    stats: &mut ComposeStats,
) {
    match op {
        Op::Layer(layer) => draw_layer_op(frame, lookup, offscreens, op, layer, dst, stats),
        Op::Group(group) => {
            if !group.layer.visible || status_reason(op).is_some() {
                return;
            }
            let Some(surface) = offscreens.get(&group.offscreen) else {
                return;
            };
            let image = ImageRef::from_texture(surface);
            let (x, y) = (group.layer.transform.x, group.layer.transform.y);
            let (draw_w, draw_h) = scaled_dims(&group.layer, surface.width, surface.height);
            draw_image(
                dst,
                image,
                x,
                y,
                draw_w,
                draw_h,
                layer_alpha(group.layer.alpha),
                group.layer.blend,
                frame.filter.mag,
                None,
                stats,
            );
        }
        Op::Transition(transition) => {
            draw_transition_op(frame, lookup, offscreens, transition, dst, stats)
        }
    }
}

fn build_offscreens(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    wanted: Option<&LayerId>,
    stats: &mut ComposeStats,
) -> BTreeMap<LayerId, Arc<Texture>> {
    let mut offscreens: BTreeMap<LayerId, Arc<Texture>> = BTreeMap::new();
    for pass in &frame.passes {
        let PassTarget::Offscreen(id) = &pass.target else {
            continue;
        };
        if let Some(want) = wanted {
            if id != want {
                continue;
            }
        }
        let (width, height) = group_surface_size(frame, id);
        if width == 0 || height == 0 {
            continue;
        }
        let started = stats.enabled.then(Instant::now);
        let clear = pass.clear.unwrap_or(Clear::explicit([0, 0, 0, 0]));
        let mut surface = Texture {
            width,
            height,
            rgba: clear.rgba.repeat(width as usize * height as usize),
        };
        for op in &pass.ops {
            draw_op(frame, lookup, &offscreens, op, &mut surface, stats);
        }
        if let Some(started) = started {
            stats.offscreen_us += started.elapsed().as_micros() as u64;
            stats.offscreen_passes += 1;
            stats.offscreen_bytes += u64::from(width) * u64::from(height) * 4;
        }
        offscreens.insert(id.clone(), Arc::new(surface));
    }
    offscreens
}

fn compose_screen_with_offscreens(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    stats: &mut ComposeStats,
) -> Result<(Texture, BTreeMap<LayerId, Arc<Texture>>), Diag> {
    let offscreens = build_offscreens(frame, lookup, None, stats);
    let started = stats.enabled.then(Instant::now);
    let (vw, vh) = (
        frame.viewport.width.max(1),
        frame.viewport.height.max(1),
    );
    let mut surface = Texture {
        width: vw,
        height: vh,
        rgba: frame
            .clear
            .rgba
            .repeat(vw as usize * vh as usize),
    };
    if let Some(pass) = frame
        .passes
        .iter()
        .find(|p| matches!(p.target, PassTarget::Screen))
    {
        for op in &pass.ops {
            draw_op(frame, lookup, &offscreens, op, &mut surface, stats);
        }
    }
    if let Some(started) = started {
        stats.screen_us += started.elapsed().as_micros() as u64;
        stats.root_bytes += u64::from(vw) * u64::from(vh) * 4;
    }
    Ok((surface, offscreens))
}

/// 命令时刻/更新阶段的**根画布**(`:/W0/` 屏幕面)CPU 合成。
///
/// 返回视口尺寸 RGBA8 表面;`COPY2 :/W0/`/GDI 呈现/`SAVE` 读回共用。
pub fn compose_screen(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
) -> Result<Texture, Diag> {
    let mut stats = ComposeStats::default();
    compose_screen_with_offscreens(frame, lookup, &mut stats).map(|(surface, _)| surface)
}

/// 更新阶段一次算出根画布与所有离屏组表面(官方 `0x408b1d` 递归
/// CPU 合成):`:/W0/` 与组层 `+0x90` 都必须在更新阶段落地,命令时刻
/// `COPY2` 才能读到上一更新阶段结果而不是当帧最新层状态。
///
/// 离屏组以 `Arc<Texture>` 返回(调用方安装/缓存共享,不整张克隆)。
pub fn compose_frame(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
) -> Result<(Texture, BTreeMap<LayerId, Arc<Texture>>), Diag> {
    let mut stats = ComposeStats::default();
    compose_frame_with_stats(frame, lookup, &mut stats)
}

/// 同 [`compose_frame`],并按 `stats.enabled` 记录分段耗时/像素/操作数。
pub fn compose_frame_with_stats(
    frame: &CompositorFrame,
    lookup: &mut dyn ComposeLookup,
    stats: &mut ComposeStats,
) -> Result<(Texture, BTreeMap<LayerId, Arc<Texture>>), Diag> {
    compose_screen_with_offscreens(frame, lookup, stats)
}

/// 单个图层组的 CPU 合成(组源 `COPY`/图像加工读命令时刻组表面)。
pub fn compose_group(
    frame: &CompositorFrame,
    group: &LayerId,
    lookup: &mut dyn ComposeLookup,
) -> Result<Texture, Diag> {
    let mut stats = ComposeStats::default();
    let offscreens = build_offscreens(frame, lookup, Some(group), &mut stats);
    if let Some(surface) = offscreens.get(group) {
        return Ok((**surface).clone());
    }
    // 主窗口组没有离屏 pass(直绘屏幕):按整屏合成。
    let is_main = frame
        .passes
        .iter()
        .flat_map(|p| p.ops.iter())
        .any(|op| matches!(op, Op::Group(g) if &g.offscreen == group));
    let _ = is_main;
    if group.as_bytes() == b":/W0" {
        return compose_screen(frame, lookup);
    }
    let (w, h) = group_surface_size(frame, group);
    Ok(Texture {
        width: w.max(1),
        height: h.max(1),
        rgba: [0, 0, 0, 0].repeat(w.max(1) as usize * h.max(1) as usize),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧通用路径(Normal、无 transition)的逐像素参考实现。
    fn draw_normal_reference(
        dst: &mut Texture,
        image: ImageRef<'_>,
        x: f64,
        y: f64,
        alpha: u8,
        filter: FilterMode,
    ) {
        let width = f64::from(image.width);
        let height = f64::from(image.height);
        let clip_x0 = x.floor() as i64;
        let clip_y0 = y.floor() as i64;
        let clip_x1 = ((x + width).ceil() as i64).min(i64::from(dst.width));
        let clip_y1 = ((y + height).ceil() as i64).min(i64::from(dst.height));
        for py in clip_y0.max(0)..clip_y1 {
            for px in clip_x0.max(0)..clip_x1 {
                let dxf = (px as f64 + 0.5) - x;
                let dyf = (py as f64 + 0.5) - y;
                let src = sample_subpixel(image, dxf, dyf, width, height, filter);
                let src_alpha = mul255(src[3], alpha);
                let di = (py as usize * dst.width as usize + px as usize) * 4;
                let dst_px = [
                    dst.rgba[di],
                    dst.rgba[di + 1],
                    dst.rgba[di + 2],
                    dst.rgba[di + 3],
                ];
                let out = blend_pixel_with_stage(
                    dst_px,
                    src,
                    alpha,
                    src_alpha,
                    BlendMode::Normal,
                    false,
                );
                dst.rgba[di..di + 4].copy_from_slice(&out);
            }
        }
    }

    fn test_texture(width: u32, height: u32, seed: u32) -> Texture {
        let mut state = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            rgba.push((state >> 24) as u8);
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            rgba.push((state >> 16) as u8);
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            rgba.push((state >> 8) as u8);
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            rgba.push((state & 0xff) as u8);
        }
        Texture {
            width,
            height,
            rgba,
        }
    }

    /// 原尺寸整数直绘快路径必须与通用 f64 路径逐字节一致(含全不透明行与半透明像素)。
    #[test]
    fn direct_normal_fast_path_matches_general_reference() {
        let mut image_tex = test_texture(7, 5, 0x0a0b_0c0d);
        // 构造一整行全不透明 alpha=255,其余保留随机 alpha。
        for x in 0..7 {
            image_tex.rgba[(2 * 7 + x) * 4 + 3] = 255;
        }
        let image = ImageRef::from_texture(&image_tex);
        for &(x, y) in &[(-1.0, 0.0), (0.0, 0.0), (1.0, -2.0)] {
            for &alpha in &[1u8, 64, 128, 255] {
                let mut fast = test_texture(9, 7, 0x9e37_79b9);
                let mut slow = fast.clone();
                let mut stats = ComposeStats {
                    enabled: true,
                    ..ComposeStats::default()
                };
                draw_image(
                    &mut fast,
                    image,
                    x,
                    y,
                    7.0,
                    5.0,
                    alpha,
                    BlendMode::Normal,
                    FilterMode::Linear,
                    None,
                    &mut stats,
                );
                draw_normal_reference(&mut slow, image, x, y, alpha, FilterMode::Linear);
                assert_eq!(
                    fast.rgba, slow.rgba,
                    "mismatch x={x} y={y} alpha={alpha}"
                );
            }
        }
    }

    /// 亚像素 Normal 快路径必须与原通用 f64 路径逐字节一致。
    #[test]
    fn subpixel_normal_fast_path_matches_general_reference() {
        let image_tex = test_texture(7, 5, 0x1234_5678);
        let image = ImageRef::from_texture(&image_tex);
        let mut checked = 0usize;
        for filter in [FilterMode::Point, FilterMode::Linear, FilterMode::Anisotropic] {
            for &(x, y) in &[
                (-1.25, 0.5),
                (-0.5, -0.25),
                (0.0, 0.5),
                (0.25, 0.75),
                (1.5, 0.0),
                (6.5, 4.5),
                (7.25, 1.5),
                (0.1, 0.3),
                (-0.37, 1.91),
                (0.3333, 2.718),
            ] {
                for &alpha in &[1u8, 64, 128, 255] {
                    let mut fast = test_texture(7, 5, 0x9e37_79b9);
                    let mut slow = fast.clone();
                    let mut stats = ComposeStats {
                        enabled: true,
                        ..ComposeStats::default()
                    };
                    draw_image(
                        &mut fast,
                        image,
                        x,
                        y,
                        7.0,
                        5.0,
                        alpha,
                        BlendMode::Normal,
                        filter,
                        None,
                        &mut stats,
                    );
                    draw_normal_reference(&mut slow, image, x, y, alpha, filter);
                    assert_eq!(
                        fast.rgba, slow.rgba,
                        "mismatch filter={filter:?} x={x} y={y} alpha={alpha}"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 0);
    }

    /// 过渡整体直绘快路径必须与通用 f64 过渡路径逐字节一致。
    #[test]
    fn transition_integral_fast_path_matches_general_reference() {
        let image_tex = test_texture(9, 7, 0x2468_ace1);
        let mask_tex = test_texture(9, 7, 0x1357_9bdf);
        let image = ImageRef::from_texture(&image_tex);
        let mask_image = ImageRef::from_texture(&mask_tex);
        for &(fade, fade2) in &[
            (0.0, 128.0),
            (0.25, 128.0),
            (0.5078125, 128.0),
            (1.0, 4.0),
        ] {
            for &reverse in &[false, true] {
                for &alpha in &[16u8, 128, 255] {
                    let mut fast = test_texture(9, 7, 0x9e37_79b9);
                    let mut slow = fast.clone();
                    let mut fast_stats = ComposeStats {
                        enabled: true,
                        ..ComposeStats::default()
                    };
                    let mask = TransitionMask {
                        image: mask_image,
                        fade,
                        fade2,
                        transform: yu_gfx::MaskTransform {
                            reverse,
                            flip_h: false,
                            flip_v: false,
                        },
                    };
                    draw_image(
                        &mut fast,
                        image,
                        0.0,
                        0.0,
                        9.0,
                        7.0,
                        alpha,
                        BlendMode::Normal,
                        FilterMode::Linear,
                        Some(mask),
                        &mut fast_stats,
                    );
                    // 参考:通用路径的对应 direct/integral 分支(f64 覆盖度 +
                    // f64 混合闭包)。
                    for py in 0..7usize {
                        for px in 0..9usize {
                            let src = image.pixel(px as u32, py as u32);
                            let mut mask_px = mask_image.pixel(px as u32, py as u32);
                            if reverse {
                                mask_px[0] = 255 - mask_px[0];
                            }
                            let mask_value = (f64::from(mask_px[0]) + 1.0) / 256.0;
                            let coverage = (fade - 0.5 * mask_value)
                                .mul_add(fade2, 0.0)
                                .clamp(0.0, 1.0);
                            let coverage = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                            let alpha_px = mul255(alpha, coverage);
                            let src_alpha = mul255(src[3], alpha_px);
                            let di = (py * 9 + px) * 4;
                            let dst_px = [
                                slow.rgba[di],
                                slow.rgba[di + 1],
                                slow.rgba[di + 2],
                                slow.rgba[di + 3],
                            ];
                            let out = blend_pixel_with_stage(
                                dst_px,
                                src,
                                alpha,
                                src_alpha,
                                BlendMode::Normal,
                                true,
                            );
                            slow.rgba[di..di + 4].copy_from_slice(&out);
                        }
                    }
                    assert_eq!(
                        fast.rgba, slow.rgba,
                        "mismatch fade={fade} fade2={fade2} reverse={reverse} alpha={alpha}"
                    );
                }
            }
        }
    }

    /// 整数落点、含缩放的过渡通用参考实现(`sample` + f64 混合)。
    #[allow(clippy::too_many_arguments)]
    fn transition_integral_reference(
        dst: &mut Texture,
        image: ImageRef<'_>,
        mask_image: ImageRef<'_>,
        x: i64,
        y: i64,
        dest_w: u32,
        dest_h: u32,
        alpha: u8,
        filter: FilterMode,
        fade: f64,
        fade2: f64,
        reverse: bool,
    ) {
        let clip_x0 = x.max(0);
        let clip_y0 = y.max(0);
        let clip_x1 = (x + i64::from(dest_w)).min(i64::from(dst.width));
        let clip_y1 = (y + i64::from(dest_h)).min(i64::from(dst.height));
        let src_direct = dest_w == image.width && dest_h == image.height;
        let mask_direct = dest_w == mask_image.width && dest_h == mask_image.height;
        for py in clip_y0..clip_y1 {
            for px in clip_x0..clip_x1 {
                let dxf = (px as f64 + 0.5) - x as f64;
                let dyf = (py as f64 + 0.5) - y as f64;
                let dx = dxf.max(0.0) as u32;
                let dy = dyf.max(0.0) as u32;
                let src = if src_direct {
                    let sx = dx.min(image.width - 1);
                    let sy = dy.min(image.height - 1);
                    image.pixel(sx, sy)
                } else {
                    sample(image, dx, dy, dest_w, dest_h, filter)
                };
                let mut mask_px = if mask_direct {
                    let mx = dx.min(mask_image.width - 1);
                    let my = dy.min(mask_image.height - 1);
                    mask_image.pixel(mx, my)
                } else {
                    sample(mask_image, dx, dy, dest_w, dest_h, filter)
                };
                if reverse {
                    mask_px[0] = 255 - mask_px[0];
                }
                let mask_value = (f64::from(mask_px[0]) + 1.0) / 256.0;
                let coverage = (fade - 0.5 * mask_value)
                    .mul_add(fade2, 0.0)
                    .clamp(0.0, 1.0);
                let coverage = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                let alpha_px = mul255(alpha, coverage);
                let src_alpha = mul255(src[3], alpha_px);
                let di = (py as usize * dst.width as usize + px as usize) * 4;
                let dst_px = [
                    dst.rgba[di],
                    dst.rgba[di + 1],
                    dst.rgba[di + 2],
                    dst.rgba[di + 3],
                ];
                let out = blend_pixel_with_stage(
                    dst_px,
                    src,
                    alpha,
                    src_alpha,
                    BlendMode::Normal,
                    true,
                );
                dst.rgba[di..di + 4].copy_from_slice(&out);
            }
        }
    }

    /// 缩放与裁剪场景下过渡快路径必须与通用路径逐字节一致。
    #[test]
    fn transition_integral_scaled_fast_path_matches_general_reference() {
        let image_tex = test_texture(7, 5, 0x2468_ace1);
        let mask_tex = test_texture(5, 4, 0x1357_9bdf);
        let image = ImageRef::from_texture(&image_tex);
        let mask_image = ImageRef::from_texture(&mask_tex);
        for filter in [FilterMode::Point, FilterMode::Linear, FilterMode::Anisotropic] {
            for &(dest_w, dest_h) in &[(9u32, 6u32), (6, 4), (7, 5)] {
                for &(x, y) in &[(-2i64, 1i64), (0, 0), (1, -1)] {
                    for &(fade, fade2) in &[(0.0, 128.0), (0.5078125, 128.0), (1.0, 4.0)] {
                        for &reverse in &[false, true] {
                            for &alpha in &[64u8, 255] {
                                let mut fast = test_texture(11, 8, 0x9e37_79b9);
                                let mut slow = fast.clone();
                                let mut stats = ComposeStats {
                                    enabled: true,
                                    ..ComposeStats::default()
                                };
                                let mask = TransitionMask {
                                    image: mask_image,
                                    fade,
                                    fade2,
                                    transform: yu_gfx::MaskTransform {
                                        reverse,
                                        flip_h: false,
                                        flip_v: false,
                                    },
                                };
                                draw_image(
                                    &mut fast,
                                    image,
                                    x as f64,
                                    y as f64,
                                    dest_w as f64,
                                    dest_h as f64,
                                    alpha,
                                    BlendMode::Normal,
                                    filter,
                                    Some(mask),
                                    &mut stats,
                                );
                                transition_integral_reference(
                                    &mut slow,
                                    image,
                                    mask_image,
                                    x,
                                    y,
                                    dest_w,
                                    dest_h,
                                    alpha,
                                    filter,
                                    fade,
                                    fade2,
                                    reverse,
                                );
                                assert_eq!(
                                    fast.rgba, slow.rgba,
                                    "mismatch filter={filter:?} dest={dest_w}x{dest_h} x={x} y={y} fade={fade} fade2={fade2} reverse={reverse} alpha={alpha}"
                                );
                            }
                        }
                    }
                }
            }
        }
        let mask1x1 = test_texture(1, 1, 0x0bad_f00d);
        let mask1_image = ImageRef::from_texture(&mask1x1);
        for filter in [FilterMode::Point, FilterMode::Linear] {
            for &alpha in &[64u8, 255] {
                let mut fast = test_texture(11, 8, 0x9e37_79b9);
                let mut slow = fast.clone();
                let mut stats = ComposeStats {
                    enabled: true,
                    ..ComposeStats::default()
                };
                let mask = TransitionMask {
                    image: mask1_image,
                    fade: 0.5078125,
                    fade2: 128.0,
                    transform: yu_gfx::MaskTransform::default(),
                };
                draw_image(
                    &mut fast,
                    image,
                    -1.0,
                    2.0,
                    9.0,
                    6.0,
                    alpha,
                    BlendMode::Normal,
                    filter,
                    Some(mask),
                    &mut stats,
                );
                transition_integral_reference(
                    &mut slow,
                    image,
                    mask1_image,
                    -1,
                    2,
                    9,
                    6,
                    alpha,
                    filter,
                    0.5078125,
                    128.0,
                    false,
                );
                assert_eq!(
                    fast.rgba, slow.rgba,
                    "1x1 mask mismatch filter={filter:?} alpha={alpha}"
                );
            }
        }
    }

    /// 普通图层缩放积分快路径必须与通用采样路径逐字节一致。
    #[test]
    fn integral_scaled_normal_fast_path_matches_general_reference() {
        let image_tex = test_texture(7, 5, 0x1234_5678);
        let image = ImageRef::from_texture(&image_tex);
        for filter in [FilterMode::Point, FilterMode::Linear, FilterMode::Anisotropic] {
            for &(dest_w, dest_h) in &[(9u32, 6u32), (6, 4), (7, 5)] {
                for &(x, y) in &[(-2i64, 1i64), (0, 0), (1, -1)] {
                    for &alpha in &[1u8, 64, 128, 255] {
                        let mut fast = test_texture(11, 8, 0x9e37_79b9);
                        let mut slow = fast.clone();
                        let mut stats = ComposeStats {
                            enabled: true,
                            ..ComposeStats::default()
                        };
                        draw_image(
                            &mut fast,
                            image,
                            x as f64,
                            y as f64,
                            dest_w as f64,
                            dest_h as f64,
                            alpha,
                            BlendMode::Normal,
                            filter,
                            None,
                            &mut stats,
                        );
                        let clip_x0 = x.max(0);
                        let clip_y0 = y.max(0);
                        let clip_x1 = (x + i64::from(dest_w)).min(i64::from(slow.width));
                        let clip_y1 = (y + i64::from(dest_h)).min(i64::from(slow.height));
                        let direct = dest_w == image.width && dest_h == image.height;
                        for py in clip_y0..clip_y1 {
                            for px in clip_x0..clip_x1 {
                                let dx = (px - x) as u32;
                                let dy = (py - y) as u32;
                                let src = if direct {
                                    image.pixel(dx.min(image.width - 1), dy.min(image.height - 1))
                                } else {
                                    sample(image, dx, dy, dest_w, dest_h, filter)
                                };
                                let src_alpha = mul255(src[3], alpha);
                                let di = (py as usize * slow.width as usize + px as usize) * 4;
                                let dst_px = [
                                    slow.rgba[di],
                                    slow.rgba[di + 1],
                                    slow.rgba[di + 2],
                                    slow.rgba[di + 3],
                                ];
                                let out = blend_pixel_with_stage(
                                    dst_px,
                                    src,
                                    alpha,
                                    src_alpha,
                                    BlendMode::Normal,
                                    false,
                                );
                                slow.rgba[di..di + 4].copy_from_slice(&out);
                            }
                        }
                        assert_eq!(
                            fast.rgba, slow.rgba,
                            "mismatch filter={filter:?} dest={dest_w}x{dest_h} x={x} y={y} alpha={alpha}"
                        );
                    }
                }
            }
        }
        let tiny = test_texture(1, 1, 0xfeed_beef);
        let tiny_ref = ImageRef::from_texture(&tiny);
        for filter in [FilterMode::Point, FilterMode::Linear] {
            for &alpha in &[64u8, 255] {
                let mut fast = test_texture(11, 8, 0x9e37_79b9);
                let mut slow = fast.clone();
                let mut stats = ComposeStats {
                    enabled: true,
                    ..ComposeStats::default()
                };
                draw_image(
                    &mut fast,
                    tiny_ref,
                    -1.0,
                    2.0,
                    9.0,
                    6.0,
                    alpha,
                    BlendMode::Normal,
                    filter,
                    None,
                    &mut stats,
                );
                let clip_x0 = 0i64;
                let clip_y0 = 2i64;
                let clip_x1 = 8i64;
                let clip_y1 = 8i64;
                for py in clip_y0..clip_y1 {
                    for px in clip_x0..clip_x1 {
                        let src = tiny_ref.pixel(0, 0);
                        let src_alpha = mul255(src[3], alpha);
                        let di = (py as usize * slow.width as usize + px as usize) * 4;
                        let dst_px = [
                            slow.rgba[di],
                            slow.rgba[di + 1],
                            slow.rgba[di + 2],
                            slow.rgba[di + 3],
                        ];
                        let out = blend_pixel_with_stage(
                            dst_px,
                            src,
                            alpha,
                            src_alpha,
                            BlendMode::Normal,
                            false,
                        );
                        slow.rgba[di..di + 4].copy_from_slice(&out);
                    }
                }
                assert_eq!(
                    fast.rgba, slow.rgba,
                    "1x1 source mismatch filter={filter:?} alpha={alpha}"
                );
            }
        }
    }
}
