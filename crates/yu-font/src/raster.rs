//! 字形栅格化端口(核心无关后端)。
//!
//! `yu-font` 核心不依赖具体光栅库:后端由独立 crate
//! (`yu-font-freetype`)在编译期显式选择并注入 [`GlyphRasterizer`] 实现;
//! 禁止运行时自动切换/回退。

use yu_log::{Boundary, Diag};

use crate::code;
use crate::image::GlyphBitmap;
use crate::source::FontSource;
use crate::style::{AaMode, Italic};

/// 输入影响基础覆盖率的参数。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterParams {
    pub sx: u16,
    pub sy: u16,
    pub bold: bool,
    pub italic: Italic,
    pub aa: AaMode,
}

impl RasterParams {
    #[must_use]
    pub fn new(sx: u16, sy: u16) -> Self {
        Self {
            sx,
            sy,
            bold: false,
            italic: Italic::None,
            aa: AaMode::Grayscale,
        }
    }
}

/// 字形光栅后端端口(编译期显式注入;无运行时 fallback)。
pub trait GlyphRasterizer: Send {
    fn rasterize(
        &mut self,
        source: &FontSource,
        face: crate::source::FaceId,
        ch: char,
        params: RasterParams,
    ) -> Result<GlyphBitmap, Diag>;

    fn set_trace(&mut self, _trace: bool) {}

    /// 默认空栅格器(测试/占位;不支持 ClearType 的统一校验走这里)。
    fn validate_params(params: RasterParams) -> Result<(), Diag>
    where
        Self: Sized,
    {
        if params.aa == AaMode::ClearType {
            return Err(Diag::unimplemented(
                code::font::UNIMPLEMENTED,
                Boundary::Domain,
            )
            .with_detail("ClearType is not used by the 0.495 engine and is not implemented"));
        }
        Ok(())
    }
}
