//! `CGACT` 图像加工的确定性像素实现。
//!
//! 语义证据(`docs/fidelity-ledger-j.md` EVID-J-02..05,
//! `docs/title-motion-ledger.md` EVID-T-13):
//! - `FUN_0042f809`(0x42f809) 行 334-342 把动作 0x18/0x19/0x1a 分派到
//!   `FUN_0043185c`(0x43185c);
//! - `FUN_0043185c` 行 47-59:模式 1 `*pixel = (SET & 0xFFFFFF) - 0x1000000`
//!   (即 `0xFF000000 | (SET & 0xFFFFFF)`,alpha 强制 255);
//! - 行 60-83:模式 2 只写像素第 4 字节(`SET & 0xFF`);模式 3 写整个 32 位值;
//! - 区域循环 `x=in_stack_00000010..=in_stack_00000018`、
//!   `y=in_stack_00000014..=in_stack_0000001c`,含端点。
//! - `REVERSE`/`HORIZONTAL` 的像素结果由官方微场景 `j2-micro-rev` 定标:
//!   REVERSE = RGB 逐通道取反(alpha 不变),HORIZONTAL = 水平镜像。
//!
//! 引擎像素 DWORD 是 `0xAARRGGBB`(内存序 B,G,R,A);本模块的 [`Texture`]
//! 是 RGBA8 行优先,因此在边界处做一次通道重排,不做任何混合/近似。

use yu_gfx::ImageAction;

use crate::texture::Texture;

/// 行独立像素处理的线程池式并行(大输出按行切分到作用域线程;结果逐位确定)。
fn parallel_rows_range(
    out: &mut [u8],
    stride: usize,
    y_start: usize,
    y_end: usize,
    render: impl Fn(usize, &mut [u8]) + Sync,
) {
    if y_start >= y_end || stride == 0 {
        return;
    }
    let rows = y_end - y_start;
    let slice = &mut out[y_start * stride..y_end * stride];
    let pixels = rows.saturating_mul(stride / 4);
    if pixels < 200_000 {
        for (i, row) in slice.chunks_exact_mut(stride).enumerate() {
            render(y_start + i, row);
        }
        return;
    }
    use rayon::prelude::*;
    slice
        .par_chunks_mut(stride)
        .enumerate()
        .for_each(|(i, row)| render(y_start + i, row));
}

/// 在纹理上执行一次 RECTPAINT 族填充。
///
/// - `set` 是脚本 `SET` 原值;模式 1/3 按 32 位截断,模式 2 只取低 8 位。
/// - `region` 为 `(x, y, x2, y2)`,含端点、纹理像素坐标;`None` = 整张纹理。
///   越界部分裁剪;`x2 < x` 或 `y2 < y` 时不写像素(引擎的循环同样不执行)。
pub fn apply_rect_paint(
    texture: &mut Texture,
    action: ImageAction,
    set: i64,
    region: Option<(i64, i64, i64, i64)>,
) -> Result<(), &'static str> {
    let mode = match action {
        ImageAction::RectPaint => 1,
        ImageAction::RectPaint2 => 2,
        ImageAction::RectPaint3 => 3,
        _ => return Err("gfx.imageop.not_rectpaint"),
    };
    if texture.width == 0 || texture.height == 0 {
        return Ok(());
    }
    let (x0, y0, x1, y1) = match region {
        Some((x, y, x2, y2)) => (x, y, x2, y2),
        None => (
            0,
            0,
            i64::from(texture.width) - 1,
            i64::from(texture.height) - 1,
        ),
    };
    if x1 < x0 || y1 < y0 {
        return Ok(());
    }
    let x0 = x0.max(0) as u32;
    let y0 = y0.max(0) as u32;
    let x1 = x1.min(i64::from(texture.width) - 1);
    let y1 = y1.min(i64::from(texture.height) - 1);
    if x1 < i64::from(x0) || y1 < i64::from(y0) {
        return Ok(());
    }
    let x1 = x1 as u32;
    let y1 = y1 as u32;
    let set = set as u32;
    let opaque = match mode {
        1 => Some([
            ((set >> 16) & 0xFF) as u8,
            ((set >> 8) & 0xFF) as u8,
            (set & 0xFF) as u8,
            0xFF,
        ]),
        3 => Some([
            ((set >> 16) & 0xFF) as u8,
            ((set >> 8) & 0xFF) as u8,
            (set & 0xFF) as u8,
            ((set >> 24) & 0xFF) as u8,
        ]),
        _ => None,
    };
    let width = texture.width as usize;
    for y in y0..=y1 {
        let row_start = (y as usize) * width * 4;
        let start = row_start + (x0 as usize) * 4;
        let end = row_start + (x1 as usize + 1) * 4;
        let span = &mut texture.rgba[start..end];
        match mode {
            1 | 3 => {
                let px = opaque.expect("mode 1/3 has pixel");
                if px == [0, 0, 0, 0] {
                    // 立绘缓冲清透明是高频整面动作:零填充可走 memset/宽存储。
                    span.fill(0);
                } else {
                    for chunk in span.chunks_exact_mut(4) {
                        chunk.copy_from_slice(&px);
                    }
                }
            }
            _ => {
                let alpha = (set & 0xFF) as u8;
                for chunk in span.chunks_exact_mut(4) {
                    chunk[3] = alpha;
                }
            }
        }
    }
    Ok(())
}

/// 整张 RGBA 缓冲填充 RECTPAINT 像素(等价于 `apply_rect_paint` 区域 = 整张)。
pub fn fill_rect_paint_full(rgba: &mut [u8], action: ImageAction, set: i64) {
    let mode = match action {
        ImageAction::RectPaint => 1,
        ImageAction::RectPaint2 => 2,
        ImageAction::RectPaint3 => 3,
        _ => return,
    };
    let set = set as u32;
    match mode {
        1 | 3 => {
            let px = if mode == 1 {
                [
                    ((set >> 16) & 0xFF) as u8,
                    ((set >> 8) & 0xFF) as u8,
                    (set & 0xFF) as u8,
                    0xFF,
                ]
            } else {
                [
                    ((set >> 16) & 0xFF) as u8,
                    ((set >> 8) & 0xFF) as u8,
                    (set & 0xFF) as u8,
                    ((set >> 24) & 0xFF) as u8,
                ]
            };
            fill_rgba_pattern(rgba, px);
        }
        _ => {
            let alpha = (set & 0xFF) as u8;
            fill_chunks(rgba, move |chunk| {
                for c in chunk.chunks_exact_mut(4) {
                    c[3] = alpha;
                }
            });
        }
    }
}

/// 整块填充单色 RGBA(`[0,0,0,0]` 走 `fill(0)`;其余 16 字节模式并行写)。
pub(crate) fn fill_rgba_pattern(rgba: &mut [u8], px: [u8; 4]) {
    if px == [0, 0, 0, 0] {
        fill_chunks(rgba, |chunk| chunk.fill(0));
        return;
    }
    // 16 字节模式填充,减少纯色整面清屏的存储指令数;
    // 尾部不足 16 字节的部分按像素补齐。
    let pattern = [
        px[0], px[1], px[2], px[3], px[0], px[1], px[2], px[3], px[0], px[1], px[2], px[3], px[0],
        px[1], px[2], px[3],
    ];
    fill_chunks(rgba, move |chunk| {
        let mut chunks = chunk.chunks_exact_mut(16);
        for c in &mut chunks {
            c.copy_from_slice(&pattern);
        }
        for c in chunks.into_remainder().chunks_exact_mut(4) {
            c.copy_from_slice(&px);
        }
    });
}

/// 大缓冲整面填充按块并行(每块 64KB,避免逐像素线程调度开销)。
fn fill_chunks(rgba: &mut [u8], fill: impl Fn(&mut [u8]) + Sync + Send) {
    const CHUNK_BYTES: usize = 64 * 1024;
    if rgba.len() >= 1_000_000 {
        use rayon::prelude::*;
        rgba.par_chunks_mut(CHUNK_BYTES).for_each(fill);
    } else {
        fill(rgba);
    }
}
/// `REVERSE=1`:RGB 逐通道取反(`255-x`),alpha 不变。
///
/// 证据:`j2-micro-rev`(官方)左半 `(32,64,96)` → `(223,191,159)`,
/// 右半 `(192,32,32)` → `(63,223,223)`;alpha 两例都保持 255。
pub fn apply_reverse(texture: &mut Texture) {
    for px in texture.rgba.chunks_exact_mut(4) {
        px[0] = 255 - px[0];
        px[1] = 255 - px[1];
        px[2] = 255 - px[2];
    }
}

