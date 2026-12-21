//! 显示列表操作(`Op`):当前帧的可见层/组/过渡呈现投影。
//!
//! 命令时刻的像素动作由 [`crate::surface::SurfaceCommand`] /
//! `SurfaceStore` 执行;本枚举只承载呈现规划所需的三种操作。任何语义缺项
//! 都用 [`OpStatus::Unimplemented`] 显式标记,不允许后端猜公式或静默跳过。

use std::sync::Arc;

use crate::group::GroupDraw;
use crate::layer::Layer;
use crate::transition::TransitionDraw;

/// 一条呈现操作。
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// 普通纹理层。
    Layer(Arc<Layer>),
    /// 图层组的离屏合成结果作为一层绘制。
    Group(GroupDraw),
    /// 双纹理过渡。
    Transition(TransitionDraw),
}

impl Op {
    pub fn status(&self) -> OpStatus {
        match self {
            Self::Layer(l) => map_layer_status(l.status),
            Self::Group(g) => map_layer_status(g.layer.status),
            Self::Transition(t) => map_layer_status(t.layer.status),
        }
    }
}

fn map_layer_status(s: crate::layer::LayerStatus) -> OpStatus {
    match s {
        crate::layer::LayerStatus::Executable => OpStatus::Executable,
        crate::layer::LayerStatus::Unimplemented(why) => OpStatus::Unimplemented(why),
    }
}

/// 操作可执行性。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpStatus {
    /// 语义已取证,后端应执行。
    Executable,
    /// 语义缺项;后端必须跳过并保留诊断,不得近似。
    Unimplemented(&'static str),
}

/// 复制种类(手册 `cg/cgact.html`)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyKind {
    /// `COPY=1`:图像 + 属性。
    Copy,
    /// `COPY2=1`:仅图像。
    Copy2,
    /// `TEXCOPY`:纹理复制(参数表 slot 68)。
    TexCopy,
    /// `TEXSSCOPY`(slot 69)。
    TexSsCopy,
}

impl CopyKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Copy2 => "copy2",
            Self::TexCopy => "texcopy",
            Self::TexSsCopy => "texsscopy",
        }
    }
}

/// 复制区域(引擎 `X/Y/X2/Y2` 原值;`Full` = 未给区域)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyRegion {
    Full,
    /// 源纹理坐标矩形(含端点)。
    ///
    /// 未指定的字段 = **源整幅范围**,不是 0。证据:
    /// - 手册 `cg/cgact.html` 例 29/30 只给部分坐标时仍是整层截图;
    /// - ERIS 按钮切片 `CGACT[ID="BT.OFF.TMP" ID2=$off COPY2=1 X=0 X2=@sx-1]`
    ///   不带 `Y/Y2`,官方 title 按钮是整高切片(不是 1px 高);
    /// - `j2-micro-copy` 显式给全四个坐标,行为不变(EVID-T-11)。
    Partial {
        x: Option<i64>,
        y: Option<i64>,
        x2: Option<i64>,
        y2: Option<i64>,
    },
}

impl CopyRegion {
    /// 解析为源纹理上的闭区间 `(x0, y0, x1, y1)`。
    ///
    /// 缺省:x0/y0 = 0,x1 = 宽−1,y1 = 高−1。显式负值/越界由调用方裁剪。
    pub fn resolve(&self, width: u32, height: u32) -> (i64, i64, i64, i64) {
        match *self {
            CopyRegion::Full => (
                0,
                0,
                i64::from(width).saturating_sub(1),
                i64::from(height).saturating_sub(1),
            ),
            CopyRegion::Partial { x, y, x2, y2 } => (
                x.unwrap_or(0),
                y.unwrap_or(0),
                x2.unwrap_or_else(|| i64::from(width).saturating_sub(1)),
                y2.unwrap_or_else(|| i64::from(height).saturating_sub(1)),
            ),
        }
    }
}

