//! 版本化表面存储(CPU 像素参考实现;官方每层当前表面 `+0x90`)。
//!
//! 官方 0.495 每层一张 CPU BGRA8 表面,命令处理体内同步改写(报告 §2.0)。
//! 本模块用**不可变版本 + 写时新版本(COW)**实现等价外部语义:
//! 快照/历史副本持有旧版本 `Arc` 时,后续写入分配新版本,不改坏已冻结版本。
//!
//! 所有像素算法直接复用 `yu-render-core` 的确定性 CPU 参考算法,命令在
//! 到达时立即执行,不保留帧级命令日志/回放。

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use rustc_hash::{FxHashMap, FxHashSet};
use yu_log::Diag;

use crate::error;
use crate::surface::{
    PixelSurface, SurfaceAck, SurfaceBase, SurfaceMeta, SurfaceSource, SurfaceVersionId,
    SurfaceView, TRANSPARENT_GRAY_RGBA,
};
use crate::{CopyKind, CopyRegion, ImageParams, LayerId, SizeU32};
use crate::imagefilters;
use crate::imageop;
use crate::scale::{scale_region, scale_region_into};
use crate::texture::{
    alloc_texture, checked_rgba_len, normalize_transparent_alpha_zero, Texture,
};

/// 不可变表面版本(`Arc` 共享;`rewrite_pixels` 时按 COW 克隆外壳)。
#[derive(Clone, Debug)]
pub struct SurfaceTex {
    pub id: u64,
    pub version: SurfaceVersionId,
    pub width: u32,
    pub height: u32,
    /// 像素字节预算(诊断/池)。
    pub bytes: u64,
    pub meta: SurfaceMeta,
    /// CPU 像素参考(命令时刻执行结果;读回/ONMOUSE/SAVE 同源)。
    pub pixels: Option<Arc<Texture>>,
}

/// 单层当前表面。
#[derive(Debug)]
struct LayerSurface {
    current: Option<Arc<SurfaceTex>>,
    meta: SurfaceMeta,
    last_frame: u64,
}

/// 存储统计(诊断;只做正确性计数,不做性能调优)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceStoreStats {
    pub created: u64,
    pub retired: u64,
    pub copied: u64,
    pub snapshots: u64,
    pub readbacks: u64,
    pub readback_hits: u64,
    pub live_bytes: u64,
}

/// 表面存储性能探针(`RenderTuning.perf_probe` 开启时累加;默认全 0)。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SurfaceStorePerf {
    pub install_calls: u64,
    pub install_bytes: u64,
    pub root_installs: u64,
    pub rewrite_calls: u64,
    pub rewrite_cow_pixel_clones: u64,
    pub rewrite_cow_pixel_bytes: u64,
    pub asset_base_clone_calls: u64,
    pub asset_base_clone_bytes: u64,
    pub asset_provide_calls: u64,
    pub asset_provide_bytes: u64,
    pub copy_calls: u64,
    pub copy_bytes: u64,
    pub copy_source_root: u64,
    pub copy_source_group: u64,
    pub copy_source_layer: u64,
    pub copy_source_snapshot: u64,
    pub copy_source_base: u64,
    pub image_calls: u64,
    pub image_output_bytes: u64,
    pub retire_pushed: u64,
    pub new_tex_calls: u64,
    pub new_tex_bytes: u64,
    /// 直接表面命令累计数(始终累计)。
    pub commands: u64,
    /// 按类别命令次数(`perf_probe` 开启时累计)。
    pub apply_calls: [u64; 10],
    /// 按类别命令耗时微秒(`perf_probe` 开启时累计)。
    pub apply_us: [u64; 10],
}

#[derive(Default)]
struct SurfaceStorePerfCells {
    install_calls: Cell<u64>,
    install_bytes: Cell<u64>,
    root_installs: Cell<u64>,
    rewrite_calls: Cell<u64>,
    rewrite_cow_pixel_clones: Cell<u64>,
    rewrite_cow_pixel_bytes: Cell<u64>,
    asset_base_clone_calls: Cell<u64>,
    asset_base_clone_bytes: Cell<u64>,
    asset_provide_calls: Cell<u64>,
    asset_provide_bytes: Cell<u64>,
    copy_calls: Cell<u64>,
    copy_bytes: Cell<u64>,
    copy_source_root: Cell<u64>,
    copy_source_group: Cell<u64>,
    copy_source_layer: Cell<u64>,
    copy_source_snapshot: Cell<u64>,
    copy_source_base: Cell<u64>,
    image_calls: Cell<u64>,
    image_output_bytes: Cell<u64>,
    retire_pushed: Cell<u64>,
    new_tex_calls: Cell<u64>,
    new_tex_bytes: Cell<u64>,
    commands: Cell<u64>,
    apply_calls: Cell<[u64; 10]>,
    apply_us: Cell<[u64; 10]>,
}

impl SurfaceStorePerfCells {
    fn snapshot(&self) -> SurfaceStorePerf {
        SurfaceStorePerf {
            install_calls: self.install_calls.get(),
            install_bytes: self.install_bytes.get(),
            root_installs: self.root_installs.get(),
            rewrite_calls: self.rewrite_calls.get(),
            rewrite_cow_pixel_clones: self.rewrite_cow_pixel_clones.get(),
            rewrite_cow_pixel_bytes: self.rewrite_cow_pixel_bytes.get(),
            asset_base_clone_calls: self.asset_base_clone_calls.get(),
            asset_base_clone_bytes: self.asset_base_clone_bytes.get(),
            asset_provide_calls: self.asset_provide_calls.get(),
            asset_provide_bytes: self.asset_provide_bytes.get(),
            copy_calls: self.copy_calls.get(),
            copy_bytes: self.copy_bytes.get(),
            copy_source_root: self.copy_source_root.get(),
            copy_source_group: self.copy_source_group.get(),
            copy_source_layer: self.copy_source_layer.get(),
            copy_source_snapshot: self.copy_source_snapshot.get(),
            copy_source_base: self.copy_source_base.get(),
            image_calls: self.image_calls.get(),
            image_output_bytes: self.image_output_bytes.get(),
            retire_pushed: self.retire_pushed.get(),
            new_tex_calls: self.new_tex_calls.get(),
            new_tex_bytes: self.new_tex_bytes.get(),
            commands: self.commands.get(),
            apply_calls: self.apply_calls.get(),
            apply_us: self.apply_us.get(),
        }
    }

    fn reset(&self) {
        self.install_calls.set(0);
        self.install_bytes.set(0);
        self.root_installs.set(0);
        self.rewrite_calls.set(0);
        self.rewrite_cow_pixel_clones.set(0);
        self.rewrite_cow_pixel_bytes.set(0);
        self.asset_base_clone_calls.set(0);
        self.asset_base_clone_bytes.set(0);
        self.asset_provide_calls.set(0);
        self.asset_provide_bytes.set(0);
        self.copy_calls.set(0);
        self.copy_bytes.set(0);
        self.copy_source_root.set(0);
        self.copy_source_group.set(0);
        self.copy_source_layer.set(0);
        self.copy_source_snapshot.set(0);
        self.copy_source_base.set(0);
        self.image_calls.set(0);
        self.image_output_bytes.set(0);
        self.retire_pushed.set(0);
        self.new_tex_calls.set(0);
        self.new_tex_bytes.set(0);
        self.commands.set(0);
        self.apply_calls.set([0; 10]);
        self.apply_us.set([0; 10]);
    }
}

/// `SIZE` 重复调用缓存项:同源版本、同参数、目标仍是上次结果版本 ⇒
/// 输出像素逐字节不变,可免一次整屏双线性缩放。
#[derive(Clone)]
struct SizeCacheEntry {
    src: LayerId,
    src_version: SurfaceVersionId,
    dw: u32,
    dh: u32,
    bilinear: bool,
    region: Option<(i64, i64, i64, i64)>,
    result_version: SurfaceVersionId,
}

/// 非锚定 `TRANSITION` 重复调用缓存项(纯函数 `f(from,to,set)`)。
#[derive(Clone)]
struct TransitionCacheEntry {
    from: LayerId,
    from_version: SurfaceVersionId,
    to: LayerId,
    to_version: SurfaceVersionId,
    set: i64,
    result_version: SurfaceVersionId,
}

/// 版本化表面存储。
pub struct SurfaceStore {
    layers: FxHashMap<LayerId, LayerSurface>,
    snapshots: BTreeMap<u64, Arc<SurfaceTex>>,
    retired: Vec<Arc<SurfaceTex>>,
    /// 资产像素表(独立使用/测试夹具:本表拥有像素)。
    assets: FxHashMap<Vec<u8>, Arc<Texture>>,
    /// 与共享 `TextureStore` 对齐的弱引用:生产会话只在这里留 `Weak`,
    /// 像素唯一真源是 `TextureStore`(预算回收后弱引用自然失效,下次解析
    /// 重新注入,不再由本表永久钉住整图)。
    asset_refs: FxHashMap<Vec<u8>, Weak<Texture>>,
    /// 图像输出缓冲池(尺寸变更/缩放复用旧分配,避免每帧 GB 级 malloc)。
    scratch_buffers: Vec<Vec<u8>>,
    /// `SIZE` / `TRANSITION` 输入版本未变时的结果复用。
    size_cache: FxHashMap<LayerId, SizeCacheEntry>,
    transition_cache: FxHashMap<LayerId, TransitionCacheEntry>,
    /// 本帧/自上次 GPU 同步以来被改写过的层;呈现只上传这些脏层。
    dirty_layers: FxHashSet<LayerId>,
    next_id: u64,
    next_version: u64,
    stats: SurfaceStoreStats,
    /// `DIFFUSION` 的跨命令随机流种子(官方 CRT `rand()` 种子 1)。
    diffusion_seed: u32,
    perf_enabled: bool,
    perf: SurfaceStorePerfCells,
}

impl Default for SurfaceStore {
    fn default() -> Self {
        Self {
            layers: FxHashMap::default(),
            snapshots: BTreeMap::new(),
            retired: Vec::new(),
            assets: FxHashMap::default(),
            asset_refs: FxHashMap::default(),
            scratch_buffers: Vec::new(),
            size_cache: FxHashMap::default(),
            transition_cache: FxHashMap::default(),
            dirty_layers: FxHashSet::default(),
            next_id: 0,
            next_version: 0,
            stats: SurfaceStoreStats::default(),
            diffusion_seed: 1,
            perf_enabled: false,
            perf: SurfaceStorePerfCells::default(),
        }
    }
}