/// `HORIZONTAL=1`:水平镜像(左右翻转),alpha 不变。
///
/// 证据:`j2-micro-rev` 的 D 层左右两半互换。
pub fn apply_horizontal(texture: &mut Texture) {
    let w = texture.width as usize;
    if w < 2 {
        return;
    }
    let stride = w * 4;
    for row in texture.rgba.chunks_exact_mut(stride) {
        for x in 0..(w / 2) {
            let a = x * 4;
            let b = (w - 1 - x) * 4;
            for c in 0..4 {
                row.swap(a + c, b + c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tex(w: u32, h: u32, px: [u8; 4]) -> Texture {
        Texture {
            width: w,
            height: h,
            rgba: px
                .iter()
                .copied()
                .cycle()
                .take((w * h * 4) as usize)
                .collect(),
        }
    }

    #[test]
    fn large_rectpaint_full_matches_uniform_pattern() {
        let (w, h) = (1024usize, 1024usize); // 4MB > 并行阈值
        let mut rgba = vec![0xAAu8; w * h * 4];
        fill_rect_paint_full(&mut rgba, ImageAction::RectPaint3, 0x00000000);
        assert!(rgba.iter().all(|b| *b == 0), "zero full clear");
        let mut rgba = vec![0u8; w * h * 4];
        fill_rect_paint_full(&mut rgba, ImageAction::RectPaint3, 0x8040C020);
        assert!(rgba
            .chunks_exact(4)
            .all(|px| px == [0x40, 0xC0, 0x20, 0x80]));
        // 非 16 字节整倍尾部保持原行为(仍按 4 字节像素写)。
        let mut small = vec![9u8; 12];
        fill_rect_paint_full(&mut small, ImageAction::RectPaint3, 0x00000000);
        assert!(small.iter().all(|b| *b == 0));
    }

    #[test]
    fn rectpaint_sets_rgb_and_forces_opaque_alpha() {
        let mut t = tex(1, 1, [10, 20, 30, 0]);
        apply_rect_paint(&mut t, ImageAction::RectPaint, 0x00112233, None).unwrap();
        // 0xAARRGGBB = 0x00112233 -> R=0x11, G=0x22, B=0x33;alpha 强制 0xFF。
        assert_eq!(t.pixel(0, 0), Some([0x11, 0x22, 0x33, 0xFF]));
    }

    #[test]
    fn rectpaint2_changes_only_alpha() {
        let mut t = tex(1, 1, [10, 20, 30, 255]);
        apply_rect_paint(&mut t, ImageAction::RectPaint2, 0x80, None).unwrap();
        assert_eq!(t.pixel(0, 0), Some([10, 20, 30, 0x80]));
    }

    #[test]
    fn rectpaint3_writes_argb() {
        let mut t = tex(1, 1, [0, 0, 0, 0]);
        apply_rect_paint(&mut t, ImageAction::RectPaint3, 0x8040C020, None).unwrap();
        assert_eq!(t.pixel(0, 0), Some([0x40, 0xC0, 0x20, 0x80]));
    }

    #[test]
    fn rectpaint_region_is_inclusive_and_clipped() {
        let mut t = tex(4, 4, [0, 0, 0, 255]);
        apply_rect_paint(
            &mut t,
            ImageAction::RectPaint3,
            0xFF00FF00,
            Some((1, 1, 2, 2)),
        )
        .unwrap();
        assert_eq!(t.pixel(0, 0), Some([0, 0, 0, 255]));
        assert_eq!(t.pixel(1, 1), Some([0, 255, 0, 255]));
        assert_eq!(t.pixel(2, 2), Some([0, 255, 0, 255]));
        assert_eq!(t.pixel(3, 3), Some([0, 0, 0, 255]));

        let mut t = tex(2, 2, [0, 0, 0, 255]);
        apply_rect_paint(
            &mut t,
            ImageAction::RectPaint3,
            0xFFFF0000,
            Some((-5, -5, 99, 99)),
        )
        .unwrap();
        assert_eq!(t.pixel(0, 0), Some([255, 0, 0, 255]));
        assert_eq!(t.pixel(1, 1), Some([255, 0, 0, 255]));
    }
}

/// `CGACT[SIZE/SIZE2]`:`src` 的矩形区域缩放到 `dst_w × dst_h`。
///
/// - 区域 `(x, y, x2, y2)` 含端点、源纹理坐标;`None` = 整张纹理;
///   越界部分按透明处理(引擎 `es.CGACT_SIZE` 的「範囲外」语义)。
/// - `SIZE`(nearest)= 目标像素映射 `src = x0 + dx*sw/dw`(整数除法);
///   `SIZE2`(bilinear)= 标准 2×2 双线性,边缘夹取。

#[cfg(test)]
mod scale_tests {
    use crate::scale::scale_region;
    use crate::texture::Texture;

    #[test]
    fn nearest_maps_with_integer_division() {
        let src = Texture {
            width: 2,
            height: 2,
            rgba: vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255],
        };
        let out = scale_region(&src, 4, 4, None, false).unwrap();
        assert_eq!(out.width, 4);
        // 目标 (0,0)/(1,0) -> 源 (0,0);(2,0)/(3,0) -> 源 (1,0)。
        assert_eq!(&out.rgba[0..4], &[1, 2, 3, 255]);
        assert_eq!(&out.rgba[8..12], &[4, 5, 6, 255]);
        // 目标 (0,2) -> 源 (0,1)。
        assert_eq!(&out.rgba[32..36], &[7, 8, 9, 255]);
    }

    #[test]
    fn region_is_inclusive() {
        let src = Texture {
            width: 4,
            height: 1,
            rgba: vec![1, 0, 0, 255, 2, 0, 0, 255, 3, 0, 0, 255, 4, 0, 0, 255],
        };
        let out = scale_region(&src, 3, 1, Some((1, 0, 2, 0)), false).unwrap();
        assert_eq!(&out.rgba[0..4], &[2, 0, 0, 255]);
        assert_eq!(&out.rgba[8..12], &[3, 0, 0, 255]);
    }
}

/// `CGACT[RESIZE=1 X=… Y=… X2=… Y2=…]`:改层尺寸,**像素不重采样**。
///
/// 手册 `cg/cgact.html` 例 21:
/// 「レイヤをリサイズする。(画像はそのままの大きさでレイヤサイズだけ変更する)
///  ※画像を大きくしたい場合は正の値、小さくしたい場合は負の値」
///
/// 几何来自官方执行体 `FUN_0043c971`(`0x43c971`,CGACT RESIZE 执行器):
/// ```text
/// 0x43c9b7  LEA EDX,[EDX+ESI-1]   ; EDX = Ytop + srcW - 1
/// 0x43c9ce  SUB EDX,EDI           ; EDI = -X  ⇒ EDX = srcW + X + X2 - 1
/// 0x43c9d0  LEA EDI,[EDX+1]       ; newW = srcW + X + X2
/// 0x43c9c6  LEA ESI,[ESI+EAX-1]   ; newH = srcH + Y + Y2
/// ```
/// 因此四个参数是**四边相对扩缩量**,不是源区域。
/// 扩出的部分透明(`memset(0)`),缩掉的部分裁掉;原图贴到 `(X, Y)`。
pub fn apply_resize(
    texture: &mut Texture,
    x: i64,
    y: i64,
    x2: i64,
    y2: i64,
) -> Result<(), &'static str> {
    let new_w = i64::from(texture.width) + x + x2;
    let new_h = i64::from(texture.height) + y + y2;
    // 官方 `0x43c9da..0x43c9e4`:newW<=0 || newH<=0 ⇒ 报错并返回 -1。
    if new_w < 1 || new_h < 1 {
        return Err("gfx.imageop.resize.invalid");
    }
    let (new_w, new_h) = (new_w as u32, new_h as u32);
    if new_w > 0x2000 {
        // 官方 `0x43c9f1 CMP EDI,0x2000; JG` ⇒ 宽度上限 8192。
        return Err("gfx.imageop.resize.too_large");
    }
    let len = (new_w as usize)
        .checked_mul(new_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or("gfx.imageop.resize.too_large")?;
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| "gfx.imageop.resize.alloc")?;
    out.resize(len, 0);
    // 原图左上角落到 (x, y);负值时按引擎的裁剪语义只拷可见部分。
    for sy in 0..texture.height as i64 {
        let dy = sy + y;
        if dy < 0 || dy >= i64::from(new_h) {
            continue;
        }
        for sx in 0..texture.width as i64 {
            let dx = sx + x;
            if dx < 0 || dx >= i64::from(new_w) {
                continue;
            }
            let si = ((sy as usize) * (texture.width as usize) + sx as usize) * 4;
            let di = ((dy as usize) * (new_w as usize) + dx as usize) * 4;
            out[di..di + 4].copy_from_slice(&texture.rgba[si..si + 4]);
        }
    }
    texture.width = new_w;
    texture.height = new_h;
    texture.rgba = out;
    Ok(())
}

/// `CGACT[TRIM=1 SET=mask]`:裁掉完全透明的边缘。
///
/// 手册 `cg/cgact.html` 例 22:`8=上, 4=下, 2=左, 1=右`,可相加
/// (`SET=15` = 四边全裁)。只裁「完全透明」的行/列(alpha 全 0)。
pub fn apply_trim(texture: &mut Texture, mask: i64) {
    let (w, h) = (texture.width, texture.height);
    if w == 0 || h == 0 {
        return;
    }
    let row_clear = |tex: &Texture, y: u32| -> bool {
        let row = (y as usize) * (tex.width as usize) * 4;
        (0..tex.width as usize).all(|x| tex.rgba[row + x * 4 + 3] == 0)
    };
    let col_clear = |tex: &Texture, x: u32| -> bool {
        (0..tex.height as usize).all(|y| tex.rgba[(y * (tex.width as usize) + x as usize) * 4 + 3] == 0)
    };
    let mut top = 0u32;
    let mut bottom = 0u32;
    let mut left = 0u32;
    let mut right = 0u32;
    if mask & 8 != 0 {
        while top < h && row_clear(texture, top) {
            top += 1;
        }
    }
    if mask & 4 != 0 {
        while bottom < h - top && row_clear(texture, h - 1 - bottom) {
            bottom += 1;
        }
    }
    if mask & 2 != 0 {
        while left < w && col_clear(texture, left) {
            left += 1;
        }
    }
    if mask & 1 != 0 {
        while right < w - left && col_clear(texture, w - 1 - right) {
            right += 1;
        }
    }
    let new_w = w.saturating_sub(left + right);
    let new_h = h.saturating_sub(top + bottom);
    if new_w == 0 || new_h == 0 {
        // 全透明:官方未取证「裁到 0」的行为,保守保持原样(不猜)。
        return;
    }
    let len = match (new_w as usize)
        .checked_mul(new_h as usize)
        .and_then(|px| px.checked_mul(4))
    {
        Some(len) => len,
        None => return,
    };
    let mut out = Vec::new();
    if out.try_reserve_exact(len).is_err() {
        return;
    }
    out.resize(len, 0);
    for y in 0..new_h as usize {
        for x in 0..new_w as usize {
            let si = ((y + top as usize) * (w as usize) + (x + left as usize)) * 4;
            let di = (y * (new_w as usize) + x) * 4;
            out[di..di + 4].copy_from_slice(&texture.rgba[si..si + 4]);
        }
    }
    texture.width = new_w;
    texture.height = new_h;
    texture.rgba = out;
}

/// `CGACT[MEIDO=1 SET=0xRRGGBB]`:逐通道明度缩放。
///
/// 手册 `cg/cgact.html` 例 7:「レイヤ「BG」の明度を赤２００％緑２００％青０％に
/// 設定する。`CGACT[ID=BG MEIDO=1 SET=0xffff00]`」
/// ⇒ 每个字节是该通道的**增益**,`0x80` = 100%(200% 写作 `0xFF`,0% 写作 `0x00`),
/// 与语料默认值 `@L.MD=0x808080`(等价于不变)一致。
/// `out = min(255, in * gain / 0x80)`。
pub fn apply_meido(texture: &mut Texture, set: i64) {
    let set = set as u32;
    let gain = [
        ((set >> 16) & 0xFF) as u32,
        ((set >> 8) & 0xFF) as u32,
        (set & 0xFF) as u32,
    ];
    for px in texture.rgba.chunks_exact_mut(4) {
        for c in 0..3 {
            let v = (u32::from(px[c]) * gain[c]) / 0x80;
            px[c] = v.min(255) as u8;
        }
    }
}

/// `CGACT[TRANSITION=1 SET=f ID=from ID2=to ID3=dst]`:两源按 `f` 线性插值。
///
/// `f` 与 `A` 同量纲(0..256):`out = from*(256-f)/256 + to*f/256`,逐通道
/// (含 alpha)。语料 `es_Sprite.yst:7978` 是唯一用法,`f` 由动画引擎在
/// 0..256 之间推进;缺失这条会让立绘/背景的动画分支输出全透明缓冲。
///
/// 尺寸取 `to` 的尺寸(新图),`from` 越界按透明;这与引擎「遷移途中画像」的
/// 用途一致(新图决定画布,旧图按同点采样)。
/// 一行里「不全为零」的列跨度(`(usize::MAX, 0)` = 整行全零)。
///
/// `blend_transition` 的输出缓冲是**新建的零面**:两个源在该像素都为零时,
/// 融合结果 `(0*inv + 0*f)/256 = 0` 与零面一致 ⇒ 整段可以跳过不写。
/// 精灵缓冲(2048²)里大部分行/列是全零,旧实现逐像素走完全图。
fn row_span_rgba(row: &[u8], width: usize) -> (usize, usize) {
    let width = width.min(row.len() / 4);
    if width == 0 {
        return (usize::MAX, 0);
    }
    let bytes = &row[..width * 4];
    let mut first = usize::MAX;
    let mut chunks = bytes.chunks_exact(16);
    let chunk_count = chunks.len();
    for (ci, c) in chunks.by_ref().enumerate() {
        if (c[0] | c[1] | c[2] | c[3] | c[4] | c[5] | c[6] | c[7] | c[8] | c[9] | c[10]
            | c[11] | c[12] | c[13] | c[14] | c[15])
            != 0
        {
            for p in 0..4 {
                let o = p * 4;
                if (c[o] | c[o + 1] | c[o + 2] | c[o + 3]) != 0 {
                    first = ci * 4 + p;
                    break;
                }
            }
            break;
        }
    }
    if first == usize::MAX {
        for (i, px) in chunks.remainder().chunks_exact(4).enumerate() {
            if (px[0] | px[1] | px[2] | px[3]) != 0 {
                first = chunk_count * 4 + i;
                break;
            }
        }
    }
    if first == usize::MAX {
        return (usize::MAX, 0);
    }
    let mut last = width - 1;
    while last >= first + 4 {
        let base = last - 3;
        let c = &bytes[base * 4..base * 4 + 16];
        if (c[0] | c[1] | c[2] | c[3] | c[4] | c[5] | c[6] | c[7] | c[8] | c[9] | c[10]
            | c[11] | c[12] | c[13] | c[14] | c[15])
            != 0
        {
            for p in (0..4).rev() {
                let o = p * 4;
                if (c[o] | c[o + 1] | c[o + 2] | c[o + 3]) != 0 {
                    return (first, base + p);
                }
            }
        }
        last -= 4;
    }
    while last > first {
        let px = &bytes[last * 4..last * 4 + 4];
        if (px[0] | px[1] | px[2] | px[3]) != 0 {
            break;
        }
        last -= 1;
    }
    (first, last)
}

/// 一行里 alpha 非零的列跨度(`(usize::MAX, 0)` = 整行透明)。
///
/// `MERGE`/`MERGE2` 在 `au == 0` 时是恒等变换(见 [`apply_merge`]),整行
/// 透明就完全不用读目标行、也不用写。
pub fn alpha_span(row: &[u8], width: usize) -> (usize, usize) {
    let width = width.min(row.len() / 4);
    if width == 0 {
        return (usize::MAX, 0);
    }
    let bytes = &row[..width * 4];
    let mut first = usize::MAX;
    let mut chunks = bytes.chunks_exact(16);
    let chunk_count = chunks.len();
    for (ci, c) in chunks.by_ref().enumerate() {
        if (c[3] | c[7] | c[11] | c[15]) != 0 {
            for p in 0..4 {
                if c[p * 4 + 3] != 0 {
                    first = ci * 4 + p;
                    break;
                }
            }
            break;
        }
    }
    if first == usize::MAX {
        for (i, px) in chunks.remainder().chunks_exact(4).enumerate() {
            if px[3] != 0 {
                first = chunk_count * 4 + i;
                break;
            }
        }
    }
    if first == usize::MAX {
        return (usize::MAX, 0);
    }
    let mut last = width - 1;
    while last >= first + 4 {
        let base = last - 3;
        let c = &bytes[base * 4..base * 4 + 16];
        if (c[3] | c[7] | c[11] | c[15]) != 0 {
            for p in (0..4).rev() {
                if c[p * 4 + 3] != 0 {
                    return (first, base + p);
                }
            }
        }
        last -= 4;
    }
    while last > first {
        if bytes[last * 4 + 3] != 0 {
            break;
        }
        last -= 1;
    }
    (first, last)
}

/// 单通道线性插值,**按 alpha 加权**(预乘语义)。
///
/// # 为什么必须加权
///
/// 立绘缓冲里存在「纯白但全透明」的像素(`(255,255,255,0)`):它们来自
/// `RECTPAINT2`——该动作**只写 alpha、保留 RGB**,作用在白色底图上就留下
/// 了白色幽灵。GPU 纹理池复用也会带出同类残留。
///
/// 逐通道直接插值会让这些像素的 RGB 参与混合:
/// `out = 255*(1-k) + 34*k` ⇒ 淡出过程中**越淡越亮**。而 alpha=0 的像素
/// 本不该贡献任何颜色。
///
/// 按 alpha 加权后:
/// `out = (from.rgb*from.a*(1-k) + to.rgb*to.a*k) / (from.a*(1-k) + to.a*k)`
///
/// **两源都不透明时退化为普通逐通道插值**,与官方 SSE 内核(`0x402d7c`)
/// 的 `a + (b-a)*k/65536` 完全一致;只在半透明/透明区域修正。
/// 官方通用式 `(num + den/2)/den` 的 2^32/den 倒数表(den ∈ 1..=65280)。
fn recip_table() -> &'static [u32] {
    static RECIP: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    RECIP.get_or_init(|| {
        let mut table = vec![0u32; 65_281];
        for (d, slot) in table.iter_mut().enumerate().skip(1) {
            *slot = ((1u64 << 32) / d as u64) as u32;
        }
        table
    })
}

/// 两源都非零(或半透明)时的通用 alpha 加权插值;`recip` 由调用方提升到
/// 行/函数外,避免逐像素 `OnceLock` 原子检查。
#[inline]
fn lerp_weighted_general(
    from: [u8; 4],
    to: [u8; 4],
    weight: u32,
    recip: &[u32],
) -> [u8; 4] {
    let wf = u32::from(from[3]) * (256 - weight);
    let wt = u32::from(to[3]) * weight;
    let den = wf + wt;
    if den == 0 {
        return [0, 0, 0, 0];
    }
    let inv = recip[den as usize];
    let half = den / 2;
    let mut out = [0u8; 4];
    for c in 0..3 {
        let num = u32::from(from[c]) * wf + u32::from(to[c]) * wt;
        // +den/2 四舍五入(与官方 PADDUSW 的舍入口径同阶)。
        let target = num + half;
        let mut q = ((u64::from(target) * u64::from(inv)) >> 32) as u32;
        if (q + 1).saturating_mul(den) <= target {
            q += 1;
        }
        out[c] = q.min(255) as u8;
    }
    out[3] = ((den + 128) >> 8).min(255) as u8;
    out
}

#[inline]
fn lerp_weighted(from: [u8; 4], to: [u8; 4], weight: u32) -> [u8; 4] {
    // 双源都不透明时权重公式退化为 `(from*(256-k)+to*k+128)>>8`,
    // 与下方通用式逐位一致;全屏过渡 1280×720 每像素 3 次除法是
    // CGACT[TRANSITION] 的主要耗时,这里走无除法快路径。
    if weight == 256 {
        // 满权重:from 权重为 0;to 全透明时结果仍是零面(不是 to 的 RGB)。
        return if to[3] == 0 { [0, 0, 0, 0] } else { to };
    }
    if from[3] == 255 && to[3] == 255 {
        let w0 = 256 - weight;
        let mix = |a: u8, b: u8| -> u8 {
            ((u32::from(a) * w0 + u32::from(b) * weight + 128) >> 8).min(255) as u8
        };
        return [
            mix(from[0], to[0]),
            mix(from[1], to[1]),
            mix(from[2], to[2]),
            255,
        ];
    }
    if from[3] == 0 {
        if to[3] == 0 {
            return [0, 0, 0, 0];
        }
        let den = u32::from(to[3]) * weight;
        if den == 0 {
            return [0, 0, 0, 0];
        }
        return [
            to[0],
            to[1],
            to[2],
            ((den + 128) >> 8).min(255) as u8,
        ];
    }
    if to[3] == 0 {
        let den = u32::from(from[3]) * (256 - weight);
        if den == 0 {
            return [0, 0, 0, 0];
        }
        return [
            from[0],
            from[1],
            from[2],
            ((den + 128) >> 8).min(255) as u8,
        ];
    }
    let wf = u32::from(from[3]) * (256 - weight);
    let wt = u32::from(to[3]) * weight;
    let den = wf + wt;
    if den == 0 {
        return [0, 0, 0, 0];
    }
    // 官方通用式 `(num + den/2)/den` 的整数除法换成 2^32/den 倒数表
    // + 余数校正(逐位等价,无除法);den ∈ 1..=65280。
    let recip = recip_table();
    let inv = recip[den as usize];
    let half = den / 2;
    let mut out = [0u8; 4];
    for c in 0..3 {
        let num = u32::from(from[c]) * wf + u32::from(to[c]) * wt;
        // +den/2 四舍五入(与官方 PADDUSW 的舍入口径同阶)。
        let target = num + half;
        let mut q = ((u64::from(target) * u64::from(inv)) >> 32) as u32;
        if (q + 1).saturating_mul(den) <= target {
            q += 1;
        }
        out[c] = q.min(255) as u8;
    }
    out[3] = ((den + 128) >> 8).min(255) as u8;
    out
}

/// 双源线性过渡:按 `to` 尺寸逐像素加权混合两个源。
///
/// 输出是 `to` 尺寸的新零面;两个源在该像素都为零时结果本就是零,因此
/// **按行求非零跨度,只写该跨度**(`row_span_rgba`)。这一步把「立绘淡入」
/// 这种 2048² 缓冲 + 局部内容的逐帧全图混合,从 `O(缓冲)` 降到 `O(内容)`
/// (实测单帧 15–52ms → 个位数;输出逐位不变)。
pub fn blend_transition(from: &Texture, to: &Texture, blend: i64) -> Texture {
    try_blend_transition(from, to, blend).unwrap_or(Texture {
        width: to.width,
        height: to.height,
        rgba: Vec::new(),
    })
}

/// 可失败的 [`blend_transition`]：`to` 尺寸超限或缓冲分配失败返回 Err，
/// 不退化成 abort。
pub fn try_blend_transition(
    from: &Texture,
    to: &Texture,
    blend: i64,
) -> Result<Texture, &'static str> {
    let (w, h) = (to.width, to.height);
    if w == 0 || h == 0 {
        return Ok(Texture {
            width: w,
            height: h,
            rgba: Vec::new(),
        });
    }
    let len = crate::texture::checked_rgba_len(w, h).map_err(|_| "gfx.transition.too_large")?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(len)
        .map_err(|_| "gfx.transition.alloc")?;
    rgba.resize(len, 0);
    blend_transition_into(from, to, blend, &mut rgba);
    Ok(Texture {
        width: w,
        height: h,
        rgba,
    })
}

