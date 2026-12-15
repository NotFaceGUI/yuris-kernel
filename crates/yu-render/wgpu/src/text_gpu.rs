//! GPU 文本 pass:把 `CGACT[TEXT]` 字形直接写进图层常驻表面(compute)。
//!
//! # 为什么
//!
//! 旧路径把每个文本层整张基面 `read_back` 到 CPU、合成后再上传;语料实测
//! 角色出场帧 **2 次全屏同步读回 = 69–73ms**(`tcpu_rb`)。官方 `0x4056b8`
//! 在层表面就地写字形,不存在「先读回整张基面」这一步。
//!
//! # 做法
//!
//! - 基面仍是 GPU 纹理(`raw.tex`):先 `copy_texture_to_texture` 到本次
//!   文本修订的目标表面(恒等采样窗);缩放修饰走 CPU 回退。
//! - 字形位图仍由 `TextComposer`(fontdue)在 CPU 栅格化(与 soft 同一份
//!   像素),按 `composite_offsets` 打包成 draw list,上传一个小 storage
//!   buffer。
//! - compute shader 用 **整数运算**复刻 `Rgba::over` / `replace`
//!   (`yu-font/src/color.rs`),逐像素读目标表面、混合、写回;因此不需要
//!   GPU→CPU 读回,也不引入浮点混合误差。
//! - 能力不支持 `Rgba8Unorm` storage read-write 时,调用方走 CPU 合成回退
//!   (计数 + `text.gpu.unsupported` 诊断)。
//!
//! 目标表面来自 `LayerSurfaces::acquire`(带 `STORAGE_BINDING`),由 content
//! `Content` 持有;文本修订不变时缓存命中,不重拷、不重 dispatch。
//!
//! # 全局字形图集(T3)
//!
//! 字形位图在 `yu_font::GlyphCache` 里已按完整样式键跨层复用;**上传**原先
//! 仍按文本任务重复打包。这里再加一层显存侧共享:所有层共用一个字形图集,
//! 键 = 已合成字形的**像素内容身份**(宽/高/像素指纹 —— 字体、字号、样式、
//! 亚像素偏移、描边/阴影/旋转/配色都已烘进像素,因此键等价于完整样式键),
//! draw list 只记图集坐标。图集分页(每页 1024²)、有字节上限,只淘汰
//! "本帧没有任务引用"的旧页;页满/预算耗尽时返回错误,由调用方回退 CPU
//! 合成(像素仍正确,只是慢),不做近似。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::Arc;

use yu_gfx::LayerId;
use yu_log::Diag;

use crate::device::GpuContext;
use crate::surfaces::{LayerSurfaces, TexRef};

/// `Rgba` 打包:`r | g<<8 | b<<16 | a<<24`(与 shader 一致)。

/// 图集键:字形**像素内容**身份。
///
/// 字体/字号/样式/亚像素/描边/阴影/旋转/配色全部已烘进 `rgba`,因此
/// 像素身份就是这些因素的最完整键(不同样式只要产出像素相同,共享
/// 图集条目是逐像素等价的)。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct GlyphAtlasKey {
    width: u32,
    height: u32,
    pixels: u64,
}

impl GlyphAtlasKey {
    fn of(image: &yu_font::GlyphImage) -> Self {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        fnv_mix(&mut hash, u64::from(image.width));
        fnv_mix(&mut hash, u64::from(image.height));
        for chunk in image.rgba.chunks_exact(4) {
            let word = u32::from(chunk[0])
                | (u32::from(chunk[1]) << 8)
                | (u32::from(chunk[2]) << 16)
                | (u32::from(chunk[3]) << 24);
            fnv_mix(&mut hash, u64::from(word));
        }
        Self {
            width: image.width,
            height: image.height,
            pixels: hash,
        }
    }
}

fn fnv_mix(hash: &mut u64, value: u64) {
    *hash ^= value;
    *hash = hash.wrapping_mul(0x100_0000_01b3);
}

