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
use std::sync::Arc;

use rustc_hash::FxHashMap;

use yu_gfx::surface::{
    PixelSurface, SurfaceAck, SurfaceBase, SurfaceCommand, SurfaceKey, SurfaceMeta,
    SurfaceReadback, SurfaceSink, SurfaceSource, SurfaceVersionId, SurfaceView,
    TRANSPARENT_GRAY_RGBA,
};
use yu_gfx::{CopyKind, CopyRegion, ImageParams, LayerId, SizeU32, SurfaceCommandKind as K};
use crate::{imagefilters, imageop};
use crate::scale::{scale_region, scale_region_into};
use crate::texture::Texture;

/// 不可变表面版本(`Arc` 共享;`rewrite_pixels` 时按 COW 克隆外壳)。
#[derive(Clone, Debug)]
pub struct SurfaceTex {
    pub id: u64,
    pub key: SurfaceKey,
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
    epoch: u64,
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
    }
}

/// 版本化表面存储。
pub struct SurfaceStore {
    layers: FxHashMap<SurfaceKey, LayerSurface>,
    /// `LayerId` → 当前最新代次键(快查;渲染/采样用)。
    latest: FxHashMap<LayerId, SurfaceKey>,
    snapshots: BTreeMap<u64, Arc<SurfaceTex>>,
    retired: Vec<Arc<SurfaceTex>>,
    readback_cache: FxHashMap<(SurfaceKey, u64), PixelSurface>,
    /// 资产像素表(`CG[FILE]` 解码结果;由宿主命令时刻注入)。
    assets: FxHashMap<Vec<u8>, Arc<Texture>>,
    /// 图像输出缓冲池(尺寸变更/缩放复用旧分配,避免每帧 GB 级 malloc)。
    scratch_buffers: Vec<Vec<u8>>,
    next_id: u64,
    next_version: u64,
    stats: SurfaceStoreStats,
    /// 命令执行期的实际版本号历史(诊断/测试)。
    history: Vec<(SurfaceKey, SurfaceVersionId, &'static str)>,
    /// `DIFFUSION` 的跨命令随机流种子(官方 CRT `rand()` 种子 1)。
    diffusion_seed: u32,
    perf_enabled: bool,
    perf: SurfaceStorePerfCells,
}

impl Default for SurfaceStore {
    fn default() -> Self {
        Self {
            layers: FxHashMap::default(),
            latest: FxHashMap::default(),
            snapshots: BTreeMap::new(),
            retired: Vec::new(),
            readback_cache: FxHashMap::default(),
            assets: FxHashMap::default(),
            scratch_buffers: Vec::new(),
            next_id: 0,
            next_version: 0,
            stats: SurfaceStoreStats::default(),
            history: Vec::new(),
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

    pub fn history(&self) -> &[(SurfaceKey, SurfaceVersionId, &'static str)] {
        &self.history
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

    pub fn reset_perf(&self) {
        self.perf.reset();
    }

    /// 提交后回收已退休版本(清空到位;真实 GPU 在 fence 后调用)。
    pub fn reclaim(&mut self) {
        self.retired.clear();
        self.update_live_bytes();
    }

    pub fn layer(&self, key: &SurfaceKey) -> Option<SurfaceView> {
        let l = self.layers.get(key)?;
        let ver = l.current.as_ref().map_or(SurfaceVersionId(0), |t| t.version);
        Some(SurfaceView {
            key: key.clone(),
            version: ver,
            meta: l.meta.clone(),
        })
    }

    /// 按图层 ID 取最新代次表面视图。
    pub fn layer_by_id(&self, layer: &LayerId) -> Option<SurfaceView> {
        let key = self.latest.get(layer)?;
        self.layer(key)
    }

    /// 按图层 ID 取当前表面像素(不可变版本)。
    pub fn pixels_by_id(&self, layer: &LayerId) -> Option<(SurfaceVersionId, Arc<Texture>, SurfaceMeta)> {
        let key = self.latest.get(layer)?;
        let l = self.layers.get(key)?;
        let t = l.current.as_ref()?;
        Some((t.version, t.pixels.clone()?, t.meta.clone()))
    }

    /// 合成/读回用:取层当前像素 `Arc` 与 blank 标记(不克隆 meta)。
    pub fn compose_layer_pixels(&self, layer: &LayerId) -> Option<(Arc<Texture>, bool)> {
        let key = self.latest.get(layer)?;
        let l = self.layers.get(key)?;
        let t = l.current.as_ref()?;
        Some((t.pixels.clone()?, l.meta.blank))
    }

    /// 按图层 ID 取当前表面元数据。
    pub fn meta_by_id(&self, layer: &LayerId) -> Option<SurfaceMeta> {
        let key = self.latest.get(layer)?;
        self.layers.get(key).map(|l| l.meta.clone())
    }

    /// 按层键取当前表面像素。
    pub fn pixels(&self, key: &SurfaceKey) -> Option<Arc<Texture>> {
        self.layers
            .get(key)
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
    pub fn provide_asset(&mut self, key: Vec<u8>, width: u32, height: u32, rgba: Vec<u8>) {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return;
        }
        if self.perf_enabled {
            self.perf
                .asset_provide_calls
                .set(self.perf.asset_provide_calls.get() + 1);
            self.perf
                .asset_provide_bytes
                .set(self.perf.asset_provide_bytes.get() + rgba.len() as u64);
        }
        self.assets.insert(
            key,
            Arc::new(Texture {
                width,
                height,
                rgba,
            }),
        );
    }

    /// 注入共享资产像素(不复制整张纹理;`TextureStore` 的 `Arc` 直接共享)。
    pub fn provide_asset_arc(&mut self, key: Vec<u8>, texture: Arc<Texture>) {
        if texture.width == 0
            || texture.height == 0
            || texture.rgba.len() != texture.width as usize * texture.height as usize * 4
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
        self.assets.insert(key, texture);
    }

    pub fn asset(&self, key: &[u8]) -> Option<Arc<Texture>> {
        self.assets.get(key).cloned()
    }

    /// 回收一块不再被引用的像素缓冲到池(旧表面/待物化场景释放时调用)。
    pub(crate) fn recycle_buffer(&mut self, buf: Vec<u8>) {
        recycle_scratch(&mut self.scratch_buffers, buf);
    }

    fn alloc_version(&mut self) -> SurfaceVersionId {
        self.next_version += 1;
        SurfaceVersionId(self.next_version)
    }

    fn make_tex(
        &mut self,
        key: SurfaceKey,
        meta: SurfaceMeta,
        pixels: Arc<Texture>,
    ) -> Arc<SurfaceTex> {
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
            key,
            version,
            width,
            height,
            bytes,
            meta,
            pixels: Some(pixels),
        })
    }

    fn replace(&mut self, key: SurfaceKey, tex: Arc<SurfaceTex>, frame: u64) -> SurfaceAck {
        let mut removed_bytes = 0u64;
        // 同层换代次(epoch 递增):旧键表面不再可达,退休处理。
        if let Some(old_key) = self.latest.get(&key.layer).cloned() {
            if old_key != key {
                if let Some(mut old) = self.layers.remove(&old_key) {
                    if let Some(old_tex) = old.current.take() {
                        removed_bytes = removed_bytes.saturating_add(old_tex.bytes);
                        self.stats.retired += 1;
                        if Arc::strong_count(&old_tex) == 1 {
                            if self.perf_enabled {
                                self.perf
                                    .retire_pushed
                                    .set(self.perf.retire_pushed.get() + 1);
                            }
                            self.retired.push(old_tex);
                        }
                    }
                }
            }
        }
        let entry = self.layers.entry(key.clone()).or_insert_with(|| LayerSurface {
            current: None,
            meta: SurfaceMeta::default(),
            epoch: key.epoch,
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
        entry.epoch = key.epoch;
        entry.last_frame = frame;
        entry.current = Some(Arc::clone(&tex));
        self.latest.insert(key.layer.clone(), key.clone());
        let version = tex.version;
        self.history.push((key, version, "apply"));
        if self.history.len() > 65536 {
            self.history.drain(..32768);
        }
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
        key: SurfaceKey,
        meta: SurfaceMeta,
        pixels: Texture,
        frame: u64,
    ) -> SurfaceAck {
        self.install_surface_arc(key, meta, Arc::new(pixels), frame)
    }

    /// 安装共享像素(`Arc<Texture>`,不复制整张纹理;组/根更新阶段用)。
    pub fn install_surface_arc(
        &mut self,
        key: SurfaceKey,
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
            if key.layer.as_bytes() == b":/W0" {
                self.perf.root_installs.set(self.perf.root_installs.get() + 1);
            }
        }
        let tex = self.make_tex(key.clone(), meta, pixels);
        self.replace(key, tex, frame)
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

    /// 表面元数据(按层键)。
    pub fn surface_meta(&self, key: &SurfaceKey) -> Option<SurfaceMeta> {
        self.layers.get(key).map(|l| l.meta.clone())
    }

    /// 命令时刻写回一整块像素(文本合成等;保留 key/meta,分配新版本)。
    pub fn write_pixels(
        &mut self,
        key: &SurfaceKey,
        pixels: Texture,
        frame: u64,
    ) -> SurfaceAck {
        let mut meta = self
            .layers
            .get(key)
            .map(|l| l.meta.clone())
            .unwrap_or_default();
        meta.width = pixels.width;
        meta.height = pixels.height;
        meta.display_size = Some(SizeU32 {
            width: pixels.width,
            height: pixels.height,
        });
        let tex = self.make_tex(key.clone(), meta, Arc::new(pixels));
        self.replace(key.clone(), tex, frame)
    }

    /// 命令时刻在已有表面上做增量像素改写(文本/字形等)。
    ///
    /// COW:仅当该版本没有其它读者(`Arc` 唯一)时原地复用像素与表面对象;
    /// 否则只克隆共享像素缓冲,旧快照/根场景仍持有旧版本不变。返回 `None`
    /// 表示层不存在(调用方走通用 `apply` 路径)。
    pub fn rewrite_pixels(
        &mut self,
        key: &SurfaceKey,
        frame: u64,
        mutate: impl FnOnce(&mut Texture),
    ) -> Option<SurfaceAck> {
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let mut cow_pixel_clone = false;
        {
            let entry = self.layers.get_mut(key)?;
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
        self.history.push((key.clone(), version, "rewrite"));
        if self.history.len() > 65536 {
            self.history.drain(..32768);
        }
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        Some(SurfaceAck { version })
    }

    /// 命令时刻原地改写当前表面(图像动作快路径)。
    ///
    /// 与 [`Self::rewrite_pixels`] 相同的 COW 语义,但按官方图像动作语义
    /// 更新 `display_size = Some(当前尺寸)` 并把 `blank` 清掉;仅当目标
    /// 就是 `latest` 且已有像素时可用,否则返回 `None` 走通用创建/替换路径。
    fn rewrite_image_pixels(
        &mut self,
        key: &SurfaceKey,
        frame: u64,
        mutate: impl FnOnce(&mut Texture),
    ) -> Option<SurfaceAck> {
        self.rewrite_image_pixels_with_pool(key, frame, |texture, _pool| mutate(texture))
    }

    fn rewrite_image_pixels_with_pool(
        &mut self,
        key: &SurfaceKey,
        frame: u64,
        mutate: impl FnOnce(&mut Texture, &mut Vec<Vec<u8>>),
    ) -> Option<SurfaceAck> {
        if self.latest.get(&key.layer) != Some(key) {
            return None;
        }
        self.layers.get(key)?.current.as_ref()?.pixels.as_ref()?;
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let mut cow_pixel_clone = false;
        {
            let entry = self.layers.get_mut(key)?;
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
        self.history.push((key.clone(), version, "image"));
        if self.history.len() > 65536 {
            self.history.drain(..32768);
        }
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        Some(SurfaceAck { version })
    }

    /// 用新生成的像素整体替换当前表面(缩放/尺寸变更/旋转等输出新缓冲的
    /// 动作):旧像素只被待物化根/组场景或快照引用时**不复制旧缓冲**,
    /// 直接写入池化输出缓冲;旧缓冲在无人引用时回收复用。
    fn replace_image_pixels_with_pool(
        &mut self,
        key: &SurfaceKey,
        frame: u64,
        build: impl FnOnce(Option<&Texture>, &mut Vec<Vec<u8>>) -> Texture,
    ) -> Option<SurfaceAck> {
        if self.latest.get(&key.layer) != Some(key) {
            return None;
        }
        self.layers.get(key)?.current.as_ref()?.pixels.as_ref()?;
        let version = self.alloc_version();
        let old_bytes;
        let new_bytes;
        let perf_enabled = self.perf_enabled;
        let mut old_pixels = None;
        {
            let entry = self.layers.get_mut(key)?;
            let current = entry.current.as_mut()?;
            old_bytes = current.bytes;
            if perf_enabled {
                self.perf.rewrite_calls.set(self.perf.rewrite_calls.get() + 1);
            }
            let old_arc = current.pixels.as_ref()?.clone();
            let new_texture = build(Some(old_arc.as_ref()), &mut self.scratch_buffers);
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
        self.history.push((key.clone(), version, "image"));
        if self.history.len() > 65536 {
            self.history.drain(..32768);
        }
        self.stats.live_bytes = self
            .stats
            .live_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        Some(SurfaceAck { version })
    }

    /// 注入像素(测试/CPU 读回路径)。
    pub fn put_pixels(&mut self, key: SurfaceKey, width: u32, height: u32, rgba: Vec<u8>) {
        let version = self
            .layers
            .get(&key)
            .and_then(|l| l.current.as_ref())
            .map_or(0, |t| t.version.0);
        self.readback_cache
            .insert((key, version), PixelSurface { width, height, rgba });
    }

    /// 读取某版本像素(缓存命中优先)。
    pub fn read_layer_pixels(
        &mut self,
        key: &SurfaceKey,
        version: SurfaceVersionId,
    ) -> Option<PixelSurface> {
        if let Some(hit) = self.readback_cache.get(&(key.clone(), version.0)) {
            self.stats.readback_hits += 1;
            return Some(hit.clone());
        }
        self.stats.readbacks += 1;
        self.layers
            .get(key)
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
        let key = self.latest.get(layer).cloned()?;
        let version = self.layers.get(&key)?.current.as_ref()?.version;
        self.read_layer_pixels(&key, version)
    }

    /// 按图层 ID 采样当前像素(坐标在表面像素空间;不复制整张表面)。
    pub fn sample_layer_by_id(&mut self, layer: &LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        let key = self.latest.get(layer)?.clone();
        let version = self.layers.get(&key)?.current.as_ref()?.version;
        if !self.readback_cache.is_empty() {
            if let Some(px) = self.readback_cache.get(&(key.clone(), version.0)) {
                if x < 0 || y < 0 || x >= i64::from(px.width) || y >= i64::from(px.height) {
                    return None;
                }
                let at = (y as usize * px.width as usize + x as usize) * 4;
                return px.rgba.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]]);
            }
        }
        let tex = self.layers.get(&key)?.current.as_ref()?.pixels.as_deref()?;
        if x < 0 || y < 0 || x >= i64::from(tex.width) || y >= i64::from(tex.height) {
            return None;
        }
        let at = (y as usize * tex.width as usize + x as usize) * 4;
        tex.rgba.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]])
    }

    fn layer_texture(&self, key: &SurfaceKey) -> Option<Arc<Texture>> {
        self.layers
            .get(key)
            .and_then(|l| l.current.as_ref())
            .and_then(|t| t.pixels.clone())
    }

    fn base_texture(&self, base: &SurfaceBase, size: Option<SizeU32>) -> Option<Arc<Texture>> {
        match base {
            SurfaceBase::Asset { key, .. } => self.assets.get(key).cloned(),
            SurfaceBase::Solid { fill, size: bsize } => {
                let s = size
                    .or(*bsize)
                    .unwrap_or(SizeU32 { width: 1, height: 1 });
                Some(Arc::new(filled_texture(
                    s.width.max(1),
                    s.height.max(1),
                    fill.unwrap_or([0, 0, 0, 0]),
                )))
            }
            SurfaceBase::Movie { .. } => None,
            SurfaceBase::Empty => {
                let s = size.unwrap_or(SizeU32 { width: 1, height: 1 });
                Some(Arc::new(filled_texture(
                    s.width.max(1),
                    s.height.max(1),
                    [0, 0, 0, 0],
                )))
            }
            SurfaceBase::Screen => self.root_texture(),
        }
    }

    fn resolve_source_arc(&self, source: &SurfaceSource) -> Option<Arc<Texture>> {
        match source {
            SurfaceSource::Layer(key) => self.layer_texture(key),
            SurfaceSource::Group(view) | SurfaceSource::Screen(view) => {
                self.layer_texture(&view.key)
            }
            SurfaceSource::Snapshot(id) => self
                .snapshots
                .get(id)
                .and_then(|t| t.pixels.clone()),
            SurfaceSource::Base(base) => match base {
                SurfaceBase::Asset { key, .. } => self.assets.get(key).cloned(),
                SurfaceBase::Movie { .. } => None,
                SurfaceBase::Screen => self.root_texture(),
                SurfaceBase::Solid { .. } | SurfaceBase::Empty => self.base_texture(base, None),
            },
            SurfaceSource::Root => self.root_texture(),
        }
    }

    fn root_texture(&self) -> Option<Arc<Texture>> {
        let root = LayerId::new(b":/W0".to_vec());
        self.latest
            .get(&root)
            .and_then(|key| self.layers.get(key))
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

fn filled_texture(width: u32, height: u32, rgba: [u8; 4]) -> Texture {
    let mut data = Vec::with_capacity(width as usize * height as usize * 4);
    for _ in 0..(width as usize * height as usize) {
        data.extend_from_slice(&rgba);
    }
    Texture {
        width,
        height,
        rgba: data,
    }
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

/// 从缓冲池取一块容量足够的缓冲;池空时按需分配。
fn take_scratch(pool: &mut Vec<Vec<u8>>, min_capacity: usize) -> Vec<u8> {
    if let Some(index) = pool
        .iter()
        .enumerate()
        .filter(|(_, buf)| buf.capacity() >= min_capacity)
        .min_by_key(|(_, buf)| buf.capacity())
        .map(|(index, _)| index)
    {
        let mut buf = pool.swap_remove(index);
        buf.clear();
        return buf;
    }
    Vec::with_capacity(min_capacity)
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
fn copy_texture_region(src: &Texture, region: CopyRegion) -> Option<Texture> {
    let (x0, y0, x1, y1) = region.resolve(src.width, src.height);
    let w = x1 - x0 + 1;
    let h = y1 - y0 + 1;
    if w <= 0 || h <= 0 || w > 0x2000 || h > 0x2000 {
        return None;
    }
    let (w, h) = (w as u32, h as u32);
    let mut out = vec![0u8; w as usize * h as usize * 4];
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
    Some(Texture {
        width: w,
        height: h,
        rgba: out,
    })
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
    fn note_image_output(&mut self, key: &SurfaceKey) {
        if !self.perf_enabled {
            return;
        }
        let Some(bytes) = self
            .layers
            .get(key)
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
        target_key: &SurfaceKey,
        source_arc: Option<&Arc<Texture>>,
        source2: Option<&SurfaceSource>,
        source3: Option<&SurfaceSource>,
        target_is_source: bool,
        action_lc: &str,
        params: &ImageParams,
        region: Option<(i64, i64, i64, i64)>,
    ) -> Option<Result<SurfaceAck, yu_log::Diag>> {
        if self.latest.get(&target_key.layer) != Some(target_key) {
            return None;
        }
        let current = self.layers.get(target_key)?.current.as_ref()?;
        let current_pixels = current.pixels.as_deref()?;
        let (cur_w, cur_h) = (current_pixels.width, current_pixels.height);
        let unchanged = |store: &mut Self| {
            Some(Ok(store.unchanged_ack(target_key, frame, None)))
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
                self.rewrite_image_pixels(target_key, frame, |texture| {
                    let _ = imageop::apply_rect_paint(texture, act, set, region);
                })?
            }
            "reverse" | "horizontal" | "vertical" => {
                self.rewrite_image_pixels(target_key, frame, |texture| {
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
                if new_w < 1 || new_h < 1 || new_w > 0x2000 {
                    return unchanged(self);
                }
                self.rewrite_image_pixels(target_key, frame, |texture| {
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
                self.rewrite_image_pixels(target_key, frame, |texture| {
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
                self.rewrite_image_pixels(target_key, frame, |texture| {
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
                self.rewrite_image_pixels(target_key, frame, |texture| {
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
                let ack = self.rewrite_image_pixels(target_key, frame, |texture| {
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
                if dw <= 0.0 || dh <= 0.0 {
                    return unchanged(self);
                }
                let partial_region = params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some();
                if partial_region {
                    return unchanged(self);
                }
                let dw = (dw.round() as i64).clamp(1, 0x2000) as u32;
                let dh = (dh.round() as i64).clamp(1, 0x2000) as u32;
                let bilinear = matches!(
                    action_lc,
                    "size2" | "size3" | "size4" | "size5"
                );
                let ack = self.replace_image_pixels_with_pool(
                    target_key,
                    frame,
                    |old, pool| {
                        let need = (dw as usize) * (dh as usize) * 4;
                        let src = if target_is_source {
                            old.expect("target pixels checked")
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let mut out = take_scratch(pool, need);
                        scale_region_into(src, dw, dh, region, bilinear, &mut out);
                        Texture {
                            width: dw,
                            height: dh,
                            rgba: out,
                        }
                    },
                )?;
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
                self.rewrite_image_pixels(target_key, frame, |lower| match action_lc {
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
                let Some(to) = source2.and_then(|s| self.resolve_source_arc(s)) else {
                    return unchanged(self);
                };
                let anchored = is_t2 || params.x.is_some() || params.y.is_some();
                let set = params.set.unwrap_or(0);
                let set2 = params.set2.unwrap_or(0);
                let mask = if is_t2 {
                    match source3.and_then(|s| self.resolve_source_arc(s)) {
                        Some(mask) => Some(mask),
                        None => return unchanged(self),
                    }
                } else {
                    None
                };
                if !anchored {
                    self.replace_image_pixels_with_pool(target_key, frame, |old, pool| {
                        let from_tex = if target_is_source {
                            old.expect("target pixels checked")
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let need = (to.width as usize) * (to.height as usize) * 4;
                        let mut out = take_scratch(pool, need);
                        imageop::blend_transition_into(from_tex, &to, set, &mut out);
                        Texture {
                            width: to.width,
                            height: to.height,
                            rgba: out,
                        }
                    })?
                } else {
                    self.replace_image_pixels_with_pool(target_key, frame, |old, pool| {
                        let base_old = old.expect("target pixels checked");
                        let from_tex = if target_is_source {
                            base_old
                        } else {
                            source_arc.expect("source checked").as_ref()
                        };
                        let mut out = take_scratch(pool, base_old.rgba.len());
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
                            imageop::transition2_into(tex, from_tex, &to, mask, dx, dy, set, set2)
                        } else {
                            imageop::transition_into_mut(&mut tex, from_tex, &to, dx, dy, set);
                            tex
                        }
                    })?
                }
            }
            _ => return unchanged(self),
        };
        self.note_image_output(target_key);
        Some(Ok(ack))
    }

    fn apply_image(
        &mut self,
        frame: u64,
        target_key: &SurfaceKey,
        source: &SurfaceSource,
        source2: Option<&SurfaceSource>,
        source3: Option<&SurfaceSource>,
        action: &str,
        params: &ImageParams,
    ) -> Result<SurfaceAck, yu_log::Diag> {
        // 未取证/参数缺失的图像命令不得触碰表面,即使目标尚未存在也不得
        // 继续落到动作分支里执行。
        if !params.executable {
            let old = self.layers.get(target_key).and_then(|l| l.current.clone());
            return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
        }
        let target_is_source = matches!(source, SurfaceSource::Layer(k) if k == target_key);
        // 源缺失:保持目标旧版本(不分配新版本号)。
        let source_arc: Option<Arc<Texture>> = if target_is_source {
            None
        } else {
            match self.resolve_source_arc(source) {
                Some(t) => Some(t),
                None => {
                    let old = self.layers.get(target_key).and_then(|l| l.current.clone());
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
            target_key,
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
        let old = self.layers.get(target_key).and_then(|l| l.current.clone());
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
                .unwrap_or_else(|| Arc::new(filled_texture(old_w, old_h, [0, 0, 0, 0])))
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
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
                }
                let Some(set) = params.set else {
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
                };
                if dw <= 0.0 || dh <= 0.0 {
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
                }
                let partial_region = params.x.is_some() != params.y.is_some()
                    || params.x.is_some() != params.x2.is_some()
                    || params.x.is_some() != params.y2.is_some();
                if partial_region {
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
                }
                let dw = (dw.round() as i64).clamp(1, 0x2000) as u32;
                let dh = (dh.round() as i64).clamp(1, 0x2000) as u32;
                let bilinear = matches!(
                    action_lc.as_str(),
                    "size2" | "size3" | "size4" | "size5"
                );
                let src = source_for_work(&old_pixels, &source_arc);
                scale_region(&src, dw, dh, region, bilinear)
            }
            "merge" | "merge2" | "xor" | "and" | "mask_alpha" => {
                let dx = params.x.map(|v| v.round() as i64).unwrap_or(0);
                let dy = params.y.map(|v| v.round() as i64).unwrap_or(0);
                // 上层只读 Arc;下层(目标旧像素)才需要可变副本。
                let upper = target_old_or_source(
                    target_is_source,
                    &old_pixels,
                    &source_arc,
                    || Arc::new(filled_texture(old_w, old_h, [0, 0, 0, 0])),
                );
                let mut lower = old_pixels
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| filled_texture(old_w, old_h, [0, 0, 0, 0]));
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
                            return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
                        }
                    }
                }
                lower
            }
            "transition" | "transition2" => {
                let is_t2 = action_lc == "transition2";
                let target_arc = target_old(&old_pixels);
                let aux = |s: &SurfaceSource| -> Option<Arc<Texture>> {
                    match s {
                        SurfaceSource::Layer(k) if k == target_key => {
                            Some(Arc::clone(&target_arc))
                        }
                        _ => self.resolve_source_arc(s),
                    }
                };
                let Some(to) = source2.and_then(&aux) else {
                    return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
                    imageop::blend_transition(&source_ref, &to, set)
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
                            .unwrap_or_else(|| filled_texture(old_w, old_h, [0, 0, 0, 0]))
                    };
                    if is_t2 {
                        let Some(mask) = source3.and_then(&aux) else {
                            return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
                return Ok(self.unchanged_ack(target_key, frame, old.as_ref()));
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
        let tex = self.make_tex(target_key.clone(), meta, Arc::new(output));
        Ok(self.replace(target_key.clone(), tex, frame))
    }

    fn unchanged_ack(
        &mut self,
        key: &SurfaceKey,
        _frame: u64,
        old: Option<&Arc<SurfaceTex>>,
    ) -> SurfaceAck {
        let version = match old {
            Some(t) => t.version,
            None => {
                let existing = self
                    .layers
                    .get(key)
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

impl SurfaceSink for SurfaceStore {
    fn apply(&mut self, cmd: &SurfaceCommand) -> Result<SurfaceAck, yu_log::Diag> {
        let frame = cmd.frame;
        match &cmd.kind {
            K::Create { key, base, size, fill }
            | K::ResetBase { key, base, size, fill } => {
                let mut s = *size;
                let mut meta = SurfaceMeta {
                    width: s.map(|s| s.width).unwrap_or(0),
                    height: s.map(|s| s.height).unwrap_or(1),
                    display_size: s,
                    ..SurfaceMeta::default()
                };
                if let Some(sz) = s.as_mut() {
                    sz.width = sz.width.max(1);
                    sz.height = sz.height.max(1);
                }
                let is_reset = matches!(cmd.kind, K::ResetBase { .. });
                let mut pixels = self.base_texture(base, s);
                if pixels.is_none() {
                    if let Some(f) = fill {
                        let sz = s.unwrap_or(SizeU32 { width: 1, height: 1 });
                        pixels = Some(Arc::new(filled_texture(
                            sz.width.max(1),
                            sz.height.max(1),
                            *f,
                        )));
                    }
                }
                let Some(pixels) = pixels else {
                    // `CG[FILE]` 失败:保留旧表面(官方失败返回 -1,旧 +0x90 不动)。
                    // GfxState 换图时先递增 epoch,旧表面挂在 `latest` 指向的旧键;
                    // 不能只查新键 `key`。
                    if is_reset {
                        let old_key = self.latest.get(&key.layer).cloned();
                        let old = old_key
                            .as_ref()
                            .and_then(|old_key| self.layers.get(old_key))
                            .and_then(|l| l.current.as_ref())
                            .or_else(|| {
                                self.layers.get(key).and_then(|l| l.current.as_ref())
                            });
                        if let Some(old) = old {
                            if old_key.as_ref() == Some(key) {
                                return Ok(SurfaceAck {
                                    version: old.version,
                                });
                            }
                            // 新版 GfxState 在换图前已递增 epoch;失败后旧像素必须
                            // 重新绑定到新键,否则后续 CGACT 会写向不存在的键。
                            let pixels = old.pixels.clone().unwrap_or_else(|| {
                                Arc::new(filled_texture(
                                    old.width.max(1),
                                    old.height.max(1),
                                    [0, 0, 0, 0],
                                ))
                            });
                            let meta = old.meta.clone();
                            let tex = self.make_tex(key.clone(), meta, pixels);
                            return Ok(self.replace(key.clone(), tex, frame));
                        }
                    }
                    let s = s.unwrap_or(SizeU32 { width: 1, height: 1 });
                    let tex = self.make_tex(
                        key.clone(),
                        meta,
                        Arc::new(filled_texture(s.width, s.height, [0, 0, 0, 0])),
                    );
                    return Ok(self.replace(key.clone(), tex, frame));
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
                let tex = self.make_tex(key.clone(), meta, pixels);
                Ok(self.replace(key.clone(), tex, frame))
            }
            K::Load {
                key,
                source,
                size,
                fill,
            } => {
                let mut base = match source {
                    SurfaceSource::Base(b) => b.clone(),
                    _ => SurfaceBase::Empty,
                };
                if let Some(f) = fill {
                    base = SurfaceBase::Solid {
                        fill: Some(*f),
                        size: *size,
                    };
                }
                let mut meta = SurfaceMeta {
                    width: size.map(|s| s.width).unwrap_or(0),
                    height: size.map(|s| s.height).unwrap_or(1),
                    display_size: *size,
                    ..SurfaceMeta::default()
                };
                let pixels = self
                    .base_texture(&base, *size)
                    .unwrap_or_else(|| Arc::new(filled_texture(1, 1, [0, 0, 0, 0])));
                let (w, h) = (pixels.width, pixels.height);
                meta.width = w;
                meta.height = h;
                if let SurfaceBase::Asset { key: file, .. } = &base {
                    meta.file = Some(file.clone());
                }
                meta.region = Some((0, 0, i64::from(w) - 1, i64::from(h) - 1));
                let tex = self.make_tex(key.clone(), meta, pixels);
                Ok(self.replace(key.clone(), tex, frame))
            }
            K::Clear { key } => {
                let old = self.layers.get(key).and_then(|l| l.current.clone());
                let (w, h) = old
                    .as_ref()
                    .map(|t| (t.width.max(1), t.height.max(1)))
                    .unwrap_or((1, 1));
                let mut meta = old.as_ref().map(|t| t.meta.clone()).unwrap_or_default();
                meta.blank = false;
                let tex = self.make_tex(
                    key.clone(),
                    meta,
                    Arc::new(filled_texture(w, h, [0, 0, 0, 0])),
                );
                Ok(self.replace(key.clone(), tex, frame))
            }
            K::Destroy { key } => {
                let mut removed_bytes = 0u64;
                if let Some(old) = self.layers.remove(key).and_then(|mut l| l.current.take()) {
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
                if self.latest.get(&key.layer) == Some(key) {
                    self.latest.remove(&key.layer);
                }
                self.stats.live_bytes = self.stats.live_bytes.saturating_sub(removed_bytes);
                Ok(SurfaceAck {
                    version: self.alloc_version(),
                })
            }
            K::Copy {
                id,
                dest,
                source,
                region,
                kind,
                blank_if_source_missing: _,
            } => {
                // 直接借用源像素做区域拷贝(不再先克隆整张源纹理;小区域
                // 复制在大立绘/全屏图上尤其关键)。
                let (copied, source_meta) = {
                    let copied = match source {
                        SurfaceSource::Layer(k) => self
                            .layers
                            .get(k)
                            .and_then(|l| l.current.as_ref())
                            .and_then(|t| t.pixels.as_deref())
                            .and_then(|src| copy_texture_region(src, *region)),
                        SurfaceSource::Group(v) | SurfaceSource::Screen(v) => self
                            .layers
                            .get(&v.key)
                            .and_then(|l| l.current.as_ref())
                            .and_then(|t| t.pixels.as_deref())
                            .and_then(|src| copy_texture_region(src, *region)),
                        SurfaceSource::Snapshot(sid) => self
                            .snapshots
                            .get(sid)
                            .and_then(|t| t.pixels.as_deref())
                            .and_then(|src| copy_texture_region(src, *region)),
                        SurfaceSource::Root => self
                            .root_texture()
                            .as_deref()
                            .and_then(|src| copy_texture_region(src, *region)),
                        SurfaceSource::Base(_) => self
                            .resolve_source_arc(source)
                            .and_then(|src| copy_texture_region(&src, *region)),
                    };
                    let meta = match source {
                        SurfaceSource::Layer(k) => self.layers.get(k).map(|l| l.meta.clone()),
                        SurfaceSource::Group(v) | SurfaceSource::Screen(v) => {
                            self.layers.get(&v.key).map(|l| l.meta.clone())
                        }
                        _ => None,
                    };
                    (copied, meta)
                };
                let Some(copied) = copied else {
                    // 源为空/缺失或区域无效:官方直接返回,不损目标(G3)。
                    let version = self
                        .layers
                        .get(dest)
                        .and_then(|l| l.current.as_ref())
                        .map(|t| t.version);
                    return Ok(SurfaceAck {
                        version: version.unwrap_or_else(|| self.alloc_version()),
                    });
                };
                let mut meta = SurfaceMeta {
                    width: copied.width,
                    height: copied.height,
                    display_size: Some(SizeU32 {
                        width: copied.width,
                        height: copied.height,
                    }),
                    source_chain: vec![*id],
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
                let tex = self.make_tex(dest.clone(), meta, Arc::new(copied));
                self.snapshots.insert(*id, Arc::clone(&tex));
                self.stats.copied += 1;
                self.stats.snapshots += 1;
                Ok(self.replace(dest.clone(), tex, frame))
            }
            K::Image {
                target,
                source,
                source2,
                source3,
                action,
                params,
            } => {
                let started = self.perf_enabled.then(std::time::Instant::now);
                let result = self.apply_image(
                    frame,
                    target,
                    source,
                    source2.as_ref(),
                    source3.as_ref(),
                    action,
                    params,
                );
                if let Some(started) = started {
                    let us = started.elapsed().as_micros() as u64;
                    if us >= 500 {
                        log::warn!(
                            target: "yu-engine",
                            "[surface] slow image action={} target={} us={}",
                            action,
                            target.layer.display(),
                            us
                        );
                    }
                }
                result
            }
            K::Text { target, .. } | K::TextGlyph { target, .. } => {
                // 文本像素合成由持有 TextComposer 的引擎表面会话执行;
                // 存储自身保持表面并递增版本(命令时刻写入由会话写回新像素)。
                let old = self.layers.get(target).and_then(|l| l.current.clone());
                let (w, h) = old
                    .as_ref()
                    .map(|t| (t.width.max(1), t.height.max(1)))
                    .unwrap_or((1, 1));
                let pixels = old
                    .as_ref()
                    .and_then(|t| t.pixels.clone())
                    .unwrap_or_else(|| Arc::new(filled_texture(w, h, [0, 0, 0, 0])));
                let mut meta = old.as_ref().map(|t| t.meta.clone()).unwrap_or_default();
                meta.blank = false;
                let tex = self.make_tex(target.clone(), meta, pixels);
                Ok(self.replace(target.clone(), tex, frame))
            }
            K::Swap { a, b, mode: _ } => {
                // SWAP 在官方只换对象名/属性、不移动对象内 `+0x90`;按
                // 脚本名(层 ID)解析时即两个名字指向的表面互换(G5)。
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
                        .unwrap_or_else(|| Arc::new(filled_texture(w.max(1), h.max(1), [0, 0, 0, 0])));
                    let mut meta = tb_src.meta.clone();
                    meta.width = px.width;
                    meta.height = px.height;
                    let tex = self.make_tex(a.clone(), meta, px);
                    latest_ack = self.replace(a.clone(), tex, frame);
                }
                if let Some(ta_src) = ta {
                    let (w, h) = (ta_src.width, ta_src.height);
                    let px = ta_src
                        .pixels
                        .clone()
                        .unwrap_or_else(|| Arc::new(filled_texture(w.max(1), h.max(1), [0, 0, 0, 0])));
                    let mut meta = ta_src.meta.clone();
                    meta.width = px.width;
                    meta.height = px.height;
                    let tex = self.make_tex(b.clone(), meta, px);
                    latest_ack = self.replace(b.clone(), tex, frame);
                }
                Ok(latest_ack)
            }
            K::Present { .. } => Ok(SurfaceAck {
                version: self.alloc_version(),
            }),
        }
    }

    fn capture_screen(&mut self, id: u64, view: &SurfaceView) -> Result<(), yu_log::Diag> {
        let w = view.meta.width.max(1);
        let h = view.meta.height.max(1);
        let pixels = self
            .root_texture()
            .unwrap_or_else(|| Arc::new(filled_texture(w, h, [0, 0, 0, 0])));
        let meta = SurfaceMeta {
            width: pixels.width,
            height: pixels.height,
            ..view.meta.clone()
        };
        let key = SurfaceKey::new(
            LayerId::new(format!("__screen_snapshot_{id}").into_bytes()),
            view.key.epoch,
        );
        let tex = self.make_tex(key, meta, pixels);
        self.snapshots.insert(id, tex);
        self.stats.snapshots += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), yu_log::Diag> {
        Ok(())
    }
}

impl SurfaceReadback for SurfaceStore {
    fn read_layer(
        &mut self,
        key: &SurfaceKey,
        version: SurfaceVersionId,
    ) -> Result<Option<PixelSurface>, yu_log::Diag> {
        Ok(self.read_layer_pixels(key, version))
    }

    fn read_snapshot(&mut self, id: u64) -> Result<Option<PixelSurface>, yu_log::Diag> {
        self.stats.readbacks += 1;
        Ok(self
            .snapshots
            .get(&id)
            .and_then(|t| t.pixels.as_deref())
            .map(|tex| PixelSurface {
                width: tex.width,
                height: tex.height,
                rgba: tex.rgba.clone(),
            }))
    }

    fn sample_layer(&mut self, key: &SurfaceKey, x: i64, y: i64) -> Option<[u8; 4]> {
        let version = self.layers.get(key)?.current.as_ref()?.version;
        if !self.readback_cache.is_empty() {
            if let Some(px) = self.readback_cache.get(&(key.clone(), version.0)) {
                if x < 0 || y < 0 || x >= i64::from(px.width) || y >= i64::from(px.height) {
                    return None;
                }
                let at = (y as usize * px.width as usize + x as usize) * 4;
                return px.rgba.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]]);
            }
        }
        let tex = self.layers.get(key)?.current.as_ref()?.pixels.as_deref()?;
        if x < 0 || y < 0 || x >= i64::from(tex.width) || y >= i64::from(tex.height) {
            return None;
        }
        let at = (y as usize * tex.width as usize + x as usize) * 4;
        tex.rgba.get(at..at + 4).map(|b| [b[0], b[1], b[2], b[3]])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yu_gfx::surface::{SurfaceBase, SurfaceVersionId};
    use yu_gfx::{CopyKind, CopyRegion, LayerId};

    fn key(name: &str, epoch: u64) -> SurfaceKey {
        SurfaceKey::new(LayerId::new(name.as_bytes().to_vec()), epoch)
    }

    fn create(store: &mut SurfaceStore, k: &SurfaceKey, fill: Option<[u8; 4]>) -> SurfaceVersionId {
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 0,
                kind: K::Create {
                    key: k.clone(),
                    base: SurfaceBase::Solid {
                        fill,
                        size: Some(SizeU32 { width: 2, height: 2 }),
                    },
                    size: Some(SizeU32 { width: 2, height: 2 }),
                    fill: None,
                },
            })
            .expect("create")
            .version
    }

    #[test]
    fn copy_produces_independent_version_surviving_destroy() {
        let mut store = SurfaceStore::new();
        let src = key(":/W0/A", 1);
        let dst = key(":/W0/B", 1);
        let src_version = create(&mut store, &src, Some([10, 20, 30, 255]));
        let copy = SurfaceCommand {
            frame: 1,
            seq: 1,
            kind: K::Copy {
                id: 7,
                dest: dst.clone(),
                source: SurfaceSource::Layer(src.clone()),
                region: CopyRegion::Full,
                kind: CopyKind::Copy2,
                blank_if_source_missing: false,
            },
        };
        let dst_version = store.apply(&copy).expect("copy").version;
        assert!(dst_version > src_version);
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Destroy { key: src.clone() },
            })
            .expect("destroy");
        assert!(store.layer(&src).is_none());
        let snap = store.snapshot(7).expect("snapshot retained");
        assert_eq!(snap.key, dst);
        assert!(snap.version >= dst_version);
        let px = snap.pixels.as_ref().expect("pixels");
        assert_eq!(&px.rgba[..4], &[10, 20, 30, 255]);
    }

    #[test]
    fn cow_write_creates_new_version_without_mutating_frozen_snapshot() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/A", 1);
        create(&mut store, &a, Some([1, 2, 3, 255]));
        let v1 = store.layer(&a).unwrap().version;
        let frozen = store.layer(&a).unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 1,
                kind: K::Image {
                    target: a.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    source2: None,
                    source3: None,
                    action: "rectpaint3".into(),
                    params: ImageParams {
                        set: Some(0x00ff0000),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        let v2 = store.layer(&a).unwrap().version;
        assert_ne!(v1, v2);
        assert_eq!(frozen.version, v1);
    }

    #[test]
    fn swap_moves_surface_between_layer_names_with_new_versions() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/A", 1);
        let b = key(":/W0/B", 1);
        create(&mut store, &a, Some([255, 0, 0, 255]));
        create(&mut store, &b, Some([0, 0, 255, 255]));
        let before_a = store.layer(&a).unwrap().version;
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Swap {
                    a: a.clone(),
                    b: b.clone(),
                    mode: 1,
                },
            })
            .unwrap();
        // 官方只换对象名(SWAP 不动对象内 +0x90);按层名解析即表面互换,
        // 版本必须更新(渲染上传缓存按版本键)。
        assert_ne!(store.layer(&a).unwrap().version, before_a);
        assert_eq!(store.sample_layer(&a, 0, 0), Some([0, 0, 255, 255]));
        assert_eq!(store.sample_layer(&b, 0, 0), Some([255, 0, 0, 255]));
    }

    #[test]
    fn readback_cache_hits_and_sample_uses_version_pixels() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/A", 1);
        let ack = store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 0,
                kind: K::Create {
                    key: a.clone(),
                    base: SurfaceBase::Empty,
                    size: Some(SizeU32 { width: 2, height: 1 }),
                    fill: None,
                },
            })
            .unwrap();
        store.put_pixels(a.clone(), 2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let px = store.read_layer(&a, ack.version).unwrap().unwrap();
        assert_eq!(px.width, 2);
        assert_eq!(store.stats().readback_hits, 1);
        assert_eq!(store.sample_layer(&a, 1, 0), Some([5, 6, 7, 8]));
        let _ = SurfaceVersionId(ack.version.0);
    }

    #[test]
    fn copy2_region_is_inclusive_and_leaves_source_empty_target_intact() {
        let mut store = SurfaceStore::new();
        let src = key(":/W0/SRC", 1);
        let dst = key(":/W0/DST", 1);
        store.provide_asset(
            b"grid".to_vec(),
            2,
            2,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        );
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 0,
                kind: K::Create {
                    key: src.clone(),
                    base: SurfaceBase::Asset {
                        key: b"grid".to_vec(),
                        format: yu_gfx::ImageFormat::Png,
                    },
                    size: Some(SizeU32 { width: 2, height: 2 }),
                    fill: None,
                },
            })
            .unwrap();
        create(&mut store, &dst, Some([0, 0, 255, 255]));
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Copy {
                    id: 9,
                    dest: dst.clone(),
                    source: SurfaceSource::Layer(src.clone()),
                    region: CopyRegion::Partial {
                        x: Some(0),
                        y: Some(0),
                        x2: Some(0),
                        y2: Some(0),
                    },
                    kind: CopyKind::Copy2,
                    blank_if_source_missing: false,
                },
            })
            .unwrap();
        let px = store.read_snapshot(9).unwrap().expect("snapshot pixels");
        assert_eq!((px.width, px.height), (1, 1));
        assert_eq!(px.rgba, vec![1, 2, 3, 4]);

        let before = store.layer(&dst).unwrap().version;
        let missing = key(":/W0/MISSING", 1);
        let ack = store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 3,
                kind: K::Copy {
                    id: 10,
                    dest: dst.clone(),
                    source: SurfaceSource::Layer(missing),
                    region: CopyRegion::Full,
                    kind: CopyKind::Copy2,
                    blank_if_source_missing: false,
                },
            })
            .unwrap();
        assert_eq!(ack.version, before);
        assert_eq!(store.sample_layer(&dst, 0, 0), Some([1, 2, 3, 4]));
    }

    #[test]
    fn size_resamples_real_pixels_and_rectpaint_is_in_place() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/SIZE", 1);
        store.provide_asset(b"p".to_vec(), 1, 1, vec![10, 20, 30, 255]);
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 0,
                kind: K::Create {
                    key: a.clone(),
                    base: SurfaceBase::Asset {
                        key: b"p".to_vec(),
                        format: yu_gfx::ImageFormat::Png,
                    },
                    size: Some(SizeU32 { width: 1, height: 1 }),
                    fill: None,
                },
            })
            .unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 1,
                kind: K::Image {
                    target: a.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    source2: None,
                    source3: None,
                    action: "size".into(),
                    params: ImageParams {
                        sx: Some(3.0),
                        sy: Some(2.0),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        let view = store.layer(&a).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (3, 2));
        assert_eq!(store.sample_layer(&a, 2, 1), Some([10, 20, 30, 255]));
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Image {
                    target: a.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    source2: None,
                    source3: None,
                    action: "size2".into(),
                    params: ImageParams {
                        sx: Some(2.0),
                        sy: Some(2.0),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        let view = store.layer(&a).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (2, 2));

        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Image {
                    target: a.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    source2: None,
                    source3: None,
                    action: "rectpaint3".into(),
                    params: ImageParams {
                        set: Some(0x80ff0000),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        assert_eq!(store.sample_layer(&a, 0, 0), Some([255, 0, 0, 0x80]));
    }

    #[test]
    fn root_copy_reads_current_root_surface() {
        let mut store = SurfaceStore::new();
        // 根画布键 = `:/W0`(session 安装更新阶段结果;初始清零)。
        let root = SurfaceKey::new(LayerId::new(b":/W0".to_vec()), 1);
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 0,
                kind: K::Create {
                    key: root.clone(),
                    base: SurfaceBase::Solid {
                        fill: Some([200, 30, 40, 255]),
                        size: Some(SizeU32 { width: 2, height: 2 }),
                    },
                    size: Some(SizeU32 { width: 2, height: 2 }),
                    fill: None,
                },
            })
            .unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 2,
                seq: 1,
                kind: K::Copy {
                    id: 21,
                    dest: key(":/W0/S1", 1),
                    source: SurfaceSource::Root,
                    region: CopyRegion::Full,
                    kind: CopyKind::Copy2,
                    blank_if_source_missing: false,
                },
            })
            .unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 2,
                seq: 2,
                kind: K::Image {
                    target: root.clone(),
                    source: SurfaceSource::Layer(root.clone()),
                    source2: None,
                    source3: None,
                    action: "rectpaint3".into(),
                    params: ImageParams {
                        set: Some(0xff0000ff),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 2,
                seq: 3,
                kind: K::Copy {
                    id: 22,
                    dest: key(":/W0/S2", 1),
                    source: SurfaceSource::Root,
                    region: CopyRegion::Full,
                    kind: CopyKind::Copy2,
                    blank_if_source_missing: false,
                },
            })
            .unwrap();
        let p1 = store.read_snapshot(21).unwrap().expect("snap21");
        let p2 = store.read_snapshot(22).unwrap().expect("snap22");
        assert_eq!(&p1.rgba[..4], &[200, 30, 40, 255]);
        assert_eq!(&p2.rgba[..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn rewrite_pixels_cow_keeps_old_snapshot_and_updates_version() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/A", 1);
        let snap_key = key(":/W0/S", 1);
        let v1 = create(&mut store, &a, Some([10, 20, 30, 255]));
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 1,
                kind: K::Copy {
                    id: 5,
                    dest: snap_key.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    region: CopyRegion::Full,
                    kind: CopyKind::Copy2,
                    blank_if_source_missing: false,
                },
            })
            .expect("copy");
        // 快照共享/复制像素前先做一次 rewrite:旧快照必须保持旧像素。
        let ack = store
            .rewrite_pixels(&a, 2, |px| {
                px.rgba[0] = 200;
            })
            .expect("rewrite");
        assert!(ack.version.0 > v1.0);
        assert_eq!(store.pixels(&a).unwrap().rgba[0], 200);
        let snap = store.snapshot(5).unwrap();
        assert_eq!(snap.pixels.as_ref().unwrap().rgba[0], 10);
        // 唯一持有后连续 rewrite 不改变结果(原地复用或 COW 均可)。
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
        let a = key(":/W0/A", 1);
        let b = key(":/W0/B", 1);
        let dst = key(":/W0/D", 1);
        create(&mut store, &a, Some([0, 0, 0, 255]));
        create(&mut store, &b, Some([200, 100, 50, 255]));
        create(&mut store, &dst, Some([0, 0, 0, 255]));
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 10,
                kind: K::Image {
                    target: dst.clone(),
                    source: SurfaceSource::Layer(a.clone()),
                    source2: Some(SurfaceSource::Layer(b.clone())),
                    source3: None,
                    action: "transition".into(),
                    params: ImageParams {
                        set: Some(128),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        // SET=128 → 权重 129/256:200*129/256=100.78→101。
        assert_eq!(store.sample_layer(&dst, 0, 0), Some([101, 50, 25, 255]));

        let t = key(":/W0/T", 1);
        store.provide_asset(
            b"trim".to_vec(),
            2,
            2,
            vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 8, 7, 255],
        );
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 11,
                kind: K::Create {
                    key: t.clone(),
                    base: SurfaceBase::Asset {
                        key: b"trim".to_vec(),
                        format: yu_gfx::ImageFormat::Png,
                    },
                    size: Some(SizeU32 { width: 2, height: 2 }),
                    fill: None,
                },
            })
            .unwrap();
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 12,
                kind: K::Image {
                    target: t.clone(),
                    source: SurfaceSource::Layer(t.clone()),
                    source2: None,
                    source3: None,
                    action: "trim".into(),
                    params: ImageParams {
                        set: Some(15),
                        ..Default::default()
                    },
                },
            })
            .unwrap();
        let view = store.layer(&t).unwrap();
        assert_eq!((view.meta.width, view.meta.height), (1, 1));
        assert_eq!(store.sample_layer(&t, 0, 0), Some([9, 8, 7, 255]));
    }

    #[test]
    fn blank_file_is_transparent_gray_and_failed_reset_keeps_old_surface() {
        let mut store = SurfaceStore::new();
        let a = key(":/W0/A", 1);
        create(&mut store, &a, Some([1, 2, 3, 255]));
        let before = store.layer(&a).unwrap().version;
        let ack = store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 1,
                kind: K::ResetBase {
                    key: a.clone(),
                    base: SurfaceBase::Asset {
                        key: b"missing".to_vec(),
                        format: yu_gfx::ImageFormat::Png,
                    },
                    size: Some(SizeU32 { width: 4, height: 4 }),
                    fill: None,
                },
            })
            .unwrap();
        assert_eq!(ack.version, before);
        assert_eq!(store.sample_layer(&a, 0, 0), Some([1, 2, 3, 255]));

        let b = key(":/W0/B", 1);
        store
            .apply(&SurfaceCommand {
                frame: 1,
                seq: 2,
                kind: K::Create {
                    key: b.clone(),
                    base: SurfaceBase::Solid {
                        fill: Some([0x80, 0x80, 0x80, 0x00]),
                        size: Some(SizeU32 { width: 1, height: 1 }),
                    },
                    size: Some(SizeU32 { width: 1, height: 1 }),
                    fill: None,
                },
            })
            .unwrap();
        assert_eq!(store.sample_layer(&b, 0, 0), Some([0x80, 0x80, 0x80, 0x00]));
    }
}