/// 与 [`blend_transition`] 逐位一致,输出写入可复用缓冲(`out` 容量足够时零分配)。
pub fn blend_transition_into(from: &Texture, to: &Texture, blend: i64, out: &mut Vec<u8>) {
    // 官方 `CGACT[TRANSITION]` 执行体 `FUN_0043bad0`(0.495, sha256 4f5eefa3…):
    //
    // ```c
    // iVar6 = 0xff;                                  // 默认 255
    // if (SET < 0x100) { iVar6 = SET; }               // SET <= 255 时取 SET
    // ... 传给混合内核的是 iVar6 + 1                  // 即 SET+1,或 256
    // ```
    //
    // 所以**权重是 `SET+1`,范围 [1, 256]**,永远不为 0。旧实现直接用
    // `clamp(SET, 0, 256)`,在 `SET=0` 时是全旧图、且整体权重偏小 1/256 ——
    // 淡变首帧因此比官方「更硬」,和现场观察的「过渡形态不一致」吻合。
    let f = (blend.clamp(0, 255) as u32) + 1;
    let (w, h) = (to.width, to.height);
    if w == 0 || h == 0 {
        out.clear();
        return;
    }
    let ww = w as usize;
    let len = ww * (h as usize) * 4;
    // 调用方可能复用同长度、未清零的池缓冲:所有行(含跨度外)必须写满,
    // 仅长度不符时 resize。这样省掉一次单线程整图清零(约 17–20MB)。
    if out.len() != len {
        out.clear();
        out.resize(len, 0);
    }
    let out = out.as_mut_slice();
    let fw = from.width as usize;
    let fh = from.height as usize;
    let overlap = fw.min(ww);
    let stride = ww * 4;
    let w0 = 256 - f;
    let recip = recip_table();
    // 半透明过渡的通用加权式每像素较贵,大图仍按行并行(200k 像素阈值;
    // 小图顺序执行,避免作用域线程创建开销)。
    parallel_rows_range(out, stride, 0, h as usize, |y, out_row| {
        let Some(to_row) = to.rgba.get(y * ww * 4..(y + 1) * ww * 4) else {
            // 短缓冲(畸形输入):该行零面,与旧实现 `unwrap_or(0)` 同义。
            out_row.fill(0);
            return;
        };
        let from_row = if y < fh {
            from.rgba.get(y * fw * 4..y * fw * 4 + overlap * 4)
        } else {
            None
        };
        let (mut x0, mut x1) = row_span_rgba(to_row, ww);
        if let Some(from_row) = from_row {
            let (fx0, fx1) = row_span_rgba(from_row, overlap);
            x0 = x0.min(fx0);
            x1 = x1.max(fx1);
        }
        if x0 > x1 {
            out_row.fill(0);
            return;
        }
        let x1 = x1.min(ww - 1);
        // 跨度外显式清零(池缓冲可能残留上一次画面)。
        if x0 > 0 {
            out_row[..x0 * 4].fill(0);
        }
        let tail = (x1 + 1) * 4;
        if tail < stride {
            out_row[tail..].fill(0);
        }
        let out_span = &mut out_row[x0 * 4..(x1 + 1) * 4];
        let to_span = &to_row[x0 * 4..(x1 + 1) * 4];
        // 满权重(SET>=255):结果与 from 无关;to 全透明像素按零面(不保留
        // 其 RGB),其余逐位等于 to。
        if f == 256 {
            for (dst, tp) in out_span.chunks_exact_mut(4).zip(to_span.chunks_exact(4)) {
                if tp[3] == 0 {
                    dst.fill(0);
                } else {
                    dst.copy_from_slice(tp);
                }
            }
            return;
        }
        // `from` 可能比 `to` 窄:取与跨度相交的那一段,越界部分按透明(0)。
        let from_span: Option<&[u8]> = from_row.and_then(|row| {
            let start = (x0 * 4).min(row.len());
            let end = ((x1 + 1) * 4).min(row.len());
            (start < end).then(|| &row[start..end])
        });
        let pixels = out_span.len() / 4;
        let full_pixels = from_span.map_or(0, |span| (span.len() / 4).min(pixels));
        if full_pixels > 0 {
            let from_span = from_span.expect("full_pixels > 0 implies Some");
            let out_chunks = out_span[..full_pixels * 4].chunks_exact_mut(4);
            let to_chunks = to_span[..full_pixels * 4].chunks_exact(4);
            let from_chunks = from_span[..full_pixels * 4].chunks_exact(4);
            for ((dst, fp), tp) in out_chunks.zip(from_chunks).zip(to_chunks) {
                let fp: [u8; 4] = fp.try_into().expect("4 bytes");
                let tp: [u8; 4] = tp.try_into().expect("4 bytes");
                let f3 = fp[3];
                let t3 = tp[3];
                if f3 == 255 && t3 == 255 {
                    dst[0] = ((u32::from(fp[0]) * w0 + u32::from(tp[0]) * f + 128) >> 8) as u8;
                    dst[1] = ((u32::from(fp[1]) * w0 + u32::from(tp[1]) * f + 128) >> 8) as u8;
                    dst[2] = ((u32::from(fp[2]) * w0 + u32::from(tp[2]) * f + 128) >> 8) as u8;
                    dst[3] = 255;
                } else if f3 == 0 {
                    if t3 == 0 {
                        dst.fill(0);
                    } else {
                        dst[0] = tp[0];
                        dst[1] = tp[1];
                        dst[2] = tp[2];
                        dst[3] = ((u32::from(t3) * f + 128) >> 8).min(255) as u8;
                    }
                } else if t3 == 0 {
                    let den = u32::from(f3) * w0;
                    if den == 0 {
                        dst.fill(0);
                    } else {
                        dst[0] = fp[0];
                        dst[1] = fp[1];
                        dst[2] = fp[2];
                        dst[3] = ((den + 128) >> 8).min(255) as u8;
                    }
                } else {
                    dst.copy_from_slice(&lerp_weighted_general(fp, tp, f, recip));
                }
            }
        }
        if full_pixels < pixels {
            let out_chunks = out_span[full_pixels * 4..].chunks_exact_mut(4);
            let to_chunks = to_span[full_pixels * 4..pixels * 4].chunks_exact(4);
            for (dst, tp) in out_chunks.zip(to_chunks) {
                let tp: [u8; 4] = tp.try_into().expect("4 bytes");
                if tp[3] == 0 {
                    dst.fill(0);
                } else {
                    dst[0] = tp[0];
                    dst[1] = tp[1];
                    dst[2] = tp[2];
                    dst[3] = ((u32::from(tp[3]) * f + 128) >> 8).min(255) as u8;
                }
            }
        }
    });
}