impl SurfaceStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> SurfaceStoreStats {
        self.stats
    }

    pub fn retired_len(&self) -> usize {
        self.retired.len()
    }

    /// 开启/关闭性能探针(默认关闭;关闭时零额外计数)。
    pub fn set_perf_enabled(&mut self, enabled: bool) {
        self.perf_enabled = enabled;
    }

    pub fn perf_snapshot(&self) -> SurfaceStorePerf {
        self.perf.snapshot()
    }

    /// 记录一条直接表面命令(命令数始终累计;关闭探针时零耗时统计)。
    pub fn record_apply(&mut self, kind_index: usize, us: u64) {
        self.perf
            .commands
            .set(self.perf.commands.get().wrapping_add(1));
        if !self.perf_enabled {
            return;
        }
        let mut calls = self.perf.apply_calls.get();
        if let Some(slot) = calls.get_mut(kind_index) {
            *slot = slot.wrapping_add(1);
            self.perf.apply_calls.set(calls);
        }
        let mut times = self.perf.apply_us.get();
        if let Some(slot) = times.get_mut(kind_index) {
            *slot = slot.saturating_add(us);
            self.perf.apply_us.set(times);
        }
    }

    /// 自上次取走以来被改写的层集合(只读)。
    pub fn dirty_layers(&self) -> &FxHashSet<LayerId> {
        &self.dirty_layers
    }

    /// 取走脏层集合(呈现同步后由调用方处理;未上传的层可再 `mark_dirty`)。
    pub fn take_dirty_layers(&mut self) -> Vec<LayerId> {
        self.dirty_layers.drain().collect()
    }

    /// 重新标记某层为脏(例如脏层本帧未被引用,留待以后上传)。
    pub fn mark_dirty(&mut self, layer: LayerId) {
        self.dirty_layers.insert(layer);
    }

    pub fn clear_dirty_layers(&mut self) {
        self.dirty_layers.clear();
    }

    pub fn reset_perf(&self) {
        self.perf.reset();
    }

    /// 提交后回收已退休版本(清空到位;真实 GPU 在 fence 后调用)。
    pub fn reclaim(&mut self) {
        self.retired.clear();
        self.update_live_bytes();
    }

    /// 按图层 ID 取当前表面视图(只读投影)。
    pub fn layer_by_id(&self, layer: &LayerId) -> Option<SurfaceView> {
        let l = self.layers.get(layer)?;
        let ver = l.current.as_ref().map_or(SurfaceVersionId(0), |t| t.version);
        Some(SurfaceView {
            layer: layer.clone(),
            version: ver,
            meta: l.meta.clone(),
        })
    }

    /// 按图层 ID 取当前表面像素(不可变版本)。
    pub fn pixels_by_id(
        &self,
        layer: &LayerId,
    ) -> Option<(SurfaceVersionId, Arc<Texture>, SurfaceMeta)> {
        let l = self.layers.get(layer)?;
        let t = l.current.as_ref()?;
        Some((t.version, t.pixels.clone()?, t.meta.clone()))
    }

    /// 合成/读回用:取层当前像素 `Arc` 与 blank 标记(不克隆 meta)。
    pub fn compose_layer_pixels(&self, layer: &LayerId) -> Option<(Arc<Texture>, bool)> {
        let l = self.layers.get(layer)?;
        let t = l.current.as_ref()?;
        Some((t.pixels.clone()?, l.meta.blank))
    }

    /// 按图层 ID 取当前表面元数据。
    pub fn meta_by_id(&self, layer: &LayerId) -> Option<SurfaceMeta> {
        self.layers.get(layer).map(|l| l.meta.clone())
    }

    /// 按图层 ID 取当前表面版本(无表面为 0)。
    pub fn version_of(&self, layer: &LayerId) -> SurfaceVersionId {
        self.layers
            .get(layer)
            .and_then(|l| l.current.as_ref())
            .map_or(SurfaceVersionId(0), |t| t.version)
    }

    /// 按图层 ID 取当前表面像素。
    pub fn pixels(&self, layer: &LayerId) -> Option<Arc<Texture>> {
        self.layers
            .get(layer)
            .and_then(|l| l.current.as_ref())
            .and_then(|t| t.pixels.clone())
    }

    pub fn snapshot(&self, id: u64) -> Option<Arc<SurfaceTex>> {
        self.snapshots.get(&id).cloned()
    }

    pub fn snapshot_ids(&self) -> Vec<u64> {
        self.snapshots.keys().copied().collect()
    }

    pub fn snapshot_count(&self) -> usize {
        self.snapshots.len()
    }

    /// 只保留仍被给定集合引用的快照(帧末内存回收)。
    pub fn retain_snapshots(&mut self, live: &std::collections::BTreeSet<u64>) {
        self.snapshots.retain(|id, _| live.contains(id));
    }

    /// 注入资产像素(宿主 `CG[FILE]` 解码完成后调用;按 key 缓存)。
    pub fn provide_asset(&mut self, key: Vec<u8>, width: u32, height: u32, mut rgba: Vec<u8>) {
        let Ok(len) = checked_rgba_len(width, height) else {
            return;
        };
        if rgba.len() != len {
            return;
        }
        normalize_transparent_alpha_zero(&mut rgba);
        if self.perf_enabled {
            self.perf
                .asset_provide_calls
                .set(self.perf.asset_provide_calls.get() + 1);
            self.perf
                .asset_provide_bytes
                .set(self.perf.asset_provide_bytes.get() + rgba.len() as u64);
        }
        self.assets.insert(
            key.clone(),
            Arc::new(Texture {
                width,
                height,
                rgba,
            }),
        );
        self.asset_refs.remove(&key);
    }

    /// 注入共享资产的弱引用(像素仍由唯一 `TextureStore` 拥有):
    /// 预算回收后条目自动失效,不再永久占用整图内存。
    pub fn provide_asset_weak(&mut self, key: Vec<u8>, texture: &Arc<Texture>) {
        if checked_rgba_len(texture.width, texture.height)
            .map_or(true, |len| texture.rgba.len() != len)
        {
            return;
        }
        if self.perf_enabled {
            let bytes = texture.rgba.len() as u64;
            self.perf
                .asset_provide_calls
                .set(self.perf.asset_provide_calls.get() + 1);
            self.perf
                .asset_provide_bytes
                .set(self.perf.asset_provide_bytes.get() + bytes);
        }
        self.assets.remove(&key);
        self.asset_refs.insert(key, Arc::downgrade(texture));
    }

    /// 清理已被 `TextureStore` 回收的弱引用条目(键本身不再累积)。
    pub fn prune_asset_refs(&mut self) {
        self.asset_refs.retain(|_, weak| weak.strong_count() > 0);
    }

    fn asset_texture(&self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(texture) = self.assets.get(key) {
            return Some(Arc::clone(texture));
        }
        self.asset_refs.get(key).and_then(Weak::upgrade)
    }

    pub fn asset(&self, key: &[u8]) -> Option<Arc<Texture>> {
        self.asset_texture(key)
    }

    /// 回收一块不再被引用的像素缓冲到池(旧表面/待物化场景释放时调用)。
    pub fn recycle_buffer(&mut self, buf: Vec<u8>) {
        recycle_scratch(&mut self.scratch_buffers, buf);
    }

    fn alloc_version(&mut self) -> SurfaceVersionId {
        self.next_version += 1;
        SurfaceVersionId(self.next_version)
    }

    fn make_tex(&mut self, meta: SurfaceMeta, pixels: Arc<Texture>) -> Arc<SurfaceTex> {
        self.next_id += 1;
        let version = self.alloc_version();
        let (width, height) = (pixels.width, pixels.height);
        let bytes = u64::from(width) * u64::from(height) * 4;
        self.stats.created += 1;
        if self.perf_enabled {
            self.perf.new_tex_calls.set(self.perf.new_tex_calls.get() + 1);
            self.perf.new_tex_bytes.set(self.perf.new_tex_bytes.get() + bytes);
        }
        Arc::new(SurfaceTex {
            id: self.next_id,
            version,
            width,
            height,
            bytes,
            meta,
            pixels: Some(pixels),
        })
    }

    fn replace(&mut self, layer: &LayerId, tex: Arc<SurfaceTex>, frame: u64) -> SurfaceAck {
        let mut removed_bytes = 0u64;
        let entry = self.layers.entry(layer.clone()).or_insert_with(|| LayerSurface {
            current: None,
            meta: SurfaceMeta::default(),
            last_frame: frame,
        });
        if let Some(old) = entry.current.take() {
            removed_bytes = removed_bytes.saturating_add(old.bytes);
            self.stats.retired += 1;
            if Arc::strong_count(&old) == 1 {
                if self.perf_enabled {
                    self.perf
                        .retire_pushed
                        .set(self.perf.retire_pushed.get() + 1);
                }
                self.retired.push(old);
            }
        }
        entry.meta = tex.meta.clone();
        entry.last_frame = frame;
        entry.current = Some(Arc::clone(&tex));
        self.dirty_layers.insert(layer.clone());
        let version = tex.version;
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(removed_bytes)
            .saturating_add(tex.bytes);
        SurfaceAck { version }
    }

    /// 宿主安装一组已合成像素(组/根更新阶段结果或测试夹具)。
    pub fn install_surface(
        &mut self,
        layer: &LayerId,
        meta: SurfaceMeta,
        pixels: Texture,
        frame: u64,
    ) -> SurfaceAck {
        self.install_surface_arc(layer, meta, Arc::new(pixels), frame)
    }

    /// 安装共享像素(`Arc<Texture>`,不复制整张纹理;组/根更新阶段用)。
    pub fn install_surface_arc(
        &mut self,
        layer: &LayerId,
        meta: SurfaceMeta,
        pixels: Arc<Texture>,
        frame: u64,
    ) -> SurfaceAck {
        let mut meta = meta;
        meta.width = pixels.width;
        meta.height = pixels.height;
        if self.perf_enabled {
            let bytes = pixels.rgba.len() as u64;
            self.perf.install_calls.set(self.perf.install_calls.get() + 1);
            self.perf.install_bytes.set(self.perf.install_bytes.get() + bytes);
            if layer.as_bytes() == b":/W0" {
                self.perf.root_installs.set(self.perf.root_installs.get() + 1);
            }
        }
        let tex = self.make_tex(meta, pixels);
        self.replace(layer, tex, frame)
    }

    fn update_live_bytes(&mut self) {
        // 兼容旧调用:仅在回收/测试夹具等非热路径使用;热路径改为增量维护。
        let live: u64 = self
            .layers
            .values()
            .filter_map(|l| l.current.as_ref())
            .map(|t| t.bytes)
            .sum();
        self.stats.live_bytes = live;
    }

    /// 命令时刻写回一整块像素(文本合成等;保留 meta,分配新版本)。
    pub fn write_pixels(
        &mut self,
        layer: &LayerId,
        pixels: Texture,
        frame: u64,
    ) -> SurfaceAck {
        let mut meta = self
            .layers
            .get(layer)
            .map(|l| l.meta.clone())
            .unwrap_or_default();
        meta.width = pixels.width;
        meta.height = pixels.height;
        meta.display_size = Some(SizeU32 {
            width: pixels.width,
            height: pixels.height,
        });
        let tex = self.make_tex(meta, Arc::new(pixels));
        self.replace(layer, tex, frame)
    }

    /// 命令时刻在已有表面上做增量像素改写(文本/字形等)。
    ///
    /// COW:仅当该版本没有其它读者(`Arc` 唯一)时原地复用像素与表面对象;
    /// 否则只克隆共享像素缓冲,旧快照/根场景仍持有旧版本不变。返回 `None`
    /// 表示层不存在(调用方走缺失面回退)。
    pub fn rewrite_pixels(
        &mut self,
        layer: &LayerId,
        frame: u64,
        mutate: impl FnOnce(&mut Texture),
    ) -> Option<SurfaceAck> {
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let mut cow_pixel_clone = false;
        {
            let entry = self.layers.get_mut(layer)?;
            let current = entry.current.as_mut()?;
            old_bytes = current.bytes;
            if perf_enabled {
                self.perf.rewrite_calls.set(self.perf.rewrite_calls.get() + 1);
                if current
                    .pixels
                    .as_ref()
                    .is_some_and(|p| Arc::strong_count(p) > 1)
                {
                    cow_pixel_clone = true;
                }
            }
            let tex = Arc::make_mut(current);
            let pixels = tex.pixels.as_mut()?;
            let texture = Arc::make_mut(pixels);
            mutate(texture);
            tex.version = version;
            tex.width = texture.width;
            tex.height = texture.height;
            tex.bytes = u64::from(texture.width) * u64::from(texture.height) * 4;
            tex.meta.width = texture.width;
            tex.meta.height = texture.height;
            tex.meta.blank = false;
            if tex.meta.display_size.is_some() {
                tex.meta.display_size = Some(SizeU32 {
                    width: texture.width,
                    height: texture.height,
                });
            }
            new_bytes = tex.bytes;
            entry.meta = tex.meta.clone();
            entry.last_frame = frame;
        }
        self.stats.created += 1;
        if perf_enabled && cow_pixel_clone {
            self.perf
                .rewrite_cow_pixel_clones
                .set(self.perf.rewrite_cow_pixel_clones.get() + 1);
            self.perf
                .rewrite_cow_pixel_bytes
                .set(self.perf.rewrite_cow_pixel_bytes.get() + old_bytes);
        }
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.dirty_layers.insert(layer.clone());
        Some(SurfaceAck { version })
    }

    /// 命令时刻原地改写当前表面(图像动作快路径)。
    ///
    /// 与 [`Self::rewrite_pixels`] 相同的 COW 语义,但按官方图像动作语义
    /// 更新 `display_size = Some(当前尺寸)` 并把 `blank` 清掉;仅当目标
    /// 就是 `latest` 且已有像素时可用,否则返回 `None` 走通用创建/替换路径。
    fn rewrite_image_pixels(
        &mut self,
        layer: &LayerId,
        frame: u64,
        mutate: impl FnOnce(&mut Texture),
    ) -> Option<SurfaceAck> {
        self.rewrite_image_pixels_with_pool(layer, frame, |texture, _pool| mutate(texture))
    }

    fn rewrite_image_pixels_with_pool(
        &mut self,
        layer: &LayerId,
        frame: u64,
        mutate: impl FnOnce(&mut Texture, &mut Vec<Vec<u8>>),
    ) -> Option<SurfaceAck> {
        self.layers.get(layer)?.current.as_ref()?.pixels.as_ref()?;
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let mut cow_pixel_clone = false;
        {
            let entry = self.layers.get_mut(layer)?;
            let current = entry.current.as_mut()?;
            old_bytes = current.bytes;
            if perf_enabled {
                self.perf.rewrite_calls.set(self.perf.rewrite_calls.get() + 1);
                if current
                    .pixels
                    .as_ref()
                    .is_some_and(|p| Arc::strong_count(p) > 1)
                {
                    cow_pixel_clone = true;
                }
            }
            let tex = Arc::make_mut(current);
            let pixels = tex.pixels.as_mut()?;
            let texture = Arc::make_mut(pixels);
            mutate(texture, &mut self.scratch_buffers);
            tex.version = version;
            tex.width = texture.width;
            tex.height = texture.height;
            tex.bytes = u64::from(texture.width) * u64::from(texture.height) * 4;
            tex.meta.width = texture.width;
            tex.meta.height = texture.height;
            tex.meta.display_size = Some(SizeU32 {
                width: texture.width,
                height: texture.height,
            });
            tex.meta.blank = false;
            new_bytes = tex.bytes;
            entry.meta = tex.meta.clone();
            entry.last_frame = frame;
        }
        self.stats.created += 1;
        if perf_enabled && cow_pixel_clone {
            self.perf
                .rewrite_cow_pixel_clones
                .set(self.perf.rewrite_cow_pixel_clones.get() + 1);
            self.perf
                .rewrite_cow_pixel_bytes
                .set(self.perf.rewrite_cow_pixel_bytes.get() + old_bytes);
        }
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.dirty_layers.insert(layer.clone());
        Some(SurfaceAck { version })
    }

    /// 不改变像素、仅推进当前表面版本(恒定动作的官方写语义)。
    ///
    /// 官方 `CGACT[MERGE*]` 即使上层全透明/无交集也会写一次目标表面,
    /// 生成新版本并清除 blank/置脏;文本字形链依赖这次版本推进提交候选。
    /// 复用原像素 `Arc`(不复制整图),只更新表面版本与元数据。
    fn touch_image_pixels(&mut self, layer: &LayerId, frame: u64) -> Option<SurfaceAck> {
        self.layers.get(layer)?.current.as_ref()?.pixels.as_ref()?;
        let version = self.alloc_version();
        let old_bytes;
        let perf_enabled = self.perf_enabled;
        {
            let entry = self.layers.get_mut(layer)?;
            let current = entry.current.as_mut()?;
            old_bytes = current.bytes;
            if perf_enabled {
                self.perf.rewrite_calls.set(self.perf.rewrite_calls.get() + 1);
            }
            let tex = Arc::make_mut(current);
            tex.version = version;
            tex.meta.width = tex.width;
            tex.meta.height = tex.height;
            tex.meta.display_size = Some(SizeU32 {
                width: tex.width,
                height: tex.height,
            });
            tex.meta.blank = false;
            entry.meta = tex.meta.clone();
            entry.last_frame = frame;
        }
        self.stats.created += 1;
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(old_bytes);
        self.dirty_layers.insert(layer.clone());
        Some(SurfaceAck { version })
    }

    /// 用新生成的像素整体替换当前表面(缩放/尺寸变更/旋转等输出新缓冲的
    /// 动作):旧像素只被待物化根/组场景或快照引用时**不复制旧缓冲**,
    /// 直接写入池化输出缓冲;旧缓冲在无人引用时回收复用。
    fn replace_image_pixels_with_pool(
        &mut self,
        layer: &LayerId,
        frame: u64,
        build: impl FnOnce(Option<&Texture>, &mut Vec<Vec<u8>>) -> Result<Texture, Diag>,
    ) -> Option<Result<SurfaceAck, Diag>> {
        self.layers.get(layer)?.current.as_ref()?.pixels.as_ref()?;
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let old_pixels;
        {
            let entry = self.layers.get_mut(layer)?;
            let current = entry.current.as_mut()?;
            old_bytes = current.bytes;
            if perf_enabled {
                self.perf.rewrite_calls.set(self.perf.rewrite_calls.get() + 1);
            }
            let old_arc = current.pixels.as_ref()?.clone();
            let new_texture = match build(Some(old_arc.as_ref()), &mut self.scratch_buffers) {
                Ok(texture) => texture,
                Err(diag) => return Some(Err(diag)),
            };
            let tex = Arc::make_mut(current);
            old_pixels = tex.pixels.replace(Arc::new(new_texture));
            let texture = tex.pixels.as_deref()?;
            tex.version = version;
            tex.width = texture.width;
            tex.height = texture.height;
            tex.bytes = u64::from(texture.width) * u64::from(texture.height) * 4;
            tex.meta.width = texture.width;
            tex.meta.height = texture.height;
            tex.meta.display_size = Some(SizeU32 {
                width: texture.width,
                height: texture.height,
            });
            tex.meta.blank = false;
            new_bytes = tex.bytes;
            entry.meta = tex.meta.clone();
            entry.last_frame = frame;
        }
        // 旧像素若已无读者(典型:无待物化根/组引用),回收其缓冲。
        if let Some(old) = old_pixels {
            if let Ok(old_tex) = Arc::try_unwrap(old) {
                recycle_scratch(&mut self.scratch_buffers, old_tex.rgba);
            }
        }
        self.stats.created += 1;
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.dirty_layers.insert(layer.clone());
        Some(Ok(SurfaceAck { version }))
    }

    /// 读取某版本像素(无整图读回缓存;直接读当前版本不可变像素)。
    pub fn read_layer_pixels(
        &mut self,
        layer: &LayerId,
        version: SurfaceVersionId,
    ) -> Option<PixelSurface> {
        self.stats.readbacks += 1;
        self.layers
            .get(layer)
            .and_then(|l| l.current.as_ref())
            .filter(|t| t.version == version)
            .and_then(|t| t.pixels.as_deref())
            .map(|tex| PixelSurface {
                width: tex.width,
                height: tex.height,
                rgba: tex.rgba.clone(),
            })
    }

    /// 按图层 ID 读当前像素(ONMOUSE/SAVE/LOAD 注入)。
    pub fn read_layer_by_id(&mut self, layer: &LayerId) -> Option<PixelSurface> {
        let version = self.layers.get(layer)?.current.as_ref()?.version;
        self.read_layer_pixels(layer, version)
    }

    /// 按图层 ID 采样当前像素(坐标在表面像素空间;不复制整张表面)。
    pub fn sample_layer_by_id(&mut self, layer: &LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        let tex = self.layers.get(layer)?.current.as_ref()?.pixels.as_deref()?;
        if x < 0 || y < 0 || x >= i64::from(tex.width) || y >= i64::from(tex.height) {
            return None;
        }
        let at = (y as usize * tex.width as usize + x as usize) * 4;
        tex.rgba.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]])
    }

    fn layer_texture(&self, layer: &LayerId) -> Option<Arc<Texture>> {
        self.layers
            .get(layer)
            .and_then(|l| l.current.as_ref())
            .and_then(|t| t.pixels.clone())
    }

    fn base_texture(
        &self,
        base: &SurfaceBase,
        size: Option<SizeU32>,
    ) -> Result<Option<Arc<Texture>>, Diag> {
        match base {
            SurfaceBase::Asset { key, .. } => Ok(self.asset_texture(key)),
            SurfaceBase::Solid { fill, size: bsize } => {
                let s = size
                    .or(*bsize)
                    .unwrap_or(SizeU32 { width: 1, height: 1 });
                Ok(Some(Arc::new(filled_texture(
                    s.width.max(1),
                    s.height.max(1),
                    fill.unwrap_or([0, 0, 0, 0]),
                )?)))
            }
            SurfaceBase::Movie { .. } => Ok(None),
            SurfaceBase::Empty => {
                let s = size.unwrap_or(SizeU32 { width: 1, height: 1 });
                Ok(Some(Arc::new(filled_texture(
                    s.width.max(1),
                    s.height.max(1),
                    [0, 0, 0, 0],
                )?)))
            }
            SurfaceBase::Screen => Ok(self.root_texture()),
        }
    }

    fn resolve_source_arc(&self, source: &SurfaceSource) -> Result<Option<Arc<Texture>>, Diag> {
        match source {
            SurfaceSource::Layer(layer)
            | SurfaceSource::Group(layer)
            | SurfaceSource::Screen(layer) => Ok(self.layer_texture(layer)),
            SurfaceSource::Snapshot(id) => Ok(self
                .snapshots
                .get(id)
                .and_then(|t| t.pixels.clone())),
            SurfaceSource::Base(base) => match base {
                SurfaceBase::Asset { key, .. } => Ok(self.asset_texture(key)),
                SurfaceBase::Movie { .. } => Ok(None),
                SurfaceBase::Screen => Ok(self.root_texture()),
                SurfaceBase::Solid { .. } | SurfaceBase::Empty => self.base_texture(base, None),
            },
            SurfaceSource::Root => Ok(self.root_texture()),
        }
    }

    fn root_texture(&self) -> Option<Arc<Texture>> {
        let root = LayerId::new(b":/W0".to_vec());
        self.layers
            .get(&root)
            .and_then(|l| l.current.as_ref())
            .and_then(|t| t.pixels.clone())
    }
}