/// 一次 `build` 内的字形键表。
///
/// 同一字形的多个 composite pass 共享同一个 `Arc<yu_font::GlyphImage>`;
/// 按指针只算一次整张像素哈希,不逐 placement 重算。`unique` 仍按像素
/// 身份去重,保持旧口径的「唯一字形数」统计(`job.glyphs` /
/// `total_glyphs`)不变。
///
/// **生命周期只限一次 `build`**:placements 在循环期间持有强引用,指针
/// 不会被释放或复用。跨帧/跨 `build` 缓存指针会因 `GlyphCache` 淘汰、
/// 字体重建或 `WholeRun` gradation 产生新分配而 ABA,不能复用。
struct GlyphKeyCache {
    by_ptr: HashMap<usize, GlyphAtlasKey>,
    unique: BTreeSet<GlyphAtlasKey>,
}

impl GlyphKeyCache {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            by_ptr: HashMap::with_capacity(capacity),
            unique: BTreeSet::new(),
        }
    }

    fn key_for(&mut self, image: &Arc<yu_font::GlyphImage>) -> GlyphAtlasKey {
        let ptr = Arc::as_ptr(image) as usize;
        if let Some(key) = self.by_ptr.get(&ptr) {
            return *key;
        }
        let key = GlyphAtlasKey::of(image);
        self.by_ptr.insert(ptr, key);
        self.unique.insert(key);
        key
    }

    fn unique_len(&self) -> usize {
        self.unique.len()
    }
}

/// 图集页边长(RGBA8 = 4MB/页)与总预算(8 页 = 32MB)。
///
/// 字形通常 10–40px 见方;一页可放数千个,菜单 170 字形远小于一页。
const ATLAS_PAGE: u32 = 1024;
const ATLAS_BUDGET_BYTES: usize = 32 * 1024 * 1024;

/// 图集空闲回收:连续这么多帧没有任何任务引用该页就释放(文本层已缓存
/// 的目标表面不受影响;文本变化重烘时字形会重新上传)。
const ATLAS_IDLE_FRAMES: u64 = 120;

struct AtlasPage {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// shelf 打包:当前行起点与行高。
    x: u32,
    y: u32,
    row_h: u32,
    /// 最近一次被任务引用的帧代(淘汰只清旧代)。
    generation: u64,
}