/// `TRANSITION` 带落点 `(dx,dy)` 的官方形态:把两源 lerp **只写进**
/// `base` 的求交矩形,矩形外保留 `base` 旧像素。
///
/// 几何与合并族同源(`FUN_0043b518`):目标起点 `(dx,dy)`、源起点 `(0,0)`、
/// 跨度 = `from` 尺寸 ∩ `base`。`from` 尺寸决定写入区域(官方循环上界),
/// `to` 越界按透明。
pub fn transition_into(
    base: Texture,
    from: &Texture,
    to: &Texture,
    dx: i64,
    dy: i64,
    blend: i64,
) -> Texture {
    let mut out = base;
    transition_into_mut(&mut out, from, to, dx, dy, blend);
    out
}

/// 与 [`transition_into`] 逐位一致,原地写 `out`(供池化缓冲/COW 复用)。
pub fn transition_into_mut(
    out: &mut Texture,
    from: &Texture,
    to: &Texture,
    dx: i64,
    dy: i64,
    blend: i64,
) {
    let dx = dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let dy = dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let (x_start, y_start, x_end, y_end, ux0, _uy0) = transition_rect(out, from, dx, dy);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    let k = (blend.clamp(0, 255) as u32) + 1;
    let (tw, th) = (to.width as i64, to.height as i64);
    let out_stride = out.width as usize * 4;
    let from_stride = from.width as usize * 4;
    let to_stride = to.width as usize * 4;
    parallel_rows_range(
        &mut out.rgba,
        out_stride,
        y_start as usize,
        y_end as usize,
        |ty, out_row| {
            let sy = (ty as i64 - dy) as usize;
            let fx0 = ux0;
            let from_row = &from.rgba[sy * from_stride + fx0 * 4..][..(x_end - x_start) as usize * 4];
            for i in 0..(x_end - x_start) as usize {
                let sx = fx0 as i64 + i as i64;
                let mut px_to = [0u8; 4];
                if sx < tw && (sy as i64) < th {
                    let ti = sy * to_stride + (sx as usize) * 4;
                    px_to.copy_from_slice(&to.rgba[ti..ti + 4]);
                }
                let fi = i * 4;
                let mut px_from = [0u8; 4];
                px_from.copy_from_slice(&from_row[fi..fi + 4]);
                let px = lerp_weighted(px_from, px_to, k);
                let di = ((x_start as usize) + i) * 4;
                out_row[di..di + 4].copy_from_slice(&px);
            }
        },
    );
}

