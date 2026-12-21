//! 表面会话:把 `GfxState` 的命令时刻 `SurfaceCommand` 落到 CPU 表面存储。
//!
//! 职责:
//! - 同步解码资产并注入 `SurfaceStore`(`CG[FILE]` 命令时刻像素);
//! - 命令时刻合成组/根表面(`COPY2 :/W0/` / 组源复制);
//! - 用 `TextComposer` 把 `CGACT[TEXT]` / 自动文本字形直接写进层表面;
//! - 保存更新阶段场景快照,供 `:/W0/` 根画布按 G1「上一更新阶段结果」读回;
//! - 向 `GfxCapture`/`ONMOUSE` 提供命令时刻像素读回。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use rustc_hash::FxHashMap;

use yu_gfx::surface::{
    PixelSurface, SurfaceAck, SurfaceBase, SurfaceCommand, SurfaceCommandKind as K, SurfaceKey,
    SurfaceMeta, SurfaceSink, SurfaceSource, SurfaceVersionId, SurfaceView,
};
use yu_gfx::text::{TextFlagsSource, TextLayoutFrame};
use yu_gfx::{
    Clear, CompositorFrame, GfxState, ImageFormat, LayerId, Op, OpStatus, PassTarget, SizeU32,
    TextureRef, Viewport,
};
use yu_log::Diag;
use crate::compose::{self, ComposeLookup, ComposeStats};
use crate::surface_store::{SurfaceStore, SurfaceStorePerf};
use crate::text::TextCacheStats;
use crate::{TextComposer, Texture, TextureStore};
use yu_vfs::{Codec, DataSource};

const ROOT_LAYER: &[u8] = b":/W0";

/// 表面命令类别(性能探针数组下标;与 `SurfaceCommandKind` 变体一一对应)。
pub const SURFACE_KIND_NAMES: [&str; 10] = [
    "create",
    "reset_base",
    "destroy",
    "copy",
    "image",
    "text",
    "text_glyph",
    "clear",
    "swap",
    "load",
];

fn surface_kind_index(kind: &K) -> usize {
    match kind {
        K::Create { .. } => 0,
        K::ResetBase { .. } => 1,
        K::Destroy { .. } => 2,
        K::Copy { .. } => 3,
        K::Image { .. } => 4,
        K::Text { .. } => 5,
        K::TextGlyph { .. } => 6,
        K::Clear { .. } => 7,
        K::Swap { .. } => 8,
        K::Load { .. } => 9,
        _ => 0,
    }
}

/// 表面会话性能快照(命令时刻 + 更新阶段 + 文本/资产;`perf_probe` 开启时有效)。
#[derive(Clone, Debug, Default)]
pub struct SurfacePerfSnapshot {
    pub commands: u64,
    pub apply_calls: [u64; 10],
    pub apply_us: [u64; 10],
    pub text_paint_calls: u64,
    pub text_paint_us: u64,
    pub text_layout_calls: u64,
    pub text_layout_us: u64,
    pub text_draws: u64,
    pub text_glyphs: u64,
    pub text_missing: u64,
    pub update_root_calls: u64,
    pub update_root_us: u64,
    pub materialize_calls: u64,
    pub materialize_us: u64,
    pub compose: ComposeStats,
    pub asset_resolve_calls: u64,
    pub asset_resolve_us: u64,
    pub asset_misses: u64,
    pub store: SurfaceStorePerf,
    pub text_cache: Option<TextCacheStats>,
}

#[derive(Default)]
struct SessionPerf {
    apply_calls: [u64; 10],
    apply_us: [u64; 10],
    text_paint_calls: u64,
    text_paint_us: u64,
    text_layout_calls: u64,
    text_layout_us: u64,
    text_draws: u64,
    text_glyphs: u64,
    text_missing: u64,
    update_root_calls: u64,
    update_root_us: u64,
    materialize_calls: u64,
    materialize_us: u64,
    compose: ComposeStats,
    asset_resolve_calls: u64,
    asset_resolve_us: u64,
    asset_misses: u64,
}

struct SessionLookup<'a> {
    store: &'a Rc<RefCell<SurfaceStore>>,
    textures: &'a mut TextureStore,
}