fn target_old_or_source(
    target_is_source: bool,
    old_pixels: &Option<Arc<Texture>>,
    source_arc: &Option<Arc<Texture>>,
    fallback: impl FnOnce() -> Arc<Texture>,
) -> Arc<Texture> {
    if target_is_source {
        old_pixels.clone().unwrap_or_else(fallback)
    } else {
        Arc::clone(source_arc.as_ref().expect("source_arc checked"))
    }
}

fn filled_texture(width: u32, height: u32, rgba: [u8; 4]) -> Result<Texture, Diag> {
    alloc_texture(width, height, rgba)
}

/// 安全空面兜底：正常表面版本不会走到这里；即便元数据损坏（尺寸超限）
/// 也不能因兜底分配 abort，退回 1x1 透明面。
fn fallback_empty_texture(width: u32, height: u32) -> Texture {
    filled_texture(width.max(1), height.max(1), [0, 0, 0, 0]).unwrap_or(Texture {
        width: 0,
        height: 0,
        rgba: Vec::new(),
    })
}

fn fallback_empty_arc(width: u32, height: u32) -> Arc<Texture> {
    Arc::new(fallback_empty_texture(width, height))
}

/// 按官方 SIZE 语义解析目标尺寸：<=0/非有限值视为无效（调用方保持旧面），
/// 超过 0x2000 返回显式错误（官方同样返回 -1，不替换表面）。
fn scale_target_dims(dw: f64, dh: f64) -> Result<Option<(u32, u32)>, Diag> {
    if !dw.is_finite() || !dh.is_finite() || dw <= 0.0 || dh <= 0.0 {
        return Ok(None);
    }
    let rw = dw.round();
    let rh = dh.round();
    let max = f64::from(crate::texture::MAX_SURFACE_DIM);
    if rw > max || rh > max {
        return Err(error::recoverable(
            error::code::SURFACE_TOO_LARGE,
            format!("SIZE 目标尺寸 {rw}x{rh} 超过官方上限 {max}x{max}"),
        ));
    }
    Ok(Some((
        rw.max(1.0) as u32,
        rh.max(1.0) as u32,
    )))
}

/// 把 `src` 像素复制进已有目标纹理,尽量复用目标 `Vec` 的容量。
fn copy_texture_into(dst: &mut Texture, src: &Texture) {
    dst.width = src.width;
    dst.height = src.height;
    if dst.rgba.len() != src.rgba.len() {
        dst.rgba.resize(src.rgba.len(), 0);
    }
    dst.rgba.copy_from_slice(&src.rgba);
}

fn scene_alloc_diag(err: &'static str) -> Diag {
    let code = if err.contains("too_large") {
        error::code::SURFACE_TOO_LARGE
    } else {
        error::code::SURFACE_ALLOC_FAILED
    };
    error::recoverable(code, format!("图像缓冲分配失败: {err}"))
}