/// `TRANSITION2`(官方 `0x43bca0`):三源 + 遮罩的逐像素过渡,结果只写
/// `base` 的求交矩形。
///
/// - `SET=0` → 原样拷贝源 A(`from`);`SET>=255` → 拷贝源 B(`to`);
/// - 中间值:遮罩字节(内存序 BGRA 的 **B** 通道,即 RGBA 的蓝通道)查
///   256 项权重表;`w<2` 取源 B,否则
///   `out[c] = B[c] - ((B[c]-A[c])·w >> 8)`(8 位回绕,官方 `FUN_0043c008`)。
/// - `SET2=256` 为硬阈值(遮罩 < SET 取 B,其余取 A);其余按
///   `FUN_0043c110` 的整数式生成渐变表。
#[allow(clippy::too_many_arguments)]
pub fn transition2_into(
    base: Texture,
    from: &Texture,
    to: &Texture,
    mask: &Texture,
    dx: i64,
    dy: i64,
    set: i64,
    set2: i64,
) -> Texture {
    let dx = dx.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let dy = dy.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    let mut out = base;
    let (x_start, y_start, x_end, y_end, ux0, _uy0) = transition_rect(&out, from, dx, dy);
    if x_start >= x_end || y_start >= y_end {
        return out;
    }
    let set = set.clamp(0, 255);
    let out_stride = out.width as usize * 4;
    let from_stride = from.width as usize * 4;
    let to_stride = to.width as usize * 4;
    let mask_stride = mask.width as usize * 4;
    let table = transition2_weight_table(256 - set as i32, set2);
    let copy_from = set == 0;
    let copy_to = set >= 255;
    let x_start_usize = x_start as usize;
    parallel_rows_range(
        &mut out.rgba,
        out_stride,
        y_start as usize,
        y_end as usize,
        |ty_usize, out_row| {
            let ty = ty_usize as i64;
            let sy = (ty - dy) as usize;
            let w = (x_end - x_start) as usize;
            let frow = &from.rgba[sy * from_stride + ux0 * 4..][..w * 4];
            // 官方按三源同尺寸读;尺寸不一致时源 B/遮罩越界按零,且必须按
            // **源坐标**判断,不能把 `ux0` 一段直接切进行缓冲(会读到下一行)。
            let trow = if sy < to.height as usize && ux0 < to.width as usize {
                let start = sy * to_stride + ux0 * 4;
                let avail = (to.width as usize - ux0) * 4;
                Some(&to.rgba[start..start + avail.min(w * 4)])
            } else {
                None
            };
            let mrow = if sy < mask.height as usize && ux0 < mask.width as usize {
                let start = sy * mask_stride + ux0 * 4;
                let avail = (mask.width as usize - ux0) * 4;
                Some(&mask.rgba[start..start + avail.min(w * 4)])
            } else {
                None
            };
            let dst_base = x_start_usize * 4;
            if copy_from {
                out_row[dst_base..dst_base + w * 4].copy_from_slice(frow);
                return;
            }
            if copy_to {
                let dst = &mut out_row[dst_base..dst_base + w * 4];
                match trow {
                    Some(row) => {
                        let n = row.len().min(w * 4);
                        dst[..n].copy_from_slice(&row[..n]);
                        if n < w * 4 {
                            dst[n..].fill(0);
                        }
                    }
                    None => dst.fill(0),
                }
                return;
            }
            for i in 0..w {
                let fi = i * 4;
                let mut px_a = [0u8; 4];
                px_a.copy_from_slice(&frow[fi..fi + 4]);
                let mut px_b = [0u8; 4];
                if let Some(row) = trow {
                    if fi + 4 <= row.len() {
                        px_b.copy_from_slice(&row[fi..fi + 4]);
                    }
                }
                let mb = mrow
                    .and_then(|row| (fi + 4 <= row.len()).then(|| row[fi + 2]))
                    .unwrap_or(0);
                let px = transition2_pixel(px_a, px_b, table[mb as usize]);
                let di = (x_start_usize + i) * 4;
                out_row[di..di + 4].copy_from_slice(&px);
            }
        },
    );
    out
}