#[derive(Clone, Copy)]
struct AtlasEntry {
    page: usize,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// 跨层共享的字形图集。
struct GlyphAtlas {
    pages: Vec<AtlasPage>,
    entries: BTreeMap<GlyphAtlasKey, AtlasEntry>,
    generation: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl GlyphAtlas {
    fn new() -> Self {
        Self {
            pages: Vec::new(),
            entries: BTreeMap::new(),
            generation: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// 新一帧:推进代,回收连续多帧无引用的页(预算内也回收)。
    fn begin_frame(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        loop {
            let victim = self
                .pages
                .iter()
                .enumerate()
                .filter(|(_, page)| {
                    page.generation.saturating_add(ATLAS_IDLE_FRAMES) < self.generation
                })
                .min_by_key(|(_, page)| page.generation)
                .map(|(index, _)| index);
            let Some(victim) = victim else {
                break;
            };
            self.evict_page(victim);
        }
        let budget_pages = ATLAS_BUDGET_BYTES / atlas_page_bytes();
        while self.pages.len() > budget_pages {
            let victim = self
                .pages
                .iter()
                .enumerate()
                .filter(|(_, page)| page.generation < self.generation.saturating_sub(1))
                .min_by_key(|(_, page)| page.generation)
                .map(|(index, _)| index);
            let Some(victim) = victim else {
                break;
            };
            self.evict_page(victim);
        }
    }

    fn evict_page(&mut self, index: usize) {
        self.pages.remove(index);
        self.entries.retain(|_, entry| entry.page != index);
        for entry in self.entries.values_mut() {
            if entry.page > index {
                entry.page -= 1;
            }
        }
        self.evictions += 1;
    }

    fn stats(&self) -> String {
        format!(
            "{}p/{}g/{}h/{}m/{}e",
            self.pages.len(),
            self.entries.len(),
            self.hits,
            self.misses,
            self.evictions
        )
    }

    /// 取或放入一个字形,返回 `(页下标, x, y, w, h)`。
    ///
    /// 键由调用方传入:同一字形位图会以多个 composite placement 重复出现
    /// (真机实测 ~9x),整张像素哈希每个唯一位图只算一次,不逐 placement
    /// 重算 —— 旧口径文本阶段 ~81% 耗在这些重复 FNV 上。
    fn ensure(
        &mut self,
        ctx: &GpuContext,
        key: GlyphAtlasKey,
        image: &yu_font::GlyphImage,
    ) -> Result<(usize, u32, u32, u32, u32), String> {
        debug_assert_eq!(
            (key.width, key.height),
            (image.width, image.height),
            "GlyphAtlasKey 与 GlyphImage 尺寸不一致"
        );
        if let Some(entry) = self.entries.get(&key) {
            self.pages[entry.page].generation = self.generation;
            self.hits += 1;
            return Ok((entry.page, entry.x, entry.y, entry.width, entry.height));
        }
        let (width, height) = (image.width, image.height);
        if width == 0 || height == 0 {
            return Err("text.gpu.atlas_empty_glyph".to_string());
        }
        if width > ATLAS_PAGE || height > ATLAS_PAGE {
            // 单字形大于整页:图集放不下,调用方回退 CPU(不拆分字形)。
            return Err("text.gpu.atlas_glyph_too_large".to_string());
        }
        let (page_index, x, y) = self.allocate(ctx, width, height)?;
        let page = &mut self.pages[page_index];
        ctx.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &page.texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            &image.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        page.generation = self.generation;
        self.entries.insert(
            key,
            AtlasEntry {
                page: page_index,
                x,
                y,
                width,
                height,
            },
        );
        self.misses += 1;
        Ok((page_index, x, y, width, height))
    }

    fn allocate(
        &mut self,
        ctx: &GpuContext,
        width: u32,
        height: u32,
    ) -> Result<(usize, u32, u32), String> {
        // 先试当前页;放不下再新开一页(预算内),否则淘汰旧代页。
        for (index, page) in self.pages.iter_mut().enumerate() {
            if page.x + width > ATLAS_PAGE {
                page.y += page.row_h;
                page.x = 0;
                page.row_h = 0;
            }
            if page.y + height > ATLAS_PAGE {
                continue;
            }
            let (x, y) = (page.x, page.y);
            page.x += width;
            page.row_h = page.row_h.max(height);
            return Ok((index, x, y));
        }
        let budget_pages = ATLAS_BUDGET_BYTES / atlas_page_bytes();
        if self.pages.len() >= budget_pages {
            let victim = self
                .pages
                .iter()
                .enumerate()
                .filter(|(_, page)| page.generation < self.generation)
                .min_by_key(|(_, page)| page.generation)
                .map(|(index, _)| index);
            if let Some(victim) = victim {
                self.evict_page(victim);
            }
        }
        if self.pages.len() >= budget_pages {
            return Err("text.gpu.atlas_full".to_string());
        }
        let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("yu-backend-wgpu glyph atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_PAGE,
                height: ATLAS_PAGE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Uint,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let index = self.pages.len();
        self.pages.push(AtlasPage {
            texture,
            view,
            x: width,
            y: 0,
            row_h: height,
            generation: self.generation,
        });
        Ok((index, 0, 0))
    }
}

fn atlas_page_bytes() -> usize {
    (ATLAS_PAGE as usize) * (ATLAS_PAGE as usize) * 4
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuDraw {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    /// 图集内左上角。
    ax: u32,
    ay: u32,
    blend: u32,
    pad: u32,
}

/// 一个待编码的 GPU 文本任务(基面拷贝 + compute)。
///
/// 一个文本层可能因为字形跨图集页而拆成多个任务:同一目标表面,每个任务
/// 绑定自己的图集页;只有第一个任务负责把基面拷到目标表面。
pub(crate) struct TextGpuJob {
    pub base: Rc<TexRef>,
    pub target: Rc<TexRef>,
    bind_group: wgpu::BindGroup,
    pub draw_count: u32,
    pub glyphs: u32,
    pub copy_base: bool,
}

struct Entry {
    identity: u64,
    target: Rc<TexRef>,
    bytes: usize,
    last_use: u64,
}

/// GPU 文本管线 + 每层缓存 + 跨层字形图集。
pub(crate) struct TextGpuRenderer {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    cache: BTreeMap<LayerId, Entry>,
    atlas: GlyphAtlas,
    clock: u64,
    pub total_jobs: u64,
    pub total_glyphs: u64,
    pub total_draws: u64,
}

/// 缓存上限:整张全屏文本表面 3.6MB + 小 buffer;32 条约 120MB。
const TEXT_GPU_BUDGET_BYTES: usize = 128 * 1024 * 1024;
const TEXT_GPU_MAX_ENTRIES: usize = 32;

/// 启动期探针:真跑一次 compute,写入两个像素并读回校验。
///
/// # 为什么不能只信能力位
///
/// `Rgba8Unorm` 的 `STORAGE_READ_WRITE` 是**适配器声明**。wgpu-hal 的
/// GLES 后端对 `Rgba8Unorm` 无条件带 `storage` 位(见 `gles/adapter.rs`
/// 的格式表),但 GLSL ES 3.1 对 `rgba8` 的 `imageLoad` 需要
/// `GL_EXT_shader_image_load_formatted`;naga 不输出该扩展。华为
/// Maleoon(实测 Pura 70)的编译器直接拒绝无访问限定符的 image 声明:
/// `Shader compilation failed: Image has to be qualified as 'readonly',
/// 'writeonly' or both.` 该错误以 `Error::Internal` 上报,而 wgpu 的
/// error scope 过滤器只有 Validation/OutOfMemory —— **捕获不到**,于是
/// `create_compute_pipeline` 仍返回一个 invalid 管线;之后每帧
/// `set_pipeline` 报 Validation、compute 一个像素都不写,文本层整片
/// 空白,且目标表面已记 `note_text_baked`,下一帧命中缓存、永不复查。
/// 这就是「GLES 字体空白」的真身。
///
/// 探针在启动期真跑一次 compute:invalid 管线必然在 `set_pipeline`
/// 触发**可捕获的** Validation;驱动接收但 `imageLoad` 返回垃圾的情况
/// 则被像素比对拒绝。
///
/// # 覆盖范围
///
/// - `(0,0)` `blend=0`(replace):只验证 store;
/// - `(1,0)` `blend=1`(over):验证 read-modify-write,即 `imageLoad`
///   确实读回了目标表面(空白 bug 的判别点)。
///
/// 任一像素不符 ⇒ 返回错误,调用方关闭 GPU 文本、整条回退 CPU 合成
/// (与 soft 逐像素一致,只是慢)。探针只在设备初始化时跑一次,成本
/// 约一次 `map_async` 等待。
fn probe(
    ctx: &GpuContext,
    pipeline: &wgpu::ComputePipeline,
    layout: &wgpu::BindGroupLayout,
) -> Result<(), String> {
    use wgpu::util::DeviceExt as _;
    const SIZE: u32 = 4;
    // 目标表面预填 `[200,100,50,255]`:over 分支必须读回它才能得出期望值。
    let fill = [200u8, 100, 50, 255];
    let filled: Vec<u8> = fill
        .iter()
        .copied()
        .cycle()
        .take((SIZE * SIZE * 4) as usize)
        .collect();
    // 图集两个字形:不透明替换色、半透明混合色。
    let glyphs: [u8; 8] = [10, 20, 30, 255, 0, 0, 255, 128];
    let pixels = ctx
        .checked_oom("GPU 文本探针", || -> Result<[u8; 8], String> {
            let dst = ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("yu-backend-wgpu text probe target"),
                size: wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let dst_view = dst.create_view(&wgpu::TextureViewDescriptor::default());
            ctx.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &dst,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &filled,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(SIZE * 4),
                    rows_per_image: Some(SIZE),
                },
                wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
            );
            let atlas = ctx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("yu-backend-wgpu text probe atlas"),
                size: wgpu::Extent3d {
                    width: 2,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Uint,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            ctx.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &atlas,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &glyphs,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(8),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width: 2,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
            let draws = [
                GpuDraw {
                    x: 0,
                    y: 0,
                    w: 1,
                    h: 1,
                    ax: 0,
                    ay: 0,
                    blend: 0,
                    pad: 0,
                },
                GpuDraw {
                    x: 1,
                    y: 0,
                    w: 1,
                    h: 1,
                    ax: 1,
                    ay: 0,
                    blend: 1,
                    pad: 0,
                },
            ];
            let draw_buf = ctx
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("yu-backend-wgpu text probe draws"),
                    contents: bytemuck::cast_slice(&draws),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                });
            let count_buf = ctx
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("yu-backend-wgpu text probe count"),
                    contents: &(draws.len() as u32).to_le_bytes(),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                });
            let bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yu-backend-wgpu text probe bind group"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&dst_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&atlas_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: draw_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: count_buf.as_entire_binding(),
                    },
                ],
            });
            let mut encoder = ctx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("yu-backend-wgpu text probe encoder"),
                });
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("yu-backend-wgpu text probe pass"),
                    timestamp_writes: None,
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.dispatch_workgroups(1, 1, 1);
            }
            // 拷第一行(2 个像素,行跨距按 256 对齐)。
            let padded_row = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("yu-backend-wgpu text probe readback"),
                size: u64::from(padded_row) * u64::from(SIZE),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &dst,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_row),
                        rows_per_image: Some(SIZE),
                    },
                },
                wgpu::Extent3d {
                    width: SIZE,
                    height: SIZE,
                    depth_or_array_layers: 1,
                },
            );
            ctx.queue.submit(std::iter::once(encoder.finish()));
            let slice = buffer.slice(..);
            let (sender, receiver) = mpsc::channel();
            slice.map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
            ctx.device
                .poll(wgpu::PollType::wait_indefinitely())
                .map_err(|err| format!("探针等待 GPU 失败: {err}"))?;
            receiver
                .recv()
                .map_err(|_| "探针映射回调丢失".to_string())?
                .map_err(|err| format!("探针缓冲映射失败: {err}"))?;
            let mapped = slice
                .get_mapped_range()
                .map_err(|err| format!("探针缓冲范围无效: {err}"))?;
            let mut pixels = [0u8; 8];
            pixels.copy_from_slice(&mapped[0..8]);
            drop(mapped);
            buffer.unmap();
            Ok(pixels)
        })
        .map_err(|diag| format!("{} {}", diag.code, diag.detail))??;
    // replace 期望 = 字形原值;over 期望按 shader 的整数公式手算
    // (见 `over_channel`):r=(0*128+200*255*127/255)/255=99,
    // g=49,b=152,a=255。
    let expected: [u8; 8] = [10, 20, 30, 255, 99, 49, 152, 255];
    if pixels != expected {
        return Err(format!(
            "GPU 文本探针像素不符: 实测 {pixels:?},期望 {expected:?}(该后端的 rgba8 storage image 读写不可靠)"
        ));
    }
    Ok(())
}

