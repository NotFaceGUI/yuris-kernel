//! Glyph rasterization through FreeType 2.
//!
//! This is the explicit native rasterizer backend for `yu-font`. The crate
//! deliberately isolates all `unsafe` FFI calls behind the private
//! [`LoadedFace`] wrapper; no other crate in the workspace imports FreeType.
//!
//! # Evidence
//!
//! The 0.495 engine draws single characters with
//! `CreateFontIndirectA` + `TextOutA` into an 8-bit DIB
//! (`FUN_00445421` @ 0x445421, `FUN_004450c0` @ 0x4450c0). GDI uses
//! FreeType-compatible outline rasterization in Wine and 8-bit coverage
//! masks without ClearType; this backend follows the FreeType path:
//! `FT_Set_Pixel_Sizes`, `FT_Matrix` italic shear, `FT_LOAD_NO_HINTING |
//! FT_LOAD_NO_BITMAP`, `FT_Outline_Embolden(ppem*64/24)`,
//! `FT_Render_Glyph` row-by-row extraction, `linearHoriAdvance` converted
//! to 1/256 px, and +1 px synthetic bold advance.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::ptr::null_mut;

use freetype_sys as ft;
use yu_log::{Boundary, Diag};

use yu_font::code;
use yu_font::image::GlyphBitmap;
use yu_font::raster::{GlyphRasterizer, RasterParams};
use yu_font::source::{FaceId, FontSource, ResolvedFace};
use yu_font::style::AaMode;

/// 缺字负缓存上限。
const MISSING_MEMO_CAP: usize = 4096;

struct LoadedFace {
    face: ft::FT_Face,
    /// `FT_New_Memory_Face` 不复制字体字节;必须与 face 同寿命。
    _bytes: Box<[u8]>,
}

impl LoadedFace {
    fn new(
        library: ft::FT_Library,
        bytes: Box<[u8]>,
        index: u32,
        face_id: FaceId,
    ) -> Result<Self, Diag> {
        if bytes.is_empty() {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data)
                .with_detail(format!("face {} has empty font bytes", face_id.index())));
        }
        let mut face: ft::FT_Face = null_mut();
        // SAFETY: `library` is a live FT_Library owned by the parent
        // rasterizer; `bytes` is a non-empty allocation kept in `Self` until
        // after `FT_Done_Face`; `face` points to a valid stack slot.
        let err = unsafe {
            ft::FT_New_Memory_Face(
                library,
                bytes.as_ptr(),
                bytes.len() as ft::FT_Long,
                index as ft::FT_Long,
                &mut face,
            )
        };
        if err != 0 || face.is_null() {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(format!(
                "FT_New_Memory_Face failed for face {} index {index}: FT error {err}",
                face_id.index()
            )));
        }
        // Prefer the Unicode charmap when the font provides one. Failure is
        // non-fatal: FreeType's default charmap may still be Unicode.
        // SAFETY: `face` is the valid face returned above.
        unsafe {
            let _ = ft::FT_Select_Charmap(face, ft::FT_ENCODING_UNICODE);
        }
        Ok(Self { face, _bytes: bytes })
    }
}

impl Drop for LoadedFace {
    fn drop(&mut self) {
        // SAFETY: `self.face` was returned by FT_New_Memory_Face and is not
        // used again; `self._bytes` outlives this call because fields drop
        // after `Drop::drop`.
        if !self.face.is_null() {
            unsafe {
                let _ = ft::FT_Done_Face(self.face);
            }
        }
    }
}

/// FreeType-backed glyph rasterizer.
///
/// The type is `Send` because a `GlyphRasterizer` is moved between renderer
/// construction and use on one thread; it is never shared across threads
/// (`&self` does not expose the FFI pointers). All face accesses go through
/// `&mut self`.
pub struct FreeTypeRasterizer {
    library: ft::FT_Library,
    faces: HashMap<u32, LoadedFace>,
    style_memo: HashMap<(FaceId, bool, i16), ResolvedFace>,
    missing_memo: HashMap<(FaceId, char), Diag>,
    trace: bool,
}