/// 从缓冲池取一块容量足够的缓冲;池空时按需分配。
fn take_pooled(pool: &mut Vec<Vec<u8>>, min_capacity: usize) -> Result<Vec<u8>, Diag> {
    if let Some(index) = pool
        .iter()
        .enumerate()
        .filter(|(_, buf)| buf.capacity() >= min_capacity)
        .min_by_key(|(_, buf)| buf.capacity())
        .map(|(index, _)| index)
    {
        return Ok(pool.swap_remove(index));
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(min_capacity).map_err(|_| {
        error::recoverable(
            error::code::SURFACE_ALLOC_FAILED,
            format!("分配 {min_capacity} 字节图像缓冲失败"),
        )
    })?;
    Ok(buf)
}

fn take_scratch(pool: &mut Vec<Vec<u8>>, min_capacity: usize) -> Result<Vec<u8>, Diag> {
    let mut buf = take_pooled(pool, min_capacity)?;
    buf.clear();
    Ok(buf)
}

/// 取一块长度恰为 `len` 的缓冲用于整块覆写。
///
/// 复用池里同长度(或更长可截断)的缓冲,保留旧字节(调用方必须写满每个
/// 字节),省掉 `clear + resize(len, 0)` 的整图清零:过渡/缩放每次都写满
/// 输出,旧实现先清零再并行写是双倍内存流量。池不够时用 `try_reserve`
/// 分配,失败显式返回诊断而不是 abort。
fn take_scratch_for_overwrite(pool: &mut Vec<Vec<u8>>, len: usize) -> Result<Vec<u8>, Diag> {
    if let Some(index) = pool
        .iter()
        .enumerate()
        .filter(|(_, buf)| buf.len() >= len)
        .min_by_key(|(_, buf)| buf.capacity())
        .map(|(index, _)| index)
    {
        let mut buf = pool.swap_remove(index);
        buf.truncate(len);
        return Ok(buf);
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| {
        error::recoverable(
            error::code::SURFACE_ALLOC_FAILED,
            format!("分配 {len} 字节图像缓冲失败"),
        )
    })?;
    buf.resize(len, 0);
    Ok(buf)
}

/// 回收缓冲;限制数量与单块容量,避免常驻占用失控。
fn recycle_scratch(pool: &mut Vec<Vec<u8>>, buf: Vec<u8>) {
    const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;
    const MAX_POOL_LEN: usize = 8;
    if buf.capacity() == 0
        || buf.capacity() > MAX_BUFFER_BYTES
        || pool.len() >= MAX_POOL_LEN
    {
        return;
    }
    pool.push(buf);
}

/// 闭区间区域复制:目标尺寸 = 区域尺寸;越界源部分为透明。
fn copy_texture_region(src: &Texture, region: CopyRegion) -> Result<Option<Texture>, Diag> {
    let (x0, y0, x1, y1) = region.resolve(src.width, src.height);
    let w = x1 - x0 + 1;
    let h = y1 - y0 + 1;
    if w <= 0 || h <= 0 || w > i64::from(crate::texture::MAX_SURFACE_DIM) || h > i64::from(crate::texture::MAX_SURFACE_DIM) {
        return Ok(None);
    }
    let (w, h) = (w as u32, h as u32);
    let mut texture = alloc_texture(w, h, [0, 0, 0, 0])?;
    let out = &mut texture.rgba;
    // 只遍历与源交集的行/列,按连续行段一次 memcpy(不再全图逐像素判越界)。
    let sx0 = x0.max(0);
    let sy0 = y0.max(0);
    let sx1 = x1.min(i64::from(src.width) - 1);
    let sy1 = y1.min(i64::from(src.height) - 1);
    if sx1 >= sx0 && sy1 >= sy0 {
        let row_bytes = (sx1 - sx0 + 1) as usize * 4;
        let out_stride = w as usize * 4;
        let dst_x = (sx0 - x0) as usize * 4;
        for sy in sy0..=sy1 {
            let si = ((sy as usize) * src.width as usize + sx0 as usize) * 4;
            let di = ((sy - y0) as usize) * out_stride + dst_x;
            out[di..di + row_bytes].copy_from_slice(&src.rgba[si..si + row_bytes]);
        }
    }
    Ok(Some(texture))
}

fn is_in_place_filter_name(name: &str) -> bool {
    matches!(
        name,
        "rotation" | "rotation2" | "resize" | "trim" | "meido" | "saido" | "akarusa" | "mono"
            | "sepia" | "mosaic" | "blur" | "blur2" | "blur3" | "blur4" | "blur5" | "blur6"
            | "diffusion" | "whirlpool" | "raster" | "raster2" | "raster3"
    )
}

impl SurfaceStore {
    fn note_image_output(&mut self, layer: &LayerId) {
        if !self.perf_enabled {
            return;
        }
        let Some(bytes) = self
            .layers
            .get(layer)
            .and_then(|l| l.current.as_ref())
            .map(|t| t.bytes)
        else {
            return;
        };
        self.perf.image_calls.set(self.perf.image_calls.get() + 1);
        self.perf
            .image_output_bytes
            .set(self.perf.image_output_bytes.get() + bytes);
    }

    /// 图像动作快路径:目标已是当前表面时直接原地改写(COW),避免整张
    /// 克隆、新 `SurfaceTex`/`Texture` 外壳和 BTreeMap 重插。
    ///
    /// 返回 `None` 表示目标不存在/非当前代次或动作需要旧路径(如创建、
    /// 过渡混合),调用方走通用路径。
    #[allow(clippy::too_many_arguments)]
    fn try_apply_image_in_place(
        &mut self,
        frame: u64,
        target: &LayerId,
        source: &SurfaceSource,
        source_arc: Option<&Arc<Texture>>,
        source2: Option<&SurfaceSource>,
        source3: Option<&SurfaceSource>,
        target_is_source: bool,
        action_lc: &str,
        params: &ImageParams,
        region: Option<(i64, i64, i64, i64)>,
    ) -> Option<Result<SurfaceAck, yu_log::Diag>> {
        let current = self.layers.get(target)?.current.as_ref()?;
        let current_pixels = current.pixels.as_deref()?;
        let (cur_w, cur_h) = (current_pixels.width, current_pixels.height);
        macro_rules! try_ack {
            ($e:expr) => {
                match $e {
                    Some(Ok(ack)) => ack,
                    Some(Err(diag)) => return Some(Err(diag)),
                    None => return None,
                }
            };
        }
        let unchanged = |store: &mut Self| {
            Some(Ok(store.unchanged_ack(target, frame, None)))
        };
        let ack = match action_lc {
            "rectpaint" | "rectpaint2" | "rectpaint3" => {
                if params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some()
                {
                    return unchanged(self);
                }
                let Some(set) = params.set else {
                    return unchanged(self);
                };
                let act = match action_lc {
                    "rectpaint" => yu_gfx::ImageAction::RectPaint,
                    "rectpaint2" => yu_gfx::ImageAction::RectPaint2,
                    _ => yu_gfx::ImageAction::RectPaint3,
                };
                let full = match region {
                    None => true,
                    Some((x, y, x2, y2)) => {
                        x <= 0
                            && y <= 0
                            && x2 >= i64::from(cur_w) - 1
                            && y2 >= i64::from(cur_h) - 1
                    }
                };
                if full && matches!(action_lc, "rectpaint" | "rectpaint3") {
                    // 旧像素唯一且非共享时直接原地覆写(并行填色);否则整层
                    // 覆写不需要保留旧像素,写池化新缓冲省一次整图 COW 拷贝。
                    let unique = self
                        .layers
                        .get(target)
                        .and_then(|l| l.current.as_ref())
                        .is_some_and(|t| {
                            Arc::strong_count(t) == 1
                                && t.pixels
                                    .as_ref()
                                    .is_some_and(|p| Arc::strong_count(p) == 1)
                        });
                    if unique {
                        self.rewrite_image_pixels_with_pool(target, frame, |texture, _pool| {
                            imageop::fill_rect_paint_full(&mut texture.rgba, act, set);
                        })?
                    } else {
                        try_ack!(self.replace_image_pixels_with_pool(target, frame, |old, pool| {
                            let old = old.expect("target pixels checked");
                            let mut out = take_scratch_for_overwrite(pool, old.rgba.len())?;
                            imageop::fill_rect_paint_full(&mut out, act, set);
                            Ok(Texture {
                                width: old.width,
                                height: old.height,
                                rgba: out,
                            })
                        }))
                    }
                } else {
                    self.rewrite_image_pixels(target, frame, |texture| {
                        let _ = imageop::apply_rect_paint(texture, act, set, region);
                    })?
                }
            }
            "reverse" if target_is_source || source_arc.is_some() => {
                let src_arc = if target_is_source {
                    None
                } else {
                    source_arc.cloned()
                };
                try_ack!(self.replace_image_pixels_with_pool(target, frame, |old, pool| {
                    let src = match &src_arc {
                        Some(src) => src.as_ref(),
                        None => old.expect("target pixels checked"),
                    };
                    let mut out = take_scratch_for_overwrite(pool, src.rgba.len())?;
                    for (dst, px) in out.chunks_exact_mut(4).zip(src.rgba.chunks_exact(4)) {
                        dst[0] = 255 - px[0];
                        dst[1] = 255 - px[1];
                        dst[2] = 255 - px[2];
                        dst[3] = px[3];
                    }
                    Ok(Texture {
                        width: src.width,
                        height: src.height,
                        rgba: out,
                    })
                }))
            }
            "reverse" | "horizontal" | "vertical" => {
                self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    match action_lc {
                        "reverse" => imageop::apply_reverse(texture),
                        "horizontal" => imageop::apply_horizontal(texture),
                        _ => imageop::apply_vertical(texture),
                    }
                })?
            }
            "resize" => {
                let (x, y, x2, y2) = (
                    params.x.unwrap_or(0.0).round() as i64,
                    params.y.unwrap_or(0.0).round() as i64,
                    params.x2.unwrap_or(0.0).round() as i64,
                    params.y2.unwrap_or(0.0).round() as i64,
                );
                let new_w = i64::from(cur_w) + x + x2;
                let new_h = i64::from(cur_h) + y + y2;
                let max_dim = i64::from(crate::texture::MAX_SURFACE_DIM);
                if new_w < 1 || new_h < 1 {
                    return unchanged(self);
                }
                if new_w > max_dim {
                    return Some(Err(error::recoverable(
                        error::code::SURFACE_TOO_LARGE,
                        format!("RESIZE 目标宽度 {new_w} 超过官方上限 {max_dim}"),
                    )));
                }
                self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    let _ = imageop::apply_resize(texture, x, y, x2, y2);
                })?
            }
            "trim" => {
                let mask = params.set.unwrap_or(0);
                self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    imageop::apply_trim(texture, mask);
                })?
            }
            "meido" => {
                let Some(set) = params.set else {
                    return unchanged(self);
                };
                self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    imageop::apply_meido(texture, set);
                })?
            }
            "rotation" | "rotation2" => {
                let set = params.set.unwrap_or(0);
                self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    imagefilters::apply_rotation(texture, set);
                })?
            }
            "saido" | "akarusa" | "mono" | "mosaic" | "blur" | "blur2" | "blur3"
            | "blur4" | "blur5" | "blur6" | "diffusion" | "whirlpool" | "raster"
            | "raster2" | "raster3" | "sepia" => {
                let set = params.set.unwrap_or(0);
                let set2 = params.set2.unwrap_or(0);
                let alpha_aware = params.alpha_aware;
                let mut seed = self.diffusion_seed;
                let ack = self.rewrite_image_pixels(target, frame, |texture| {
                    if !target_is_source {
                        if let Some(src) = source_arc {
                            copy_texture_into(texture, src);
                        }
                    }
                    match action_lc {
                        "saido" => imagefilters::apply_saido(texture, set),
                        "akarusa" => imagefilters::apply_akarusa(texture, set),
                        "mono" => imagefilters::apply_mono(texture, set),
                        "mosaic" => imagefilters::apply_mosaic(texture, set),
                        "blur" | "blur4" => {
                            imagefilters::apply_blur(texture, set.max(1), alpha_aware)
                        }
                        "blur2" => {
                            imagefilters::apply_blur_h(texture, set.max(1), alpha_aware)
                        }
                        "blur3" => {
                            imagefilters::apply_blur_v(texture, set.max(1), alpha_aware)
                        }
                        "blur5" => imagefilters::apply_blur_alpha_mask(texture, set.max(1)),
                        "blur6" => {
                            if alpha_aware {
                                imagefilters::apply_blur_alpha_mask(texture, set.max(1))
                            } else {
                                imagefilters::apply_blur(texture, set.max(1), false)
                            }
                        }
                        "diffusion" => imagefilters::apply_diffusion(texture, set, &mut seed),
                        "whirlpool" => imagefilters::apply_whirlpool(texture, set),
                        "raster" => imagefilters::apply_raster(
                            texture,
                            set,
                            set2,
                            imagefilters::RasterAxis::Horizontal,
                        ),
                        "raster2" => imagefilters::apply_raster(
                            texture,
                            set,
                            set2,
                            imagefilters::RasterAxis::Vertical,
                        ),
                        "raster3" => imagefilters::apply_raster(
                            texture,
                            set,
                            set2,
                            imagefilters::RasterAxis::Both,
                        ),
                        _ => imagefilters::apply_sepia(texture),
                    }
                })?;
                self.diffusion_seed = seed;
                ack
            }
            "size" | "size2" | "size3" | "size4" | "size5" => {
                let (Some(dw), Some(dh)) = (params.sx, params.sy) else {
                    return unchanged(self);
                };
                let partial_region = params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some();
                if partial_region {
                    return unchanged(self);
                }
                let (dw, dh) = match scale_target_dims(dw, dh) {
                    Ok(Some(dims)) => dims,
                    Ok(None) => return unchanged(self),
                    Err(e) => return Some(Err(e)),
                };
                let bilinear = matches!(
                    action_lc,
                    "size2" | "size3" | "size4" | "size5"
                );
                let full_region = region.is_none()
                    || region
                        == Some((0, 0, i64::from(cur_w) - 1, i64::from(cur_h) - 1));
                if target_is_source
                    && full_region
                    && dw == cur_w
                    && dh == cur_h
                    && !self
                        .layers
                        .get(target)
                        .is_some_and(|layer| layer.meta.blank)
                {
                    return unchanged(self);
                }
                let cache_src = if target_is_source {
                    None
                } else {
                    match source {
                        SurfaceSource::Layer(src_layer) => Some((
                            src_layer.clone(),
                            self.version_of(src_layer),
                        )),
                        _ => None,
                    }
                };
                if let Some((src_layer, src_version)) = &cache_src {
                    let target_version = self.version_of(target);
                    if let Some(cache) = self.size_cache.get(target) {
                        if cache.src == *src_layer
                            && cache.src_version == *src_version
                            && cache.dw == dw
                            && cache.dh == dh
                            && cache.bilinear == bilinear
                            && cache.region == region
                            && cache.result_version == target_version
                        {
                            return Some(Ok(SurfaceAck {
                                version: target_version,
                            }));
                        }
                    }
                }
                let ack = try_ack!(self.replace_image_pixels_with_pool(
                    target,
                    frame,
                    |old, pool| {
                        let need = checked_rgba_len(dw, dh)?;
                        let src = if target_is_source {
                            old.expect("target pixels checked")
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let mut out = take_scratch_for_overwrite(pool, need)?;
                        scale_region_into(src, dw, dh, region, bilinear, &mut out)
                            .map_err(scene_alloc_diag)?;
                        Ok(Texture {
                            width: dw,
                            height: dh,
                            rgba: out,
                        })
                    },
                ));
                if let Some((src_layer, src_version)) = cache_src {
                    self.size_cache.insert(
                        target.clone(),
                        SizeCacheEntry {
                            src: src_layer,
                            src_version,
                            dw,
                            dh,
                            bilinear,
                            region,
                            result_version: ack.version,
                        },
                    );
                }
                ack
            }
            "merge" | "merge2" | "xor" | "and" | "mask_alpha" => {
                if target_is_source {
                    return None;
                }
                let src = source_arc?;
                if action_lc == "mask_alpha"
                    && (cur_w != src.width || cur_h != src.height)
                {
                    return unchanged(self);
                }
                let dx = params.x.map(|v| v.round() as i64).unwrap_or(0);
                let dy = params.y.map(|v| v.round() as i64).unwrap_or(0);
                let source_alpha = params.source_alpha.clamp(0, 256) as u32;
                let target_alpha = params.target_alpha.clamp(0, 256) as u32;
                // 合并族恒等快路径:先判掉完全无写入/no-op,避免
                // `rewrite_image_pixels` 在目标像素被场景共享时整张 COW
                // 克隆(1332×3351 立绘约 17.8MB,典型 1.5ms/次,实际只改
                // 1 个像素或全透明上层)。官方 MERGE/MERGE2 在 ua=0 时
                // 权重为 0;MERGE2 在 dstA=256 时同样恒等(dstA<256 会
                // 压暗下层 alpha,不能跳过)。
                if matches!(action_lc, "merge" | "merge2") {
                    let uw = i64::from(src.width);
                    let uh = i64::from(src.height);
                    let intersection_empty = dx.max(0) >= (dx + uw).min(i64::from(cur_w))
                        || dy.max(0) >= (dy + uh).min(i64::from(cur_h));
                    let identity_alpha = action_lc == "merge" || target_alpha == 256;
                    let transparent_identity = identity_alpha
                        && (source_alpha == 0
                            || src.rgba.chunks_exact(4).all(|p| p[3] == 0));
                    if intersection_empty || transparent_identity {
                        // 像素不变但官方仍写一次目标表面(版本推进/dirty/blank 清除),
                        // 不能直接 unchanged_ack:文本字形链按表面版本提交。
                        let ack = self.touch_image_pixels(target, frame)?;
                        self.note_image_output(target);
                        return Some(Ok(ack));
                    }
                }
                self.rewrite_image_pixels(target, frame, |lower| match action_lc {
                    "merge" => imagefilters::apply_merge_at_layers(
                        lower,
                        src,
                        false,
                        dx,
                        dy,
                        source_alpha,
                        256,
                    ),
                    "merge2" => imagefilters::apply_merge_at_layers(
                        lower,
                        src,
                        true,
                        dx,
                        dy,
                        source_alpha,
                        target_alpha,
                    ),
                    "xor" => imagefilters::apply_bitwise_at(lower, src, true, dx, dy),
                    "and" => imagefilters::apply_bitwise_at(lower, src, false, dx, dy),
                    _ => {
                        let n = (lower.width as usize).saturating_mul(lower.height as usize);
                        for i in 0..n {
                            lower.rgba[i * 4 + 3] = src.rgba[i * 4];
                        }
                    }
                })?
            }
            "transition" | "transition2" => {
                let is_t2 = action_lc == "transition2";
                let Some(source2) = source2 else {
                    return unchanged(self);
                };
                let to = match self.resolve_source_arc(source2) {
                    Ok(Some(t)) => t,
                    Ok(None) => return unchanged(self),
                    Err(e) => return Some(Err(e)),
                };
                let anchored = is_t2 || params.x.is_some() || params.y.is_some();
                let set = params.set.unwrap_or(0);
                let set2 = params.set2.unwrap_or(0);
                let mask = if is_t2 {
                    let Some(source3) = source3 else {
                        return unchanged(self);
                    };
                    match self.resolve_source_arc(source3) {
                        Ok(Some(mask)) => Some(mask),
                        Ok(None) => return unchanged(self),
                        Err(e) => return Some(Err(e)),
                    }
                } else {
                    None
                };
                let transition_sources = if is_t2 || anchored {
                    None
                } else {
                    match (source, source2) {
                        (SurfaceSource::Layer(from), SurfaceSource::Layer(to)) => Some((
                            from.clone(),
                            self.version_of(from),
                            to.clone(),
                            self.version_of(to),
                        )),
                        _ => None,
                    }
                };
                if let Some((from, from_version, to_name, to_version)) = &transition_sources {
                    let target_version = self.version_of(target);
                    if let Some(cache) = self.transition_cache.get(target) {
                        if cache.from == *from
                            && cache.from_version == *from_version
                            && cache.to == *to_name
                            && cache.to_version == *to_version
                            && cache.set == set
                            && cache.result_version == target_version
                        {
                            return Some(Ok(SurfaceAck {
                                version: target_version,
                            }));
                        }
                    }
                }
                let ack = if !anchored {
                    try_ack!(self.replace_image_pixels_with_pool(target, frame, |old, pool| {
                        let from_tex = if target_is_source {
                            old.expect("target pixels checked")
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let need = checked_rgba_len(to.width, to.height)?;
                        let mut out = take_scratch_for_overwrite(pool, need)?;
                        imageop::blend_transition_into(from_tex, &to, set, &mut out);
                        Ok(Texture {
                            width: to.width,
                            height: to.height,
                            rgba: out,
                        })
                    }))
                } else {
                    try_ack!(self.replace_image_pixels_with_pool(target, frame, |old, pool| {
                        let base_old = old.expect("target pixels checked");
                        let from_tex = if target_is_source {
                            base_old
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let mut out = take_scratch(pool, base_old.rgba.len())?;
                        out.clear();
                        out.extend_from_slice(&base_old.rgba);
                        let mut tex = Texture {
                            width: base_old.width,
                            height: base_old.height,
                            rgba: out,
                        };
                        let dx = params.x.map(|v| v.round() as i64).unwrap_or(0);
                        let dy = params.y.map(|v| v.round() as i64).unwrap_or(0);
                        if is_t2 {
                            let mask = mask.as_ref().expect("mask resolved");
                            Ok(imageop::transition2_into(
                                tex, from_tex, &to, mask, dx, dy, set, set2,
                            ))
                        } else {
                            imageop::transition_into_mut(&mut tex, from_tex, &to, dx, dy, set);
                            Ok(tex)
                        }
                    }))
                };
                if let Some((from, from_version, to_name, to_version)) = transition_sources {
                    self.transition_cache.insert(
                        target.clone(),
                        TransitionCacheEntry {
                            from,
                            from_version,
                            to: to_name,
                            to_version,
                            set,
                            result_version: ack.version,
                        },
                    );
                }
                ack
            }
            _ => return unchanged(self),
        };
        self.note_image_output(target);
        Some(Ok(ack))
    }

    fn apply_image(
        &mut self,
        frame: u64,
        target: &LayerId,
        source: &SurfaceSource,
        source2: Option<&SurfaceSource>,
        source3: Option<&SurfaceSource>,
        action: &str,
        params: &ImageParams,
    ) -> Result<SurfaceAck, yu_log::Diag> {
        // 未取证/参数缺失的图像命令不得触碰表面,即使目标尚未存在也不得
        // 继续落到动作分支里执行。
        if !params.executable {
            let old = self.layers.get(target).and_then(|l| l.current.clone());
            return Ok(self.unchanged_ack(target, frame, old.as_ref()));
        }
        let target_is_source = matches!(source, SurfaceSource::Layer(k) if k == target);
        // 源缺失:保持目标旧版本(不分配新版本号)。
        let source_arc: Option<Arc<Texture>> = if target_is_source {
            None
        } else {
            match self.resolve_source_arc(source)? {
                Some(t) => Some(t),
                None => {
                    let old = self.layers.get(target).and_then(|l| l.current.clone());
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                }
            }
        };
        let action_lc = action.to_ascii_lowercase();
        let region = match (params.x, params.y, params.x2, params.y2) {
            (Some(x), Some(y), Some(x2), Some(y2))
                if !matches!(action_lc.as_str(), "transition" | "transition2") =>
            {
                Some((
                    x.round() as i64,
                    y.round() as i64,
                    x2.round() as i64,
                    y2.round() as i64,
                ))
            }
            _ => None,
        };
        if let Some(result) = self.try_apply_image_in_place(
            frame,
            target,
            source,
            source_arc.as_ref(),
            source2,
            source3,
            target_is_source,
            &action_lc,
            params,
            region,
        ) {
            return result;
        }
        let old = self.layers.get(target).and_then(|l| l.current.clone());
        let old_meta = old.as_ref().map(|t| t.meta.clone()).unwrap_or_default();
        let old_pixels = old.as_ref().and_then(|t| t.pixels.clone());
        let (old_w, old_h) = old
            .as_ref()
            .map(|t| (t.width.max(1), t.height.max(1)))
            .unwrap_or((1, 1));
        // 目标旧像素(共享 Arc;真正需要可变工作副本的动作才 clone)。
        let target_old = |old_pixels: &Option<Arc<Texture>>| -> Arc<Texture> {
            old_pixels
                .clone()
                .unwrap_or_else(|| fallback_empty_arc(old_w, old_h))
        };
        // 以「源」为输入的变换:target_is_source 时源 = 目标旧像素,
        // 否则直接借用源 Arc(调用方只在原地滤波时才 clone 一次)。
        let source_for_work = |old_pixels: &Option<Arc<Texture>>,
                               source_arc: &Option<Arc<Texture>>| -> Arc<Texture> {
            if target_is_source {
                target_old(old_pixels)
            } else {
                Arc::clone(source_arc.as_ref().expect("source_arc checked"))
            }
        };

        let output: Texture = match action_lc.as_str() {
            "rectpaint" | "rectpaint2" | "rectpaint3" => {
                if params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some()
                {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                }
                let Some(set) = params.set else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let act = match action_lc.as_str() {
                    "rectpaint" => yu_gfx::ImageAction::RectPaint,
                    "rectpaint2" => yu_gfx::ImageAction::RectPaint2,
                    _ => yu_gfx::ImageAction::RectPaint3,
                };
                let mut work = target_old(&old_pixels).as_ref().clone();
                let _ = imageop::apply_rect_paint(&mut work, act, set, region);
                work
            }
            "reverse" | "horizontal" | "vertical" => {
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                match action_lc.as_str() {
                    "reverse" => imageop::apply_reverse(&mut work),
                    "horizontal" => imageop::apply_horizontal(&mut work),
                    _ => imageop::apply_vertical(&mut work),
                }
                work
            }
            "resize" => {
                let (x, y, x2, y2) = (
                    params.x.unwrap_or(0.0).round() as i64,
                    params.y.unwrap_or(0.0).round() as i64,
                    params.x2.unwrap_or(0.0).round() as i64,
                    params.y2.unwrap_or(0.0).round() as i64,
                );
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                if imageop::apply_resize(&mut work, x, y, x2, y2).is_err() {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                }
                work
            }
            "trim" => {
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                imageop::apply_trim(&mut work, params.set.unwrap_or(0));
                work
            }
            "meido" => {
                let Some(set) = params.set else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                imageop::apply_meido(&mut work, set);
                work
            }
            "rotation" | "rotation2" => {
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                imagefilters::apply_rotation(&mut work, params.set.unwrap_or(0));
                work
            }
            "saido" | "akarusa" | "mono" | "mosaic" | "blur" | "blur2" | "blur3"
            | "blur4" | "blur5" | "blur6" | "diffusion" | "whirlpool" | "raster"
            | "raster2" | "raster3" => {
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                let set = params.set.unwrap_or(0);
                let set2 = params.set2.unwrap_or(0);
                match action_lc.as_str() {
                    "saido" => imagefilters::apply_saido(&mut work, set),
                    "akarusa" => imagefilters::apply_akarusa(&mut work, set),
                    "mono" => imagefilters::apply_mono(&mut work, set),
                    "mosaic" => imagefilters::apply_mosaic(&mut work, set),
                    "blur" | "blur4" => {
                        imagefilters::apply_blur(&mut work, set.max(1), params.alpha_aware)
                    }
                    "blur2" => {
                        imagefilters::apply_blur_h(&mut work, set.max(1), params.alpha_aware)
                    }
                    "blur3" => {
                        imagefilters::apply_blur_v(&mut work, set.max(1), params.alpha_aware)
                    }
                    "blur5" => imagefilters::apply_blur_alpha_mask(&mut work, set.max(1)),
                    "blur6" => {
                        if params.alpha_aware {
                            imagefilters::apply_blur_alpha_mask(&mut work, set.max(1))
                        } else {
                            imagefilters::apply_blur(&mut work, set.max(1), false)
                        }
                    }
                    "diffusion" => {
                        imagefilters::apply_diffusion(&mut work, set, &mut self.diffusion_seed)
                    }
                    "whirlpool" => imagefilters::apply_whirlpool(&mut work, set),
                    "raster" => imagefilters::apply_raster(
                        &mut work,
                        set,
                        set2,
                        imagefilters::RasterAxis::Horizontal,
                    ),
                    "raster2" => imagefilters::apply_raster(
                        &mut work,
                        set,
                        set2,
                        imagefilters::RasterAxis::Vertical,
                    ),
                    "raster3" => imagefilters::apply_raster(
                        &mut work,
                        set,
                        set2,
                        imagefilters::RasterAxis::Both,
                    ),
                    _ => {}
                }
                work
            }
            "sepia" => {
                let mut work = source_for_work(&old_pixels, &source_arc).as_ref().clone();
                imagefilters::apply_sepia(&mut work);
                work
            }
            "size" | "size2" | "size3" | "size4" | "size5" => {
                let (Some(dw), Some(dh)) = (params.sx, params.sy) else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let partial_region = params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some();
                if partial_region {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                }
                let Some((dw, dh)) = scale_target_dims(dw, dh)? else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let bilinear = matches!(
                    action_lc.as_str(),
                    "size2" | "size3" | "size4" | "size5"
                );
                let src = source_for_work(&old_pixels, &source_arc);
                scale_region(&src, dw, dh, region, bilinear).map_err(scene_alloc_diag)?
            }
            "merge" | "merge2" | "xor" | "and" | "mask_alpha" => {
                let dx = params.x.map(|v| v.round() as i64).unwrap_or(0);
                let dy = params.y.map(|v| v.round() as i64).unwrap_or(0);
                // 上层只读 Arc;下层(目标旧像素)才需要可变副本。
                let upper = target_old_or_source(
                    target_is_source,
                    &old_pixels,
                    &source_arc,
                    || fallback_empty_arc(old_w, old_h),
                );
                let mut lower = old_pixels
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| fallback_empty_texture(old_w, old_h));
                match action_lc.as_str() {
                    "merge" => {
                        imagefilters::apply_merge_at_layers(
                            &mut lower,
                            &upper,
                            false,
                            dx,
                            dy,
                            params.source_alpha.clamp(0, 256) as u32,
                            256,
                        );
                    }
                    "merge2" => {
                        imagefilters::apply_merge_at_layers(
                            &mut lower,
                            &upper,
                            true,
                            dx,
                            dy,
                            params.source_alpha.clamp(0, 256) as u32,
                            params.target_alpha.clamp(0, 256) as u32,
                        );
                    }
                    "xor" => imagefilters::apply_bitwise_at(&mut lower, &upper, true, dx, dy),
                    "and" => imagefilters::apply_bitwise_at(&mut lower, &upper, false, dx, dy),
                    _ => {
                        if lower.width == upper.width && lower.height == upper.height {
                            let n = (lower.width as usize).saturating_mul(lower.height as usize);
                            for i in 0..n {
                                lower.rgba[i * 4 + 3] = upper.rgba[i * 4];
                            }
                        } else {
                            return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                        }
                    }
                }
                lower
            }
            "transition" | "transition2" => {
                let is_t2 = action_lc == "transition2";
                let target_arc = target_old(&old_pixels);
                let aux = |s: &SurfaceSource| -> Result<Option<Arc<Texture>>, Diag> {
                    match s {
                        SurfaceSource::Layer(k) if k == target => {
                            Ok(Some(Arc::clone(&target_arc)))
                        }
                        _ => self.resolve_source_arc(s),
                    }
                };
                let Some(source2) = source2 else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let Some(to) = aux(source2)? else {
                    return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                };
                let anchored = is_t2 || params.x.is_some() || params.y.is_some();
                let set = params.set.unwrap_or(0);
                let set2 = params.set2.unwrap_or(0);
                let source_ref = if target_is_source {
                    Arc::clone(&target_arc)
                } else {
                    Arc::clone(source_arc.as_ref().expect("source_arc checked"))
                };
                if !anchored {
                    imageop::try_blend_transition(&source_ref, &to, set)
                        .map_err(scene_alloc_diag)?
                } else {
                    let dx = params.x.map(|v| v.round() as i64).unwrap_or(0);
                    let dy = params.y.map(|v| v.round() as i64).unwrap_or(0);
                    let base = if target_is_source {
                        // `target_old` 已被 source_ref 共享;这里要独立可变副本。
                        target_arc.as_ref().clone()
                    } else {
                        old_pixels
                            .as_deref()
                            .cloned()
                            .unwrap_or_else(|| fallback_empty_texture(old_w, old_h))
                    };
                    if is_t2 {
                        let Some(source3) = source3 else {
                            return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                        };
                        let Some(mask) = aux(source3)? else {
                            return Ok(self.unchanged_ack(target, frame, old.as_ref()));
                        };
                        imageop::transition2_into(
                            base,
                            &source_ref,
                            &to,
                            &mask,
                            dx,
                            dy,
                            set,
                            set2,
                        )
                    } else {
                        imageop::transition_into(base, &source_ref, &to, dx, dy, set)
                    }
                }
            }
            _ => {
                // 未知/纯文本动作不改像素。
                let _ = is_in_place_filter_name(&action_lc);
                return Ok(self.unchanged_ack(target, frame, old.as_ref()));
            }
        };
        let mut meta = old_meta;
        meta.width = output.width;
        meta.height = output.height;
        meta.display_size = Some(SizeU32 {
            width: output.width,
            height: output.height,
        });
        meta.blank = false;
        if self.perf_enabled {
            self.perf.image_calls.set(self.perf.image_calls.get() + 1);
            self.perf
                .image_output_bytes
                .set(self.perf.image_output_bytes.get() + output.rgba.len() as u64);
        }
        let tex = self.make_tex(meta, Arc::new(output));
        Ok(self.replace(target, tex, frame))
    }

    fn unchanged_ack(
        &mut self,
        layer: &LayerId,
        _frame: u64,
        old: Option<&Arc<SurfaceTex>>,
    ) -> SurfaceAck {
        let version = match old {
            Some(t) => t.version,
            None => {
                let existing = self
                    .layers
                    .get(layer)
                    .and_then(|l| l.current.as_ref())
                    .map(|t| t.version);
                match existing {
                    Some(version) => version,
                    None => self.alloc_version(),
                }
            }
        };
        SurfaceAck { version }
    }
}