impl TextGpuRenderer {
    pub fn new(ctx: &GpuContext) -> Result<Self, Diag> {
        // 这里只能捕获 Validation/OOM;GLES 驱动把着色器编译失败报成
        // `Error::Internal`,**抓不到**(且 wgpu 仍返回 invalid 管线)。
        // 那种情况由紧接其后的 `probe` 兜底(见其文档)。
        let error_scope = ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = ctx
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("yu-backend-wgpu text glyph"),
                source: wgpu::ShaderSource::Wgsl(include_str!("shaders/text_glyph.wgsl").into()),
            });
        let layout = ctx
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("yu-backend-wgpu text glyph layout"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::StorageTexture {
                            access: wgpu::StorageTextureAccess::ReadWrite,
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            view_dimension: wgpu::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Uint,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
            });
        let pipeline_layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("yu-backend-wgpu text glyph pipeline layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let pipeline = ctx
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("yu-backend-wgpu text glyph pipeline"),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some("main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                cache: None,
            });
        if let Some(error) = pollster::block_on(error_scope.pop()) {
            return Err(
                Diag::fatal(crate::device::code::TARGET, yu_log::Boundary::Platform)
                    .with_detail(format!("GPU 文本管线创建失败: {error}")),
            );
        }
        probe(ctx, &pipeline, &layout).map_err(|detail| {
            Diag::fatal(crate::device::code::TARGET, yu_log::Boundary::Platform)
                .with_detail(format!("GPU 文本探针失败: {detail}"))
        })?;
        Ok(Self {
            pipeline,
            layout,
            cache: BTreeMap::new(),
            atlas: GlyphAtlas::new(),
            clock: 0,
            total_jobs: 0,
            total_glyphs: 0,
            total_draws: 0,
        })
    }

    /// 新一帧开始:推进图集代(淘汰"上一帧也没用"的旧页)。
    pub fn begin_frame(&mut self) {
        self.atlas.begin_frame();
    }

    /// 图集诊断(`页/字形/命中/未命中/淘汰`)。
    pub fn atlas_stats(&self) -> String {
        self.atlas.stats()
    }

    /// 同一层 + 同一文本修订/基面身份:直接复用已写好的目标表面。
    pub fn cached(&mut self, layer: &LayerId, identity: u64) -> Option<Rc<TexRef>> {
        let entry = self.cache.get_mut(layer)?;
        if entry.identity != identity {
            return None;
        }
        self.clock += 1;
        entry.last_use = self.clock;
        Some(Rc::clone(&entry.target))
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        // 引擎重启 = 新运行代际:图集里的字形属于上一局的字体/文本,
        // 一并释放(重启后按需重新上传)。
        self.atlas = GlyphAtlas::new();
    }

    /// 拷贝基面 + 字形进图集 + 建 bind group,返回目标表面与待编码任务。
    ///
    /// 一个文本层的字形可能分布在不同图集页(页满后新开页),因此返回
    /// **任务列表**:同一目标表面,第一个任务负责基面拷贝。
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        &mut self,
        ctx: &GpuContext,
        surfaces: &mut LayerSurfaces,
        layer: &LayerId,
        identity: u64,
        base: Rc<TexRef>,
        placements: &[yu_render_core::GlyphPlacement],
    ) -> Result<(Rc<TexRef>, Vec<TextGpuJob>), String> {
        if placements.is_empty() {
            return Err("text.gpu.no_glyphs".to_string());
        }
        let width = base.width;
        let height = base.height;
        // 同一层文本逐字变化时复用上一张目标表面(encode 会先整面拷贝基面,
        // 再写新字形);否则每显示一个字都 `acquire` 一张层尺寸纹理,
        // 一局游戏累积数千张,render 从 ~1ms 涨到几十 ms。
        let reused = self
            .cache
            .get(layer)
            .filter(|entry| {
                entry.target.width == width
                    && entry.target.height == height
                    && entry.target.id != base.id
            })
            .map(|entry| Rc::clone(&entry.target));
        let target = match reused {
            Some(target) => target,
            None => surfaces.acquire(ctx, width, height, "text_gpu")?,
        };
        // 按图集页分组:同一页的字形进同一个 draw list / compute job。
        // 键按 Arc 指针去重:同一字形位图在一帧内以多个 composite pass
        // 重复出现,像素哈希每个唯一位图只算一次(不逐 placement 重算)。
        let mut by_page: BTreeMap<usize, Vec<GpuDraw>> = BTreeMap::new();
        let mut glyph_keys = GlyphKeyCache::with_capacity(placements.len());
        for placement in placements {
            let key = glyph_keys.key_for(&placement.image);
            let (page, ax, ay, glyph_w, glyph_h) = self.atlas.ensure(ctx, key, &placement.image)?;
            by_page.entry(page).or_default().push(GpuDraw {
                x: placement.x,
                y: placement.y,
                w: glyph_w,
                h: glyph_h,
                ax,
                ay,
                blend: u32::from(placement.blend),
                pad: 0,
            });
        }
        let mut jobs = Vec::with_capacity(by_page.len());
        let mut copy_base = true;
        let mut draw_bytes_total = 0usize;
        for (page, draws) in by_page {
            let draw_bytes = (draws.len() * std::mem::size_of::<GpuDraw>()).max(4) as u64;
            draw_bytes_total += draw_bytes as usize;
            let draw_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("yu-backend-wgpu text draws"),
                size: draw_bytes,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ctx.queue
                .write_buffer(&draw_buf, 0, bytemuck::cast_slice(&draws));
            let draw_count = draws.len() as u32;
            let count_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("yu-backend-wgpu text draw count"),
                size: 4,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            ctx.queue
                .write_buffer(&count_buf, 0, &draw_count.to_le_bytes());
            let bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("yu-backend-wgpu text glyph bind group"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&target.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&self.atlas.pages[page].view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: draw_buf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: count_buf.as_entire_binding(),
                    },
                ],
            });
            jobs.push(TextGpuJob {
                base: Rc::clone(&base),
                target: Rc::clone(&target),
                bind_group,
                draw_count,
                glyphs: if copy_base {
                    glyph_keys.unique_len() as u32
                } else {
                    0
                },
                copy_base,
            });
            copy_base = false;
        }
        let bytes = (width as usize) * (height as usize) * 4 + draw_bytes_total;
        self.clock += 1;
        self.cache.insert(
            layer.clone(),
            Entry {
                identity,
                target: Rc::clone(&target),
                bytes,
                last_use: self.clock,
            },
        );
        self.evict();
        self.total_jobs += jobs.len() as u64;
        self.total_glyphs += glyph_keys.unique_len() as u64;
        self.total_draws += placements.len() as u64;
        Ok((target, jobs))
    }

    fn evict(&mut self) {
        while self.cache.len() > TEXT_GPU_MAX_ENTRIES
            || self.cache.values().map(|e| e.bytes).sum::<usize>() > TEXT_GPU_BUDGET_BYTES
        {
            let victim = self
                .cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_use)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                break;
            };
            self.cache.remove(&victim);
        }
    }
}