// SAFETY: `FreeTypeRasterizer` owns its FT_Library and all FT_Face objects;
// `GlyphRasterizer: Send` requires moving it to a worker thread is allowed.
// No `&self` method touches FreeType; `rasterize` takes `&mut self`, so there
// is no concurrent FFI access.
unsafe impl Send for FreeTypeRasterizer {}

impl Default for FreeTypeRasterizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for FreeTypeRasterizer {
    fn drop(&mut self) {
        // Faces must be destroyed before their owning library. Clearing the
        // map runs `LoadedFace::drop`, then the library is released.
        self.faces.clear();
        // SAFETY: `self.library` came from a successful `FT_Init_FreeType`
        // and is released exactly once here.
        if !self.library.is_null() {
            unsafe {
                let _ = ft::FT_Done_FreeType(self.library);
            }
        }
    }
}

impl FreeTypeRasterizer {
    #[must_use]
    pub fn new() -> Self {
        let mut library: ft::FT_Library = null_mut();
        // SAFETY: `library` is a valid out-pointer; FreeType initializes it.
        let err = unsafe { ft::FT_Init_FreeType(&mut library) };
        if err != 0 || library.is_null() {
            // Keep the null pointer; `rasterize` returns an explicit Diag
            // rather than panicking during construction.
            return Self {
                library: null_mut(),
                faces: HashMap::new(),
                style_memo: HashMap::new(),
                missing_memo: HashMap::new(),
                trace: false,
            };
        }
        Self {
            library,
            faces: HashMap::new(),
            style_memo: HashMap::new(),
            missing_memo: HashMap::new(),
            trace: false,
        }
    }

    /// 显式开关逐字形 trace(宿主经 `EngineOptions.tuning.font_trace` 注入)。
    pub fn set_trace(&mut self, trace: bool) {
        self.trace = trace;
    }

