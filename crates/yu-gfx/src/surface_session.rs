//! 表面会话:`GfxState` 命令时刻直接执行表面动作的 CPU 表面设施。
//!
//! 职责:
//! - 同步解码资产并注入 `SurfaceStore`(`CG[FILE]` 命令时刻像素);
//! - 命令内组/根合成(`CGACT` 组 `ID` 时按官方 `0x408b1d(group,1)` 重算;
//!   普通 `COPY2 :/W0/` 读根 `+0x90` 当前表面);
//! - 用 `TextComposer` 把 `CGACT[TEXT]` / 自动文本字形直接写进层表面;
//! - 保存更新阶段场景快照,供 `:/W0/` 根画布按 G1「上一更新阶段结果」读回;
//! - 向 `GfxCapture`/`ONMOUSE` 提供命令时刻像素读回。
//!
//! 命令执行本身由 `GfxState` 直接调用 `SurfaceStore` 具体方法,本会话只提供
//! 资产/文字/根组物化等需要 I/O 与字体设施的能力(不再有按命令转发的
//! `表面会话` trait object)。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use rustc_hash::FxHashMap;

use crate::surface::{PixelSurface, SurfaceAck, SurfaceMeta, SurfaceVersionId, SurfaceView};
use crate::{
    Clear, CompositorFrame, ImageFormat, LayerId, Op, OpStatus, PassTarget, SizeU32, TextureRef,
    Viewport,
};
use yu_log::Diag;
use crate::compose::{self, ComposeLookup, ComposeStats};
use crate::surface_store::{SurfaceStore, SurfaceStorePerf};
use crate::text_compose::TextCacheStats;
use crate::{TextComposer, Texture, TextureStore};
use yu_vfs::{Codec, DataSource};

const ROOT_LAYER: &[u8] = b":/W0";

/// 表面命令类别(性能探针数组下标;与 `surface::kind` 常量一一对应)。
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
    textures: &'a Rc<RefCell<TextureStore>>,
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
        let resolved = self.textures.borrow_mut().resolve_shared(key).ok()?;
        self.store
            .borrow_mut()
            .provide_asset_weak(key.to_vec(), &resolved);
        Some(resolved)
    }

    fn movie(&mut self, asset: &[u8], frame: u32) -> Option<Arc<Texture>> {
        // 影片帧通常由引擎 `insert_rgba(:movie/current)` 注入;YMV 帧按需解。
        resolve_movie_shared_in(self.store, self.textures, asset, frame).ok()
    }
}