impl SurfaceStore {
    fn apply_base(
        &mut self,
        layer: &LayerId,
        base: &SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
        frame: u64,
        is_reset: bool,
    ) -> Result<SurfaceAck, Diag> {
        let mut s = size;
        if let Some(sz) = s.as_mut() {
            sz.width = sz.width.max(1);
            sz.height = sz.height.max(1);
        }
        // 官方尺寸检查先于像素分配；超限/分�失败保留旧表面。
        if let Some(sz) = s {
            checked_rgba_len(sz.width, sz.height)?;
        }
        let mut meta = SurfaceMeta {
            width: s.map(|s| s.width).unwrap_or(0),
            height: s.map(|s| s.height).unwrap_or(1),
            display_size: s,
            ..SurfaceMeta::default()
        };
        let mut pixels = self.base_texture(base, s)?;
        if pixels.is_none() {
            if let Some(f) = fill {
                let sz = s.unwrap_or(SizeU32 { width: 1, height: 1 });
                pixels = Some(Arc::new(filled_texture(
                    sz.width.max(1),
                    sz.height.max(1),
                    f,
                )?));
            }
        }
        let Some(pixels) = pixels else {
            // `CG[FILE]` 失败:保留旧表面(官方失败返回 -1,旧 +0x90 不动)。
            if is_reset {
                if let Some(old) = self.layers.get(layer).and_then(|l| l.current.as_ref()) {
                    return Ok(SurfaceAck {
                        version: old.version,
                    });
                }
            }
            let s = s.unwrap_or(SizeU32 { width: 1, height: 1 });
            let tex = self.make_tex(
                meta,
                Arc::new(filled_texture(s.width, s.height, [0, 0, 0, 0])?),
            );
            return Ok(self.replace(layer, tex, frame));
        };
        let (w, h) = (pixels.width, pixels.height);
        meta.width = w;
        meta.height = h;
        meta.display_size = Some(SizeU32 { width: w, height: h });
        if let SurfaceBase::Asset { key: file, .. } = base {
            meta.file = Some(file.clone());
        }
        meta.blank = matches!(
            base,
            SurfaceBase::Solid { fill: Some(fill), .. }
                if *fill == TRANSPARENT_GRAY_RGBA
        );
        let tex = self.make_tex(meta, pixels);
        Ok(self.replace(layer, tex, frame))
    }