impl ComposeLookup for SessionLookup<'_> {
    fn layer(&mut self, id: &LayerId) -> Option<Arc<Texture>> {
        if self
            .store
            .borrow()
            .meta_by_id(id)
            .is_some_and(|meta| meta.blank)
        {
            // 未加工的 `CG[FILE=""]` 空白面:像素存储保持透明灰,直接绘制/
            // 过渡取样按手册黑口径(`SOLID_BLACK_PX`)。
            return Some(Arc::new(Texture {
                width: 1,
                height: 1,
                rgba: crate::texture::SOLID_BLACK_PX.to_vec(),
            }));
        }
        self.store
            .borrow()
            .pixels_by_id(id)
            .map(|(_, tex, _)| tex)
    }

    fn snapshot(&mut self, id: yu_gfx::CopyId) -> Option<Arc<Texture>> {
        self.store
            .borrow()
            .snapshot(id.0)
            .and_then(|tex| tex.pixels.clone())
    }

    fn asset(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(tex) = self.store.borrow().asset(key) {
            return Some(tex);
        }
        let resolved = self.textures.resolve_shared(key).ok()?;
        self.store
            .borrow_mut()
            .provide_asset_arc(key.to_vec(), Arc::clone(&resolved));
        Some(resolved)
    }

    fn movie(&mut self, asset: &[u8], frame: u32) -> Option<Arc<Texture>> {
        // 影片帧通常由引擎 `insert_rgba(:movie/current)` 注入;YMV 帧按需解。
        self.textures.resolve_movie_shared(asset, frame).ok()
    }
}

/// 更新阶段冻结的场景查找结果:把 `update_root` 时刻各层/快照/资产/影片帧
/// 的不可变像素 `Arc` 固定下来,延迟到真正读写根/组表面时再合成。
///
/// 关键语义:命令时刻对根/组的读(`COPY2 :/W0/`)或写仍看到「上一更新阶段
/// 结果」(G1);之后的层命令/快照回收/资产覆盖都不能影响这次延迟合成。
struct FrozenScene {
    frame: Arc<CompositorFrame>,
    layers: FxHashMap<LayerId, Option<Arc<Texture>>>,
    snapshots: FxHashMap<u64, Option<Arc<Texture>>>,
    assets: FxHashMap<Vec<u8>, Option<Arc<Texture>>>,
    movies: FxHashMap<Vec<u8>, FxHashMap<u32, Option<Arc<Texture>>>>,
    /// 冻结帧里的组层集合(含根 `:/W0`):命令时刻 O(1) 判定是否触及
    /// 根/组表面,避免每条表面命令全量扫描 500–1000 层。
    groups: rustc_hash::FxHashSet<LayerId>,
}

struct FrozenLookup<'a> {
    scene: &'a FrozenScene,
}

impl ComposeLookup for FrozenLookup<'_> {
    fn layer(&mut self, id: &LayerId) -> Option<Arc<Texture>> {
        self.scene.layers.get(id).cloned().flatten()
    }

    fn snapshot(&mut self, id: yu_gfx::CopyId) -> Option<Arc<Texture>> {
        self.scene.snapshots.get(&id.0).cloned().flatten()
    }

    fn asset(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        self.scene.assets.get(key).cloned().flatten()
    }

    fn movie(&mut self, asset: &[u8], frame: u32) -> Option<Arc<Texture>> {
        self.scene
            .movies
            .get(asset)
            .and_then(|frames| frames.get(&frame))
            .cloned()
            .flatten()
    }
}

/// 冻结扫描器:按 `compose_frame` 实际会做的查找顺序解析并缓存查找结果
/// (不执行像素合成)。
struct SceneFreezer<'a> {
    store: &'a Rc<RefCell<SurfaceStore>>,
    textures: &'a mut TextureStore,
    layers: FxHashMap<LayerId, Option<Arc<Texture>>>,
    snapshots: FxHashMap<u64, Option<Arc<Texture>>>,
    assets: FxHashMap<Vec<u8>, Option<Arc<Texture>>>,
    movies: FxHashMap<Vec<u8>, FxHashMap<u32, Option<Arc<Texture>>>>,
}

impl SceneFreezer<'_> {
    fn layer(&mut self, id: &LayerId) -> Option<Arc<Texture>> {
        if let Some(cached) = self.layers.get(id) {
            return cached.clone();
        }
        let value = {
            let store = self.store.borrow();
            if store.meta_by_id(id).is_some_and(|meta| meta.blank) {
                Some(Arc::new(Texture {
                    width: 1,
                    height: 1,
                    rgba: crate::texture::SOLID_BLACK_PX.to_vec(),
                }))
            } else {
                store.pixels_by_id(id).map(|(_, tex, _)| tex)
            }
        };
        self.layers.insert(id.clone(), value.clone());
        value
    }

    fn snapshot(&mut self, id: u64) -> Option<Arc<Texture>> {
        if let Some(cached) = self.snapshots.get(&id) {
            return cached.clone();
        }
        let value = self
            .store
            .borrow()
            .snapshot(id)
            .and_then(|tex| tex.pixels.clone());
        self.snapshots.insert(id, value.clone());
        value
    }

    fn asset(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(cached) = self.assets.get(key) {
            return cached.clone();
        }
        let value = match self.store.borrow().asset(key) {
            Some(tex) => Some(tex),
            None => match self.textures.resolve_shared(key) {
                Ok(tex) => {
                    self.store
                        .borrow_mut()
                        .provide_asset_arc(key.to_vec(), Arc::clone(&tex));
                    Some(tex)
                }
                Err(_) => None,
            },
        };
        self.assets.insert(key.to_vec(), value.clone());
        value
    }

    fn movie(&mut self, asset: &[u8], frame: u32) -> Option<Arc<Texture>> {
        if let Some(frames) = self.movies.get(asset) {
            if let Some(cached) = frames.get(&frame) {
                return cached.clone();
            }
        }
        let value = self.textures.resolve_movie_shared(asset, frame).ok();
        self.movies
            .entry(asset.to_vec())
            .or_default()
            .insert(frame, value.clone());
        value
    }

    fn texture_ref(&mut self, texture: &TextureRef) -> Option<Arc<Texture>> {
        match texture {
            TextureRef::Asset(key) => self.asset(key),
            TextureRef::Movie { asset, frame } => self.movie(asset, *frame),
            TextureRef::Snapshot(id) => self.snapshot(id.0),
            TextureRef::SolidBlack1x1 | TextureRef::Offscreen(_) | TextureRef::None => None,
        }
    }

    fn layer_op(&mut self, layer: &yu_gfx::Layer) {
        if self.layer(&layer.id).is_some() || layer.fill.is_some() {
            return;
        }
        let _ = self.texture_ref(&layer.texture);
    }
}