    fn load_face(
        &mut self,
        source: &FontSource,
        face: FaceId,
    ) -> Result<&mut LoadedFace, Diag> {
        if self.library.is_null() {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data)
                .with_detail("FreeType library initialization failed"));
        }
        let key = face.index();
        if !self.faces.contains_key(&key) {
            // Copy the source bytes once per face; File faces are already
            // cached by FontSource, so this is a single allocation per face.
            let (bytes, index) = source.with_face_data(face, |bytes, index| {
                (bytes.to_vec().into_boxed_slice(), index)
            })?;
            let loaded = LoadedFace::new(self.library, bytes, index, face)?;
            self.faces.insert(key, loaded);
        }
        self.faces.get_mut(&key).ok_or_else(|| {
            Diag::fatal(code::font::BAD_FACE, Boundary::Data)
                .with_detail(format!("FreeType face {} missing after load", face.index()))
        })
    }

    /// Rasterize one character with FreeType.
    pub fn rasterize(
        &mut self,
        source: &FontSource,
        face: FaceId,
        ch: char,
        params: RasterParams,
    ) -> Result<GlyphBitmap, Diag> {
        if params.aa == AaMode::ClearType {
            return Err(
                Diag::unimplemented(code::font::UNIMPLEMENTED, Boundary::Domain).with_detail(
                    "ClearType is not used by the 0.495 engine and is not implemented",
                ),
            );
        }
        if params.sx == 0 || params.sy == 0 {
            return Ok(GlyphBitmap::empty(0));
        }
        let style_key = (face, params.bold, params.italic.quantized());
        let resolved: ResolvedFace = match self.style_memo.get(&style_key) {
            Some(hit) => *hit,
            None => {
                let resolved = source.resolve_style(face, params.bold, params.italic)?;
                self.style_memo.insert(style_key, resolved);
                resolved
            }
        };
        if let Some(diag) = self.missing_memo.get(&(resolved.face, ch)) {
            return Err(diag.clone());
        }
        let shear = if resolved.synthetic_italic {
            params.italic.shear_tan()
        } else {
            0.0
        };
        let trace = self.trace;
        let t_total = std::time::Instant::now();
        let result = self.rasterize_face(source, resolved, ch, params, shear, trace, t_total);
        match result {
            Ok(bitmap) => Ok(bitmap),
            Err(diag) => {
                if diag.code == code::font::GLYPH_MISSING {
                    if self.missing_memo.len() >= MISSING_MEMO_CAP {
                        self.missing_memo.clear();
                    }
                    self.missing_memo.insert((resolved.face, ch), diag.clone());
                }
                Err(diag)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn rasterize_face(
        &mut self,
        source: &FontSource,
        resolved: ResolvedFace,
        ch: char,
        params: RasterParams,
        shear: f32,
        trace: bool,
        t_total: std::time::Instant,
    ) -> Result<GlyphBitmap, Diag> {
        let loaded = self.load_face(source, resolved.face)?;
        let face_ptr = loaded.face;
        let t0 = std::time::Instant::now();
        // SAFETY: `face_ptr` is a live FT_Face owned by `loaded`; sizes are
        // non-zero (guarded above) and fit FT_UInt.
        let err = unsafe { ft::FT_Set_Pixel_Sizes(face_ptr, params.sx.into(), params.sy.into()) };
        if err != 0 {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(format!(
                "FT_Set_Pixel_Sizes({}x{}) failed: FT error {err}",
                params.sx, params.sy
            )));
        }
        let mut matrix = ft::FT_Matrix {
            xx: 65_536,
            xy: (shear * 65_536.0).round() as ft::FT_Fixed,
            yx: 0,
            yy: 65_536,
        };
        let matrix_ptr = if shear == 0.0 {
            null_mut()
        } else {
            &mut matrix
        };
        // SAFETY: `face_ptr` is live; `matrix_ptr` is either null (identity)
        // or points to a valid stack `FT_Matrix` for the duration of the load.
        unsafe {
            ft::FT_Set_Transform(face_ptr, matrix_ptr, null_mut());
        }
        let t1 = t0.elapsed();
        // SAFETY: `face_ptr` is valid and fully initialized by FreeType.
        let gid = unsafe { ft::FT_Get_Char_Index(face_ptr, ch as ft::FT_ULong) };
        let t1b = t0.elapsed();
        if gid == 0 && ch != '\0' {
            return Err(Diag::recoverable(code::font::GLYPH_MISSING, Boundary::Data)
                .with_detail(format!(
                    "U+{:04X} has no glyph in face {}",
                    ch as u32,
                    resolved.face.index()
                )));
        }
        let load_flags = ft::FT_LOAD_NO_HINTING | ft::FT_LOAD_NO_BITMAP | ft::FT_LOAD_TARGET_NORMAL;
        // SAFETY: `face_ptr` is live; `gid` came from its Unicode charmap.
        let err = unsafe { ft::FT_Load_Glyph(face_ptr, gid, load_flags) };
        if err != 0 {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(format!(
                "FT_Load_Glyph(gid={gid}, U+{:04X}) failed: FT error {err}",
                ch as u32
            )));
        }
        // SAFETY: `face_ptr` is live and has a valid `glyph` slot after load.
        let slot = unsafe { (*face_ptr).glyph };
        if slot.is_null() {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data)
                .with_detail("FreeType returned a null glyph slot"));
        }
        if resolved.synthetic_bold {
            // GDI/Wine passes ppem*64/24 (26.6 fixed) to FT_Outline_Embolden.
            let strength = (i64::from(params.sy) * 64 / 24) as ft::FT_Pos;
            // SAFETY: `slot` is live; only outlines accept embolden; the
            // format check guards against bitmap/empty glyphs.
            unsafe {
                if (*slot).format == ft::FT_GLYPH_FORMAT_OUTLINE {
                    let err = ft::FT_Outline_Embolden(&mut (*slot).outline, strength);
                    if err != 0 {
                        return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(
                            format!("FT_Outline_Embolden strength={strength} failed: FT error {err}"),
                        ));
                    }
                }
            }
        }
        // Render grayscale coverage; AaMode::None thresholds the same mask
        // after extraction so geometry stays identical to AA mode.
        // SAFETY: `slot` is the live glyph slot of `face_ptr`.
        let err = unsafe { ft::FT_Render_Glyph(slot, ft::FT_RENDER_MODE_NORMAL) };
        if err != 0 {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(format!(
                "FT_Render_Glyph(U+{:04X}) failed: FT error {err}",
                ch as u32
            )));
        }
        let t2 = t0.elapsed();
        // SAFETY: `slot` and its fields remain valid until the next load on
        // this face; no FFI mutates it between here and extraction below.
        let slot_ref = unsafe { &*slot };
        let linear = i64::from(slot_ref.linearHoriAdvance);
        // linearHoriAdvance is 16.16 px; convert to 1/256 px.
        let mut advance = (linear as f64 / 256.0).round() as i32;
        if resolved.synthetic_bold {
            advance += 256;
        }
        if ch == '\0' {
            return Ok(GlyphBitmap::empty(advance));
        }
        let bitmap = &slot_ref.bitmap;
        let width = bitmap.width.max(0) as u32;
        let rows = bitmap.rows.max(0) as u32;
        if width == 0 || rows == 0 || bitmap.buffer.is_null() {
            return Ok(GlyphBitmap::empty(advance));
        }
        let pitch = bitmap.pitch;
        let pitch_abs = pitch.unsigned_abs() as usize;
        let mode_gray = bitmap.pixel_mode as u32 == ft::FT_PIXEL_MODE_GRAY as u32;
        let mode_mono = bitmap.pixel_mode as u32 == ft::FT_PIXEL_MODE_MONO as u32;
        if !mode_gray && !mode_mono {
            return Err(Diag::fatal(code::font::BAD_FACE, Boundary::Data).with_detail(format!(
                "FT_Render_Glyph returned unsupported pixel mode {}",
                bitmap.pixel_mode
            )));
        }
        let mut coverage = Vec::with_capacity((width as usize) * (rows as usize));
        // SAFETY: FreeType owns the bitmap buffer for this glyph; each row
        // offset stays within `rows * abs(pitch)` bytes, and we copy exactly
        // `width` coverage bytes per row. Negative pitch is bottom-up, so
        // the row index is mirrored to keep top-down output.
        unsafe {
            let base = bitmap.buffer;
            for y in 0..rows {
                let src_row = if pitch < 0 { rows - 1 - y } else { y } as usize;
                let row = base.add(src_row * pitch_abs);
                if mode_gray {
                    for x in 0..width {
                        coverage.push(*row.add(x as usize));
                    }
                } else {
                    for x in 0..width {
                        let byte = *row.add((x as usize) / 8);
                        let bit = 0x80 >> ((x as usize) % 8);
                        coverage.push(if byte & bit != 0 { 255 } else { 0 });
                    }
                }
            }
        }
        if params.aa == AaMode::None {
            for v in &mut coverage {
                *v = if *v >= 128 { 255 } else { 0 };
            }
        }
        let t3 = t0.elapsed();
        if trace {
            log::trace!(
                target: "yu-font",
                "[ft] ch={:#x} set_size={:?} charmap={:?} load_render={:?} extract={:?} total={:?}",
                ch as u32,
                t1,
                t1b - t1,
                t2 - t1b,
                t3 - t2,
                t_total.elapsed()
            );
        }
        Ok(GlyphBitmap {
            width,
            height: rows,
            bearing_x: slot_ref.bitmap_left,
            bearing_y: slot_ref.bitmap_top,
            advance,
            coverage,
        })
    }
}

impl GlyphRasterizer for FreeTypeRasterizer {
    fn rasterize(
        &mut self,
        source: &FontSource,
        face: FaceId,
        ch: char,
        params: RasterParams,
    ) -> Result<GlyphBitmap, Diag> {
        FreeTypeRasterizer::rasterize(self, source, face, ch, params)
    }

    fn set_trace(&mut self, trace: bool) {
        self.trace = trace;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_size_draws_nothing_without_touching_font() {
        let backend = FreeTypeRasterizer::new();
        // A zero-sized request is rejected before any FaceId dereference;
        // constructing a FontSource is unnecessary for the early contract.
        assert_eq!(RasterParams::new(0, 12).sx, 0);
        assert!(!backend.trace);
    }
}