    /// 新建层表面(`CG[FILE]` 首建)。
    pub fn create(
        &mut self,
        layer: &LayerId,
        base: &SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
        frame: u64,
    ) -> Result<SurfaceAck, Diag> {
        self.apply_base(layer, base, size, fill, frame, false)
    }

    /// 重置层基面(`CG[FILE]` 成功替换);失败保留旧表面与旧版本。
    pub fn reset_base(
        &mut self,
        layer: &LayerId,
        base: &SurfaceBase,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
        frame: u64,
    ) -> Result<SurfaceAck, Diag> {
        self.apply_base(layer, base, size, fill, frame, true)
    }

    /// `LOAD[ID]`:重建层表面。
    pub fn load(
        &mut self,
        layer: &LayerId,
        source: &SurfaceSource,
        size: Option<SizeU32>,
        fill: Option<[u8; 4]>,
        frame: u64,
    ) -> Result<SurfaceAck, Diag> {
        let mut base = match source {
            SurfaceSource::Base(b) => b.clone(),
            _ => SurfaceBase::Empty,
        };
        if let Some(f) = fill {
            base = SurfaceBase::Solid {
                fill: Some(f),
                size,
            };
        }
        if let Some(sz) = size {
            checked_rgba_len(sz.width.max(1), sz.height.max(1))?;
        }
        let mut meta = SurfaceMeta {
            width: size.map(|s| s.width).unwrap_or(0),
            height: size.map(|s| s.height).unwrap_or(1),
            display_size: size,
            ..SurfaceMeta::default()
        };
        let pixels = match self.base_texture(&base, size)? {
            Some(texture) => texture,
            None => Arc::new(filled_texture(1, 1, [0, 0, 0, 0])?),
        };
        let (w, h) = (pixels.width, pixels.height);
        meta.width = w;
        meta.height = h;
        if let SurfaceBase::Asset { key: file, .. } = &base {
            meta.file = Some(file.clone());
        }
        meta.region = Some((0, 0, i64::from(w) - 1, i64::from(h) - 1));
        let tex = self.make_tex(meta, pixels);
        Ok(self.replace(layer, tex, frame))
    }

    /// `'P'` 换页:清空层表面像素(保留尺寸/元数据)。
    pub fn clear(&mut self, layer: &LayerId, frame: u64) -> Result<SurfaceAck, Diag> {
        let old = self.layers.get(layer).and_then(|l| l.current.clone());
        let (w, h) = old
            .as_ref()
            .map(|t| (t.width.max(1), t.height.max(1)))
            .unwrap_or((1, 1));
        let mut meta = old.as_ref().map(|t| t.meta.clone()).unwrap_or_default();
        meta.blank = false;
        let tex = self.make_tex(meta, Arc::new(filled_texture(w, h, [0, 0, 0, 0])?));
        Ok(self.replace(layer, tex, frame))
    }

    /// `CGEND`:释放层表面(不撤销已 COPY 到别层的像素)。
    pub fn destroy(&mut self, layer: &LayerId, _frame: u64) -> SurfaceAck {
        let mut removed_bytes = 0u64;
        if let Some(old) = self.layers.remove(layer).and_then(|mut l| l.current.take()) {
            removed_bytes = old.bytes;
            self.stats.retired += 1;
            if Arc::strong_count(&old) == 1 {
                if self.perf_enabled {
                    self.perf
                        .retire_pushed
                        .set(self.perf.retire_pushed.get() + 1);
                }
                self.retired.push(old);
            }
        }
        self.dirty_layers.remove(layer);
        self.stats.live_bytes = self.stats.live_bytes.saturating_sub(removed_bytes);
        SurfaceAck {
            version: self.alloc_version(),
        }
    }

    /// `COPY/COPY2`:独立新目标版本 + 命令时刻源快照。
    pub fn copy(
        &mut self,
        id: u64,
        dest: &LayerId,
        source: &SurfaceSource,
        region: CopyRegion,
        kind: CopyKind,
        frame: u64,
    ) -> Result<SurfaceAck, Diag> {
        let (copied, source_meta) = {
            // 整幅复制直接共享源像素 `Arc`:快照不可变语义由各处写路径
            // 的 COW(`Arc::make_mut` / 整体替换)保证,像素内容与拷贝一份
            // 逐字节相同;局部区域仍需裁剪新缓冲。
            let copied: Option<Arc<Texture>> = match region {
                CopyRegion::Full => match source {
                    SurfaceSource::Layer(layer)
                    | SurfaceSource::Group(layer)
                    | SurfaceSource::Screen(layer) => self
                        .layers
                        .get(layer)
                        .and_then(|l| l.current.as_ref())
                        .and_then(|t| t.pixels.clone()),
                    SurfaceSource::Snapshot(sid) => self
                        .snapshots
                        .get(&sid)
                        .and_then(|t| t.pixels.clone()),
                    SurfaceSource::Root => self.root_texture(),
                    SurfaceSource::Base(_) => self.resolve_source_arc(source)?,
                },
                CopyRegion::Partial { .. } => {
                    let region_tex = match source {
                        SurfaceSource::Layer(layer)
                        | SurfaceSource::Group(layer)
                        | SurfaceSource::Screen(layer) => match self
                            .layers
                            .get(layer)
                            .and_then(|l| l.current.as_ref())
                            .and_then(|t| t.pixels.as_deref())
                        {
                            Some(src) => copy_texture_region(src, region)?,
                            None => None,
                        },
                        SurfaceSource::Snapshot(sid) => match self
                            .snapshots
                            .get(&sid)
                            .and_then(|t| t.pixels.as_deref())
                        {
                            Some(src) => copy_texture_region(src, region)?,
                            None => None,
                        },
                        SurfaceSource::Root => match self.root_texture() {
                            Some(src) => copy_texture_region(&src, region)?,
                            None => None,
                        },
                        SurfaceSource::Base(_) => match self.resolve_source_arc(source)? {
                            Some(src) => copy_texture_region(&src, region)?,
                            None => None,
                        },
                    };
                    region_tex.map(Arc::new)
                }
            };
            let meta = match source {
                SurfaceSource::Layer(layer)
                | SurfaceSource::Group(layer)
                | SurfaceSource::Screen(layer) => self.layers.get(layer).map(|l| l.meta.clone()),
                _ => None,
            };
            (copied, meta)
        };
        let Some(copied) = copied else {
            // 源为空/缺失或区域无效:官方直接返回,不损目标(G3)。
            return Ok(SurfaceAck {
                version: self.version_of(dest),
            });
        };
        let mut meta = SurfaceMeta {
            width: copied.width,
            height: copied.height,
            display_size: Some(SizeU32 {
                width: copied.width,
                height: copied.height,
            }),
            source_chain: vec![id],
            ..SurfaceMeta::default()
        };
        if self.perf_enabled {
            self.perf.copy_calls.set(self.perf.copy_calls.get() + 1);
            self.perf
                .copy_bytes
                .set(self.perf.copy_bytes.get() + copied.rgba.len() as u64);
            match source {
                SurfaceSource::Root => self
                    .perf
                    .copy_source_root
                    .set(self.perf.copy_source_root.get() + 1),
                SurfaceSource::Group(_) | SurfaceSource::Screen(_) => self
                    .perf
                    .copy_source_group
                    .set(self.perf.copy_source_group.get() + 1),
                SurfaceSource::Layer(_) => self
                    .perf
                    .copy_source_layer
                    .set(self.perf.copy_source_layer.get() + 1),
                SurfaceSource::Snapshot(_) => self
                    .perf
                    .copy_source_snapshot
                    .set(self.perf.copy_source_snapshot.get() + 1),
                SurfaceSource::Base(_) => self
                    .perf
                    .copy_source_base
                    .set(self.perf.copy_source_base.get() + 1),
            }
        }
        if matches!(kind, CopyKind::Copy) {
            if let Some(src_meta) = source_meta {
                meta.file = src_meta.file;
                meta.region = src_meta.region;
                meta.origin = src_meta.origin;
                meta.display_size = Some(SizeU32 {
                    width: copied.width,
                    height: copied.height,
                });
            }
        }
        let tex = self.make_tex(meta, Arc::clone(&copied));
        self.snapshots.insert(id, Arc::clone(&tex));
        self.stats.copied += 1;
        self.stats.snapshots += 1;
        Ok(self.replace(dest, tex, frame))
    }