/// 落点求交:返回目标矩形 `[x_start,x_end) × [y_start,y_end)` 与源起点。
fn transition_rect(
    base: &Texture,
    from: &Texture,
    dx: i64,
    dy: i64,
) -> (i64, i64, i64, i64, usize, usize) {
    let x_start = dx.max(0);
    let y_start = dy.max(0);
    let x_end = dx
        .saturating_add(i64::from(from.width))
        .min(i64::from(base.width));
    let y_end = dy
        .saturating_add(i64::from(from.height))
        .min(i64::from(base.height));
    let ux0 = (x_start - dx) as usize;
    let uy0 = (y_start - dy) as usize;
    (x_start, y_start, x_end.max(x_start), y_end.max(y_start), ux0, uy0)
}

/// `FUN_0043c110`:256 项遮罩权重表,值域 1..=256。
fn transition2_weight_table(k: i32, set2: i64) -> [i32; 256] {
    let s2 = set2.clamp(0, 256) as i32;
    let mut table = [0i32; 256];
    if s2 == 256 {
        // 硬阈值:遮罩 < SET(=256-k) 取源 B(0),其余取源 A(256)。
        let set = 256 - k;
        for (j, w) in table.iter_mut().enumerate() {
            *w = if (j as i32) < set { 0 } else { 256 };
        }
        return table;
    }
    let mut acc = 0i32;
    for w in table.iter_mut() {
        let mut v = (acc >> 1) + ((s2 >> 1) * k) + (s2 * -128) + k;
        if v > 255 {
            v = 255;
        }
        *w = v + 1;
        acc = acc.wrapping_add(s2);
    }
    table
}

/// 单像素:官方 `FUN_0043c008` 的整数式(8 位回绕,不 clamp)。
fn transition2_pixel(a: [u8; 4], b: [u8; 4], w: i32) -> [u8; 4] {
    if w < 2 {
        return b;
    }
    let mut out = [0u8; 4];
    for c in 0..4 {
        let v = i32::from(b[c]) - (((i32::from(b[c]) - i32::from(a[c])) * w) >> 8);
        out[c] = v as u8;
    }
    out
}

#[cfg(test)]
mod blend_tests {
    use super::*;

    fn tex(w: u32, h: u32, px: [u8; 4]) -> Texture {
        Texture {
            width: w,
            height: h,
            rgba: px.iter().copied().cycle().take((w * h * 4) as usize).collect(),
        }
    }

    fn solid(w: u32, h: u32, px: [u8; 4]) -> Texture {
        tex(w, h, px)
    }

    /// 权重 = `SET+1`(官方 `0x43bad0` 的 `iVar6 + 1`),范围 [1, 256]。
    ///
    /// - `SET=0` ⇒ k=1:几乎全旧图,但**不是**逐位相等(1/256 偏向新图);
    /// - `SET=255` ⇒ k=256:逐位等于新图(真端点);
    /// - `SET>=256` ⇒ k=256:同 `SET=255`。
    #[test]
    fn lerp_weighted_fast_paths_match_general_formula_bitwise() {
        fn reference(from: [u8; 4], to: [u8; 4], weight: u32) -> [u8; 4] {
            if from[3] == 0 && to[3] == 0 {
                return [0, 0, 0, 0];
            }
            let wf = u32::from(from[3]) * (256 - weight);
            let wt = u32::from(to[3]) * weight;
            let den = wf + wt;
            if den == 0 {
                return [0, 0, 0, 0];
            }
            let half = den / 2;
            let mut out = [0u8; 4];
            for c in 0..3 {
                let num = u32::from(from[c]) * wf + u32::from(to[c]) * wt;
                out[c] = ((num + half) / den).min(255) as u8;
            }
            out[3] = ((den + 128) >> 8).min(255) as u8;
            out
        }
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..200_000 {
            let from = [next() as u8, next() as u8, next() as u8, next() as u8];
            let to = [next() as u8, next() as u8, next() as u8, next() as u8];
            let weight = 1 + (next() % 256) as u32;
            assert_eq!(
                lerp_weighted(from, to, weight),
                reference(from, to, weight),
                "from={from:?} to={to:?} weight={weight}"
            );
        }
    }

    #[test]
    fn blend_transition_endpoints_and_midpoint() {
        let from = tex(1, 1, [0, 0, 0, 255]);
        let to = tex(1, 1, [200, 100, 50, 255]);
        // SET=0 → k=1/256:200*1/256 = 0.78 → 四舍五入 1
        assert_eq!(
            blend_transition(&from, &to, 0).rgba,
            vec![1, 0, 0, 255],
            "k=1 时几乎全旧图但不为零(官方 `iVar6+1` 语义)"
        );
        assert_eq!(
            blend_transition(&from, &to, 255).rgba,
            vec![200, 100, 50, 255],
            "SET=255 → k=256 = 逐位新图"
        );
        assert_eq!(
            blend_transition(&from, &to, 400).rgba,
            vec![200, 100, 50, 255],
            "SET 超上限也钳到 k=256"
        );
        // SET=128 → k=129:200*129/256 = 100.78 → 101
        assert_eq!(
            blend_transition(&from, &to, 128).rgba,
            vec![101, 50, 25, 255],
            "中点四舍五入,不是截断"
        );
    }

    /// 画布取新图尺寸;旧图越界部分按透明(0)。
    ///
    /// `SET=0` ⇒ k=1:旧图 255 与「越界透明 0」按 1/256 混 ⇒ 254(四舍五入)。
    #[test]
    fn blend_transition_uses_to_size_and_zero_pads_from() {
        let from = tex(1, 1, [255, 255, 255, 255]);
        let to = tex(2, 1, [0, 0, 0, 0]);
        let out = blend_transition(&from, &to, 0);
        assert_eq!((out.width, out.height), (2, 1));
        assert_eq!(out.rgba.len(), 8);
        // 第 1 像素:from 不透明、to 越界按全透明加权 ⇒ **RGB 保持 255**,
        // 只有 alpha 按 255/256 略降。全透明的源不该拉低 RGB。
        assert_eq!(&out.rgba[0..4], &[255, 255, 255, 254]);
        assert_eq!(&out.rgba[4..8], &[0, 0, 0, 0]);
    }

    /// 「纯白全透明」的源不得把结果提亮。
    ///
    /// 回归:立绘缓冲里存在 `(255,255,255,0)`(`RECTPAINT2` 只写 alpha、
    /// 保留白色底图的 RGB;纹理池复用同样会带出)。逐通道直插会让这些像素
    /// 的 RGB 参与混合 ⇒ 淡出过程**越淡越亮**。按 alpha 加权后它们零贡献。
    #[test]
    fn blend_transition_ignores_white_transparent_pixels() {
        // from 是「纯白全透明」,to 是深色半透明。
        let from = tex(1, 1, [255, 255, 255, 0]);
        let to = tex(1, 1, [34, 2, 16, 26]);
        let out = blend_transition(&from, &to, 204);
        // 期望结果只由 to 决定(白像素 alpha=0,权重为 0)。
        assert_eq!(
            out.rgba,
            vec![34, 2, 16, 21],
            "全透明源的 RGB 不得参与混合(实际 {:?})",
            out.rgba
        );
        // 反向:to 全透明时,from 的 RGB 原样保留。
        let rev = blend_transition(&to, &from, 204);
        assert_eq!(rev.rgba, vec![34, 2, 16, 5], "to 全透明只降 alpha");
    }

