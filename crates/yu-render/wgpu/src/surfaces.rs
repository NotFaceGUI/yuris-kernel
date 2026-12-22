//! 呈现期图层表面视图与统计。
//!
//! 命令时刻像素由 `SurfaceStore` 执行并保存为不可变版本;`plan_surfaces`
//! 按 `(layer, version)` 把图层当前版本上传为 GPU 纹理,再在 [`Contents`]
//! 中提供规划器所需的采样视图。本模块不再保存跨帧的命令前缀或重放状态。
//!
//! 不变量:
//! 1. 内容纹理只引用当前命令时刻表面版本,版本变化才重新上传。
//! 2. `TexRef` 为引用计数句柄,克隆共享同一张 GPU 纹理。
//! 3. [`SurfaceStats`] 只统计呈现期资源;所有计数在 `begin_frame` 清零。

use std::ops::{Deref, DerefMut};
use std::rc::Rc;

use rustc_hash::FxHashMap;
use yu_gfx::{LayerId, TextureRef};

/// 一张可采样/可渲染的纹理句柄。`wgpu::Texture`/`TextureView` 内部是
/// 引用计数句柄,克隆只 bump 一次计数。
#[derive(Clone)]
pub struct TexRef {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
}

impl TexRef {
    pub fn from_target(target: &crate::textures::RenderTarget) -> Self {
        Self {
            id: target.id,
            width: target.width,
            height: target.height,
            texture: target.texture.clone(),
            view: target.view.clone(),
        }
    }

    pub fn bytes(&self) -> usize {
        (self.width as usize) * (self.height as usize) * 4
    }
}

/// 一层的当前像素视图。
///
/// `tex` + `uv` 是采样窗口;逻辑像素网格为 `width × height`。当前命令
/// 时刻表面路径的像素已在 `SurfaceStore` 中完成尺寸/重采样,上传后通常
/// 为恒等视图。
#[derive(Clone)]
pub struct Content {
    pub tex: Rc<TexRef>,
    /// 采样窗口(归一化,闭区间换算:宽 `x1-x0+1`)。
    pub uv: [f32; 4],
    /// 逻辑像素网格(显示尺寸;恒等时 = tex 尺寸)。
    pub width: u32,
    pub height: u32,
    /// `SIZE` 族最近一次指定的滤波提示。
    pub bilinear: bool,
    /// 显式显示尺寸(浮点;`None` = 用层声明尺寸)。
    pub display: Option<(f64, f64)>,
    /// 内容身份:表面版本变化时不同。
    pub hash: u64,
}

impl Content {
    pub fn identity(tex: Rc<TexRef>, hash: u64) -> Self {
        let (width, height) = (tex.width, tex.height);
        Self {
            tex,
            uv: [0.0, 0.0, 1.0, 1.0],
            width,
            height,
            bilinear: false,
            display: None,
            hash,
        }
    }

    /// 采样窗口是否已经是恒等(像素网格 = 纹理尺寸,UV 全幅)。
    pub fn is_identity(&self) -> bool {
        self.uv == [0.0, 0.0, 1.0, 1.0]
            && self.width == self.tex.width
            && self.height == self.tex.height
    }
}

/// 一帧的图层内容视图(`LayerId → Content`)。
///
/// `bases` 记录每份内容对应的命令时刻基面(`TextureRef`),用于防止同名
/// 层被 `CG[FILE]` 复用后旧内容被当作新层像素。
#[derive(Clone, Default)]
pub(crate) struct Contents {
    map: FxHashMap<LayerId, Content>,
    bases: FxHashMap<LayerId, TextureRef>,
}

impl Contents {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录内容对应的命令时刻基面。
    pub fn set_base(&mut self, id: &LayerId, base: TextureRef) {
        self.bases.insert(id.clone(), base);
    }

    /// 移除某层的内容与基底记录。
    pub fn remove(&mut self, id: &LayerId) {
        self.map.remove(id);
        self.bases.remove(id);
    }

    /// 当前内容是否属于 `base` 这条基面。没有记录时按兼容口径视为匹配。
    pub fn base_matches(&self, id: &LayerId, base: Option<&TextureRef>) -> bool {
        match base {
            Some(base) => self.bases.get(id).is_none_or(|known| known == base),
            None => true,
        }
    }

    /// 活层合成用的内容视图:基面必须就是该层当前纹理。
    pub fn for_layer(&self, id: &LayerId, texture: &TextureRef) -> Option<&Content> {
        if !self.base_matches(id, Some(texture)) {
            return None;
        }
        self.map.get(id)
    }
}

impl Deref for Contents {
    type Target = FxHashMap<LayerId, Content>;

    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

impl DerefMut for Contents {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.map
    }
}

/// 渲染表面统计(诊断/日志)。
///
/// 字段保持稳定供宿主日志与资源快照使用;命令时刻像素统计由
/// `SurfaceSession`/`SurfaceStore` 产生,呈现期只记录实际上传的图层表面。
#[derive(Clone, Copy, Debug, Default)]
pub struct SurfaceStats {
    /// 本帧新建的层表面纹理数。
    pub created: u64,
    /// 本帧复用的纹理数。
    pub reused: u64,
    /// 本帧释放的纹理数。
    pub released: u64,
    /// 同源同区域结果去重次数。
    pub snapshot_deduped: u64,
    /// 延迟物化的快照数。
    pub snapshots_deferred: u64,
    /// 被整层覆盖且无读者的写跳过数。
    pub dead_writes: u64,
    /// 过渡因源相同或 SET=255 直接别名次数。
    pub transitions_elided: u64,
    /// 表面像素 pass 数。
    pub surface_passes: u64,
    /// MERGE 提交的像素总数。
    pub merge_pixels: u64,
    pub merge_patch_draws: u64,
    /// 纹理区域复制次数。
    pub blits: u64,
    /// 操作前缀相同而复用的层数。
    pub reused_layers: u64,
    /// 为采样修饰物化的次数。
    pub materialized: u64,
    /// 按需 CPU 回退次数。
    pub cpu_fallbacks: u64,
    /// 当前常驻图层表面纹理数 / 字节。
    pub live_surfaces: usize,
    pub live_bytes: usize,
    /// 池中空闲纹理数 / 字节。
    pub pooled: usize,
    pub pooled_bytes: usize,
    /// 快照别名命中数。
    pub alias_hits: u64,
}

/// 呈现期表面统计容器。
pub struct LayerSurfaces {
    stats: SurfaceStats,
}

impl Default for LayerSurfaces {
    fn default() -> Self {
        Self::new()
    }
}

impl LayerSurfaces {
    pub fn new() -> Self {
        Self {
            stats: SurfaceStats::default(),
        }
    }

    /// 帧开始:清本帧统计。
    pub fn begin_frame(&mut self, _frame: u64) {
        self.stats = SurfaceStats::default();
    }

    pub fn stats(&self) -> SurfaceStats {
        self.stats
    }

    /// 帧末记录当前仍驻留 GPU 的图层表面数量/字节。
    pub fn end_frame(&mut self, live_layers: usize, live_bytes: usize) {
        self.stats.live_surfaces = live_layers;
        self.stats.live_bytes = live_bytes;
    }

    /// 引擎重启:清统计与跨帧状态。
    pub fn reset(&mut self) {
        self.stats = SurfaceStats::default();
    }

    /// 常驻层表面字节数(不含合成目标)。
    pub fn total_bytes(&self) -> usize {
        self.stats.live_bytes
    }
}