    /// `CGACT` 图像加工:新面或原地等价交换(按动作)。
    #[allow(clippy::too_many_arguments)]
    pub fn image(
        &mut self,
        frame: u64,
        target: &LayerId,
        source: &SurfaceSource,
        source2: Option<&SurfaceSource>,
        source3: Option<&SurfaceSource>,
        action: &str,
        params: &ImageParams,
    ) -> Result<SurfaceAck, yu_log::Diag> {
        let started = self.perf_enabled.then(std::time::Instant::now);
        let pre_target = self
            .layers
            .get(target)
            .and_then(|l| l.current.as_ref())
            .map(|t| (t.width, t.height));
        let result = self.apply_image(frame, target, source, source2, source3, action, params);
        if let Some(started) = started {
            let us = started.elapsed().as_micros() as u64;
            if us >= 500 {
                let source_dims = |s: &SurfaceSource| -> Option<(u32, u32)> {
                    match s {
                        SurfaceSource::Layer(layer)
                        | SurfaceSource::Group(layer)
                        | SurfaceSource::Screen(layer) => self
                            .layers
                            .get(layer)
                            .and_then(|l| l.current.as_ref())
                            .map(|t| (t.width, t.height)),
                        SurfaceSource::Snapshot(sid) => self
                            .snapshots
                            .get(sid)
                            .and_then(|t| t.pixels.as_ref())
                            .map(|t| (t.width, t.height)),
                        SurfaceSource::Root => self.root_texture().map(|t| (t.width, t.height)),
                        SurfaceSource::Base(SurfaceBase::Asset { key, .. }) => self
                            .asset_texture(key)
                            .map(|t| (t.width, t.height)),
                        SurfaceSource::Base(SurfaceBase::Solid { size, .. }) => {
                            size.map(|s| (s.width, s.height))
                        }
                        SurfaceSource::Base(_) => None,
                    }
                };
                log::warn!(
                    target: "yu-engine",
                    "[surface] slow image action={} target={} us={} cur={:?} src={:?} src2={:?} sx={:?} sy={:?} x={:?} y={:?} x2={:?} y2={:?}",
                    action,
                    target.display(),
                    us,
                    pre_target,
                    source_dims(source),
                    source2.and_then(source_dims),
                    params.sx,
                    params.sy,
                    params.x,
                    params.y,
                    params.x2,
                    params.y2
                );
            }
        }
        result
    }

    /// 文本/字形命令缺少可绘制像素面时的回退:保留/分配目标表面并推进版本。
    pub fn text_fallback(&mut self, target: &LayerId, frame: u64) -> SurfaceAck {
        let old = self.layers.get(target).and_then(|l| l.current.clone());
        let (w, h) = old
            .as_ref()
            .map(|t| (t.width.max(1), t.height.max(1)))
            .unwrap_or((1, 1));
        let pixels = old
            .as_ref()
            .and_then(|t| t.pixels.clone())
            .unwrap_or_else(|| fallback_empty_arc(w, h));
        let mut meta = old.as_ref().map(|t| t.meta.clone()).unwrap_or_default();
        meta.blank = false;
        let tex = self.make_tex(meta, pixels);
        self.replace(target, tex, frame)
    }