fn freeze_scene(
    store: &Rc<RefCell<SurfaceStore>>,
    textures: &mut TextureStore,
    frame: Arc<CompositorFrame>,
) -> FrozenScene {
    let mut freezer = SceneFreezer {
        store,
        textures,
        layers: FxHashMap::default(),
        snapshots: FxHashMap::default(),
        assets: FxHashMap::default(),
        movies: FxHashMap::default(),
    };
    for pass in &frame.passes {
        if !matches!(pass.target, PassTarget::Offscreen(_) | PassTarget::Screen) {
            continue;
        }
        for op in &pass.ops {
            if op.status() != OpStatus::Executable {
                continue;
            }
            match op {
                Op::Layer(layer) => {
                    if !layer.visible || !layer.parts.is_empty() {
                        continue;
                    }
                    freezer.layer_op(layer);
                }
                Op::Group(_) => {}
                Op::Transition(transition) => {
                    if !transition.layer.visible {
                        continue;
                    }
                    let Some(to_ref) = transition.to.as_ref() else {
                        if !transition.layer.parts.is_empty() {
                            continue;
                        }
                        freezer.layer_op(&transition.layer);
                        continue;
                    };
                    let from = transition
                        .from_layer
                        .as_ref()
                        .map(|id| freezer.layer(id))
                        .unwrap_or(None);
                    if from.is_none() && freezer.texture_ref(&transition.from).is_none() {
                        continue;
                    }
                    let mask = transition
                        .to_layer
                        .as_ref()
                        .map(|id| freezer.layer(id))
                        .unwrap_or(None);
                    if mask.is_none() {
                        let _ = freezer.texture_ref(to_ref);
                    }
                }
            }
        }
    }
    let mut groups = rustc_hash::FxHashSet::default();
    groups.insert(LayerId::new(ROOT_LAYER.to_vec()));
    for layer in &frame.layers {
        if layer.is_group() {
            groups.insert(layer.id.clone());
        }
    }
    FrozenScene {
        frame,
        layers: freezer.layers,
        snapshots: freezer.snapshots,
        assets: freezer.assets,
        movies: freezer.movies,
        groups,
    }
}

/// 引擎持有的表面会话(命令时刻执行 + 读回 + 文本合成)。
pub struct SurfaceSession {
    store: Rc<RefCell<SurfaceStore>>,
    textures: TextureStore,
    text: TextComposer,
    viewport: Viewport,
    clear: Clear,
    /// 已执行表面命令计数(诊断/验收)。
    pub commands: u64,
    /// 资产解码失败次数(显式计数,不静默)。
    pub asset_misses: u64,
    /// 最近一次更新阶段冻结、尚未物化的场景(根/组按需合成)。
    pending: Option<FrozenScene>,
    perf_enabled: bool,
    perf: SessionPerf,
}