/// `CGACT` 图像加工种类(当前命令时刻表面动作的分类)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageAction {
    RectPaint,
    RectPaint2,
    RectPaint3,
    Text,
    SizeNearest,
    SizeBilinear,
    Rotation,
    Resize,
    Trim,
    Merge,
    Merge2,
    /// `REVERSE=1`:RGB 逐通道取反(`255-x`),alpha 不变。
    Reverse,
    /// `HORIZONTAL=1`:水平镜像。
    Horizontal,
    /// `VERTICAL=1`:垂直镜像(上下翻转),alpha 不变。
    Vertical,
    Other(&'static str),
}

impl ImageAction {
    pub fn name(&self) -> &str {
        match self {
            Self::RectPaint => "rectpaint",
            Self::RectPaint2 => "rectpaint2",
            Self::RectPaint3 => "rectpaint3",
            Self::Text => "text",
            Self::SizeNearest => "size",
            Self::SizeBilinear => "size2",
            Self::Rotation => "rotation",
            Self::Resize => "resize",
            Self::Trim => "trim",
            Self::Merge => "merge",
            Self::Merge2 => "merge2",
            Self::Reverse => "reverse",
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
            Self::Other(s) => s,
        }
    }

    /// 缩放族:`SIZE`/`SIZE2` 与 `SIZE3`/`SIZE4`/`SIZE5`。
    pub fn is_scale(&self) -> bool {
        matches!(
            self,
            Self::SizeNearest | Self::SizeBilinear | Self::Other("size3" | "size4" | "size5")
        )
    }

    /// `RESIZE`:改层尺寸、像素不重采样(手册例 21)。
    pub fn is_resize(&self) -> bool {
        matches!(self, Self::Resize)
    }

    /// `TRIM`:裁掉完全透明边缘(手册例 22)。
    pub fn is_trim(&self) -> bool {
        matches!(self, Self::Trim)
    }

    /// `MEIDO`:逐通道明度缩放(手册例 7)。
    pub fn is_meido(&self) -> bool {
        matches!(self, Self::Other("meido"))
    }

    /// 纯颜色滤镜(`MEIDO`/`SAIDO`/`AKARUSA`/`MONO`/`SEPIA`)。
    #[must_use]
    pub fn is_color_filter(&self) -> bool {
        matches!(
            self,
            Self::Other("meido" | "saido" | "akarusa" | "mono" | "sepia")
        )
    }

    /// 逐层原地滤镜族(手册例 5..17 + 无页同族键)。
    pub fn is_in_place_filter(&self) -> bool {
        if matches!(self, Self::Rotation | Self::Resize | Self::Trim) {
            return true;
        }
        matches!(
            self,
            Self::Other(
                "meido"
                    | "saido"
                    | "akarusa"
                    | "mono"
                    | "sepia"
                    | "mosaic"
                    | "blur"
                    | "blur2"
                    | "blur3"
                    | "blur4"
                    | "blur5"
                    | "blur6"
                    | "diffusion"
                    | "whirlpool"
                    | "raster"
                    | "raster1"
                    | "raster2"
                    | "raster3"
                    | "rotation2"
            )
        )
    }

    /// 两图层合成族(`ID` 上层、`ID2` 下层、结果写 `ID2`)。
    pub fn is_layer_composite(&self) -> bool {
        matches!(
            self,
            Self::Merge | Self::Merge2 | Self::Other("xor" | "and" | "mask_alpha")
        )
    }

    /// 改变层尺寸的动作。
    pub fn changes_extent(&self) -> bool {
        self.is_resize() || self.is_trim()
    }

    /// 该动作是否读取 `ID` 源层的像素(只有 RECTPAINT 族不读源)。
    #[must_use]
    pub fn reads_source_pixels(&self) -> bool {
        !matches!(
            self,
            Self::RectPaint | Self::RectPaint2 | Self::RectPaint3
        )
    }

    /// 走双线性(或更高画质)重采样。
    pub fn is_bilinear_scale(&self) -> bool {
        matches!(
            self,
            Self::SizeBilinear | Self::Other("size3" | "size4" | "size5")
        )
    }
}