    /// `SWAP/SWAP2`:只换脚本名指向的表面(**不交换 `+0x90`** 的层内身份语义
    /// 由层 ID 重命名等价表达)。
    pub fn swap(&mut self, a: &LayerId, b: &LayerId, frame: u64, _mode: i64) -> SurfaceAck {
        let ta = self.layers.get(a).and_then(|l| l.current.clone());
        let tb = self.layers.get(b).and_then(|l| l.current.clone());
        let mut latest_ack = SurfaceAck {
            version: self.alloc_version(),
        };
        if let Some(tb_src) = tb {
            let (w, h) = (tb_src.width, tb_src.height);
            let px = tb_src
                .pixels
                .clone()
                .unwrap_or_else(|| fallback_empty_arc(w, h));
            let mut meta = tb_src.meta.clone();
            meta.width = px.width;
            meta.height = px.height;
            let tex = self.make_tex(meta, px);
            latest_ack = self.replace(a, tex, frame);
        }
        if let Some(ta_src) = ta {
            let (w, h) = (ta_src.width, ta_src.height);
            let px = ta_src
                .pixels
                .clone()
                .unwrap_or_else(|| fallback_empty_arc(w, h));
            let mut meta = ta_src.meta.clone();
            meta.width = px.width;
            meta.height = px.height;
            let tex = self.make_tex(meta, px);
            latest_ack = self.replace(b, tex, frame);
        }
        latest_ack
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{SurfaceBase, SurfaceVersionId};
    use crate::{CopyKind, CopyRegion, LayerId};

    fn layer(name: &str) -> LayerId {
        LayerId::new(name.as_bytes().to_vec())
    }

    fn create(store: &mut SurfaceStore, layer: &LayerId, fill: Option<[u8; 4]>) -> SurfaceVersionId {
        store
            .create(
                layer,
                &SurfaceBase::Solid {
                    fill,
                    size: Some(SizeU32 { width: 2, height: 2 }),
                },
                Some(SizeU32 { width: 2, height: 2 }),
                None,
                1,
            )
            .unwrap().version
    }

    fn snapshot_pixels(store: &SurfaceStore, id: u64) -> PixelSurface {
        let snap = store.snapshot(id).expect("snapshot retained");
        let px = snap.pixels.as_ref().expect("pixels");
        PixelSurface {
            width: px.width,
            height: px.height,
            rgba: px.rgba.clone(),
        }
    }

    #[test]
    fn copy_produces_independent_version_surviving_destroy() {
        let mut store = SurfaceStore::new();
        let src = layer(":/W0/A");
        let dst = layer(":/W0/B");
        let src_version = create(&mut store, &src, Some([10, 20, 30, 255]));
        let dst_version = store
            .copy(
                7,
                &dst,
                &SurfaceSource::Layer(src.clone()),
                CopyRegion::Full,
                CopyKind::Copy2,
                1,
            )
            .unwrap().version;
        assert!(dst_version > src_version);
        store.destroy(&src, 1);
        assert!(store.layer_by_id(&src).is_none());
        let snap = store.snapshot(7).expect("snapshot retained");
        assert!(snap.version >= dst_version);
        let px = snap.pixels.as_ref().expect("pixels");
        assert_eq!(&px.rgba[..4], &[10, 20, 30, 255]);
    }

    #[test]
    fn cow_write_creates_new_version_without_mutating_frozen_snapshot() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        create(&mut store, &a, Some([1, 2, 3, 255]));
        let v1 = store.layer_by_id(&a).unwrap().version;
        let frozen = store.layer_by_id(&a).unwrap();
        let params = ImageParams {
            set: Some(0x00ff0000),
            ..Default::default()
        };
        store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "rectpaint3",
                &params,
            )
            .unwrap();
        let v2 = store.layer_by_id(&a).unwrap().version;
        assert_ne!(v1, v2);
        assert_eq!(frozen.version, v1);
    }

    #[test]
    fn swap_moves_surface_between_layer_names_with_new_versions() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        let b = layer(":/W0/B");
        create(&mut store, &a, Some([255, 0, 0, 255]));
        create(&mut store, &b, Some([0, 0, 255, 255]));
        let before_a = store.layer_by_id(&a).unwrap().version;
        store.swap(&a, &b, 2, 1);
        // 官方只换对象名(SWAP 不动对象内 +0x90);按层名解析即表面互换,
        // 版本必须更新(渲染上传缓存按版本键)。
        assert_ne!(store.layer_by_id(&a).unwrap().version, before_a);
        assert_eq!(store.sample_layer_by_id(&a, 0, 0), Some([0, 0, 255, 255]));
        assert_eq!(store.sample_layer_by_id(&b, 0, 0), Some([255, 0, 0, 255]));
    }

    #[test]
    fn read_layer_pixels_and_sample_use_version_pixels() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        store.provide_asset(b"px".to_vec(), 2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let ack = store.create(
            &a,
            &SurfaceBase::Asset {
                key: b"px".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: 2, height: 1 }),
            None,
            1,
        ).unwrap();
        let px = store.read_layer_pixels(&a, ack.version).unwrap();
        assert_eq!((px.width, px.height), (2, 1));
        assert_eq!(px.rgba, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(store.stats().readbacks, 1);
        assert_eq!(store.sample_layer_by_id(&a, 1, 0), Some([5, 6, 7, 8]));
        let _ = SurfaceVersionId(ack.version.0);
    }

    #[test]
    fn copy2_region_is_inclusive_and_leaves_source_empty_target_intact() {
        let mut store = SurfaceStore::new();
        let src = layer(":/W0/SRC");
        let dst = layer(":/W0/DST");
        store.provide_asset(
            b"grid".to_vec(),
            2,
            2,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        );
        store.create(
            &src,
            &SurfaceBase::Asset {
                key: b"grid".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: 2, height: 2 }),
            None,
            1,
        ).unwrap();
        create(&mut store, &dst, Some([0, 0, 255, 255]));
        store.copy(
            9,
            &dst,
            &SurfaceSource::Layer(src.clone()),
            CopyRegion::Partial {
                x: Some(0),
                y: Some(0),
                x2: Some(0),
                y2: Some(0),
            },
            CopyKind::Copy2,
            1,
        ).unwrap();
        let px = snapshot_pixels(&store, 9);
        assert_eq!((px.width, px.height), (1, 1));
        assert_eq!(px.rgba, vec![1, 2, 3, 4]);

        let before = store.layer_by_id(&dst).unwrap().version;
        let missing = layer(":/W0/MISSING");
        let ack = store.copy(
            10,
            &dst,
            &SurfaceSource::Layer(missing),
            CopyRegion::Full,
            CopyKind::Copy2,
            1,
        ).unwrap();
        assert_eq!(ack.version, before);
        assert_eq!(store.sample_layer_by_id(&dst, 0, 0), Some([1, 2, 3, 4]));
    }

    #[test]
    fn size_resamples_real_pixels_and_rectpaint_is_in_place() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/SIZE");
        store.provide_asset(b"p".to_vec(), 1, 1, vec![10, 20, 30, 255]);
        store.create(
            &a,
            &SurfaceBase::Asset {
                key: b"p".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: 1, height: 1 }),
            None,
            1,
        ).unwrap();
        let params = ImageParams {
            sx: Some(3.0),
            sy: Some(2.0),
            ..Default::default()
        };
        store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "size",
                &params,
            )
            .unwrap();
        let view = store.layer_by_id(&a).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (3, 2));
        assert_eq!(store.sample_layer_by_id(&a, 2, 1), Some([10, 20, 30, 255]));
        let params = ImageParams {
            sx: Some(2.0),
            sy: Some(2.0),
            ..Default::default()
        };
        store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "size2",
                &params,
            )
            .unwrap();
        let view = store.layer_by_id(&a).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (2, 2));

        let params = ImageParams {
            set: Some(0x80ff0000),
            ..Default::default()
        };
        store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "rectpaint3",
                &params,
            )
            .unwrap();
        assert_eq!(store.sample_layer_by_id(&a, 0, 0), Some([255, 0, 0, 0x80]));
    }

    #[test]
    fn large_full_rectpaint3_shared_then_in_place() {
        let mut store = SurfaceStore::new();
        let (w, h) = (512u32, 512u32); // 1MiB,命中并行整面填充阈值
        let a = layer(":/W0/BIG");
        store.provide_asset(b"big".to_vec(), w, h, vec![9u8; (w * h * 4) as usize]);
        store.create(
            &a,
            &SurfaceBase::Asset {
                key: b"big".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: w, height: h }),
            None,
            1,
        ).unwrap();
        // 资产共享 → replace 路径(新缓冲整面写满)。
        let params = ImageParams {
            set: Some(0x1122_3344),
            ..Default::default()
        };
        let v1 = store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "rectpaint3",
                &params,
            )
            .unwrap()
            .version;
        let px = store.read_layer_by_id(&a).unwrap();
        assert_eq!((px.width, px.height), (w, h));
        assert!(px
            .rgba
            .chunks_exact(4)
            .all(|px| px == [0x22, 0x33, 0x44, 0x11]));
        // 旧资产像素不受写影响。
        assert!(store
            .asset(b"big")
            .unwrap()
            .rgba
            .chunks_exact(4)
            .all(|px| px == [9, 9, 9, 9]));
        // 现在目标像素唯一 → 原地并行覆写。
        let params = ImageParams {
            set: Some(0x8000_0000),
            ..Default::default()
        };
        let v2 = store
            .image(
                2,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "rectpaint3",
                &params,
            )
            .unwrap()
            .version;
        assert_ne!(v1, v2);
        let px = store.read_layer_by_id(&a).unwrap();
        assert!(px.rgba.chunks_exact(4).all(|px| px == [0, 0, 0, 0x80]));
    }

    #[test]
    fn root_copy_reads_current_root_surface() {
        let mut store = SurfaceStore::new();
        let root = layer(":/W0");
        store.create(
            &root,
            &SurfaceBase::Solid {
                fill: Some([200, 30, 40, 255]),
                size: Some(SizeU32 { width: 2, height: 2 }),
            },
            Some(SizeU32 { width: 2, height: 2 }),
            None,
            1,
        ).unwrap();
        store.copy(
            21,
            &layer(":/W0/S1"),
            &SurfaceSource::Root,
            CopyRegion::Full,
            CopyKind::Copy2,
            2,
        ).unwrap();
        let params = ImageParams {
            set: Some(0xff0000ff),
            ..Default::default()
        };
        store
            .image(
                2,
                &root,
                &SurfaceSource::Layer(root.clone()),
                None,
                None,
                "rectpaint3",
                &params,
            )
            .unwrap();
        store.copy(
            22,
            &layer(":/W0/S2"),
            &SurfaceSource::Root,
            CopyRegion::Full,
            CopyKind::Copy2,
            2,
        ).unwrap();
        let p1 = snapshot_pixels(&store, 21);
        let p2 = snapshot_pixels(&store, 22);
        assert_eq!(&p1.rgba[..4], &[200, 30, 40, 255]);
        assert_eq!(&p2.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn rewrite_pixels_cow_keeps_old_snapshot_and_updates_version() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        let snap_key = layer(":/W0/S");
        let v1 = create(&mut store, &a, Some([10, 20, 30, 255]));
        store.copy(
            5,
            &snap_key,
            &SurfaceSource::Layer(a.clone()),
            CopyRegion::Full,
            CopyKind::Copy2,
            1,
        ).unwrap();
        let ack = store
            .rewrite_pixels(&a, 2, |px| {
                px.rgba[0] = 200;
            })
            .expect("rewrite");
        assert!(ack.version.0 > v1.0);
        assert_eq!(store.pixels(&a).unwrap().rgba[0], 200);
        let snap = store.snapshot(5).unwrap();
        assert_eq!(snap.pixels.as_ref().unwrap().rgba[0], 10);
        let ack2 = store
            .rewrite_pixels(&a, 3, |px| {
                px.rgba[0] = 201;
            })
            .expect("rewrite2");
        assert!(ack2.version.0 > ack.version.0);
        assert_eq!(store.pixels(&a).unwrap().rgba[0], 201);
    }

    #[test]
    fn transition_merge_and_trim_use_core_reference_algorithm() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        let b = layer(":/W0/B");
        let dst = layer(":/W0/D");
        create(&mut store, &a, Some([0, 0, 0, 255]));
        create(&mut store, &b, Some([200, 100, 50, 255]));
        create(&mut store, &dst, Some([0, 0, 0, 255]));
        let params = ImageParams {
            set: Some(128),
            ..Default::default()
        };
        let source2 = SurfaceSource::Layer(b.clone());
        store
            .image(
                1,
                &dst,
                &SurfaceSource::Layer(a.clone()),
                Some(&source2),
                None,
                "transition",
                &params,
            )
            .unwrap();
        assert_eq!(
            store.sample_layer_by_id(&dst, 0, 0),
            Some([101, 50, 25, 255])
        );

        let t = layer(":/W0/T");
        store.provide_asset(
            b"trim".to_vec(),
            2,
            2,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 8, 7, 255],
        );
        store.create(
            &t,
            &SurfaceBase::Asset {
                key: b"trim".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: 2, height: 2 }),
            None,
            1,
        ).unwrap();
        let params = ImageParams {
            set: Some(15),
            ..Default::default()
        };
        store
            .image(
                1,
                &t,
                &SurfaceSource::Layer(t.clone()),
                None,
                None,
                "trim",
                &params,
            )
            .unwrap();
        let view = store.layer_by_id(&t).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (1, 1));
        assert_eq!(store.sample_layer_by_id(&t, 0, 0), Some([9, 8, 7, 255]));
    }

    #[test]
    fn blank_file_is_transparent_gray_and_failed_reset_keeps_old_surface() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/A");
        create(&mut store, &a, Some([1, 2, 3, 255]));
        let before = store.layer_by_id(&a).unwrap().version;
        let ack = store.reset_base(
            &a,
            &SurfaceBase::Asset {
                key: b"missing".to_vec(),
                format: crate::ImageFormat::Png,
            },
            Some(SizeU32 { width: 4, height: 4 }),
            None,
            1,
        ).unwrap();
        assert_eq!(ack.version, before);
        assert_eq!(store.sample_layer_by_id(&a, 0, 0), Some([1, 2, 3, 255]));

        let b = layer(":/W0/B");
        store.create(
            &b,
            &SurfaceBase::Solid {
                fill: Some([0x80, 0x80, 0x80, 0x00]),
                size: Some(SizeU32 { width: 1, height: 1 }),
            },
            Some(SizeU32 { width: 1, height: 1 }),
            None,
            1,
        ).unwrap();
        assert_eq!(
            store.sample_layer_by_id(&b, 0, 0),
            Some([0x80, 0x80, 0x80, 0x00])
        );
    }

    #[test]
    fn transparent_upper_merge_is_identity_without_rewrite() {
        let mut store = SurfaceStore::new();
        let lower = layer(":/W0/L");
        let upper = layer(":/W0/U");
        create(&mut store, &lower, Some([10, 20, 30, 255]));
        let before = store.layer_by_id(&lower).unwrap().version;
        store.create(
            &upper,
            &SurfaceBase::Solid {
                fill: Some([9, 9, 9, 0]),
                size: Some(SizeU32 { width: 1, height: 1 }),
            },
            Some(SizeU32 { width: 1, height: 1 }),
            None,
            1,
        ).unwrap();
        let params = ImageParams {
            x: Some(0.0),
            y: Some(0.0),
            ..Default::default()
        };
        let ack = store
            .image(
                2,
                &lower,
                &SurfaceSource::Layer(upper.clone()),
                None,
                None,
                "merge",
                &params,
            )
            .unwrap();
        assert!(
            ack.version > before,
            "恒定 MERGE 仍需推进目标表面版本(官方写入语义/文本链依赖)"
        );
        assert_eq!(store.sample_layer_by_id(&lower, 0, 0), Some([10, 20, 30, 255]));
        // MERGE2 + 下层 alpha<256 会压暗 alpha,不能走恒等快路径。
        let params2 = ImageParams {
            x: Some(0.0),
            y: Some(0.0),
            target_alpha: 128,
            ..Default::default()
        };
        store
            .image(
                3,
                &lower,
                &SurfaceSource::Layer(upper),
                None,
                None,
                "merge2",
                &params2,
            )
            .unwrap();
        assert_eq!(store.sample_layer_by_id(&lower, 0, 0), Some([10, 20, 30, 127]));
    }

    #[test]
    fn weak_asset_refs_expire_and_prune_removes_dead_keys() {
        let mut store = SurfaceStore::new();
        let key = b"pic".to_vec();
        // 尺寸非法:直接忽略,不占表。
        let bad = Arc::new(Texture {
            width: 2,
            height: 2,
            rgba: vec![0; 3],
        });
        store.provide_asset_weak(b"bad".to_vec(), &bad);
        assert!(store.assets.is_empty() && store.asset_refs.is_empty());

        let live = Arc::new(Texture {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        });
        store.provide_asset_weak(key.clone(), &live);
        store.provide_asset_weak(b"live".to_vec(), &live);
        assert_eq!(store.asset_refs.len(), 2);
        assert_eq!(
            store.asset(&key).map(|t| t.rgba.clone()),
            Some(vec![1, 2, 3, 255])
        );

        // live 仍被外部 Arc 持有:prune 不得清掉它。
        store.prune_asset_refs();
        assert_eq!(store.asset_refs.len(), 2);
        assert!(store.asset(&key).is_some());

        // 外部唯一强引用释放后:弱引用升级失败,prune 清掉死键。
        drop(live);
        assert!(store.asset(&key).is_none());
        assert!(store.asset(b"live").is_none());
        store.prune_asset_refs();
        assert!(store.asset_refs.is_empty(), "死弱引用键必须被清理");

        // provide_asset(测试/独立强表)接管同 key 时移除旧弱引用,避免双表。
        let strong = Arc::new(Texture {
            width: 1,
            height: 1,
            rgba: vec![9, 8, 7, 255],
        });
        store.provide_asset_weak(key.clone(), &strong);
        assert_eq!(store.asset_refs.len(), 1);
        store.provide_asset(key.clone(), 1, 1, vec![4, 5, 6, 255]);
        assert!(store.asset_refs.is_empty());
        assert_eq!(
            store.asset(&key).map(|t| t.rgba.clone()),
            Some(vec![4, 5, 6, 255])
        );
    }

    #[test]
    fn oversized_surface_create_fails_without_allocating_and_preserves_old() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/BIG");
        let before = create(&mut store, &a, Some([1, 2, 3, 255]));
        let huge = SizeU32 {
            width: crate::texture::MAX_SURFACE_DIM + 1,
            height: 1,
        };
        let err = store
            .reset_base(
                &a,
                &SurfaceBase::Solid {
                    fill: Some([9, 9, 9, 255]),
                    size: Some(huge),
                },
                Some(huge),
                None,
                2,
            )
            .unwrap_err();
        assert_eq!(err.code.as_ref(), crate::error::code::SURFACE_TOO_LARGE);
        assert_eq!(store.layer_by_id(&a).unwrap().version, before);
        assert_eq!(store.sample_layer_by_id(&a, 0, 0), Some([1, 2, 3, 255]));

        // u32::MAX * u32::MAX 不得 saturating_mul 后巨量分配。
        let b = layer(":/W0/MAX");
        let err = store
            .create(
                &b,
                &SurfaceBase::Empty,
                Some(SizeU32 {
                    width: u32::MAX,
                    height: u32::MAX,
                }),
                None,
                1,
            )
            .unwrap_err();
        assert_eq!(err.code.as_ref(), crate::error::code::SURFACE_TOO_LARGE);
        assert!(store.layer_by_id(&b).is_none());
    }

    #[test]
    fn size_resize_actions_reject_over_limit_and_preserve_surface() {
        let mut store = SurfaceStore::new();
        let a = layer(":/W0/ACTION");
        create(&mut store, &a, Some([10, 20, 30, 255]));
        let before = store.layer_by_id(&a).unwrap().version;

        let params = ImageParams {
            sx: Some(8193.0),
            sy: Some(1.0),
            ..Default::default()
        };
        let err = store
            .image(
                1,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "size4",
                &params,
            )
            .unwrap_err();
        assert_eq!(err.code.as_ref(), crate::error::code::SURFACE_TOO_LARGE);
        let view = store.layer_by_id(&a).unwrap();
        assert_eq!(view.version, before);
        assert_eq!((view.meta.width, view.meta.height), (2, 2));

        // 边界值 8192 允许（高度 1，仅 32KiB）。
        let params = ImageParams {
            sx: Some(8192.0),
            sy: Some(1.0),
            ..Default::default()
        };
        store
            .image(
                2,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "size",
                &params,
            )
            .unwrap();
        let view = store.layer_by_id(&a).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (8192, 1));

        // RESIZE 宽度超过 8192 显式拒绝，不改表面。
        let before_resize = store.layer_by_id(&a).unwrap().version;
        let params = ImageParams {
            x: Some(0.0),
            y: Some(0.0),
            x2: Some(8192.0),
            y2: Some(0.0),
            ..Default::default()
        };
        let err = store
            .image(
                3,
                &a,
                &SurfaceSource::Layer(a.clone()),
                None,
                None,
                "resize",
                &params,
            )
            .unwrap_err();
        assert_eq!(err.code.as_ref(), crate::error::code::SURFACE_TOO_LARGE);
        let view = store.layer_by_id(&a).unwrap();
        assert_eq!(view.version, before_resize);
        assert_eq!((view.meta.width, view.meta.height), (8192, 1));
    }
}