impl SurfaceSession {
    pub fn new(
        source: Box<dyn DataSource>,
        codec: Codec,
        probe_order: Vec<ImageFormat>,
        tuning: crate::RenderTuning,
        viewport: Viewport,
        clear: Clear,
        rasterizer_factory: crate::text::RasterizerFactory,
    ) -> Self {
        let mut store = SurfaceStore::new();
        store.set_perf_enabled(tuning.perf_probe);
        let (w, h) = (viewport.width.max(1), viewport.height.max(1));
        {
            // 官方 `0x42bfc4` 创建根 W0:`+0x90` 清零(全零 alpha=0),
            // 首帧更新阶段之前 `COPY2 :/W0/` 读到这块透明面。
            let root_id = LayerId::new(ROOT_LAYER.to_vec());
            let meta = SurfaceMeta {
                width: w,
                height: h,
                display_size: Some(SizeU32 { width: w, height: h }),
                ..SurfaceMeta::default()
            };
            store.install_surface(
                SurfaceKey::new(root_id, 1),
                meta,
                Texture {
                    width: w,
                    height: h,
                    rgba: vec![0u8; w as usize * h as usize * 4],
                },
                0,
            );
        }
        Self {
            store: Rc::new(RefCell::new(store)),
            textures: TextureStore::new_with_tuning(source, codec, probe_order, tuning),
            text: TextComposer::with_tuning(tuning, rasterizer_factory),
            viewport,
            clear,
            commands: 0,
            asset_misses: 0,
            pending: None,
            perf_enabled: tuning.perf_probe,
            perf: SessionPerf::default(),
        }
    }

    /// 性能探针快照(合并会话计数、存储计数与字形缓存统计)。
    pub fn perf_snapshot(&self) -> SurfacePerfSnapshot {
        let store = self.store.borrow();
        SurfacePerfSnapshot {
            commands: self.commands,
            apply_calls: self.perf.apply_calls,
            apply_us: self.perf.apply_us,
            text_paint_calls: self.perf.text_paint_calls,
            text_paint_us: self.perf.text_paint_us,
            text_layout_calls: self.perf.text_layout_calls,
            text_layout_us: self.perf.text_layout_us,
            text_draws: self.perf.text_draws,
            text_glyphs: self.perf.text_glyphs,
            text_missing: self.perf.text_missing,
            update_root_calls: self.perf.update_root_calls,
            update_root_us: self.perf.update_root_us,
            materialize_calls: self.perf.materialize_calls,
            materialize_us: self.perf.materialize_us,
            compose: self.perf.compose,
            asset_resolve_calls: self.perf.asset_resolve_calls,
            asset_resolve_us: self.perf.asset_resolve_us,
            asset_misses: self.perf.asset_misses,
            store: store.perf_snapshot(),
            text_cache: self.text.glyph_cache_stats(),
        }
    }

    /// 清空性能探针累计(用于稳态窗口测量;不改变表面状态)。
    pub fn reset_perf(&mut self) {
        self.perf = SessionPerf::default();
        self.store.borrow().reset_perf();
    }

    pub fn store_handle(&self) -> Rc<RefCell<SurfaceStore>> {
        Rc::clone(&self.store)
    }

    pub fn text_mut(&mut self) -> &mut TextComposer {
        &mut self.text
    }

    /// 外部画面注册到图层当前代次键(renderer/引擎每帧更新调用;未建层时
    /// 以首建代次 2 安装)。每次调用分配新版本,旧快照保留旧版。
    pub fn register_external_layer(
        &mut self,
        layer: &LayerId,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        frame: u64,
    ) -> bool {
        let epoch = self
            .store
            .borrow()
            .layer_by_id(layer)
            .map(|view| view.key.epoch)
            .unwrap_or(2);
        self.register_external_surface(layer, epoch, width, height, rgba, frame)
    }