impl TextGpuRenderer {
    /// 编码:基面整面拷贝到目标表面(每个目标一次),再按 draw 列表 dispatch。
    pub fn encode(&self, jobs: &[TextGpuJob], encoder: &mut wgpu::CommandEncoder) {
        for job in jobs {
            if job.copy_base && job.base.id != job.target.id {
                encoder.copy_texture_to_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &job.base.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &job.target.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: job.base.width,
                        height: job.base.height,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        for job in jobs {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("yu-backend-wgpu text glyph pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &job.bind_group, &[]);
            pass.dispatch_workgroups(1, 1, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(rgba: [u8; 4]) -> Arc<yu_font::GlyphImage> {
        Arc::new(yu_font::GlyphImage {
            width: 1,
            height: 1,
            left: 0,
            top: 0,
            advance: 0,
            rgba: rgba.to_vec(),
        })
    }

    #[test]
    fn glyph_key_cache_dedups_by_arc_and_keeps_pixel_identity_count() {
        let first = glyph([0x11; 4]);
        let same_pixels = glyph([0x11; 4]);
        let other = glyph([0x22; 4]);
        let mut cache = GlyphKeyCache::with_capacity(4);

        let first_key = cache.key_for(&first);
        // 同一 Arc 的多个 composite pass:不重复哈希。
        assert_eq!(cache.key_for(&first), first_key);
        // 不同 Arc、像素相同:各算一次,但唯一像素身份仍只计 1(旧口径)。
        assert_eq!(cache.key_for(&same_pixels), first_key);
        let other_key = cache.key_for(&other);
        assert_ne!(first_key, other_key);

        assert_eq!(cache.by_ptr.len(), 3);
        assert_eq!(cache.unique_len(), 2);
    }
}