    /// 参考实现 = **朴素全图逐像素**版(跨度优化的对照基线)。
    ///
    /// 公式必须与 [`blend_transition`] 完全一致(alpha 加权 + `SET+1` 权重),
    /// 否则这条对拍测的是两套不同语义。
    fn blend_reference(from: &Texture, to: &Texture, blend: i64) -> Texture {
        let f = (blend.clamp(0, 255) as u32) + 1;
        let (w, h) = (to.width, to.height);
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let d = (y * w as usize + x) * 4;
                let ti = if d + 4 <= to.rgba.len() { d } else { 0 };
                let fi = if x < from.width as usize && y < from.height as usize {
                    (y * from.width as usize + x) * 4
                } else {
                    usize::MAX
                };
                let mut px_to = [0u8; 4];
                let mut px_from = [0u8; 4];
                for c in 0..4 {
                    px_to[c] = to.rgba.get(ti + c).copied().unwrap_or(0);
                    px_from[c] = if fi == usize::MAX {
                        0
                    } else {
                        from.rgba.get(fi + c).copied().unwrap_or(0)
                    };
                }
                out[d..d + 4].copy_from_slice(&lerp_weighted(px_from, px_to, f));
            }
        }
        Texture {
            width: w,
            height: h,
            rgba: out,
        }
    }

    /// 跨度优化必须**逐位**等于旧公式:随机内容(含全零行/窄源/异尺寸)。
    #[test]
    fn blend_transition_span_optimization_is_bit_exact() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..64 {
            let tw = 1 + (next() % 37) as u32;
            let th = 1 + (next() % 29) as u32;
            let fw = 1 + (next() % 41) as u32;
            let fh = 1 + (next() % 33) as u32;
            let mut to = Texture {
                width: tw,
                height: th,
                rgba: vec![0; (tw * th * 4) as usize],
            };
            let mut from = Texture {
                width: fw,
                height: fh,
                rgba: vec![0; (fw * fh * 4) as usize],
            };
            for byte in to.rgba.iter_mut() {
                *byte = (next() % 256) as u8;
            }
            for byte in from.rgba.iter_mut() {
                *byte = (next() % 256) as u8;
            }
            // 每 3 例留一整行全零(覆盖「跳过整行」路径)。
            if case % 3 == 0 {
                let y = (next() % th as u64) as usize;
                for byte in &mut to.rgba[y * tw as usize * 4..(y + 1) * tw as usize * 4] {
                    *byte = 0;
                }
            }
            let blend = (next() % 257) as i64;
            assert_eq!(
                blend_transition(&from, &to, blend),
                blend_reference(&from, &to, blend),
                "case {case} (to {tw}x{th}, from {fw}x{fh}, blend {blend})"
            );
        }
    }

    /// `TRANSITION` 带落点:只写求交矩形,矩形外保留目标旧像素。
    #[test]
    fn blend_transition_into_overwrites_stale_buffer() {
        let mut seed = 0xfeed_faceu32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        let (w, h) = (37u32, 29u32);
        let mut from = Texture {
            width: w,
            height: h,
            rgba: vec![0; (w * h * 4) as usize],
        };
        let mut to = from.clone();
        for b in from.rgba.iter_mut() {
            *b = (next() % 256) as u8;
        }
        for b in to.rgba.iter_mut() {
            *b = (next() % 256) as u8;
        }
        for blend in [0i64, 64, 200, 255] {
            let want = blend_transition(&from, &to, blend);
            let mut stale = vec![0xAAu8; want.rgba.len()];
            blend_transition_into(&from, &to, blend, &mut stale);
            assert_eq!(stale, want.rgba, "blend {blend}");
        }
    }

    #[test]
    fn blend_transition_parallel_matches_reference() {
        // 输出 > 200_000 像素,命中 rayon 行并行路径。
        let mut seed = 0x0bad_f00d_cafe_babeu64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (w, h) = (640u32, 480u32);
        let mut from = Texture {
            width: w,
            height: h,
            rgba: vec![0; (w * h * 4) as usize],
        };
        let mut to = from.clone();
        for byte in from.rgba.iter_mut() {
            *byte = (next() % 256) as u8;
        }
        for byte in to.rgba.iter_mut() {
            *byte = (next() % 256) as u8;
        }
        for blend in [0i64, 1, 127, 128, 254, 255] {
            assert_eq!(
                blend_transition(&from, &to, blend),
                blend_reference(&from, &to, blend),
                "blend {blend}"
            );
        }
    }

    #[test]
    fn transition_into_writes_only_anchored_rect() {
        let base = solid(4, 4, [10, 20, 30, 255]);
        let from = solid(2, 2, [0, 0, 0, 255]);
        let to = solid(2, 2, [200, 100, 50, 255]);
        // SET=255 ⇒ k=256,矩形内逐位等于 to。
        let out = transition_into(base.clone(), &from, &to, 1, 1, 255);
        let px = |x: usize, y: usize| {
            let i = (y * 4 + x) * 4;
            &out.rgba[i..i + 4]
        };
        assert_eq!(px(1, 1), &[200, 100, 50, 255]);
        assert_eq!(px(2, 2), &[200, 100, 50, 255]);
        assert_eq!(px(0, 0), &[10, 20, 30, 255], "矩形外保持目标旧像素");
        assert_eq!(px(3, 3), &[10, 20, 30, 255]);
        // 负落点 + 越界:只写实际交集,源从 (-dx,-dy) 起。
        let out = transition_into(base.clone(), &from, &to, -1, -1, 255);
        let px = |x: usize, y: usize| {
            let i = (y * 4 + x) * 4;
            &out.rgba[i..i + 4]
        };
        assert_eq!(px(0, 0), &[200, 100, 50, 255], "源 (1,1) 落到目标 (0,0)");
        assert_eq!(px(3, 0), &[10, 20, 30, 255], "矩形外不动");
    }

    /// `TRANSITION2` 端点:`SET=0` 拷贝源 A,`SET>=255` 拷贝源 B。
    #[test]
    fn transition2_endpoints_copy_sources() {
        let base = solid(2, 2, [1, 2, 3, 4]);
        let from = solid(2, 2, [200, 0, 0, 255]);
        let to = solid(2, 2, [0, 100, 0, 128]);
        let mask = solid(2, 2, [0, 0, 0, 255]);
        let a = transition2_into(base.clone(), &from, &to, &mask, 0, 0, 0, 256);
        assert_eq!(&a.rgba[0..4], &[200, 0, 0, 255]);
        let b = transition2_into(base.clone(), &from, &to, &mask, 0, 0, 255, 256);
        assert_eq!(&b.rgba[0..4], &[0, 100, 0, 128]);
    }

    /// `TRANSITION2` 硬阈值(`SET2=256`):遮罩蓝通道 < SET 取源 B,
    /// 否则取源 A;`SET=128` 时阈值 128。
    #[test]
    fn transition2_hard_threshold_uses_mask_blue() {
        let base = solid(2, 1, [0, 0, 0, 0]);
        let from = solid(2, 1, [200, 0, 0, 255]);
        let to = solid(2, 1, [0, 100, 0, 255]);
        // RGBA 蓝通道:0 与 255。
        let mask = Texture {
            width: 2,
            height: 1,
            rgba: vec![0, 0, 0, 255, 0, 0, 255, 255],
        };
        let out = transition2_into(base.clone(), &from, &to, &mask, 0, 0, 128, 256);
        assert_eq!(&out.rgba[0..4], &[0, 100, 0, 255], "mask=0 → 源 B");
        assert_eq!(&out.rgba[4..8], &[200, 0, 0, 255], "mask=255 → 源 A");
    }

    /// `SET2=0` 退化为均匀混合:权重 `k+1` 与遮罩无关。
    #[test]
    fn transition2_zero_contrast_is_uniform_blend() {
        let a = [200u8, 0, 0, 255];
        let b = [0u8, 100, 0, 255];
        let table = transition2_weight_table(128, 0); // SET=128 ⇒ k=128
        assert_eq!(table[0], 129);
        assert_eq!(table[255], 129);
        let out = transition2_pixel(a, b, table[0]);
        // 129/256 偏向源 A。
        assert_eq!(out[0], 101);
        assert_eq!(out[1], 50);
    }

    /// 源 B/遮罩比源 A 窄时,源坐标越界必须按零,不能读到下一行。
    #[test]
    fn span_scanners_match_naive_scan() {
        fn naive_rgba(row: &[u8], width: usize) -> (usize, usize) {
            let width = width.min(row.len() / 4);
            let mut first = usize::MAX;
            let mut last = 0usize;
            for x in 0..width {
                if row[x * 4..x * 4 + 4].iter().any(|b| *b != 0) {
                    if first == usize::MAX {
                        first = x;
                    }
                    last = x;
                }
            }
            if first == usize::MAX {
                (usize::MAX, 0)
            } else {
                (first, last)
            }
        }
        fn naive_alpha(row: &[u8], width: usize) -> (usize, usize) {
            let width = width.min(row.len() / 4);
            let mut first = usize::MAX;
            let mut last = 0usize;
            for x in 0..width {
                if row[x * 4 + 3] != 0 {
                    if first == usize::MAX {
                        first = x;
                    }
                    last = x;
                }
            }
            if first == usize::MAX {
                (usize::MAX, 0)
            } else {
                (first, last)
            }
        }
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed
        };
        for width in 0..70usize {
            let mut row = vec![0u8; width * 4];
            for px in row.chunks_exact_mut(4) {
                if next() % 29 == 0 {
                    let v = (next() % 256) as u8;
                    px[(next() % 4) as usize] = v.max(1);
                }
            }
            assert_eq!(
                row_span_rgba(&row, width),
                naive_rgba(&row, width),
                "rgba width {width}"
            );
            assert_eq!(
                alpha_span(&row, width),
                naive_alpha(&row, width),
                "alpha width {width}"
            );
        }
    }

    #[test]
    fn transition2_pads_narrow_b_and_mask_with_zero() {
        let base = solid(2, 1, [9, 9, 9, 255]);
        let from = solid(3, 1, [100, 110, 120, 255]);
        // 宽 1、高 2:第二行是干扰行;源坐标 x=1 越界时必须取零。
        let to = Texture {
            width: 1,
            height: 2,
            rgba: vec![10, 20, 30, 255, 200, 250, 240, 255],
        };
        let mask = Texture {
            width: 1,
            height: 2,
            rgba: vec![0, 0, 255, 255, 0, 0, 255, 255],
        };
        // dx=-1 ⇒ 目标 x=0 对应源 x=1;B 宽 1 ⇒ 越界零。
        // SET=255 ⇒ 端点直拷源 B。
        let out = transition2_into(base, &from, &to, &mask, -1, 0, 255, 0);
        assert_eq!(&out.rgba[0..4], &[0, 0, 0, 0], "越界 B 取零,不能读第二行");
        assert_eq!(&out.rgba[4..8], &[0, 0, 0, 0], "源 x=2 同样越界");
    }
}

