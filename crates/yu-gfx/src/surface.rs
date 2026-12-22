//! 表面模型:纯语义类型(无 GPU 类型)。
//!
//! 官方 0.495(报告 §2.0):每层一张 CPU BGRA8 表面 `+0x90`;`CG`/`CGACT`/
//! `CGEND` 在命令处理体内同步读写;没有帧命令日志/回放/前缀/COW 命令 DTO。
//! 本模块只保留直接表面操作共享的语义参数与只读投影类型;命令由
//! [`GfxState`](crate::GfxState) 在命令处理体里直接调用 [`SurfaceStore`]
//! (crate::surface_store::SurfaceStore) 的具体方法。

use crate::layer::{ImageFormat, LayerId, SizeU32};

/// `CG[FILE=""]` 的 1×1 表面:官方 `0x40c748` 把 alpha=0 归一化后的
/// 透明灰(BGRA `80 80 80 00`,RGBA 通道同为 `[0x80,0x80,0x80,0x00]`)。
pub const TRANSPARENT_GRAY_RGBA: [u8; 4] = [0x80, 0x80, 0x80, 0x00];

/// 性能探针类别下标(与 [`SURFACE_KIND_NAMES`](crate::SURFACE_KIND_NAMES) 一一对应)。
pub mod kind {
    pub const CREATE: usize = 0;
    pub const RESET_BASE: usize = 1;
    pub const DESTROY: usize = 2;
    pub const COPY: usize = 3;
    pub const IMAGE: usize = 4;
    pub const TEXT: usize = 5;
    pub const TEXT_GLYPH: usize = 6;
    pub const CLEAR: usize = 7;
    pub const SWAP: usize = 8;
    pub const LOAD: usize = 9;
}

/// 表面版本号(单调;每个改变像素的命令产生新版本或原地版本号)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SurfaceVersionId(pub u64);

/// 表面基准来源。
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceBase {
    Asset {
        key: Vec<u8>,
        format: ImageFormat,
    },
    Movie {
        asset: Vec<u8>,
        frame: u32,
    },
    Solid {
        fill: Option<[u8; 4]>,
        size: Option<SizeU32>,
    },
    Empty,
    Screen,
}

/// 表面读源(GFX 语义键;不含 GPU 句柄)。
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceSource {
    Layer(LayerId),
    Group(LayerId),
    Screen(LayerId),
    Snapshot(u64),
    Base(SurfaceBase),
    /// 屏幕根画布 `:/W0/` 的当前合成版本(G1:命令时刻/更新阶段语义)。
    Root,
}

/// 图像加工参数(命令时刻直接传给表面存储)。
#[derive(Clone, Debug, PartialEq)]
pub struct ImageParams {
    pub set: Option<i64>,
    pub set2: Option<i64>,
    pub sx: Option<f64>,
    pub sy: Option<f64>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    /// 命令时刻上层层不透明度(`0..=256`,`MERGE`/`MERGE2` 用)。
    pub source_alpha: i16,
    /// 命令时刻下层层不透明度(`0..=256`,仅 `MERGE2` 用)。
    pub target_alpha: i16,
    /// 命令时刻源层 `[+0x86]`(模糊族 `BLUR6` 用)。
    pub alpha_aware: bool,
    /// 可执行性(未取证/参数缺失项只记录诊断,不改表面)。
    pub executable: bool,
    /// 不可执行原因(与诊断/旧 `OpStatus` 对齐;可执行时 `None`)。
    pub reject_reason: Option<&'static str>,
}

impl Default for ImageParams {
    fn default() -> Self {
        Self {
            set: None,
            set2: None,
            sx: None,
            sy: None,
            x: None,
            y: None,
            x2: None,
            y2: None,
            source_alpha: 256,
            target_alpha: 256,
            alpha_aware: false,
            executable: true,
            reject_reason: None,
        }
    }
}

/// 只读表面视图(查询/诊断用投影;不携带命令队列语义)。
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceView {
    pub layer: LayerId,
    pub version: SurfaceVersionId,
    pub meta: SurfaceMeta,
}

/// `YMV` 影片帧注入表面资产时使用的内部 key 前缀。
pub fn movie_surface_key(asset: &[u8]) -> Vec<u8> {
    let mut key = b"\0movie_surface/".to_vec();
    key.extend_from_slice(asset);
    key
}

/// 表面元数据(从层/快照继承;`MFILE`/`ONMOUSE`/`SAVE` 派生链依赖)。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceMeta {
    pub width: u32,
    pub height: u32,
    /// 源资产键(`CGINFO[MFILE]`/ONMOUSE 回源)。
    pub file: Option<Vec<u8>>,
    pub region: Option<(i64, i64, i64, i64)>,
    pub origin: (i64, i64),
    pub source_chain: Vec<u64>,
    pub display_size: Option<SizeU32>,
    /// 未加工的 `CG[FILE=""]` 1×1 透明灰空白面(像素运算读透明灰,
    /// 直接绘制/过渡取样按手册走黑;一旦有加工/文本/复制/清面即清)。
    pub blank: bool,
}

/// 命令 ack(成功时为分配的版本)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceAck {
    pub version: SurfaceVersionId,
}

/// 像素读回/表面像素(RGBA8,行优先)。
///
/// 与 [`crate::Texture`] 是同一像素缓冲模型(旧实现两份同形结构重复定义);
/// 统一为同一类型的别名,读回/资产/表面之间不再做字段级转换。
pub use crate::texture::Texture as PixelSurface;