/// 解析共享 `TextureStore` + 在 `SurfaceStore` 留弱引用(唯一像素真源 =
/// `TextureStore`;预算回收后弱引用自动失效)。
fn resolve_movie_shared_in(
    store: &Rc<RefCell<SurfaceStore>>,
    textures: &Rc<RefCell<TextureStore>>,
    asset: &[u8],
    frame: u32,
) -> Result<Arc<Texture>, Diag> {
    let tex = textures.borrow_mut().resolve_movie_shared(asset, frame)?;
    store
        .borrow_mut()
        .provide_asset_weak(crate::surface::movie_surface_key(asset), &tex);
    Ok(tex)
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
    textures: &'a Rc<RefCell<TextureStore>>,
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
            None => match self.textures.borrow_mut().resolve_shared(key) {
                Ok(tex) => {
                    self.store
                        .borrow_mut()
                        .provide_asset_weak(key.to_vec(), &tex);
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
        let value = resolve_movie_shared_in(self.store, self.textures, asset, frame).ok();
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
    textures: &Rc<RefCell<TextureStore>>,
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

/// 组没有离屏 pass(无可见内容/为空)时的透明表面:尺寸取组声明尺寸,
/// 未声明时取帧视口(与 `materialize_pending` 历史行为逐像素一致)。
fn fallback_group_texture(frame: &CompositorFrame, layer: &yu_gfx::Layer) -> Arc<Texture> {
    let (w, h) = layer
        .group_size()
        .map(|s| (s.width.max(1), s.height.max(1)))
        .unwrap_or((
            frame.viewport.width.max(1),
            frame.viewport.height.max(1),
        ));
    Arc::new(
        crate::texture::alloc_texture(w, h, [0, 0, 0, 0]).unwrap_or(Texture {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        }),
    )
}

/// 引擎持有的表面会话(命令时刻执行 + 读回 + 文本合成)。
pub struct SurfaceSession {
    store: Rc<RefCell<SurfaceStore>>,
    /// 唯一权威资产生成/预算缓存(引擎与 `WgpuRenderer` 共享同一句柄)。
    textures: Rc<RefCell<TextureStore>>,
    /// 唯一权威文本合成器(命令时刻绘制;引擎与 `WgpuRenderer` 共享同一
    /// 句柄,字体枚举/预热/配置只作用一次)。
    text: Rc<RefCell<TextComposer>>,
    viewport: Viewport,
    clear: Clear,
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
        rasterizer_factory: crate::text_compose::RasterizerFactory,
    ) -> Self {
        let store = Rc::new(RefCell::new(SurfaceStore::new()));
        Self::with_store(
            store,
            source,
            codec,
            probe_order,
            tuning,
            viewport,
            clear,
            rasterizer_factory,
        )
    }

    /// 与 `GfxState` 共享同一 CPU 表面存储构造(生产路径:命令时刻直接写入
    /// 同一份像素,呈现/查询/合成共用)。
    pub fn with_store(
        store: Rc<RefCell<SurfaceStore>>,
        source: Box<dyn DataSource>,
        codec: Codec,
        probe_order: Vec<ImageFormat>,
        tuning: crate::RenderTuning,
        viewport: Viewport,
        clear: Clear,
        rasterizer_factory: crate::text_compose::RasterizerFactory,
    ) -> Self {
        store.borrow_mut().set_perf_enabled(tuning.perf_probe);
        let (w, h) = (viewport.width.max(1), viewport.height.max(1));
        let root_id = LayerId::new(ROOT_LAYER.to_vec());
        if store.borrow().layer_by_id(&root_id).is_none() {
            // 官方 `0x42bfc4` 创建根 W0:`+0x90` 清零(全零 alpha=0),
            // 首帧更新阶段之前 `COPY2 :/W0/` 读到这块透明面。
            let meta = SurfaceMeta {
                width: w,
                height: h,
                display_size: Some(SizeU32 { width: w, height: h }),
                ..SurfaceMeta::default()
            };
            store.borrow_mut().install_surface(
                &root_id,
                meta,
                crate::texture::alloc_texture(w, h, [0, 0, 0, 0]).unwrap_or(Texture {
                    width: 1,
                    height: 1,
                    rgba: vec![0; 4],
                }),
                0,
            );
        }
        Self {
            store,
            textures: Rc::new(RefCell::new(TextureStore::new_with_tuning(
                source,
                codec,
                probe_order,
                tuning,
            ))),
            text: Rc::new(RefCell::new(TextComposer::with_tuning(
                tuning,
                rasterizer_factory,
            ))),
            viewport,
            clear,
            asset_misses: 0,
            pending: None,
            perf_enabled: tuning.perf_probe,
            perf: SessionPerf::default(),
        }
    }

    /// 唯一 `TextureStore` 共享句柄(引擎注入给 `WgpuRenderer`,两边共用同一
    /// 解码/预取/预算缓存)。
    pub fn textures_handle(&self) -> Rc<RefCell<TextureStore>> {
        Rc::clone(&self.textures)
    }

    /// 重启代际切换:保留渲染器跨重启的资产生成缓存句柄。
    pub fn replace_texture_store(&mut self, textures: Rc<RefCell<TextureStore>>) {
        self.textures = textures;
    }

    /// 唯一文本合成器共享句柄(引擎注入给 `WgpuRenderer`)。
    pub fn text_handle(&self) -> Rc<RefCell<TextComposer>> {
        Rc::clone(&self.text)
    }

    /// 重启代际切换:保留渲染器跨重启的文本合成器(字体枚举/配置)。
    pub fn replace_text_composer(&mut self, text: Rc<RefCell<TextComposer>>) {
        self.text = text;
    }

    /// 性能探针快照(合并会话计数、存储计数与字形缓存统计)。
    pub fn perf_snapshot(&self) -> SurfacePerfSnapshot {
        let store_perf = self.store.borrow().perf_snapshot();
        SurfacePerfSnapshot {
            commands: store_perf.commands,
            apply_calls: store_perf.apply_calls,
            apply_us: store_perf.apply_us,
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
            store: store_perf,
            text_cache: self.text.borrow().glyph_cache_stats(),
        }
    }

    /// 性能探针是否开启(引擎据此决定是否给命令计时)。
    pub fn perf_enabled(&self) -> bool {
        self.perf_enabled
    }

    /// 清空性能探针累计(用于稳态窗口测量;不改变表面状态)。
    pub fn reset_perf(&mut self) {
        self.perf = SessionPerf::default();
        self.store.borrow().reset_perf();
    }

    pub fn store_handle(&self) -> Rc<RefCell<SurfaceStore>> {
        Rc::clone(&self.store)
    }

    pub fn text_mut(&mut self) -> std::cell::RefMut<'_, TextComposer> {
        self.text.borrow_mut()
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
        self.register_external_surface(layer, width, height, rgba, frame)
    }

    /// 外部画面(E-mote/影片)注册为图层当前表面(命令时刻 COPY/图像/
    /// 查询都读这一份不可变版本)。每次更新分配新版本,旧快照/派生保留旧版。
    pub fn register_external_surface(
        &mut self,
        layer: &LayerId,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        frame: u64,
    ) -> bool {
        if crate::texture::checked_rgba_len(width, height)
            .map_or(true, |len| rgba.len() != len)
        {
            return false;
        }
        let meta = SurfaceMeta {
            width,
            height,
            display_size: Some(SizeU32 { width, height }),
            ..SurfaceMeta::default()
        };
        self.store.borrow_mut().install_surface(
            layer,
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

    /// 官方 `0x42c400`(同形 `0x4285ec`)应用 pending E/A + `0x408b1d(layer,1)`
    /// 命令内组合成的等价:CGACT 解析出带 `/` 的组/根 `ID` 后,先用当前层树
    /// 立刻重算该组/根表面并写回 `SurfaceStore`,供紧随其后的动作(尤其
    /// `CGACT[COPY2=1 ID=":/W0/" ID2=...]`)读取。
    ///
    /// 不是命令时刻通用屏幕快照:仅有 CGACT 的 `ID` 为组/根时走这里;
    /// 普通图层目标与更新阶段的「上一更新阶段」读法都不受影响。
    pub fn compose_group_current(
        &mut self,
        frame: &CompositorFrame,
        group: &LayerId,
    ) -> Result<(), Diag> {
        let started = self.perf_enabled.then(Instant::now);
        let root_id = LayerId::new(ROOT_LAYER.to_vec());
        if group == &root_id {
            // 根 `0x408b1d(W0,1)` 递归重算根与全部组:旧的延迟场景整帧都会
            // 被这次当前状态合成覆盖,直接丢弃即可。
            if let Some(old) = self.pending.take() {
                self.recycle_scene_buffers(old);
            }
        } else {
            // 其他组的上一更新阶段结果仍需保留;先物化,再覆盖目标子树。
            self.materialize_pending();
        }
        let (pixels, groups, compose_stats) = {
            let mut lookup = SessionLookup {
                store: &self.store,
                textures: &self.textures,
            };
            if self.perf_enabled {
                let mut stats = ComposeStats {
                    enabled: true,
                    ..ComposeStats::default()
                };
                match compose::compose_frame_with_stats(frame, &mut lookup, &mut stats) {
                    Ok((root, groups)) => (root, groups, stats),
                    Err(diag) => return Err(diag),
                }
            } else {
                match compose::compose_frame(frame, &mut lookup) {
                    Ok((root, groups)) => (root, groups, ComposeStats::default()),
                    Err(diag) => return Err(diag),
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
        if group == &root_id {
            self.install_composed_root_and_groups(frame, pixels, &groups);
        } else {
            self.install_composed_group_subtree(frame, group, &groups);
        }
        Ok(())
    }

    /// 安装一次根/全部组合成结果(更新阶段物化与命令内根重算共用)。
    fn install_composed_root_and_groups(
        &mut self,
        frame: &CompositorFrame,
        pixels: Texture,
        groups: &BTreeMap<LayerId, Arc<Texture>>,
    ) {
        let root_id = LayerId::new(ROOT_LAYER.to_vec());
        let root_meta = SurfaceMeta {
            width: pixels.width,
            height: pixels.height,
            display_size: Some(SizeU32 {
                width: pixels.width,
                height: pixels.height,
            }),
            ..SurfaceMeta::default()
        };
        let frame_no = frame.frame;
        let mut store = self.store.borrow_mut();
        store.install_surface_arc(&root_id, root_meta, Arc::new(pixels), frame_no);
        for layer in &frame.layers {
            if !layer.is_group() || layer.id == root_id {
                continue;
            }
            let pixels = groups
                .get(&layer.id)
                .cloned()
                .unwrap_or_else(|| fallback_group_texture(frame, layer));
            let meta = SurfaceMeta {
                width: pixels.width,
                height: pixels.height,
                display_size: Some(SizeU32 {
                    width: pixels.width,
                    height: pixels.height,
                }),
                ..SurfaceMeta::default()
            };
            store.install_surface_arc(&layer.id, meta, pixels, frame_no);
        }
    }

    /// 安装单个组及其后代的命令内合成结果(官方 `0x408b1d(group,1)` 只递归
    /// 重算目标子树,兄弟组仍保持上一更新阶段表面)。
    fn install_composed_group_subtree(
        &mut self,
        frame: &CompositorFrame,
        group: &LayerId,
        groups: &BTreeMap<LayerId, Arc<Texture>>,
    ) {
        let frame_no = frame.frame;
        let prefix = group.as_bytes();
        let mut store = self.store.borrow_mut();
        for layer in &frame.layers {
            if !layer.is_group() {
                continue;
            }
            let id = layer.id.as_bytes();
            let in_subtree = id == prefix
                || (id.len() > prefix.len()
                    && id.starts_with(prefix)
                    && id[prefix.len()] == b'/');
            if !in_subtree {
                continue;
            }
            let pixels = groups
                .get(&layer.id)
                .cloned()
                .unwrap_or_else(|| fallback_group_texture(frame, layer));
            let meta = SurfaceMeta {
                width: pixels.width,
                height: pixels.height,
                display_size: Some(SizeU32 {
                    width: pixels.width,
                    height: pixels.height,
                }),
                ..SurfaceMeta::default()
            };
            store.install_surface_arc(&layer.id, meta, pixels, frame_no);
        }
    }

    /// CPU 参考合成当前帧(诊断/测试;与服务端 GPU 呈现同一套合成规则)。
    pub fn compose_screen_now(&mut self, frame: &CompositorFrame) -> Result<Texture, Diag> {
        self.materialize_pending();
        let mut lookup = SessionLookup {
            store: &self.store,
            textures: &self.textures,
        };
        compose::compose_screen(frame, &mut lookup)
    }

    /// 影片/合成资产注入(与 `TextureStore::insert_rgba` 同键)。
    ///
    /// 像素只写入唯一 `TextureStore`,`SurfaceStore` 留弱引用(不复制缓冲)。
    pub fn insert_rgba(
        &mut self,
        key: &[u8],
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> Option<Vec<u8>> {
        let spare = self
            .textures
            .borrow_mut()
            .insert_rgba(key, width, height, rgba);
        if let Ok(tex) = self.textures.borrow_mut().resolve_shared(key) {
            self.store.borrow_mut().provide_asset_weak(key.to_vec(), &tex);
        }
        spare
    }

    /// 解析并注入共享资产(命令时刻 `CG[FILE]` / 源资产需要像素时调用)。
    ///
    /// 失败计数并返回 `None`,由存储走空白面/保留旧面语义。
    pub fn ensure_asset_shared(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(tex) = self.store.borrow().asset(key) {
            return Some(tex);
        }
        let started = self.perf_enabled.then(Instant::now);
        match self.textures.borrow_mut().resolve_shared(key) {
            Ok(tex) => {
                if let Some(started) = started {
                    self.perf.asset_resolve_calls += 1;
                    self.perf.asset_resolve_us += started.elapsed().as_micros() as u64;
                }
                self.store
                    .borrow_mut()
                    .provide_asset_weak(key.to_vec(), &tex);
                Some(tex)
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
                None
            }
        }
    }

    /// 解析 `TextureRef` 为共享纹理(ONMOUSE 采样等查询用;统一走会话
    /// 资产/快照/影片存储,避免第三套 `TextureStore`)。
    pub fn resolve_ref_shared(&mut self, texture: &TextureRef) -> Option<Arc<Texture>> {
        match texture {
            TextureRef::Asset(key) => self.resolve_asset_shared(key),
            TextureRef::Snapshot(id) => self
                .store
                .borrow()
                .snapshot(id.0)
                .and_then(|tex| tex.pixels.clone()),
            TextureRef::SolidBlack1x1 => Some(Arc::new(Texture {
                width: 1,
                height: 1,
                rgba: crate::texture::SOLID_BLACK_PX.to_vec(),
            })),
            TextureRef::Offscreen(id) => self
                .store
                .borrow()
                .pixels_by_id(id)
                .map(|(_, tex, _)| tex),
            TextureRef::Movie { asset, frame } => {
                resolve_movie_shared_in(&self.store, &self.textures, asset, *frame).ok()
            }
            TextureRef::None => None,
        }
    }

    /// 解析资产为共享纹理:优先会话资产表,否则从唯一 `TextureStore`
    /// 解码并注入弱引用。供 `CGINFO[ONMOUSE/SX/SY]` 等查询复用。
    pub fn resolve_asset_shared(&mut self, key: &[u8]) -> Option<Arc<Texture>> {
        if let Some(tex) = self.store.borrow().asset(key) {
            return Some(tex);
        }
        let tex = self.textures.borrow_mut().resolve_shared(key).ok()?;
        self.store
            .borrow_mut()
            .provide_asset_weak(key.to_vec(), &tex);
        Some(tex)
    }

    /// 解码 `YMV` 影片帧为共享纹理(失败显式计数并携带诊断)。
    pub fn resolve_movie_shared(&mut self, asset: &[u8], frame: u32) -> Result<Arc<Texture>, Diag> {
        match resolve_movie_shared_in(&self.store, &self.textures, asset, frame) {
            Ok(tex) => Ok(tex),
            Err(diag) => {
                self.asset_misses += 1;
                Err(diag)
            }
        }
    }

    fn clear_texture(&self) -> Texture {
        let w = self.viewport.width.max(1);
        let h = self.viewport.height.max(1);
        // 官方 `0x42bfc4` 创建 W0 时把 `+0x90` 清零(全零 alpha=0);
        // 首次写入/更新阶段合成前 `+0x90` 就是这份透明面。
        let _ = self.clear;
        crate::texture::alloc_texture(w, h, [0, 0, 0, 0]).unwrap_or(Texture {
            width: 1,
            height: 1,
            rgba: vec![0; 4],
        })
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
        if frame.frame % 300 == 0 {
            self.store.borrow_mut().prune_asset_refs();
        }
        let scene = freeze_scene(&self.store, &self.textures, frame);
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

    /// 该层是否属于待物化的根/组(命令触碰它前需要先物化)。
    pub fn pending_touches(&self, layer: &LayerId) -> bool {
        self.is_pending_root_or_group(layer)
    }

    /// 是否存在尚未物化的根/组场景。
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// 物化最近一次更新阶段冻结的场景:执行 CPU 合成并把根/组安装进
    /// `SurfaceStore`(与原先 `update_root` 立即合成完全同序同像素)。
    pub fn materialize_pending(&mut self) {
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
        self.install_composed_root_and_groups(&scene.frame, pixels, &groups);
        self.recycle_scene_buffers(scene);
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

    pub fn store_layer(&self, layer: &LayerId) -> Option<SurfaceView> {
        self.store.borrow().layer_by_id(layer)
    }

    pub fn store_version(&self, layer: &LayerId) -> SurfaceVersionId {
        self.store.borrow().version_of(layer)
    }

    /// 命令时刻在目标层表面绘制一项文字(`CGACT[TEXT]`)。
    pub fn paint_text(
        &mut self,
        target: &LayerId,
        frame: u64,
        draw: &crate::text::TextDraw,
    ) -> Result<SurfaceAck, Diag> {
        let missing = self.store.borrow().pixels(target).is_none();
        if missing {
            return Ok(self.store.borrow_mut().text_fallback(target, frame));
        }
        let mut text = self.text.borrow_mut();
        let mut paint_stats = crate::text_compose::TextPaintStats::default();
        let text_started = self.perf_enabled.then(Instant::now);
        let ack = self.store.borrow_mut().rewrite_pixels(target, frame, |pixels| {
            paint_stats = text.paint_draws(
                &mut pixels.rgba,
                pixels.width,
                pixels.height,
                std::slice::from_ref(draw),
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
            None => Ok(self.store.borrow_mut().text_fallback(target, frame)),
        }
    }

    /// 命令时刻在目标层表面绘制自动文本字形。
    pub fn paint_text_glyph(
        &mut self,
        target: &LayerId,
        frame: u64,
        glyph: &crate::text::TextGlyph,
        style: &crate::text::TextStyle,
    ) -> Result<SurfaceAck, Diag> {
        self.paint_text_glyph_rotation(target, frame, glyph, style.rotation)
    }

    /// 同 [`Self::paint_text_glyph`],只带字形快照未覆盖的 `rotation`。
    pub(crate) fn paint_text_glyph_rotation(
        &mut self,
        target: &LayerId,
        frame: u64,
        glyph: &crate::text::TextGlyph,
        rotation: i64,
    ) -> Result<SurfaceAck, Diag> {
        let missing = self.store.borrow().pixels(target).is_none();
        if missing {
            return Ok(self.store.borrow_mut().text_fallback(target, frame));
        }
        let mut text = self.text.borrow_mut();
        let mut paint_stats = crate::text_compose::TextPaintStats::default();
        let text_started = self.perf_enabled.then(Instant::now);
        let ack = self.store.borrow_mut().rewrite_pixels(target, frame, |pixels| {
            paint_stats = text.paint_glyph_rotation(
                &mut pixels.rgba,
                pixels.width,
                pixels.height,
                glyph,
                rotation,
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
            None => Ok(self.store.borrow_mut().text_fallback(target, frame)),
        }
    }
}