/// `VERTICAL=1`:垂直镜像(上下翻转),alpha 不变。
///
/// 与 `HORIZONTAL` 同为整层几何翻转,手册 `cg/cgact.html` 例 10/11 把两者
/// 并列(「垂直に反転」/「水平に反転」);语料 `es_Sprite.yst:8233/8240`
/// 在 `es.SP.DRAW.POST` 里成对出现(各自的 `IF[@POSTF_*]` 门控)。
pub fn apply_vertical(texture: &mut Texture) {
    let h = texture.height as usize;
    let w = texture.width as usize;
    if h < 2 || w == 0 {
        return;
    }
    let stride = w * 4;
    for y in 0..(h / 2) {
        let a = y * stride;
        let b = (h - 1 - y) * stride;
        for i in 0..stride {
            texture.rgba.swap(a + i, b + i);
        }
    }
}

#[cfg(test)]
mod flip_tests {
    use super::*;

    fn tex2x2() -> Texture {
        // 行 0: 红,绿 ; 行 1: 蓝,白
        Texture {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, /**/ 0, 255, 0, 255, /**/ 0, 0, 255, 255, /**/ 255, 255, 255, 128,
            ],
        }
    }

    /// `VERTICAL` = 上下翻转:行 0 与行 1 互换,列不变。
    #[test]
    fn vertical_swaps_rows_only() {
        let mut t = tex2x2();
        apply_vertical(&mut t);
        assert_eq!(&t.rgba[0..4], &[0, 0, 255, 255], "新行 0 = 原行 1 左");
        assert_eq!(&t.rgba[4..8], &[255, 255, 255, 128], "新行 0 = 原行 1 右");
        assert_eq!(&t.rgba[8..12], &[255, 0, 0, 255], "新行 1 = 原行 0 左");
        assert_eq!(&t.rgba[12..16], &[0, 255, 0, 255], "新行 1 = 原行 0 右");
    }

    /// `HORIZONTAL` = 左右翻转:列互换、行不变;且两次翻转回到原图。
    #[test]
    fn horizontal_swaps_columns_only_and_roundtrips() {
        let mut t = tex2x2();
        apply_horizontal(&mut t);
        assert_eq!(&t.rgba[0..4], &[0, 255, 0, 255], "新行 0 左 = 原行 0 右");
        assert_eq!(&t.rgba[8..12], &[255, 255, 255, 128], "新行 1 左 = 原行 1 右");
        apply_horizontal(&mut t);
        assert_eq!(t.rgba, tex2x2().rgba, "两次水平翻转应还原");
    }

    /// 三次垂直翻转应等于一次(奇偶性),且 alpha 不变。
    #[test]
    fn vertical_is_involution() {
        let mut t = tex2x2();
        apply_vertical(&mut t);
        apply_vertical(&mut t);
        assert_eq!(t.rgba, tex2x2().rgba, "两次垂直翻转应还原");
    }
}

#[cfg(test)]
mod extent_tests {
    use super::*;

    fn tex(w: u32, h: u32) -> Texture {
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x * 10) as u8, (y * 10) as u8, 7, 255]);
            }
        }
        Texture {
            width: w,
            height: h,
            rgba,
        }
    }

    fn px(t: &Texture, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * t.width + x) * 4) as usize;
        [t.rgba[i], t.rgba[i + 1], t.rgba[i + 2], t.rgba[i + 3]]
    }

    /// 手册例 21:`+10/-30`(右)、`+20/-40`(下)⇒ 宽 10+10-30=-10、
    /// 高 10+20-40=-10 ⇒ 非法(官方 `0x43c9da` 同样报错)。
    #[test]
    fn resize_follows_official_geometry() {
        let mut t = tex(10, 10);
        // newW = 10 + 5 + (-3) = 12; newH = 10 + 2 + (-1) = 11
        apply_resize(&mut t, 5, 2, -3, -1).unwrap();
        assert_eq!((t.width, t.height), (12, 11), "newW=srcW+X+X2");
        // 原图左上角贴到 (5,2):(0,0) 仍在透明补齐区
        assert_eq!(px(&t, 0, 0), [0, 0, 0, 0], "扩出的部分透明");
        assert_eq!(px(&t, 5, 2), [0, 0, 7, 255], "原图 (0,0) 落到 (X,Y)");
        assert_eq!(px(&t, 6, 3), [10, 10, 7, 255], "原图 (1,1)");
    }

    /// 负边距裁掉部分原图(左/上被切)。
    #[test]
    fn resize_negative_margin_crops() {
        let mut t = tex(10, 10);
        // newW = 10 - 4 + 0 = 6;newH = 10 - 3 + 0 = 7
        apply_resize(&mut t, -4, -3, 0, 0).unwrap();
        assert_eq!((t.width, t.height), (6, 7));
        // 原图 (4,3) 落到 (0,0)
        assert_eq!(px(&t, 0, 0), [40, 30, 7, 255]);
    }

    #[test]
    fn resize_rejects_non_positive_and_too_large() {
        let mut t = tex(10, 10);
        assert!(apply_resize(&mut t, -20, 0, 0, 0).is_err(), "newW<1 应报错");
        assert!(apply_resize(&mut t, 9000, 0, 0, 0).is_err(), "宽度超过 0x2000 应报错");
        // 失败不得改动原纹理。
        assert_eq!((t.width, t.height), (10, 10));
    }

    /// 手册例 22:`SET=15` 四边全裁,只裁 alpha 全 0 的行/列。
    #[test]
    fn trim_removes_fully_transparent_edges() {
        // 4x4,只有中心 2x2 不透明
        let mut t = Texture {
            width: 4,
            height: 4,
            rgba: vec![0; 4 * 4 * 4],
        };
        for y in 1..3 {
            for x in 1..3 {
                let i = ((y * 4 + x) * 4) as usize;
                t.rgba[i] = 9;
                t.rgba[i + 3] = 255;
            }
        }
        apply_trim(&mut t, 15);
        assert_eq!((t.width, t.height), (2, 2));
        assert_eq!(px(&t, 0, 0), [9, 0, 0, 255]);
    }

    /// 只裁指定方向:`SET=8` 只裁上边。
    #[test]
    fn trim_honours_direction_mask() {
        let mut t = Texture {
            width: 2,
            height: 3,
            rgba: vec![0; 2 * 3 * 4],
        };
        // 底两行不透明,顶行透明
        for y in 1..3 {
            for x in 0..2 {
                let i = ((y * 2 + x) * 4) as usize;
                t.rgba[i + 3] = 255;
            }
        }
        apply_trim(&mut t, 8);
        assert_eq!(t.height, 2, "只裁上边");
        assert_eq!(t.width, 2, "宽度不变");
    }

    /// `SET` 缺失时官方值槽为 0(0.495 `0x42c998..0x42c9b6`):
    /// 四边都不裁,尺寸与像素保持不变。
    #[test]
    fn trim_zero_mask_is_noop() {
        let mut t = Texture {
            width: 4,
            height: 4,
            rgba: vec![0; 4 * 4 * 4],
        };
        for y in 1..3 {
            for x in 1..3 {
                let i = ((y * 4 + x) * 4) as usize;
                t.rgba[i] = 9;
                t.rgba[i + 3] = 255;
            }
        }
        let before = t.rgba.clone();
        apply_trim(&mut t, 0);
        assert_eq!((t.width, t.height), (4, 4));
        assert_eq!(t.rgba, before);
    }

    /// 手册例 7:`SET=0xffff00` ⇒ 红 200%、绿 200%、蓝 0%。
    #[test]
    fn meido_scales_channels_by_half_byte_ratio() {
        let mut t = Texture {
            width: 1,
            height: 1,
            rgba: vec![100, 100, 100, 255],
        };
        apply_meido(&mut t, 0x00ff_ff00);
        // 0xFF/0x80 ≈ 1.992 ⇒ 100*255/128 = 199
        assert_eq!(px(&t, 0, 0), [199, 199, 0, 255], "蓝色增益 0 ⇒ 0");
    }

    /// 默认值 `0x808080` 必须等价于不变(语料 `@L.MD=0x808080` 用作「无效果」)。
    #[test]
    fn meido_default_gain_is_identity() {
        let mut t = tex(2, 2);
        let before = t.rgba.clone();
        apply_meido(&mut t, 0x0080_8080);
        assert_eq!(t.rgba, before);
    }
}