    /// 外部画面(E-mote/影片)按 epoch 注册为图层表面(命令时刻 COPY/图像/
    /// 查询都读这一份不可变版本)。每次更新分配新版本,旧快照/派生保留旧版。
    pub fn register_external_surface(
        &mut self,
        layer: &LayerId,
        epoch: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        frame: u64,
    ) -> bool {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return false;
        }
        let key = SurfaceKey::new(layer.clone(), epoch);
        let meta = SurfaceMeta {
            width,
            height,
            display_size: Some(SizeU32 { width, height }),
            ..SurfaceMeta::default()
        };
        self.store.borrow_mut().install_surface(
            key,
            meta,
            Texture {
                width,
                height,
                rgba,
            },
            frame,
        );
        true
    }

    /// CPU 参考合成当前帧(诊断/测试;与服务端 GPU 呈现同一套合成规则)。
    pub fn compose_screen_now(&mut self, frame: &CompositorFrame) -> Result<Texture, Diag> {
        self.materialize_pending();
        let mut lookup = SessionLookup {
            store: &self.store,
            textures: &mut self.textures,
        };
        compose::compose_screen(frame, &mut lookup)
    }

    /// 影片/合成资产注入(与 `TextureStore::insert_rgba` 同键)。
    pub fn insert_rgba(
        &mut self,
        key: &[u8],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> Option<Vec<u8>> {
        self.store
            .borrow_mut()
            .provide_asset(key.to_vec(), width, height, rgba.clone());
        self.textures.insert_rgba(key, width, height, rgba)
    }

    fn ensure_asset(&mut self, key: &[u8]) {
        if self.store.borrow().asset(key).is_some() {
            return;
        }
        let started = self.perf_enabled.then(Instant::now);
        match self.textures.resolve_shared(key) {
            Ok(tex) => {
                if let Some(started) = started {
                    self.perf.asset_resolve_calls += 1;
                    self.perf.asset_resolve_us += started.elapsed().as_micros() as u64;
                }
                self.store
                    .borrow_mut()
                    .provide_asset_arc(key.to_vec(), Arc::clone(&tex));
            }
            Err(diag) => {
                if let Some(started) = started {
                    self.perf.asset_resolve_calls += 1;
                    self.perf.asset_resolve_us += started.elapsed().as_micros() as u64;
                    self.perf.asset_misses += 1;
                }
                self.asset_misses += 1;
                log::debug!(
                    target: "yu-engine",
                    "[surface] 资产解码失败 key={}: {} {}",
                    String::from_utf8_lossy(key),
                    diag.code,
                    diag.detail
                );
            }
        }
    }

    /// 解析资产为共享纹理:优先会话资产表,否则从会话唯一 `TextureStore`
    /// 解码并注入 `Arc`。供 `CGINFO[ONMOUSE/SX/SY]` 等查询复用,避免
    /// 另开第三套 `TextureStore` 重复解码同一张图。
    pub fn resolve_asset_shared(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(tex) = self.store.borrow().asset(key) {
            return Some(tex);
        }
        let tex = self.textures.resolve_shared(key).ok()?;
        self.store
            .borrow_mut()
            .provide_asset_arc(key.to_vec(), Arc::clone(&tex));
        Some(tex)
    }

    fn clear_texture(&self) -> Texture {
        let w = self.viewport.width.max(1);
        let h = self.viewport.height.max(1);
        // 官方 `0x42bfc4` 创建 W0 时把 `+0x90` 清零(全零 alpha=0);
        // 首个更新阶段前的 `COPY2 :/W0/` 读到的就是这份透明面。
        let _ = self.clear;
        Texture {
            width: w,
            height: h,
            rgba: vec![0u8; w as usize * h as usize * 4],
        }
    }

    /// 更新阶段(`0x408a1c→0x408b1d` 官方语义):把当前可见场景冻结为
    /// 「上一更新阶段」,根层 `:/W0` 与离屏组层的 CPU 合成推迟到真正读写
    /// 根/组表面时一次物化(`materialize_pending`)。
    ///
    /// 不物化时每帧只做查找结果冻结(O(帧图层/op) `Arc` 引用),消除
    /// 每 tick 无条件全屏 CPU 合成;一旦 `COPY2 :/W0/`、组源读、根/组写、
    /// 截屏/采样等触及根/组,物化结果与原先立即合成逐像素一致。
    pub fn update_root(&mut self, frame: &CompositorFrame) {
        self.update_root_shared(Arc::new(frame.clone()));
    }

    /// 同 [`Self::update_root`],接收共享帧(`Arc`)避免整帧克隆。
    pub fn update_root_shared(&mut self, frame: Arc<CompositorFrame>) {
        let started = self.perf_enabled.then(Instant::now);
        if let Some(old) = self.pending.take() {
            self.recycle_scene_buffers(old);
        }
        let scene = freeze_scene(&self.store, &mut self.textures, frame);
        self.pending = Some(scene);
        if let Some(started) = started {
            self.perf.update_root_calls += 1;
            self.perf.update_root_us += started.elapsed().as_micros() as u64;
        }
    }

    /// 待物化场景被替换/消费时,回收其中已无读者的旧层缓冲(典型为
    /// 本 tick 被图像动作替换掉的旧表面),供下一 tick 缩放输出复用。
    fn recycle_scene_buffers(&mut self, scene: FrozenScene) {
        let mut store = self.store.borrow_mut();
        for (_, tex) in scene.layers {
            if let Some(arc) = tex {
                if let Ok(tex) = Arc::try_unwrap(arc) {
                    store.recycle_buffer(tex.rgba);
                }
            }
        }
        for (_, tex) in scene.snapshots {
            if let Some(arc) = tex {
                if let Ok(tex) = Arc::try_unwrap(arc) {
                    store.recycle_buffer(tex.rgba);
                }
            }
        }
    }

    fn is_pending_root_or_group(&self, layer: &LayerId) -> bool {
        let Some(scene) = &self.pending else {
            return false;
        };
        scene.groups.contains(layer)
    }

    fn source_touches_pending(&self, source: &SurfaceSource) -> bool {
        match source {
            SurfaceSource::Root => true,
            SurfaceSource::Layer(key) => self.is_pending_root_or_group(&key.layer),
            SurfaceSource::Group(view) | SurfaceSource::Screen(view) => {
                self.is_pending_root_or_group(&view.key.layer)
            }
            SurfaceSource::Base(SurfaceBase::Screen) => true,
            SurfaceSource::Base(_) | SurfaceSource::Snapshot(_) => false,
        }
    }

    fn command_touches_pending(&self, kind: &K) -> bool {
        if self.pending.is_none() {
            return false;
        }
        match kind {
            K::Create { key, base, .. } | K::ResetBase { key, base, .. } => {
                self.is_pending_root_or_group(&key.layer)
                    || matches!(base, SurfaceBase::Screen)
            }
            K::Clear { key } | K::Destroy { key } => self.is_pending_root_or_group(&key.layer),
            K::Copy { dest, source, .. } => {
                self.is_pending_root_or_group(&dest.layer)
                    || self.source_touches_pending(source)
            }
            K::Image {
                target,
                source,
                source2,
                source3,
                ..
            } => {
                self.is_pending_root_or_group(&target.layer)
                    || self.source_touches_pending(source)
                    || source2
                        .as_ref()
                        .is_some_and(|s| self.source_touches_pending(s))
                    || source3
                        .as_ref()
                        .is_some_and(|s| self.source_touches_pending(s))
            }
            K::Text { target, .. } | K::TextGlyph { target, .. } => {
                self.is_pending_root_or_group(&target.layer)
            }
            K::Swap { a, b, .. } => {
                self.is_pending_root_or_group(&a.layer)
                    || self.is_pending_root_or_group(&b.layer)
            }
            K::Load { key, source, .. } => {
                self.is_pending_root_or_group(&key.layer)
                    || self.source_touches_pending(source)
            }
            K::Present { .. } => false,
        }
    }

    /// 物化最近一次更新阶段冻结的场景:执行 CPU 合成并把根/组安装进
    /// `SurfaceStore`(与原先 `update_root` 立即合成完全同序同像素)。
    fn materialize_pending(&mut self) {
        let Some(scene) = self.pending.take() else {
            return;
        };
        let started = self.perf_enabled.then(Instant::now);
        let (pixels, groups, compose_stats) = {
            let mut lookup = FrozenLookup { scene: &scene };
            if self.perf_enabled {
                let mut stats = ComposeStats {
                    enabled: true,
                    ..ComposeStats::default()
                };
                match compose::compose_frame_with_stats(&scene.frame, &mut lookup, &mut stats) {
                    Ok((root, groups)) => (root, groups, stats),
                    Err(diag) => {
                        log::warn!(target: "yu-engine", "[surface] 根合成失败: {diag}");
                        (self.clear_texture(), BTreeMap::new(), stats)
                    }
                }
            } else {
                match compose::compose_frame(&scene.frame, &mut lookup) {
                    Ok((root, groups)) => (root, groups, ComposeStats::default()),
                    Err(diag) => {
                        log::warn!(target: "yu-engine", "[surface] 根合成失败: {diag}");
                        (self.clear_texture(), BTreeMap::new(), ComposeStats::default())
                    }
                }
            }
        };
        if let Some(started) = started {
            self.perf.materialize_calls += 1;
            self.perf.materialize_us += started.elapsed().as_micros() as u64;
            let total = &mut self.perf.compose;
            total.enabled = true;
            total.offscreen_us += compose_stats.offscreen_us;
            total.screen_us += compose_stats.screen_us;
            total.offscreen_passes += compose_stats.offscreen_passes;
            total.offscreen_bytes += compose_stats.offscreen_bytes;
            total.root_bytes += compose_stats.root_bytes;
            total.layer_ops += compose_stats.layer_ops;
            total.group_ops += compose_stats.group_ops;
            total.transition_ops += compose_stats.transition_ops;
            total.layer_us += compose_stats.layer_us;
            total.group_us += compose_stats.group_us;
            total.transition_us += compose_stats.transition_us;
            total.fast_ops += compose_stats.fast_ops;
            total.general_ops += compose_stats.general_ops;
        }
        let root_meta = SurfaceMeta {
            width: pixels.width,
            height: pixels.height,
            display_size: Some(SizeU32 {
                width: pixels.width,
                height: pixels.height,
            }),
            ..SurfaceMeta::default()
        };
        let root_id = LayerId::new(ROOT_LAYER.to_vec());
        let frame_no = scene.frame.frame;
        {
            let mut store = self.store.borrow_mut();
            store.install_surface_arc(
                SurfaceKey::new(root_id.clone(), 1),
                root_meta,
                Arc::new(pixels),
                frame_no,
            );
            for layer in &scene.frame.layers {
                if !layer.is_group() || layer.id == root_id {
                    continue;
                }
                let pixels = groups.get(&layer.id).cloned().unwrap_or_else(|| {
                    let (w, h) = layer
                        .group_size()
                        .map(|s| (s.width.max(1), s.height.max(1)))
                        .unwrap_or((
                            scene.frame.viewport.width.max(1),
                            scene.frame.viewport.height.max(1),
                        ));
                    Arc::new(Texture {
                        width: w,
                        height: h,
                        rgba: vec![0u8; w as usize * h as usize * 4],
                    })
                });
                let meta = SurfaceMeta {
                    width: pixels.width,
                    height: pixels.height,
                    display_size: Some(SizeU32 {
                        width: pixels.width,
                        height: pixels.height,
                    }),
                    ..SurfaceMeta::default()
                };
                store.install_surface_arc(
                    SurfaceKey::new(layer.id.clone(), 1),
                    meta,
                    pixels,
                    frame_no,
                );
            }
        }
        self.recycle_scene_buffers(scene);
    }

    /// 解码 `YMV` 影片帧为表面资产并返回其合成资产键。
    ///
    /// key 按**资产**而非帧号复用:`provide_asset` 会被新帧覆盖,但已生成的
    /// 层表面持有独立 `SurfaceTex` 像素,不会被旧快照/层引用反过来串改。
    fn prepare_movie_asset(&mut self, asset: &[u8], frame: u32) -> Result<Vec<u8>, Diag> {
        let tex = match self.textures.resolve_movie_shared(asset, frame) {
            Ok(tex) => tex,
            Err(diag) => {
                self.asset_misses += 1;
                return Err(diag);
            }
        };
        let mut key = b"\0movie_surface/".to_vec();
        key.extend_from_slice(asset);
        self.store
            .borrow_mut()
            .provide_asset_arc(key.clone(), tex);
        Ok(key)
    }

    fn rewrite_movie_base(
        &mut self,
        cmd: &SurfaceCommand,
        asset: &[u8],
        frame: u32,
    ) -> Result<SurfaceCommand, Diag> {
        let key = self.prepare_movie_asset(asset, frame)?;
        let mut out = cmd.clone();
        match &mut out.kind {
            K::Create { base, .. } | K::ResetBase { base, .. } => {
                *base = SurfaceBase::Asset {
                    key,
                    format: ImageFormat::Png,
                };
            }
            K::Load { source, .. } => {
                *source = SurfaceSource::Base(SurfaceBase::Asset {
                    key,
                    format: ImageFormat::Png,
                });
            }
            _ => {}
        }
        Ok(out)
    }

    fn prepare_source(
        &mut self,
        source: &SurfaceSource,
        state: &GfxState,
        frame_no: u64,
    ) -> Result<(), Diag> {
        match source {
            SurfaceSource::Root => {
                let _ = frame_no;
                Ok(())
            }
            SurfaceSource::Group(_) | SurfaceSource::Screen(_) => {
                // G1:组表面同样由 update_root 在更新阶段提交;命令时刻读取
                // 上一更新阶段结果。`state` 仅为接口统一保留。
                let _ = (state, frame_no);
                Ok(())
            }
            SurfaceSource::Base(SurfaceBase::Asset { key, .. }) => {
                self.ensure_asset(key);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// 命令时刻执行一条表面命令(宿主 GfxHost 在每个同步回调末尾驱动)。
    pub fn apply(&mut self, cmd: &SurfaceCommand, state: &GfxState) -> Result<SurfaceAck, Diag> {
        if !self.perf_enabled {
            return self.apply_inner(cmd, state);
        }
        let started = Instant::now();
        let kind = surface_kind_index(&cmd.kind);
        let result = self.apply_inner(cmd, state);
        self.perf.apply_calls[kind] += 1;
        self.perf.apply_us[kind] += started.elapsed().as_micros() as u64;
        result
    }

    fn apply_inner(&mut self, cmd: &SurfaceCommand, state: &GfxState) -> Result<SurfaceAck, Diag> {
        self.commands += 1;
        if self.command_touches_pending(&cmd.kind) {
            self.materialize_pending();
        }
        match &cmd.kind {
            K::Create { base, .. } | K::ResetBase { base, .. } => {
                if let SurfaceBase::Movie { asset, frame } = base {
                    let effective = self.rewrite_movie_base(cmd, asset, *frame)?;
                    return self.store.borrow_mut().apply(&effective);
                }
                if let SurfaceBase::Asset { key, .. } = base {
                    self.ensure_asset(key);
                }
                self.store.borrow_mut().apply(cmd)
            }
            K::Load { source, .. } => {
                if let SurfaceSource::Base(SurfaceBase::Movie { asset, frame }) = source {
                    let effective = self.rewrite_movie_base(cmd, asset, *frame)?;
                    return self.store.borrow_mut().apply(&effective);
                }
                if let SurfaceSource::Base(SurfaceBase::Asset { key, .. }) = source {
                    self.ensure_asset(key);
                }
                self.store.borrow_mut().apply(cmd)
            }
            K::Copy { source, .. } => {
                self.prepare_source(source, state, cmd.frame)?;
                self.store.borrow_mut().apply(cmd)
            }
            K::Image {
                source,
                source2,
                source3,
                ..
            } => {
                self.prepare_source(source, state, cmd.frame)?;
                if let Some(source2) = source2 {
                    self.prepare_source(source2, state, cmd.frame)?;
                }
                if let Some(source3) = source3 {
                    self.prepare_source(source3, state, cmd.frame)?;
                }
                self.store.borrow_mut().apply(cmd)
            }
            K::Text { target, draw } => {
                if self.store.borrow().pixels(target).is_none() {
                    return self.store.borrow_mut().apply(cmd);
                }
                let text = &mut self.text;
                let mut paint_stats = crate::text::TextPaintStats::default();
                let text_started = self.perf_enabled.then(Instant::now);
                let ack = self.store.borrow_mut().rewrite_pixels(target, cmd.frame, |pixels| {
                    paint_stats = text.paint_draws(
                        &mut pixels.rgba,
                        pixels.width,
                        pixels.height,
                        std::slice::from_ref(&**draw),
                    );
                });
                if let Some(started) = text_started {
                    self.perf.text_paint_calls += 1;
                    self.perf.text_paint_us += started.elapsed().as_micros() as u64;
                    self.perf.text_draws += paint_stats.draws as u64;
                    self.perf.text_glyphs += paint_stats.glyphs as u64;
                    self.perf.text_missing += paint_stats.missing as u64;
                }
                match ack {
                    Some(ack) => Ok(ack),
                    None => self.store.borrow_mut().apply(cmd),
                }
            }
            K::TextGlyph {
                target,
                glyph,
                style,
            } => {
                if self.store.borrow().pixels(target).is_none() {
                    return self.store.borrow_mut().apply(cmd);
                }
                let layout = TextLayoutFrame {
                    target: target.layer.clone(),
                    style: (**style).clone(),
                    glyphs: vec![(**glyph).clone()],
                    line_height: style.line_height(),
                    chars: 1,
                    flags_source: TextFlagsSource::TextFlag,
                };
                let text = &mut self.text;
                let mut paint_stats = crate::text::TextPaintStats::default();
                let text_started = self.perf_enabled.then(Instant::now);
                let ack = self.store.borrow_mut().rewrite_pixels(target, cmd.frame, |pixels| {
                    paint_stats = text.paint_layout(
                        &mut pixels.rgba,
                        pixels.width,
                        pixels.height,
                        &layout,
                    );
                });
                if let Some(started) = text_started {
                    self.perf.text_layout_calls += 1;
                    self.perf.text_layout_us += started.elapsed().as_micros() as u64;
                    self.perf.text_draws += paint_stats.draws as u64;
                    self.perf.text_glyphs += paint_stats.glyphs as u64;
                    self.perf.text_missing += paint_stats.missing as u64;
                }
                match ack {
                    Some(ack) => Ok(ack),
                    None => self.store.borrow_mut().apply(cmd),
                }
            }
            _ => self.store.borrow_mut().apply(cmd),
        }
    }

    pub fn read_layer_pixels(&mut self, layer: &LayerId) -> Option<PixelSurface> {
        if self.is_pending_root_or_group(layer) {
            self.materialize_pending();
        }
        self.store.borrow_mut().read_layer_by_id(layer)
    }

    pub fn read_snapshot_pixels(&mut self, id: yu_gfx::CopyId) -> Option<PixelSurface> {
        let tex = self.store.borrow().snapshot(id.0)?;
        let pixels = tex.pixels.as_deref()?;
        Some(PixelSurface {
            width: pixels.width,
            height: pixels.height,
            rgba: pixels.rgba.clone(),
        })
    }

    pub fn layer_size(&mut self, layer: &LayerId) -> Option<SizeU32> {
        if self.is_pending_root_or_group(layer) {
            self.materialize_pending();
        }
        let store = self.store.borrow();
        let (_, tex, meta) = store.pixels_by_id(layer)?;
        let _ = tex;
        Some(SizeU32 {
            width: meta.width,
            height: meta.height,
        })
    }

    pub fn sample_layer(&mut self, layer: &LayerId, x: i64, y: i64) -> Option<[u8; 4]> {
        if self.is_pending_root_or_group(layer) {
            self.materialize_pending();
        }
        self.store.borrow_mut().sample_layer_by_id(layer, x, y)
    }

    /// 帧末回收不再被活层/派生链引用的快照像素版本与已退休版本。
    pub fn prune_snapshots(&mut self, live: &std::collections::BTreeSet<u64>) -> usize {
        let mut store = self.store.borrow_mut();
        let before = store.snapshot_count();
        store.retain_snapshots(live);
        store.reclaim();
        before.saturating_sub(store.snapshot_count())
    }

    pub fn store_layer(&self, key: &SurfaceKey) -> Option<SurfaceView> {
        self.store.borrow().layer(key)
    }

    pub fn store_version(&self, key: &SurfaceKey) -> SurfaceVersionId {
        self.store
            .borrow()
            .layer(key)
            .map(|v| v.version)
            .unwrap_or(SurfaceVersionId(0))
    }
}
