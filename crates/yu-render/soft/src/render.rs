//! 确定性软件合成器。
//!
//! 严格按 [`CompositorFrame::passes`] 顺序执行;任何未取证/未实现的语义都
//! 跳过并写入 [`RenderReport`],不近似、不猜测。
//!
//! 像素规则(`docs/render-parity.md` §12):
//!
//! - 固定管线 alpha = `min(max(A,0),255)/255`;纹理 alpha 与层 alpha 在混合
//!   方程里相乘,纹理保持直通 alpha(不预乘);
//! - `MODE 0`: RGB `src·a + dst·(1−a)` / alpha `a² + dst·(1−a)`;
//!   `MODE 1`: RGB `src·a + dst` / alpha `a² + dst`;
//!   `MODE 2`: RGB `dst − src·a` / alpha `dst − a²`。
//!   alpha 源项是 `a²` 而不是 `a`:D3D9 未启用 `SEPARATEALPHABLENDENABLE`
//!   时 alpha 通道复用同一组因子(`SRCALPHA` 因子为 `(As,As,As,As)`)。
//!   证据:`EVID-J-01`(`docs/fidelity-ledger-j.md`)。
//! - 双纹理过渡 = 官方 effect Pass1(psC):RGB 取本层纹理;覆盖度 =
//!   `sat((YS_FadeVal - 0.5*mask/256) * TA)`(mask = 配对基图 R 通道),
//!   再乘纹理 α 与层 `A/256`;`T>=256` 时 `YS_FadeVal` 恰好让覆盖度为满。
//! - `Point` 最近邻,`Linear/Anisotropic` 双线性;缩放采样全部用整数
//!   16.16 定点,避免浮点跨平台差异;
//! - 颜色空间按存储值直接混合,不做 sRGB↔线性转换。

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

use yu_gfx::{
    BlendMode, Clear, CompositorFrame, CopyId, CopyOp, CopySource, FilterMode, ImageAction,
    ImageOp, ImageTargetBase, Layer, LayerId, Op, OpStatus, PassTarget, ScreenSnapshot, TextDraw,
    TextureRef,
};

use crate::imageop::{
    apply_horizontal, apply_meido, apply_rect_paint, apply_resize, apply_reverse, apply_trim,
    apply_vertical,
};
use crate::text::{
    layer_base, layer_base_dims, text_base_key, texture_content_hash, TextComposer, TextPaintStats,
};
use crate::texture::{Texture, TextureStore};
use yu_render_core::{
    blit, ImageCacheKey, ImageOpSig, ImageSource, RenderReport, SizeSource, SkippedOp, Surface,
    SOLID_BLACK_PX, SOLID_EMPTY,
};

/// `render_frame` 的输出。
///
/// `surface` 用 `Arc` 共享:软后端要把同一份屏幕像素留作下一帧的
/// `COPY ID=:/W0/` 后缓冲,引擎/宿主又要消费返回值。入 `Arc` 后
/// 每帧不再复制 800×600×4 ≈ 1.9MB 的整帧。
#[derive(Clone, Debug)]
pub struct RenderOutput {
    pub surface: Arc<Surface>,
    pub report: RenderReport,
}

/// `CopyId -> 已捕获的快照表面`。
///
/// EVID-T-12:官方 COPY 在**命令执行时**取源层当前状态,快照在目标层存活
/// 期间保持。因此同一 `CopyId` 只捕获一次;新的 COPY 命令由 gfx 分配新 id。
pub(crate) type Snapshots = BTreeMap<CopyId, Surface>;

/// 软件渲染器:持有纹理解析缓存、帧内离屏表面与持久快照。
pub struct SoftRenderer {
    textures: TextureStore,
    snapshots: Snapshots,
    /// 上一帧呈现的屏幕内容(引擎 `COPY ID=:/W0/` 读的是当时后缓冲)。
    last_screen: Option<Arc<Surface>>,
    /// `CGACT[SIZE/SIZE2]`/`REVERSE`/`HORIZONTAL` 结果缓存(源身份 + 参数)。
    ///
    /// 精灵脚本每帧对所有可见层重发 SIZE;官方是 GPU StretchRect,
    /// 本后端若每帧重算 800×600 会把帧耗时推到数百 ms(EVID-J3-04)。
    image_cache: BTreeMap<ImageCacheKey, Rc<Texture>>,
    /// 文本栅格化/合成器(懒加载系统字体;无文本帧零成本)。
    text: TextComposer,
    /// `DIFFUSION` 用的 CRT `rand()` 状态(MSVC LCG,种子 1)。
    ///
    /// 官方 `_rand`(`0x46ac0c`)的状态在 CRT 线程局部区、**进程级**;
    /// 本内核一个渲染器 ≈ 一个引擎进程,所以状态挂在渲染器上:
    /// 跨帧延续、新渲染器从种子 1 重来(与 wgpu 的
    /// `LayerSurfaces::diffusion_blocks` 同口径)。
    diffusion_seed: u32,
}

impl SoftRenderer {
    pub fn new(textures: TextureStore) -> Self {
        Self::new_with_tuning(textures, yu_render_core::RenderTuning::default())
    }

    /// 用宿主给定的运行参数构造(引擎走这条;示例/测试可用 [`Self::new`])。
    pub fn new_with_tuning(
        textures: TextureStore,
        tuning: yu_render_core::RenderTuning,
    ) -> Self {
        Self {
            textures,
            snapshots: BTreeMap::new(),
            last_screen: None,
            image_cache: BTreeMap::new(),
            text: TextComposer::with_tuning(tuning),
            diffusion_seed: 1,
        }
    }

    /// 在命令时刻预热资产(官方 `CG[FILE]` 同步装载);soft 只需解码入
    /// `TextureStore` 缓存,渲染首用命中。
    pub fn preload_assets(&mut self, keys: &[Vec<u8>]) -> (u64, u64) {
        self.textures.preload_parallel(keys);
        let mut errors = 0u64;
        for key in keys {
            if let Err(diag) = self.textures.resolve(key) {
                errors += 1;
                // 官方 `CG[FILE]` 装载失败**静默**(层只是没有图片):商业包里
                // `es_Button`/`es_Config` 引用了本作没有发行的通用 cgsys
                // 资产(`btn_click_bt3`、`tip_namewindow_back`、`exp/playstyle/02`
                // 等),每次启动都会命中。缺资产的事实已由 `RenderReport`
                // (`missing assets` 计数 / `asset.missing` 跳过项)统计,
                // 这里不按 WARN 重复刷屏。
                log::debug!(
                    target: "yu-render",
                    "[asset] preload miss key={}: {} {}",
                    String::from_utf8_lossy(key),
                    diag.code,
                    diag.detail
                );
            }
        }
        (keys.len() as u64, errors)
    }

    /// 预取(默认关闭):把"可能要用"的资产交给后台解码线程。
    ///
    /// 不改变缓存/诊断/像素;未命中时 `preload_assets`/`resolve` 仍按原路径
    /// 同步解码。返回本次提交的 key 数。
    pub fn prefetch_assets(&mut self, keys: &[Vec<u8>]) -> u64 {
        self.textures.prefetch_request(keys)
    }

    /// 预取是否生效。
    pub fn prefetch_enabled(&self) -> bool {
        self.textures.prefetch_enabled()
    }

    /// 用调用方字体源构造文本合成器(测试/自带字体)。
    pub fn with_text_source(mut self, source: yu_font::FontSource) -> Self {
        self.text = TextComposer::with_source(source);
        self
    }

    /// 文本合成器(诊断/测试用)。
    pub fn text_composer(&mut self) -> &mut TextComposer {
        &mut self.text
    }

    /// 预枚举系统字体(宿主启动时;见 `TextComposer::warm`)。
    pub fn warm_text(&mut self) {
        let _ = self.text.warm();
    }

    /// 系统字体源摘要(预热后非空;见 `TextComposer::source_summary`)。
    #[must_use]
    pub fn font_summary(&self) -> Option<&str> {
        self.text.source_summary()
    }

    /// 当前强制字体 family(`None` = 脚本语义;补丁字体/诊断用)。
    #[must_use]
    pub fn force_font(&self) -> Option<&str> {
        self.text.force_font()
    }

    /// 强制所有 `FONT` 请求使用指定 family(`None` = 恢复脚本语义)。
    pub fn set_force_font(&mut self, family: Option<String>) {
        self.text.set_force_font(family);
    }

    /// 丢弃跨帧状态(重启用;DIV-HOST-001)。
    ///
    /// 引擎重启 = 新设备:后缓冲、快照、图像加工缓存都属于上一轮
    /// `GfxState`。`CopyId` 在新 `GfxState` 里从 0 重新分配,若不清理,
    /// 新复制会命中同 id 的旧快照(冻结早退)而拿到重启前的像素。
    ///
    /// 纹理解析缓存(`TextureStore`)保留 —— 它只依赖游戏数据。
    pub fn reset(&mut self) {
        self.snapshots.clear();
        self.last_screen = None;
        self.image_cache.clear();
        // 新 GfxState 的文本修订号从 0 重新计数:旧合成/基面缓存键会撞。
        self.text.clear_text_caches();
    }

    pub fn textures(&self) -> &TextureStore {
        &self.textures
    }

    pub fn textures_mut(&mut self) -> &mut TextureStore {
        &mut self.textures
    }

    /// 该资产 key 是否已有缓存条目(含失败条目;引擎 tick 末 sweep 用)。
    pub fn asset_cached(&self, key: &[u8]) -> bool {
        self.textures.cached(key)
    }

    /// 注入「上一帧屏幕」(引擎 `COPY ID=:/W0/` 读的后缓冲)。
    ///
    /// 供离屏抓帧(存档缩略图)复用主渲染路径:抓帧渲染器不参与逐帧呈现,
    /// 只有把引擎已呈现的上一帧喂进来,副本语义才与主渲染器一致。
    pub fn set_last_screen(&mut self, screen: Option<std::sync::Arc<Surface>>) {
        self.last_screen = screen;
    }

    /// 用命令时刻冻结的 `ScreenSnapshot` 合成一张屏幕面。
    ///
    /// 与主渲染路径 `CopySource::Screen` 命中 `frame.screen_snapshots` 的
    /// 分支同口径(先画组离屏 pass 再画屏幕 pass),供 `SAVE[ID]` 抓帧取
    /// 历史屏幕复制的命令时刻像素;不改变本渲染器的 `last_screen`/快照表
    /// 在下一帧的呈现语义(临时 side effects 由合成函数自行回滚)。
    pub fn compose_frozen_screen(
        &mut self,
        frame: &CompositorFrame,
        snapshot: &ScreenSnapshot,
    ) -> Option<Surface> {
        let empty = crate::ExternalImages::default();
        // 冻结快照是「按命令时刻重放」的只读查询:DIFFUSION 的 LCG 状态
        // 不能被这次查询推进,否则后续 replay_snapshot 的像素会漂移。
        let seed = self.diffusion_seed;
        let mut st = RenderState::new(frame, &mut self.text, &mut self.diffusion_seed, &empty);
        let result =
            compose_screen_snapshot(&mut self.textures, &self.snapshots, frame, snapshot, &mut st)
                .ok();
        self.diffusion_seed = seed;
        result
    }

    /// 取一帧内捕获的快照表面(`CGACT[COPY/COPY2]` 的落点)。
    ///
    /// 用于 `SAVE[ID]`:命令时刻的图层像素就是快照表面(官方读的是同一块
    /// 层表面)。未捕获/已被剪枝返回 `None`。
    pub fn snapshot_surface(&self, id: CopyId) -> Option<&Surface> {
        self.snapshots.get(&id)
    }

    /// 执行一帧。输出表面尺寸恒为 `frame.viewport`。
    pub fn render_frame(&mut self, frame: &CompositorFrame) -> RenderOutput {
        let empty = crate::ExternalImages::default();
        self.render_frame_with_externals(frame, &empty)
    }

    /// 执行一帧,并把宿主外部画面(`TextureRef::Asset` 对应 `.psb`)接入
    /// 普通图层绘制路径。`externals` 是 CPU 图像(soft 模式/测试/golden);
    /// 图层的 z/alpha/transform/clip/混合仍走原图层契约。
    pub fn render_frame_with_externals(
        &mut self,
        frame: &CompositorFrame,
        externals: &crate::ExternalImages,
    ) -> RenderOutput {
        // 本帧仍被图层/文本引用的资产:预算回收硬保护(图层只存 key,
        // 帧间 `strong_count == 1`,不保护会被误回收后重解码)。
        self.textures.begin_frame_for(frame);
        prune_snapshots(&mut self.snapshots, frame);
        let mut st = RenderState::new(
            frame,
            &mut self.text,
            &mut self.diffusion_seed,
            externals,
        );
        let mut screen: Option<Surface> = None;

        for pass in &frame.passes {
            st.report.passes += 1;
            match &pass.target {
                PassTarget::Texture(target) => {
                    for op in &pass.ops {
                        st.report.ops_total += 1;
                        match op {
                            Op::Image(image) if op.status() == OpStatus::Executable => {
                                match apply_image_op(
                                    &mut self.textures,
                                    &self.snapshots,
                                    frame,
                                    target,
                                    image,
                                    &mut st,
                                    &mut self.image_cache,
                                ) {
                                    Ok(()) => st.report.ops_drawn += 1,
                                    Err(reason) => st.skip_op(op, reason),
                                }
                            }
                            Op::Copy(copy) if op.status() == OpStatus::Executable => {
                                match apply_copy_op(
                                    &mut self.textures,
                                    &mut self.snapshots,
                                    frame,
                                    target,
                                    copy,
                                    &mut st,
                                    self.last_screen.as_deref(),
                                ) {
                                    Ok(()) => st.report.ops_drawn += 1,
                                    Err(reason) => st.skip_op(op, reason),
                                }
                            }
                            _ => {
                                let reason = match op.status() {
                                    OpStatus::Unimplemented(why) => why.to_string(),
                                    OpStatus::Executable => "texture_pass.not_executed".to_string(),
                                };
                                st.skip_op(op, reason);
                            }
                        }
                    }
                }
                PassTarget::Offscreen(id) => {
                    let (width, height) = group_surface_size(frame, id);
                    if width == 0 || height == 0 {
                        for op in &pass.ops {
                            st.report.ops_total += 1;
                            st.skip_op(op, "group.size.zero");
                        }
                        continue;
                    }
                    let clear = pass.clear.unwrap_or(Clear::explicit([0, 0, 0, 0]));
                    let mut surface = Surface::new(width, height, clear.rgba);
                    for op in &pass.ops {
                        draw_op(
                            &mut self.textures,
                            &self.snapshots,
                            frame,
                            op,
                            &mut surface,
                            &mut st,
                        );
                    }
                    st.report.offscreen_passes += 1;
                    // EVID-J-08:官方子组 RT 的 alpha 不参与父级合成
                    // (K4 `A=128` 在组内先与黑底混合,组再按自身 A 合成;
                    // 最终 `(0,128,0)`,不是屏幕上再乘一次 128)。等价实现:
                    // RT 合成完后把 alpha 固定为不透明,父级只乘组 A。
                    for px in surface.rgba.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                    st.offscreens.insert(id.clone(), surface);
                }
                PassTarget::Screen => {
                    // 契约:屏幕 pass 的清屏来自 CompositorFrame.clear
                    // (`Pass.clear` 只服务离屏目标)。
                    let clear = frame.clear;
                    let mut surface =
                        Surface::new(frame.viewport.width, frame.viewport.height, clear.rgba);
                    for op in &pass.ops {
                        draw_op(
                            &mut self.textures,
                            &self.snapshots,
                            frame,
                            op,
                            &mut surface,
                            &mut st,
                        );
                    }
                    screen = Some(surface);
                }
            }
        }

        debug_assert_eq!(
            st.report.ops_total,
            st.report.ops_drawn + st.report.skipped_ops_total as usize,
            "每个 op 必须恰好被绘制或跳过"
        );
        st.report.missing_assets = self.textures.issues();
        let mut surface = screen.unwrap_or_else(|| {
            Surface::new(
                frame.viewport.width,
                frame.viewport.height,
                frame.clear.rgba,
            )
        });
        // 自动文本已提交到目标层表面(官方 `FUN_00404914` 直接写
        // `TEXT[ID]` 层像素);没有目标层时 gfx 不产出 layout,不做屏幕叠加。
        if let Some(layout) = frame.text_layout.as_ref() {
            if let Some(target) = &layout.target {
                if !frame.layers.iter().any(|l| &l.id == target) {
                    let why = format!("text.layout_target_missing: {}", target.display());
                    if !st.report.text_diags.contains(&why) {
                        st.report.text_diags.push(why);
                        st.report.text_diags.sort();
                    }
                }
            }
        }
        // 屏幕是 opaque 窗口:组 RT 的 alpha 只参与“组合成到屏幕”这一步,
        // 最终呈现不带逐像素 alpha(D3D9 窗口后缓冲不用于桌面混合;浏览器
        // canvas 也是 alphaMode=opaque)。不归一会在按钮抗锯齿等半透明像素上
        // 留下 <255 的屏幕 alpha,使 soft/wgpu 与浏览器读回的同帧哈希不同。
        for px in surface.rgba.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let surface = Arc::new(surface);
        self.last_screen = Some(Arc::clone(&surface));
        RenderOutput {
            surface,
            report: st.finish(),
        }
    }
}

/// 只保留本帧仍被引用的快照(`CopyId` 由目标层 `Snapshot` 或本帧复制引用)。
fn prune_snapshots(snapshots: &mut Snapshots, frame: &CompositorFrame) {
    if snapshots.is_empty() {
        return;
    }
    let mut live = std::collections::BTreeSet::new();
    for layer in &frame.layers {
        if let TextureRef::Snapshot(id) = &layer.texture {
            live.insert(*id);
        }
    }
    for pass in &frame.passes {
        for op in &pass.ops {
            if let Op::Copy(copy) = op {
                live.insert(copy.id);
                // 中间层被删除后,后续 copy 仍以它的快照为源
                // (`source_texture`);快照必须保留到消费完。
                if let Some(TextureRef::Snapshot(id)) = &copy.source_texture {
                    live.insert(*id);
                }
            }
        }
    }
    // 命令时刻屏幕快照的图层/过渡纹理也可能是快照(按钮切片等):
    // 主窗口截屏在首帧物化前,这些生产者不能回收。集合在采集时算好。
    for snapshot in frame.screen_snapshots.values() {
        live.extend(snapshot.snapshot_textures.iter().copied());
    }
    snapshots.retain(|id, _| live.contains(id));
}

/// 执行一个可执行的 `Op::Image`。
///
/// 目标图层的基图在帧内第一次被加工时拷贝出可变副本;后续加工继续
/// 作用在同一副本上。图层绘制阶段优先使用该副本。
fn apply_image_op(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    pass_target: &LayerId,
    image: &ImageOp,
    st: &mut RenderState,
    image_cache: &mut BTreeMap<ImageCacheKey, Rc<Texture>>,
) -> Result<(), String> {
    let target = image.target.as_ref().unwrap_or(&image.source);
    if target != pass_target {
        return Err("gfx.imageop.target.mismatch".to_string());
    }
    // 原地加工(源=目标)的目标层可能已被 `CGEND` 删除。官方在命令到达时
    // 已把结果写进层表面,删除不撤销 ⇒ 重放时用命令时刻记录的基图。
    let target_fallback = if target == &image.source {
        image.source_texture.as_ref()
    } else {
        None
    };
    // 同一层 ID 在一帧内被 `CG[FILE]` 换图时(缩略图 `_TMP_OF` 逐槽复用),
    // 上一槽的加工结果属于旧基图,必须丢弃后从新基图重算;否则 hover/
    // 缩略图会显示上一张 CG。
    //
    // `target_base` 是**命令时刻**目标层基面(纹理 + fill + 尺寸);
    // 非原地加工同样要参与:目标层被换图后,旧 override 的基面身份与
    // 当前命令基面不一致,直接丢弃。
    let command_base = image
        .target_base
        .as_ref()
        .map(|base| base.texture.clone())
        .or_else(|| {
            if target == &image.source {
                image.source_texture.clone()
            } else {
                None
            }
        });
    if let Some(base) = command_base {
        if st
            .override_bases
            .get(target)
            .is_some_and(|prev| prev != &base)
        {
            st.texture_overrides.remove(target);
        }
        st.override_bases.insert(target.clone(), base);
    } else {
        // 非原地加工且没有记录基面:结果是“派生面”,后续原地加工应链式接上。
        st.override_bases.remove(target);
    }
    // `MERGE/MERGE2/XOR/AND`:`ID`(上层)合成到 `ID2`(下层),结果写 `ID2`。
    //
    // `X/Y` 是**落点**(上层左上角在下层表面上的坐标),不是源区域 ——
    // 必须先于区域解析处理,否则 `X=0 Y=0`(语料存读档的缩略图合成)
    // 会被误判成 `gfx.imageop.region.partial` 整条跳过。
    //
    // 证据(REA 0.495):
    // - `MERGE`  `0x43b33c` / `MERGE2` `0x43b8ec`、XOR/AND 等 4 个同族
    //   执行体,都把 `X`/`Y` 当**目标落点**:`upper.width + X` 与下层宽比
    //   (越右置剪切位 8)、`upper.height + Y` 与下层高比(位 2)、`X<0`
    //   (位 4)、`Y<0`(位 1);
    // - 共享落点/裁剪设置 `FUN_0043b518`(0x43b518):目标起点
    //   `(clamp(X,0,·), clamp(Y,0,·))`,源起点 `(-X,-Y)` 截到 0,
    //   跨度为 `min(upper, lower-X/Y)` —— 与下面的求交循环同义。
    //
    // 脚本侧:`es_SPExec.yst` 先把差分帧 `SIZE` 裁成小表面,再
    // `CGACT[ID=sp.tmp ID2=<立绘缓冲> X=<部件坐标> Y=<部件坐标> MERGE=1]`。
    // 落点被忽略时口型/眨眼差分全部贴到画布 `(0,0)`(立绘左上角出现错位
    // 碎片)。手册本族无页,见 `DIV-GFX-086`。
    if image.action.is_layer_composite() {
        let dx = image.x.map_or(0, |v| v.round() as i64);
        let dy = image.y.map_or(0, |v| v.round() as i64);
        // 先解析上层；缺资产时不能取走下层已经合成的像素。
        let upper = image_source_surface(
            textures,
            snapshots,
            frame,
            st,
            &image.source,
            image.source_texture.as_ref(),
            &image.texts,
            image.texts_signature,
        )?;
        let mut lower = match st.texture_overrides.remove(target) {
            Some(t) => Rc::try_unwrap(t).unwrap_or_else(|rc| (*rc).clone()),
            None => base_texture(textures, snapshots, st.externals, frame, target, target_fallback, image.target_base.as_ref(), None)?,
        };
        let upper = crate::texture::Texture {
            width: upper.width,
            height: upper.height,
            rgba: upper.rgba,
        };
        // 层不透明度(`[层+0x80]`,0..256)作为独立乘数。REA 0.495:
        // - `MERGE`  `FUN_0043b33c`:`blend(dst, src, srcLayerAlpha, span)`
        // - `MERGE2` `FUN_0043b8ec`:`blend(dst, src, dstLayerAlpha, srcLayerAlpha, span)`
        // 即 `MERGE` **不吃下层的层 alpha**,`MERGE2` 两层都吃。
        let src_layer_alpha = u32::from(image.source_alpha.clamp(0, 256) as u16);
        let dst_layer_alpha = u32::from(image.target_alpha.clamp(0, 256) as u16);
        match &image.action {
            ImageAction::Merge => crate::imagefilters::apply_merge_at_layers(
                &mut lower,
                &upper,
                false,
                dx,
                dy,
                src_layer_alpha,
                256, // MERGE 不使用下层的层 alpha
            ),
            ImageAction::Merge2 => crate::imagefilters::apply_merge_at_layers(
                &mut lower,
                &upper,
                true,
                dx,
                dy,
                src_layer_alpha,
                dst_layer_alpha,
            ),
            ImageAction::Other("xor") => {
                crate::imagefilters::apply_bitwise_at(&mut lower, &upper, true, dx, dy)
            }
            ImageAction::Other("and") => {
                crate::imagefilters::apply_bitwise_at(&mut lower, &upper, false, dx, dy)
            }
            // `CG[MID]`:REA `0x42a862..0x42a88c` 要求两层宽高相等,然后
            // 逐像素 `target.a = mask.r`(RGB 不动),并置 `+0x86=1`。
            ImageAction::Other("mask_alpha") => {
                if lower.width != upper.width || lower.height != upper.height {
                    return Err("gfx.mask.size.mismatch".to_string());
                }
                for i in 0..(lower.width as usize * lower.height as usize) {
                    lower.rgba[i * 4 + 3] = upper.rgba[i * 4];
                }
            }
            _ => return Err("gfx.imageop.unsupported".to_string()),
        }
        st.texture_overrides.insert(target.clone(), Rc::new(lower));
        return Ok(());
    }
    // 软后端是**整数像素**参考实现(`scale_region` 逐 texel 重采样),区域
    // 在这里显式取整。产品路径(wgpu)保留浮点并用 UV 子矩形做亚像素采样
    // —— 精灵系统的位置小数部分正是靠那条路径才不抖。
    // 过渡族的 `X/Y` 是**落点**,不是源区域;`X2/Y2` 官方也不读
    // (`0x43bad0`/`0x43bca0` 只取 X/Y),因此不参与区域解析。
    let region = if matches!(
        &image.action,
        ImageAction::Other("transition" | "transition2")
    ) {
        None
    } else {
        match (image.x, image.y, image.x2, image.y2) {
            (Some(x), Some(y), Some(x2), Some(y2)) => Some((
                x.round() as i64,
                y.round() as i64,
                x2.round() as i64,
                y2.round() as i64,
            )),
            (None, None, None, None) => None,
            _ => return Err("gfx.imageop.region.partial".to_string()),
        }
    };
    if image.action.is_scale() {
        let (Some(dw), Some(dh)) = (image.sx, image.sy) else {
            return Err("gfx.imageop.size.missing".to_string());
        };
        // 缩放尺寸是浮点(实测 `SY=825.5`);`<= 0` 才是「无尺寸」。
        if dw <= 0.0 || dh <= 0.0 {
            return Ok(());
        }
        // 纹理像素只能是整数:四舍五入(与 `yu-gfx` 写层尺寸的口径一致)。
        let (dw, dh) = (dw.round() as u32, dh.round() as u32);
        let layer = frame
            .layers
            .iter()
            .find(|layer| layer.id == image.source)
            .ok_or_else(|| "gfx.copy.source.missing".to_string())?;
        let source_key = if st.texture_overrides.contains_key(&image.source)
            // 带命令时刻文字的源面不走图像缓存:缓存键只含基图身份,文字
            // 换了(同一缓冲层换一行字)会命中上一行的结果。文字合成本身
            // 由合成器按「内容签名 + 基面身份」缓存,不逐帧重烤。
            || !image.texts.is_empty()
        {
            None
        } else {
            match &layer.texture {
                TextureRef::Asset(key) => Some(SizeSource::Asset(key.clone())),
                TextureRef::SolidBlack1x1 => Some(SizeSource::Solid),
                TextureRef::Snapshot(id) => Some(SizeSource::Snapshot(id.0)),
                TextureRef::Movie { asset, frame } => Some(SizeSource::Movie {
                    asset: asset.clone(),
                    frame: *frame,
                }),
                _ => None,
            }
        };
        let key = source_key.as_ref().map(|source| ImageCacheKey {
            source: source.clone(),
            op: ImageOpSig::Size {
                bilinear: image.action.is_bilinear_scale(),
                width: dw,
                height: dh,
            },
            region,
        });
        if let Some(key) = &key {
            if let Some(hit) = image_cache.get(key) {
                st.texture_overrides.insert(target.clone(), hit.clone());
                return Ok(());
            }
        }
        // 源层可能已被 `CGEND` 删除(`ImageOp::source_texture`)。
        let source = image_source_surface(
            textures,
            snapshots,
            frame,
            st,
            &image.source,
            image.source_texture.as_ref(),
            &image.texts,
            image.texts_signature,
        )?;
        if region.is_none() {
            // 无区域 = 整幅源缩放到目标尺寸。绘制目标层时纹理会按
            // `layer.image_size()`(= `SX×SY`)拉伸,因此**像素无需重采样**:
            // 直接复用源纹理即可(与引擎的 StretchRect 等价,且省掉整幅
            // CPU 缩放;`SPLTRBUF→SPLTR` 每帧一条曾占 ~14 ms)。
            let texture = crate::texture::Texture {
                width: source.width,
                height: source.height,
                rgba: source.rgba,
            };
            let shared = Rc::new(texture);
            if let Some(key) = key {
                image_cache.insert(key, shared.clone());
            }
            st.texture_overrides.insert(target.clone(), shared);
            return Ok(());
        }
        let source = crate::texture::Texture {
            width: source.width,
            height: source.height,
            rgba: source.rgba,
        };
        let scaled = Rc::new(yu_render_core::scale_region(
            &source,
            dw,
            dh,
            region,
            image.action.is_bilinear_scale(),
        ));
        if let Some(key) = key {
            image_cache.insert(key, scaled.clone());
        }
        st.texture_overrides.insert(target.clone(), scaled);
        return Ok(());
    }
    // `REVERSE`/`HORIZONTAL`:整层像素变换,同样按“源身份 + 操作”缓存。
    // 脚本每帧重发同一条(配对 mask 每帧一次),缓存后帧内零像素工作。
    if matches!(
        image.action,
        ImageAction::Reverse | ImageAction::Horizontal | ImageAction::Vertical
    ) {
        if let Some(src) = st.texture_overrides.get(&image.source) {
            // 源已在本帧加工过:基于当前像素做一次(结果随源变化,不缓存)。
            let mut texture = (**src).clone();
            match image.action {
                ImageAction::Reverse => apply_reverse(&mut texture),
                ImageAction::Vertical => apply_vertical(&mut texture),
                _ => apply_horizontal(&mut texture),
            }
            st.texture_overrides
                .insert(target.clone(), Rc::new(texture));
            return Ok(());
        }
        if let Some(layer) = frame.layers.iter().find(|l| l.id == image.source) {
            let sig = match image.action {
                ImageAction::Reverse => ImageOpSig::Reverse,
                ImageAction::Vertical => ImageOpSig::Vertical,
                _ => ImageOpSig::Horizontal,
            };
            let source_id = match &layer.texture {
                TextureRef::Asset(key) => Some(ImageSource::Asset(key.clone())),
                TextureRef::SolidBlack1x1 => Some(ImageSource::Solid),
                TextureRef::Snapshot(id) => Some(ImageSource::Snapshot(id.0)),
                TextureRef::Movie { asset, frame } => Some(ImageSource::Movie {
                    asset: asset.clone(),
                    frame: *frame,
                }),
                _ => None,
            };
            let key = source_id.map(|source| ImageCacheKey {
                source,
                op: sig,
                region: None,
            });
            if let Some(key) = &key {
                if let Some(hit) = image_cache.get(key) {
                    st.texture_overrides.insert(target.clone(), hit.clone());
                    return Ok(());
                }
            }
            let mut texture =
                base_texture(textures, snapshots, st.externals, frame, target, target_fallback, image.target_base.as_ref(), None)?;
            match image.action {
                ImageAction::Reverse => apply_reverse(&mut texture),
                ImageAction::Vertical => apply_vertical(&mut texture),
                _ => apply_horizontal(&mut texture),
            }
            let shared = Rc::new(texture);
            if let Some(key) = key {
                image_cache.insert(key, shared.clone());
            }
            st.texture_overrides.insert(target.clone(), shared);
            return Ok(());
        }
    }
    // `TRANSITION`:两源线性插值写成目标层。源是 `image.source` /
    // `image.source2`,与「目标层旧像素」无关,因此不走下面的 in-place 路径。
    //
    // 无 `X/Y`(语料唯一形态)= 旧路径:整层 lerp、画布取 `to` 尺寸。
    // 带 `X/Y` 或 `TRANSITION2` = 官方落点形态:只写目标层求交矩形,
    // 矩形外保留目标旧像素(REA `FUN_0043b518`)。
    if matches!(&image.action, ImageAction::Other("transition"))
        && image.x.is_none()
        && image.y.is_none()
    {
        let from_id = &image.source;
        let to_id = image
            .source2
            .as_ref()
            .ok_or_else(|| "gfx.imageop.source.missing".to_string())?;
        let from = image_source_surface(
            textures,
            snapshots,
            frame,
            st,
            from_id,
            image.source_texture.as_ref(),
            &image.texts,
            image.texts_signature,
        )?;
        let to = layer_surface(textures, snapshots, frame, to_id, st, None)?;
        let blend = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
        let blended = crate::imageop::blend_transition(
            &crate::texture::Texture {
                width: from.width,
                height: from.height,
                rgba: from.rgba,
            },
            &crate::texture::Texture {
                width: to.width,
                height: to.height,
                rgba: to.rgba,
            },
            blend,
        );
        st.texture_overrides
            .insert(target.clone(), Rc::new(blended));
        return Ok(());
    }
    if matches!(
        &image.action,
        ImageAction::Other("transition" | "transition2")
    ) {
        let from_id = &image.source;
        let to_id = image
            .source2
            .as_ref()
            .ok_or_else(|| "gfx.imageop.source.missing".to_string())?;
        let is_t2 = matches!(&image.action, ImageAction::Other("transition2"));
        let mask_id = if is_t2 {
            Some(
                image
                    .source3
                    .as_ref()
                    .ok_or_else(|| "gfx.imageop.source.missing".to_string())?,
            )
        } else {
            None
        };
        let from = image_source_surface(
            textures,
            snapshots,
            frame,
            st,
            from_id,
            image.source_texture.as_ref(),
            &image.texts,
            image.texts_signature,
        )?;
        let to = layer_surface(textures, snapshots, frame, to_id, st, None)?;
        let from = crate::texture::Texture {
            width: from.width,
            height: from.height,
            rgba: from.rgba,
        };
        let to = crate::texture::Texture {
            width: to.width,
            height: to.height,
            rgba: to.rgba,
        };
        // 目标底面:官方只写求交矩形,矩形外必须是目标旧像素。目标也是源
        // (自过渡)时不能摘掉 override,否则源读到的不是当前表面。
        let target_is_source =
            target == from_id || target == to_id || mask_id.is_some_and(|id| target == id);
        let base = if target_is_source {
            match st.texture_overrides.get(target) {
                Some(texture) => (**texture).clone(),
                None => base_texture(textures, snapshots, st.externals, frame, target, target_fallback, image.target_base.as_ref(), None)?,
            }
        } else {
            match st.texture_overrides.remove(target) {
                Some(texture) => {
                    Rc::try_unwrap(texture).unwrap_or_else(|rc| (*rc).clone())
                }
                None => base_texture(textures, snapshots, st.externals, frame, target, target_fallback, image.target_base.as_ref(), None)?,
            }
        };
        let dx = image.x.map_or(0, |v| v.round() as i64);
        let dy = image.y.map_or(0, |v| v.round() as i64);
        let out = if let Some(mask_id) = mask_id {
            let mask = layer_surface(textures, snapshots, frame, mask_id, st, None)?;
            let mask = crate::texture::Texture {
                width: mask.width,
                height: mask.height,
                rgba: mask.rgba,
            };
            let set = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            let set2 = image.set2.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            crate::imageop::transition2_into(base, &from, &to, &mask, dx, dy, set, set2)
        } else {
            let blend = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            crate::imageop::transition_into(base, &from, &to, dx, dy, blend)
        };
        st.texture_overrides.insert(target.clone(), Rc::new(out));
        return Ok(());
    }
    // (MERGE/MERGE2/XOR/AND 在函数入口已按绘制偏移处理,不会走到这里。)
    //
    // `ID2` 原地滤镜(源 != 目标):官方读**源层**像素、写目标层。旧实现
    // 一律从目标基面开始 ⇒ 0.290 标题 logo 的
    // `ROTATION ID=LOGO.BUF ID2=LOGO.1` 旋转的是空白目标,中间的漩涡丢失。
    let filter_from_source = image
        .target
        .as_ref()
        .is_some_and(|t| t != &image.source)
        && image.action.is_in_place_filter();
    let texture = if filter_from_source {
        match st.texture_overrides.get(&image.source) {
            Some(texture) => (**texture).clone(),
            None => base_texture(
                textures,
                snapshots,
                st.externals,
                frame,
                &image.source,
                image.source_texture.as_ref(),
                None,
                image.resize_base,
            )?,
        }
    } else {
        match st.texture_overrides.remove(target) {
            Some(texture) => Rc::try_unwrap(texture).unwrap_or_else(|rc| (*rc).clone()),
            None => base_texture(
                textures,
                snapshots,
                st.externals,
                frame,
                target,
                target_fallback,
                image.target_base.as_ref(),
                image.resize_base,
            )?,
        }
    };
    let mut texture = texture;
    // 源面的覆盖纹理若已是显示用文字合成结果(`text_override_ids`),
    // 字已在像素里,不再叠一遍命令时刻快照。
    if filter_from_source
        && !image.texts.is_empty()
        && !st.text_override_ids.contains(&image.source)
    {
        let base_key = source_text_base_key(frame, st, &image.source, image.source_texture.as_ref());
        let composed = compose_source_texts(
            textures,
            st,
            &image.source,
            texture,
            base_key,
            &image.texts,
            image.texts_signature,
        )?;
        // 合成器的缓存也持有这份结果,只能克隆出可继续加工的 owned 像素。
        texture = (*composed).clone();
    }
    match image.action {
        ImageAction::RectPaint | ImageAction::RectPaint2 | ImageAction::RectPaint3 => {
            let Some(set) = image.set.as_ref().and_then(|v| v.as_int()) else {
                return Err("gfx.imageop.set.missing".to_string());
            };
            apply_rect_paint(&mut texture, image.action.clone(), set, region)?;
        }
        ImageAction::Reverse => {
            if region.is_some() {
                return Err("gfx.imageop.region.unsupported".to_string());
            }
            apply_reverse(&mut texture);
        }
        ImageAction::Horizontal => {
            if region.is_some() {
                return Err("gfx.imageop.region.unsupported".to_string());
            }
            apply_horizontal(&mut texture);
        }
        ImageAction::Vertical => {
            if region.is_some() {
                return Err("gfx.imageop.region.unsupported".to_string());
            }
            apply_vertical(&mut texture);
        }
        ImageAction::Resize => {
            // RESIZE 的 X/Y/X2/Y2 是四边相对扩缩量(不是源区域),
            // 因此走专用路径:上面统一解析出的 `region` 只对区域类动作有意义。
            let (x, y, x2, y2) = (
                image.x.unwrap_or(0.0).round() as i64,
                image.y.unwrap_or(0.0).round() as i64,
                image.x2.unwrap_or(0.0).round() as i64,
                image.y2.unwrap_or(0.0).round() as i64,
            );
            apply_resize(&mut texture, x, y, x2, y2)?;
        }
        ImageAction::Trim => {
            // 官方 0.495 `FUN_0043c539` 调用点:SET 缺失时值槽为 0
            // (0x42c998..0x42c9b6),掩码 0 = 四边都不裁。缺省 0 不是错误。
            let set = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            apply_trim(&mut texture, set);
        }
        ImageAction::Other("meido") => {
            let Some(set) = image.set.as_ref().and_then(|v| v.as_int()) else {
                return Err("gfx.imageop.set.missing".to_string());
            };
            apply_meido(&mut texture, set);
        }
        ImageAction::Rotation => {
            let deg = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            crate::imagefilters::apply_rotation(&mut texture, deg);
        }
        ImageAction::Other(
            name @ ("saido" | "akarusa" | "mono" | "mosaic" | "blur" | "diffusion" | "whirlpool"
            | "raster" | "raster2" | "raster3" | "blur2" | "blur3" | "blur4" | "blur5"
            | "blur6" | "rotation2"),
        ) => {
            let set = image.set.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            let set2 = image.set2.as_ref().and_then(|v| v.as_int()).unwrap_or(0);
            match name {
                "saido" => crate::imagefilters::apply_saido(&mut texture, set),
                "akarusa" => crate::imagefilters::apply_akarusa(&mut texture, set),
                "mono" => crate::imagefilters::apply_mono(&mut texture, set),
                "mosaic" => crate::imagefilters::apply_mosaic(&mut texture, set),
                // 官方半径 = `max(1, SET)`(六个变体 prologue 一致):`SET=0`
                // 也按半径 1 模糊,不是"不模糊"。
                // `BLUR`/`BLUR4` 都是 H→V 两遍盒式(两种实现、同一像素结果);
                // `BLUR2` 只有水平遍、`BLUR3` 只有垂直遍;
                // `BLUR5` 恒为 alpha-only 遮罩(RGB 归零),`BLUR6` 按层
                // `[+0x86]`(`image.alpha_aware`)二选一 —— 这五条已逐个
                // 反编译取证(`FUN_0043265c`/`432e58`/`433718`/`434748`/
                // `434b7c`),不再是"按同族猜"。
                "blur" | "blur4" => {
                    crate::imagefilters::apply_blur(&mut texture, set.max(1), image.alpha_aware);
                }
                "blur2" => {
                    crate::imagefilters::apply_blur_h(&mut texture, set.max(1), image.alpha_aware)
                }
                "blur3" => {
                    crate::imagefilters::apply_blur_v(&mut texture, set.max(1), image.alpha_aware)
                }
                "blur5" => crate::imagefilters::apply_blur_alpha_mask(&mut texture, set.max(1)),
                "blur6" => {
                    if image.alpha_aware {
                        crate::imagefilters::apply_blur_alpha_mask(&mut texture, set.max(1))
                    } else {
                        crate::imagefilters::apply_blur(&mut texture, set.max(1), false)
                    }
                }
                "diffusion" => {
                    crate::imagefilters::apply_diffusion(&mut texture, set, st.diffusion_seed)
                }
                "whirlpool" => crate::imagefilters::apply_whirlpool(&mut texture, set),
                // `RASTER` 族:`SET` = 位移幅度、`SET2` = 相位(不是"带宽/进度")。
                // `RASTER` = 只有水平(正弦按行)、`RASTER2` = 只有垂直(余弦按列)、
                // `RASTER3` = 两者(REA `FUN_0042f809` 的 0x15/0x16 内联支 +
                // `FUN_00431658` 的 variant 1/2/3)。
                "raster" => crate::imagefilters::apply_raster(
                    &mut texture,
                    set,
                    set2,
                    crate::imagefilters::RasterAxis::Horizontal,
                ),
                "raster2" => crate::imagefilters::apply_raster(
                    &mut texture,
                    set,
                    set2,
                    crate::imagefilters::RasterAxis::Vertical,
                ),
                "raster3" => crate::imagefilters::apply_raster(
                    &mut texture,
                    set,
                    set2,
                    crate::imagefilters::RasterAxis::Both,
                ),
                // `ROTATION2` 无手册页:按 ROTATION 同族(SET 为度)。
                "rotation2" => crate::imagefilters::apply_rotation(&mut texture, set),
                _ => return Err("gfx.imageop.unsupported".to_string()),
            }
        }
        ImageAction::Other("sepia") => crate::imagefilters::apply_sepia(&mut texture),
        _ => return Err("gfx.imageop.unsupported".to_string()),
    }
    st.texture_overrides
        .insert(target.clone(), Rc::new(texture));
    Ok(())
}

/// 执行一次 COPY/COPY2。
///
/// 语义(EVID-T-11/T-12):
/// - 源 = 命令执行时的当前状态:图层取当前基图/快照,组取当前子层合成;
/// - 区域 `X/Y/X2/Y2` 是**源**纹理坐标、含端点;裁剪块写到目标 `(0,0)`;
/// - 无区域 = 整图复制;目标表面尺寸 = 目标层显式尺寸,否则取快照尺寸;
/// - 同一 `CopyId` 只捕获一次(快照在目标层存活期间冻结)。
#[allow(clippy::too_many_arguments)]
fn apply_copy_op(
    textures: &mut TextureStore,
    snapshots: &mut Snapshots,
    frame: &CompositorFrame,
    pass_target: &LayerId,
    copy: &CopyOp,
    st: &mut RenderState,
    last_screen: Option<&Surface>,
) -> Result<(), String> {
    if &copy.dest != pass_target {
        return Err("gfx.copy.target.mismatch".to_string());
    }
    if snapshots.contains_key(&copy.id) {
        // 已捕获:快照冻结,不再从当前状态重算。
        return Ok(());
    }
    // `COPY ID=:/W0/` 读**该命令执行时**的窗口画面,不是上一呈现帧:
    // ERIS 的 `es.CGTSS`(拍旧屏)→ 隐藏 UI → `es.CGSSS`(拍隐藏后的屏)
    // 在同一帧内完成,随后 `es.SS.FADE` 让第一张淡出,形成「旧屏 → 新屏」
    // 的交叉叠化。若两次都取上一帧,淡出目标与底下那张完全相同,画面
    // 不会变化(消去/菜单无法隐藏)。gfx 在复制命令处记录了命令时刻的
    // 绘制契约(`CompositorFrame::screen_snapshots`),这里按它合成。
    //
    // **首帧没有快照/后缓冲**(DIV-GFX-051):D3D9 设备创建后后缓冲即存在,
    // 内容是初始化清屏色;主组已直绘,因此回退用 `frame.clear` 合成一张
    // 视口大小的初值——与“官方首帧截图 = 启动黑屏”一致,而不是报
    // `offscreen_missing` 跳过。
    let source = match &copy.source {
        // `Screen` 是**类型化**的屏幕源（gfx 在 COPY 命令处定型）：
        // 命令时刻有快照契约则合成快照，否则读上次呈现帧；首帧回退清屏色。
        CopySource::Screen(_) => {
            if let Some(snapshot) = frame.screen_snapshots.get(&copy.id) {
                compose_screen_snapshot(textures, snapshots, frame, snapshot, st)?
            } else {
                match last_screen {
                    Some(surface) => surface.clone(),
                    None => Surface::new(
                        frame.viewport.width,
                        frame.viewport.height,
                        frame.clear.rgba,
                    ),
                }
            }
        }
        CopySource::Group(id) => compose_group(textures, snapshots, frame, id, st)?,
        CopySource::Layer(_) if copy.has_frozen_empty_source() => Surface::new(1, 1, SOLID_EMPTY),
        CopySource::Layer(id) => {
            let mut surface = match layer_surface(
                textures,
                snapshots,
                frame,
                id,
                st,
                copy.source_texture.as_ref(),
            ) {
                Err(reason) if copy.blank_if_source_missing
                    && copy.texts.is_empty()
                    && matches!(copy.source_texture, Some(TextureRef::Asset(_)))
                    && reason == yu_render_core::texture::code::MISSING =>
                {
                    Surface::new(1, 1, SOLID_EMPTY)
                }
                result => result?,
            };
            if !copy.texts.is_empty() {
                compose_copy_texts(textures, &mut surface, copy, st);
            }
            surface
        }
    };
    // 表面尺寸 = 源表面(区域只决定复制哪一块),**不看**目标层的显示尺寸。
    //
    // 证据:官方 COPY 替换目标表面(尺寸随源);`CG`/`CGACT` 的尺寸只是
    // 绘制拉伸。语料 `es_SaveLoad` 的缩略图链:COPY2 800×600 → `SIZE2`
    // 缩到 100×75;若按目标层当时的显示尺寸(100×75)裁剪,只会截到画面
    // 左上角(实测整张缩略图变黑)。
    let (x0, y0, x1, y1) = copy.region.resolve(source.width, source.height);
    // 局部复制(EVID-T-11 “裁剪块写到目标 (0,0),其余清空”)的**图层源**
    // 目标表面仍是源表面尺寸:区域外像素清空,而不是把区域缩放到目标层。
    // 组源(主窗口截屏)保持区域尺寸,避免改变既有截图裁剪语义。
    //
    // 反例(2026-11-05 商業包 環境設定):按钮状态层由 `CG[FILE=""]` 建立、
    // `COPY2 X=36 X2=53` 取 18×18 状态标,随后 `SIZE` 按按钮尺寸 50×18
    // 裁剪 `X=0 X2=50`。若快照只有 18×18,`SIZE` 会把状态标横向拉伸
    // ≈2.8 倍,盖住背景图里烤好的 “on/off” 标签(红框症状)。
    // 保留 54×18 源表面后,区域标落在 (0,0),`SIZE` 只是 51→50 的
    // 近似无缩放裁剪。
    let layer_source = matches!(copy.source, yu_gfx::CopySource::Layer(_));
    let (width, height) = if layer_source {
        (source.width, source.height)
    } else {
        let region_w = (x1 - x0 + 1).max(0) as u32;
        let region_h = (y1 - y0 + 1).max(0) as u32;
        if region_w > 0 && region_h > 0 {
            (region_w, region_h)
        } else {
            (source.width, source.height)
        }
    };
    let mut surface = Surface::new(width, height, [0, 0, 0, 0]);
    blit(&source, &mut surface, x0, y0, x1, y1);
    snapshots.insert(copy.id, surface);
    Ok(())
}

/// 在 COPY 源面上合成命令时刻冻结的文本(DIV-GFX-058:官方 `CGACT[TEXT]`
/// 写层表面,COPY 天然携带已画文本)。
fn compose_copy_texts(
    textures: &mut TextureStore,
    surface: &mut Surface,
    copy: &CopyOp,
    st: &mut RenderState,
) {
    let base = Texture {
        width: surface.width,
        height: surface.height,
        rgba: std::mem::take(&mut surface.rgba),
    };
    let refs: Vec<&TextDraw> = copy.texts.iter().collect();
    let images = text_images_for_draws(textures, &refs);
    let (composed, stats) = st
        .text
        .compose_layer_assets(&base, &copy.texts, None, &images);
    merge_text_stats(&mut st.report, stats);
    if let Some(texture) = composed {
        surface.width = texture.width;
        surface.height = texture.height;
        surface.rgba = texture.rgba;
    } else {
        surface.rgba = base.rgba;
    }
}

/// 把 `src` 的矩形(含端点)写到 `dst` 的 `(0,0)`;越界裁剪。
///
/// 快照 CPU 镜像的构造(wgpu 端 DIV-GFX-058)复用同一裁剪规则。

/// 组源:按当前子层状态重绘组的离屏内容(EVID-T-12 的“命令执行时当前状态”)。
/// 合成命令时刻的主窗口屏幕快照(`COPY2 ID=:/W0/`)。
///
/// 快照自带命令时刻的图层表、组离屏 pass 与屏幕 pass;这里用一份临时
/// `CompositorFrame` 走与正常帧相同的 `draw_op` 路径。组 pass 先画进临时
/// `offscreens`(不进报告),再画屏幕 pass —— 与正常帧的 pass 顺序一致。
/// 临时合成对文本/加工缓存的影响全部回滚,不改变本帧随后真实绘制的状态。
fn compose_screen_snapshot(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    snapshot: &ScreenSnapshot,
    st: &mut RenderState,
) -> Result<Surface, String> {
    let mut snap_frame = CompositorFrame::new(frame.frame, frame.viewport);
    snap_frame.dx_mode = frame.dx_mode;
    snap_frame.clear = frame.clear;
    snap_frame.color_space = frame.color_space;
    snap_frame.filter = frame.filter;
    snap_frame.image_probe_order = frame.image_probe_order.clone();
    snap_frame.layers = snapshot.layers.clone();
    snap_frame.passes = snapshot.passes.clone();
    snap_frame.text_draws = snapshot.text_draws.clone();
    snap_frame.text_revisions = snapshot.text_revisions.clone();
    snap_frame.text_layout = snapshot.text_layout.clone();

    // 临时合成的副作用隔离:真实帧随后还要按最终状态绘制。
    let saved_offscreens = std::mem::take(&mut st.offscreens);
    let saved_overrides = std::mem::take(&mut st.texture_overrides);
    let saved_bases = std::mem::take(&mut st.override_bases);
    let saved_text_ids = std::mem::take(&mut st.text_override_ids);
    let saved_composed = std::mem::take(&mut st.text_composed);
    let saved_report = st.report.clone();
    let saved_skipped = st.skipped.clone();
    // 快照必须携带**命令时刻已经加工**的层像素(官方 COPY 读层表面
    // `+0x90`,RECTPAINT/MERGE 结果已经写入)。旧实现把 `texture_overrides`
    // 整表 take 走,快照里的加工层退回基图:soft 实测 RECTPAINT 红色层在
    // `COPY2 :/W0/` 后仍显示蓝色原图。这里只把快照层的加工结果临时放回
    // `st`(同名层已换图的结果丢弃),合成后整体还原真实帧状态。
    st.texture_overrides = {
        let mut filtered = std::collections::BTreeMap::new();
        for (id, texture) in &saved_overrides {
            let Some(snap_layer) = snapshot.layers.iter().find(|layer| &layer.id == id) else {
                continue;
            };
            let replaced = frame
                .layers
                .iter()
                .find(|live| &live.id == id)
                .is_some_and(|live| live.texture != snap_layer.texture);
            if !replaced {
                filtered.insert(id.clone(), texture.clone());
            }
        }
        filtered
    };
    st.override_bases = {
        let mut filtered = std::collections::BTreeMap::new();
        for (id, base) in &saved_bases {
            let Some(snap_layer) = snapshot.layers.iter().find(|layer| &layer.id == id) else {
                continue;
            };
            let replaced = frame
                .layers
                .iter()
                .find(|live| &live.id == id)
                .is_some_and(|live| live.texture != snap_layer.texture);
            if !replaced {
                filtered.insert(id.clone(), base.clone());
            }
        }
        filtered
    };

    let result = (|| {
        for pass in &snap_frame.passes {
            let PassTarget::Offscreen(id) = &pass.target else {
                continue;
            };
            let (width, height) = group_surface_size(&snap_frame, id);
            if width == 0 || height == 0 {
                continue;
            }
            let clear = pass.clear.unwrap_or(Clear::explicit([0, 0, 0, 0]));
            let mut surface = Surface::new(width, height, clear.rgba);
            for op in &pass.ops {
                draw_op(textures, snapshots, &snap_frame, op, &mut surface, st);
            }
            st.offscreens.insert(id.clone(), surface);
        }
        let screen_pass = snap_frame
            .passes
            .iter()
            .find(|pass| matches!(pass.target, PassTarget::Screen))
            .ok_or_else(|| "gfx.copy.screen_snapshot.pass_missing".to_string())?;
        let mut surface = Surface::new(
            frame.viewport.width,
            frame.viewport.height,
            frame.clear.rgba,
        );
        for op in &screen_pass.ops {
            draw_op(textures, snapshots, &snap_frame, op, &mut surface, st);
        }
        Ok(surface)
    })();

    st.offscreens = saved_offscreens;
    st.texture_overrides = saved_overrides;
    st.override_bases = saved_bases;
    st.text_override_ids = saved_text_ids;
    st.text_composed = saved_composed;
    st.report = saved_report;
    st.skipped = saved_skipped;
    result
}

fn compose_group(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    id: &LayerId,
    st: &mut RenderState,
) -> Result<Surface, String> {
    if let Some(surface) = st.offscreens.get(id) {
        return Ok(surface.clone());
    }
    let pass = frame
        .passes
        .iter()
        .find(|pass| matches!(&pass.target, PassTarget::Offscreen(target) if target == id))
        .ok_or_else(|| "gfx.copy.source.offscreen_missing".to_string())?;
    let (width, height) = group_surface_size(frame, id);
    if width == 0 || height == 0 {
        return Err("group.size.zero".to_string());
    }
    let clear = pass.clear.unwrap_or(Clear::explicit([0, 0, 0, 0]));
    let mut surface = Surface::new(width, height, clear.rgba);
    // 这是为 COPY 复用组内容而提前重绘(EVID-T-12:复制取命令执行时状态),
    // 不是 CompositorFrame 的独立 pass:该组的 offscreen pass 稍后仍会被
    // 正常绘制并计一次数。若把这次重绘也计入报告,soft 的 ops_total 会比
    // wgpu 多出组内 op 数(两端报告必须逐字段一致)。因此只保留像素/覆盖
    // 纹理副作用,报告计数与跳过聚合回滚。
    let report = st.report.clone();
    let skipped = st.skipped.clone();
    for op in &pass.ops {
        draw_op(textures, snapshots, frame, op, &mut surface, st);
    }
    st.report = report;
    st.skipped = skipped;
    Ok(surface)
}

/// `CG[FILE=""]` 符号表面作为**像素运算源**时的当前实色(`RECTPAINT*` 结果),
/// 按 `SX/SY` 铺开。
///
/// 没有 `fill` 时用**四个字节全 0** — 官方 `FILE=""` 的空串分支把 1×1
/// 新缓冲四字节全写 0(REA `0x40c5f8`),`CGACT SIZE/COPY/MERGE` 读的就是
/// 这份像素。**直接绘制**同一张 1×1 则按手册呈现为黑(`SOLID_BLACK_PX`,
/// 见 `draw_layer`),两者用途不同,不能共用一个默认值。
fn solid_fill_texture(layer: Option<&Layer>) -> Texture {
    solid_fill_texture_with(
        layer.and_then(|layer| layer.fill),
        layer
            .and_then(|layer| layer.image_size())
            .map(|size| (size.width, size.height)),
    )
}

/// 实色符号表面的最终构造:像素与尺寸都可来自命令时刻快照。
///
/// `RESIZE` 回放必须用**命令时刻**的基数(`ImageOp::resize_base`),不能用
/// 已更新后的图层矩形:1×1 符号表面若按最终矩形铺开,后端会把增量再加
/// 一遍。其余调用按目标层命令时刻的显式尺寸铺开。
fn solid_fill_texture_with(fill: Option<[u8; 4]>, size: Option<(u32, u32)>) -> Texture {
    let px = fill.unwrap_or(SOLID_EMPTY);
    match size {
        Some((width, height)) if width > 0 && height > 0 => Texture {
            width,
            height,
            rgba: px.repeat((width as usize) * (height as usize)),
        },
        _ => Texture {
            width: 1,
            height: 1,
            rgba: px.to_vec(),
        },
    }
}

/// 图层源:当前基图(帧内加工副本优先)。
///
/// 源层可能已被 `CGEND` 删除(`DIV-GFX-053`),或者同名层被后续 `CG[X]`
/// **重建**成空纹理(`_CGTMP999` 的预览链):两种情况下命令时刻的
/// `source_texture` 才是官方 COPY 真正读到的像素。活层纹理与命令时刻
/// 不一致(或被清空)时一律回退到它,否则快照会拿到 `None` 而整条
/// `COPY2 → CGEND → MERGE` 链丢图(2026-11-01 CG 预览实测)。
fn layer_surface(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    id: &LayerId,
    st: &mut RenderState,
    fallback: Option<&TextureRef>,
) -> Result<Surface, String> {
    let layer = frame.layers.iter().find(|layer| &layer.id == id);
    // 活层被重建/换图 ⇒ 当前纹理不是命令时刻那一份,不能再用本帧加工
    // 结果(那是新层的像素),直接按命令时刻基图重放。
    let replaced = matches!(
        (layer, fallback),
        (Some(layer), Some(fallback)) if layer.texture != *fallback
    );
    // 文本覆盖纹理不作为 COPY 源(DIV-GFX-058):快照面 = 基图(+图像加工)
    // + `copy.texts` 在命令时刻冻结的文本,不带帧末实时文本。
    // 旧 COPY 快照上的加工可能刚按序重放；只接受同一快照的加工结果。
    if !replaced || matches!(fallback, Some(TextureRef::Snapshot(_))) {
        if let Some(texture) = st
            .texture_overrides
            .get(id)
            .filter(|_| !st.text_override_ids.contains(id))
        {
            let provenance_ok = match fallback {
                Some(fallback) => st.override_bases.get(id).map_or(!replaced, |base| base == fallback),
                None => true,
            };
            if provenance_ok {
                return Ok(Surface::from_texture(texture));
            }
        }
    }
    let texture = match (layer, fallback) {
        // 命令时刻纹理与活层不一致 ⇒ 用命令时刻的。
        (Some(layer), Some(fallback)) if layer.texture != *fallback => fallback,
        (Some(layer), _) => &layer.texture,
        (None, Some(fallback)) => fallback,
        (None, None) => return Err("gfx.copy.source.gone".to_string()),
    };
    match texture {
        // 宿主外部画面(E-mote):资产键仍是 `.psb`,像素由宿主实时提供。
        // 活层就是当前画面,优先于任何帧内加工缓存。
        TextureRef::Asset(key) => {
            if let Some(image) = st.externals.resolve(Some(id), texture) {
                return Ok((**image).clone());
            }
            textures
                .resolve(key)
                .map(Surface::from_texture)
                .map_err(|diag| diag.code.to_string())
        }
        TextureRef::Movie { asset, frame } => textures
            .resolve_movie(asset, *frame)
            .map(Surface::from_texture)
            .map_err(|diag| diag.code.to_string()),
        TextureRef::SolidBlack1x1 => Ok(Surface::from_texture(&solid_fill_texture(
            layer.map(|l| l.as_ref()),
        ))),
        TextureRef::Snapshot(copy_id) => snapshots
            .get(copy_id)
            .cloned()
            .ok_or_else(|| "gfx.copy.source.snapshot_missing".to_string()),
        TextureRef::Offscreen(group) => compose_group(textures, snapshots, frame, group, st),
        TextureRef::None => Err("gfx.copy.source.texture_none".to_string()),
    }
}

/// 图像加工的**源面**:跨层读取时先合入命令时刻文字([`ImageOp::texts`])。
///
/// 官方 `CGACT` 在命令处理体内读写层像素表面,`CGACT[TEXT]` 写的是同一张
/// 表面(REA `FUN_0042f809` / `FUN_004056b8`;DIV-GFX-076 §1)。ERIS 文字精灵
/// (`es.SP.LOADCGT` → `es.CGACT_SIZE`)把字一次性画进隐藏缓冲层
/// `SPLBUF<n>`(`E=0`),再逐帧 `CGACT[ID=$LB1 ID2=$L1 SIZE=1 …]` 拷到
/// 显示层;缓冲层不可见,`apply_layer_text` 永远不会为它合成文字,所以
/// 必须在**读侧**把随命令冻结的文字先合进源面(DIV-GFX-076 §8)。
#[allow(clippy::too_many_arguments)]
fn image_source_surface(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    st: &mut RenderState,
    id: &LayerId,
    fallback: Option<&TextureRef>,
    texts: &[yu_gfx::TextDraw],
    texts_signature: u64,
) -> Result<Surface, String> {
    let surface = layer_surface(textures, snapshots, frame, id, st, fallback)?;
    if texts.is_empty() {
        return Ok(surface);
    }
    let base_key = source_text_base_key(frame, st, id, fallback);
    let base = Texture {
        width: surface.width,
        height: surface.height,
        rgba: surface.rgba,
    };
    let composed = compose_source_texts(
        textures,
        st,
        id,
        base,
        base_key,
        texts,
        texts_signature,
    )?;
    Ok(Surface::from_texture(composed.as_ref()))
}

/// 源面文字合成的基面身份(与 `apply_layer_text` 同口径):层纹理身份 +
/// 本帧加工覆盖的像素哈希;没有覆盖时取整层实色填充。
fn source_text_base_key(
    frame: &CompositorFrame,
    st: &RenderState,
    id: &LayerId,
    fallback: Option<&TextureRef>,
) -> u64 {
    let layer = frame.layers.iter().find(|layer| &layer.id == id);
    // 与 `layer_surface` 同一取舍:活层纹理与命令时刻不一致 ⇒ 用命令时刻的。
    let texture = match (layer, fallback) {
        (Some(layer), Some(fallback)) if layer.texture != *fallback => Some(fallback),
        (Some(layer), _) => Some(&layer.texture),
        (None, fallback) => fallback,
    };
    let Some(texture) = texture else {
        return 0;
    };
    let override_hash = st
        .texture_overrides
        .get(id)
        .filter(|_| !st.text_override_ids.contains(id))
        .map(|texture| yu_render_core::text::texture_content_hash(texture))
        .or_else(|| {
            // 整层 RECTPAINT* 后的实色也是基面身份;颜色变了必须重烤。
            layer.and_then(|layer| layer.fill).map(|px| {
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for b in px {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x100_0000_01b3);
                }
                h
            })
        });
    yu_render_core::text::text_base_key(texture, override_hash)
}

/// 把命令时刻的文字快照合进图像加工的源面(纯「基面 + 文字」合成)。
///
/// 合成结果由 [`TextComposer`] 按「层键 + 内容签名 + 基面身份」缓存:文字
/// 精灵淡入/淡出期间逐帧重发同一条 `SIZE`,文字不变 ⇒ 逐帧命中。
/// 层键是源层 ID 派生的独立命名空间,不与该层显示时的文字合成缓存互相挤占。
fn compose_source_texts(
    textures: &mut TextureStore,
    st: &mut RenderState,
    source: &LayerId,
    base: Texture,
    base_key: u64,
    texts: &[yu_gfx::TextDraw],
    texts_signature: u64,
) -> Result<Rc<Texture>, String> {
    let dims = (base.width, base.height);
    if dims.0 == 0 || dims.1 == 0 {
        return Err("text.layer_base: text.layer_size_unknown".to_string());
    }
    let draws: Vec<&yu_gfx::TextDraw> = texts.iter().collect();
    let images = text_images_for_draws(textures, &draws);
    let key = LayerId::new([source.as_bytes(), b"\0#t"].concat());
    let base = Rc::new(base);
    let (composed, _stats) = st.text.compose_layer_cached_assets(
        &key,
        texts_signature,
        base_key,
        dims,
        &draws,
        None,
        &images,
        || Ok(Rc::clone(&base)),
    )?;
    Ok(composed.map_or(base, |composed| composed.texture))
}

/// 取目标图层的基图副本(资产/1×1 黑/快照)。
///
/// `fallback` 只在**原地加工**(源=目标)且目标层已被 `CGEND` 删除时使用:
/// 官方命令到达时已把结果写进层表面,删除不撤销;重放需要命令时刻记录的
/// 基图(`ImageOp::source_texture`)。
///
/// `recorded` 是动作**命令时刻**的目标基面。跨层动作的目标层可能在同一
/// tick 稍后被 `CGEND` 删除;官方像素运算已经完成,不能退回 1×1 符号面。
fn base_texture(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    externals: &crate::ExternalImages,
    frame: &CompositorFrame,
    target: &LayerId,
    fallback: Option<&TextureRef>,
    recorded: Option<&ImageTargetBase>,
    solid_size: Option<(u32, u32)>,
) -> Result<Texture, String> {
    let layer = frame.layers.iter().find(|layer| &layer.id == target);
    // 目标层仍存活 ⇒ 用活层当前基面(缩略图/hover 槽位会被 `CG[FILE]`
    // 逐张复用,历史加工必须作用在当前图上)。只有目标已被 `CGEND` 删除
    // 时才用命令时刻记录,重建已消失的下层。
    let recorded_texture = if layer.is_none() {
        recorded.map(|base| &base.texture)
    } else {
        None
    };
    let live = layer
        .map(|layer| &layer.texture)
        .filter(|texture| !matches!(texture, TextureRef::None));
    let texture = if let Some(recorded_texture) = recorded_texture {
        recorded_texture
    } else {
        match (live, fallback) {
            (Some(live), Some(fallback)) if *live != *fallback => fallback,
            (Some(live), _) => live,
            (None, Some(fallback)) => fallback,
            (None, None) => {
                return Err(if layer.is_some() {
                    "gfx.imageop.texture.none"
                } else {
                    "gfx.imageop.target.unsupported"
                }
                .to_string())
            }
        }
    };
    let fill = if layer.is_some() {
        layer.and_then(|layer| layer.fill)
    } else {
        recorded.and_then(|base| base.fill)
    };
    let explicit_size = solid_size.or_else(|| {
        if layer.is_some() {
            layer
                .and_then(|layer| layer.image_size())
                .map(|size| (size.width, size.height))
        } else {
            recorded
                .and_then(|base| base.size)
                .map(|size| (size.width, size.height))
        }
    });
    match texture {
        TextureRef::Asset(key) => {
            if let Some(image) = externals.resolve(Some(target), texture) {
                return Ok(Texture {
                    width: image.width,
                    height: image.height,
                    rgba: image.rgba.clone(),
                });
            }
            textures
                .resolve(key)
                .map(|texture| Texture {
                    width: texture.width,
                    height: texture.height,
                    rgba: texture.rgba.clone(),
                })
                .map_err(|diag| diag.code.to_string())
        }
        TextureRef::Movie { asset, frame } => textures
            .resolve_movie(asset, *frame)
            .map(|texture| Texture {
                width: texture.width,
                height: texture.height,
                rgba: texture.rgba.clone(),
            })
            .map_err(|diag| diag.code.to_string()),
        TextureRef::SolidBlack1x1 => Ok(solid_fill_texture_with(fill, explicit_size)),
        TextureRef::Snapshot(copy_id) => snapshots
            .get(copy_id)
            .map(|surface| Texture {
                width: surface.width,
                height: surface.height,
                rgba: surface.rgba.clone(),
            })
            .ok_or_else(|| "gfx.imageop.copy_source.unsupported".to_string()),
        TextureRef::Offscreen(_) => Err("gfx.imageop.target.group".to_string()),
        TextureRef::None => Err("gfx.imageop.texture.none".to_string()),
    }
}

fn draw_op(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    op: &Op,
    dst: &mut Surface,
    st: &mut RenderState,
) {
    st.report.ops_total += 1;
    match op {
        Op::Layer(layer) => {
            apply_layer_text(textures, snapshots, frame, layer, st);
            draw_layer(textures, snapshots, frame, op, layer, dst, st)
        }
        Op::Group(group) => {
            if !group.layer.visible {
                st.skip_op(op, "invisible");
                return;
            }
            if let Some(why) = status_reason(op) {
                st.skip_op(op, why);
                return;
            }
            let Some(mode) = supported_blend(group.layer.blend) else {
                st.skip_op(op, format!("blend.{}", group.layer.blend.name()));
                return;
            };
            let Some(surface) = st.offscreens.get(&group.offscreen) else {
                st.skip_op(op, "offscreen.missing");
                return;
            };
            let (width, height) = (surface.width, surface.height);
            if width == 0 || height == 0 {
                st.skip_op(op, "group.size.zero");
                return;
            }
            let (x, y) = (group.layer.transform.x, group.layer.transform.y);
            let alpha = layer_alpha(group.layer.alpha);
            let filter = frame.filter.mag;
            {
                let image = ImageRef::from_surface(surface);
                let (draw_w, draw_h) = scaled_dims(&group.layer, width, height);
                draw_image(dst, image, x, y, draw_w, draw_h, alpha, mode, filter, None);
            }
            st.report.ops_drawn += 1;
        }
        Op::Transition(transition) => {
            draw_transition(textures, snapshots, frame, op, transition, dst, st)
        }
        Op::Mask(_) => {
            let reason = status_reason(op).unwrap_or("mask.unsupported");
            st.skip_op(op, reason);
        }
        Op::Copy(_) => {
            let reason = status_reason(op).unwrap_or("copy.unsupported");
            st.skip_op(op, reason);
        }
        Op::Image(_) => {
            let reason = status_reason(op).unwrap_or("imageop.unsupported");
            st.skip_op(op, reason);
        }
    }
}

/// 把文本合成进图层基图的副本,供随后的常规图层绘制使用。
///
/// 化学等价性:引擎把文字写进图层像素,再按图层 `A/MODE` 合成;这里先生成
/// "基图+文本"的覆盖纹理,再走同一 `draw_image` 路径(EVID/论证见
/// `docs/divergences/gfx-text.md` DIV-GFX-055)。
fn apply_layer_text(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    layer: &Layer,
    st: &mut RenderState,
) {
    let draws: Vec<&TextDraw> = frame
        .text_draws
        .iter()
        .filter(|d| d.target == layer.id)
        .collect();
    let layout = frame
        .text_layout
        .as_ref()
        .filter(|l| l.target.as_ref() == Some(&layer.id));
    if draws.is_empty() && layout.is_none() {
        return;
    }
    if !layer.visible {
        return;
    }
    // 同一层一帧内可能被绘制多次(COPY 的按需组重绘 + 自身 pass);
    // 覆盖纹理已含文本,重复合成会在 DRAWMODE=1 下加深。
    if !st.text_composed.insert(layer.id.clone()) {
        return;
    }
    // 持久文本是烘焙语义:内容(revision)与基面都没变 ⇒ 直接复用上次合成
    // 结果,不再逐帧重烤(P8 性能;wgpu 的上传缓存随内容哈希一起命中)。
    // 新字符只增量画尾部;基图只在真正重烤时才克隆(命中路径零复制)。
    let revision = frame.text_revisions.get(&layer.id).copied().unwrap_or(0);
    let override_hash = st
        .texture_overrides
        .get(&layer.id)
        .map(|t| texture_content_hash(t))
        .or_else(|| {
            // 整层 RECTPAINT* 后的实色也是基面身份;颜色变了必须重烤。
            layer.fill.map(|px| {
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for b in px {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x100_0000_01b3);
                }
                h
            })
        });
    let base_key = text_base_key(&layer.texture, override_hash);
    let dims = match st.texture_overrides.get(&layer.id) {
        Some(t) => Ok((t.width, t.height)),
        None => layer_base_dims(textures, snapshots, st.externals, layer),
    };
    let images = text_images_for_draws(textures, &draws);
    let composed = match dims {
        Ok(dims) => {
            let overrides = &st.texture_overrides;
            st.text.compose_layer_cached_assets(
                &layer.id,
                revision,
                base_key,
                dims,
                &draws,
                layout,
                &images,
                || match overrides.get(&layer.id) {
                    Some(t) => Ok(t.clone()),
                    None => layer_base(textures, snapshots, st.externals, layer).map(Rc::new),
                },
            )
        }
        Err(reason) => Err(reason),
    };
    let composed = match composed {
        Ok((composed, stats)) => {
            merge_text_stats(&mut st.report, stats);
            composed
        }
        Err(reason) => {
            let why = format!("text.layer_base: {reason}");
            if !st.report.text_diags.contains(&why) {
                st.report.text_diags.push(why);
                st.report.text_diags.sort();
            }
            return;
        }
    };
    if let Some(composed) = composed {
        st.texture_overrides
            .insert(layer.id.clone(), composed.texture);
        st.text_override_ids.insert(layer.id.clone());
    }
}

/// 解析文本绘制项里的图像字形资产(外字图)。缺资产时留空,合成器按
/// `text.image_missing` 诊断,不猜。
fn text_images_for_draws(
    textures: &mut TextureStore,
    draws: &[&TextDraw],
) -> std::collections::BTreeMap<Vec<u8>, std::rc::Rc<Texture>> {
    let mut images = std::collections::BTreeMap::new();
    for draw in draws {
        let Some(image) = &draw.image else {
            continue;
        };
        if images.contains_key(&image.asset) {
            continue;
        }
        // 同 wgpu:共享缓存纹理,避免每次文本变化整页 RGBA 深拷贝。
        if let Ok(texture) = textures.resolve_shared(&image.asset) {
            images.insert(image.asset.clone(), texture);
        }
    }
    images
}

fn merge_text_stats(report: &mut RenderReport, stats: TextPaintStats) {
    report.text_draws += stats.draws;
    report.text_glyphs += stats.glyphs;
    report.text_missing += stats.missing;
    for d in stats.diags {
        if !report.text_diags.contains(&d) {
            report.text_diags.push(d);
            report.text_diags.sort();
        }
    }
}

/// 双纹理过渡:RGB 取本层纹理,alpha = 纹理 α × 覆盖度 × 层 A。
///
/// 覆盖度的 mask 取自配对纹理的 G 通道(EVID-T-05);`T>=256` 为满。
fn draw_transition(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    op: &Op,
    transition: &yu_gfx::TransitionDraw,
    dst: &mut Surface,
    st: &mut RenderState,
) {
    let layer = &transition.layer;
    if !layer.visible {
        st.skip_op(op, "invisible");
        return;
    }
    if let Some(why) = status_reason(op) {
        st.skip_op(op, why);
        return;
    }
    let Some(mode) = supported_blend(layer.blend) else {
        st.skip_op(op, format!("blend.{}", layer.blend.name()));
        return;
    };
    // 配对缺失(不应到达;gfx 已在 op_for_layer 回退普通层)按单纹理绘制。
    let Some(to) = transition.to.as_ref() else {
        draw_layer(textures, snapshots, frame, op, layer, dst, st);
        return;
    };
    // 引擎取样的是图层**当前像素**(EVID-T-05):脚本可能先对配对层做
    // `CGACT[REVERSE]` 等加工,因此优先用该层的图像加工覆盖纹理。
    // 空白 1×1 没有覆盖纹理时按**图层 `fill`**(`RECTPAINT*` 实色)取色;
    // 无 `fill` 才用直接绘制口径的黑 —— 与 wgpu 的 `resolve_ref` 一致。
    let layer_fill = |id: Option<&yu_gfx::LayerId>| {
        id.and_then(|id| frame.layers.iter().find(|l| &l.id == id))
            .and_then(|l| l.fill)
    };
    let from = match resolve_source_with_override(
        textures,
        snapshots,
        st,
        transition.from_layer.as_ref(),
        layer_fill(transition.from_layer.as_ref()),
        &transition.from,
    ) {
        Ok(image) => image,
        Err(reason) => {
            st.skip_op(op, reason);
            return;
        }
    };
    // 官方 `YS_Texture2` 取配对层**基图**(层 `+0x21c`),不是 `CGACT`
    // 加工表面(`+0x90`)。脚本对遮罩缓冲做的 `REVERSE` 等显示加工不进入
    // 转场,因此优先用 gfx 追溯出的 `to_base`;没有基图时才回退加工表面。
    let mask_fill = layer_fill(transition.to_layer.as_ref());
    let mask = match transition.to_base.as_ref() {
        Some(base) => {
            resolve_source_with_override(textures, snapshots, st, None, mask_fill, base)
        }
        None => resolve_source_with_override(
            textures,
            snapshots,
            st,
            transition.to_layer.as_ref(),
            mask_fill,
            to,
        ),
    };
    let mask = match mask {
        Ok(image) => image,
        Err(reason) => {
            st.skip_op(op, reason);
            return;
        }
    };
    let from_ref = from.as_image();
    let mask_ref = mask.as_image();
    let (width, height) = match layer.image_size() {
        Some(size) => (size.width, size.height),
        None => (from_ref.width, from_ref.height),
    };
    let filter = pick_filter(frame, from_ref.width, from_ref.height, width, height);
    let (x, y) = (layer.transform.x, layer.transform.y);
    // 官方转场 = effect Pass1(psC):配对且 `TA>=1` 即走此路径,与
    // `_DXMODE` 无关(`FUN_00414ba4` `0x414dfa` BeginPass(1))。
    // `oC0.a = tex1.a * sat((FadeVal - 0.5*mask.r) * TA) * (A/256)`。
    let alpha = ((f64::from(layer.alpha.clamp(0, 256)) * 255.0) / 256.0).round() as u8;
    let (draw_w, draw_h) = scaled_dims(layer, width, height);
    draw_image(
        dst,
        from_ref,
        x,
        y,
        draw_w,
        draw_h,
        alpha,
        mode,
        filter,
        Some(TransitionMask {
            image: mask_ref,
            fade: transition.fade,
            fade2: f64::from(transition.ta),
            transform: transition.mask_transform,
        }),
    );
    st.report.ops_drawn += 1;
}

/// 一次过渡取样需要的图像(拥有型:资产解析的可变借用不能跨到绘制阶段)。
struct OwnedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl OwnedImage {
    fn as_image(&self) -> ImageRef<'_> {
        ImageRef {
            width: self.width,
            height: self.height,
            rgba: &self.rgba,
        }
    }
}

/// 把 [`TextureRef`] 解析成可采样图像(帧内加工副本优先)。
///
/// 软后端是参考实现:资产/快照/离屏内容在这里复制一份,避免可变借用
/// (`TextureStore::resolve`)跨到绘制阶段。过渡 op 的基数很小。
/// 过渡取样:优先取图层加工后的覆盖纹理(EVID-J3-05),否则按 `TextureRef` 解析。
fn resolve_source_with_override(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    st: &RenderState,
    layer: Option<&LayerId>,
    fill: Option<[u8; 4]>,
    texture: &TextureRef,
) -> Result<OwnedImage, String> {
    if let Some(image) = st.externals.resolve(layer, texture) {
        return Ok(OwnedImage {
            width: image.width,
            height: image.height,
            rgba: image.rgba.clone(),
        });
    }
    if let Some(id) = layer {
        if let Some(owned) = st.texture_overrides.get(id) {
            return Ok(OwnedImage {
                width: owned.width,
                height: owned.height,
                rgba: owned.rgba.clone(),
            });
        }
    }
    resolve_source(textures, snapshots, st, fill, texture)
}

fn resolve_source(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    st: &RenderState,
    fill: Option<[u8; 4]>,
    texture: &TextureRef,
) -> Result<OwnedImage, String> {
    match texture {
        TextureRef::Asset(key) => {
            if let Some(image) = st.externals.resolve(None, texture) {
                return Ok(OwnedImage {
                    width: image.width,
                    height: image.height,
                    rgba: image.rgba.clone(),
                });
            }
            textures
                .resolve(key)
                .map(|texture| OwnedImage {
                    width: texture.width,
                    height: texture.height,
                    rgba: texture.rgba.clone(),
                })
                .map_err(|diag| diag.code.to_string())
        }
        TextureRef::Movie { asset, frame } => textures
            .resolve_movie(asset, *frame)
            .map(|texture| OwnedImage {
                width: texture.width,
                height: texture.height,
                rgba: texture.rgba.clone(),
            })
            .map_err(|diag| diag.code.to_string()),
        // 直接绘制/过渡取样口径:空白 1×1 呈黑;`fill`(`RECTPAINT*` 实色)
        // 优先。像素运算源的透明口径在 `solid_fill_texture`,不要混用
        // (DIV-GFX-085)。
        TextureRef::SolidBlack1x1 => Ok(OwnedImage {
            width: 1,
            height: 1,
            rgba: fill.unwrap_or(SOLID_BLACK_PX).to_vec(),
        }),
        TextureRef::Snapshot(copy_id) => snapshots
            .get(copy_id)
            .map(|surface| OwnedImage {
                width: surface.width,
                height: surface.height,
                rgba: surface.rgba.clone(),
            })
            .ok_or_else(|| "snapshot.unsupported".to_string()),
        TextureRef::Offscreen(id) => st
            .offscreens
            .get(id)
            .map(|surface| OwnedImage {
                width: surface.width,
                height: surface.height,
                rgba: surface.rgba.clone(),
            })
            .ok_or_else(|| "offscreen.missing".to_string()),
        TextureRef::None => Err("texture.none".to_string()),
    }
}

fn draw_layer(
    textures: &mut TextureStore,
    snapshots: &Snapshots,
    frame: &CompositorFrame,
    op: &Op,
    layer: &Layer,
    dst: &mut Surface,
    st: &mut RenderState,
) {
    if !layer.visible {
        st.skip_op(op, "invisible");
        return;
    }
    if let Some(why) = status_reason(op) {
        st.skip_op(op, why);
        return;
    }
    if !layer.parts.is_empty() {
        st.skip_op(op, "gfx.parts.unsupported");
        return;
    }
    let Some(mode) = supported_blend(layer.blend) else {
        st.skip_op(op, format!("blend.{}", layer.blend.name()));
        return;
    };
    // 普通图层缩放(`FBX/FBY` ÷10000);0 维度由 draw_image 直接跳过。
    let (scale_x, scale_y) = layer.affine_scale();
    // 覆盖纹理必须属于当前活层基面:同名层被 `CG[FILE]` 换图后,
    // 上一生命周期的加工结果不能继续显示(缩略图/hover 会停在上张图)。
    let override_ok = st
        .override_bases
        .get(&layer.id)
        .is_none_or(|base| base == &layer.texture);
    if let Some(texture) = st.texture_overrides.get(&layer.id).filter(|_| override_ok) {
        let (width, height) = match layer.image_size() {
            Some(size) => (size.width, size.height),
            None => (texture.width, texture.height),
        };
        let filter = pick_filter(frame, texture.width, texture.height, width, height);
        let (x, y) = (layer.transform.x, layer.transform.y);
        {
            let image = ImageRef::from_texture(texture);
            let (draw_w, draw_h) = scaled_dims(layer, width, height);
            draw_image(
                dst,
                image,
                x,
                y,
                draw_w,
                draw_h,
                layer_alpha(layer.alpha),
                mode,
                filter,
                None,
            );
        }
        st.report.ops_drawn += 1;
        return;
    }
    // 宿主外部画面(E-mote):资产键仍是 `.psb`,像素以图层为键注册在
    // `externals`。官方 E-mote 层(kind==2)在 `FUN_00414ba4` 把自身
    // FX/FY/FBX/FBY/FRZ 全部忽略(0/0/100%/100%/0),屏幕尺寸 RT 1:1
    // 全屏直铺(方向已由宿主按 `FUN_004148e4` 的 `_11` 负号翻转)。
    if let Some(image) = st.externals.resolve(Some(&layer.id), &layer.texture) {
        // Official E-mote layers always carry a screen-sized player render
        // target; only then is the kind-2 identity blit applicable. Synthetic
        // host externals with a different natural size keep the generic layer
        // transform contract.
        if layer.emote && image.width == dst.width && image.height == dst.height {
            let width = f64::from(dst.width);
            let height = f64::from(dst.height);
            draw_image(
                dst,
                ImageRef::from_surface(image),
                0.0,
                0.0,
                width,
                height,
                layer_alpha(layer.alpha),
                mode,
                frame.filter.mag,
                None,
            );
            st.report.ops_drawn += 1;
            return;
        }
        let (width, height) = match layer.image_size() {
            Some(size) => (size.width, size.height),
            None => (image.width, image.height),
        };
        let filter = pick_filter(frame, image.width, image.height, width, height);
        let (x, y) = (layer.transform.x, layer.transform.y);
        let (draw_w, draw_h) = scaled_dims(layer, width, height);
        draw_image(
            dst,
            ImageRef::from_surface(image),
            x,
            y,
            draw_w,
            draw_h,
            layer_alpha(layer.alpha),
            mode,
            filter,
            None,
        );
        st.report.ops_drawn += 1;
        return;
    }
    if layer.emote {
        // `.psb` 层没有宿主画面 = E-mote 装载/渲染失败;不要回退到图片
        // 解码器(它解不了 PSB),按外部画面缺失显式跳过。
        st.skip_op(op, "external.missing");
        return;
    }
    let (explicit_width, explicit_height) = match layer.image_size() {
        Some(size) => (Some(size.width), Some(size.height)),
        None => (None, None),
    };

    match &layer.texture {
        // `YMV[FRAME]`:与快照同型 —— 显式 `CGACT[SIZE]` 存在时按图层矩形
        // 缩放绘制(官方把影片表面画进图层矩形),否则按纹理自然尺寸。
        TextureRef::Movie {
            asset,
            frame: movie_frame,
        } => match textures.resolve_movie(asset, *movie_frame) {
            Ok(texture) => {
                let (src_w, src_h) = (texture.width, texture.height);
                let (width, height) = match layer.image_size() {
                    Some(size) => (size.width, size.height),
                    None => (src_w, src_h),
                };
                let filter = pick_filter(frame, src_w, src_h, width, height);
                let (x, y) = (layer.transform.x, layer.transform.y);
                {
                    let image = ImageRef::from_texture(texture);
                    draw_image(
                        dst,
                        image,
                        x,
                        y,
                        f64::from(width) * scale_x,
                        f64::from(height) * scale_y,
                        layer_alpha(layer.alpha),
                        mode,
                        filter,
                        None,
                    );
                }
                st.report.ops_drawn += 1;
            }
            Err(diag) => st.skip_op(op, diag.code.to_string()),
        },
        TextureRef::Asset(key) => {
            match textures.resolve(key) {
                Ok(texture) => {
                    let (natural_width, natural_height) = (texture.width, texture.height);
                    // 显式目标尺寸(`CGACT[SIZE]`/`MOVIE` 投影矩形)⇒ 按矩形
                    // 缩放绘制,与 [`TextureRef::Movie`] 同型;缺省用纹理
                    // 自然尺寸。
                    let (width, height) = match layer.image_size() {
                        Some(size) => (size.width, size.height),
                        None => (natural_width, natural_height),
                    };
                    let filter = pick_filter(frame, natural_width, natural_height, width, height);
                    let (x, y) = (layer.transform.x, layer.transform.y);
                    {
                        let image = ImageRef::from_texture(texture);
                        draw_image(
                            dst,
                            image,
                            x,
                            y,
                            f64::from(width) * scale_x,
                            f64::from(height) * scale_y,
                            layer_alpha(layer.alpha),
                            mode,
                            filter,
                            None,
                        );
                    }
                    st.report.ops_drawn += 1;
                }
                Err(diag) => st.skip_op(op, diag.code.to_string()),
            }
        }
        TextureRef::SolidBlack1x1 => {
            let width = explicit_width.unwrap_or(1);
            let height = explicit_height.unwrap_or(1);
            let filter = pick_filter(frame, 1, 1, width, height);
            let (x, y) = (layer.transform.x, layer.transform.y);
            let px = layer.fill.unwrap_or(SOLID_BLACK_PX);
            {
                let image = ImageRef {
                    width: 1,
                    height: 1,
                    rgba: &px,
                };
                draw_image(
                    dst,
                    image,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    layer_alpha(layer.alpha),
                    mode,
                    filter,
                    None,
                );
            }
            st.report.ops_drawn += 1;
        }
        TextureRef::Offscreen(id) => {
            let Some(surface) = st.offscreens.get(id) else {
                st.skip_op(op, "offscreen.missing");
                return;
            };
            let (width, height) = (surface.width, surface.height);
            let (x, y) = (layer.transform.x, layer.transform.y);
            {
                let image = ImageRef::from_surface(surface);
                draw_image(
                    dst,
                    image,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    layer_alpha(layer.alpha),
                    mode,
                    frame.filter.mag,
                    None,
                );
            }
            st.report.ops_drawn += 1;
        }
        TextureRef::Snapshot(copy_id) => {
            let Some(surface) = snapshots.get(copy_id) else {
                st.skip_op(op, "snapshot.unsupported");
                return;
            };
            let (width, height) = match layer.image_size() {
                Some(size) => (size.width, size.height),
                None => (surface.width, surface.height),
            };
            let filter = pick_filter(frame, surface.width, surface.height, width, height);
            let (x, y) = (layer.transform.x, layer.transform.y);
            {
                let image = ImageRef::from_surface(surface);
                draw_image(
                    dst,
                    image,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    layer_alpha(layer.alpha),
                    mode,
                    filter,
                    None,
                );
            }
            st.report.ops_drawn += 1;
        }
        TextureRef::None => st.skip_op(op, "texture.none"),
    }
}

struct RenderState<'a> {
    offscreens: BTreeMap<LayerId, Surface>,
    /// `DIFFUSION` 的 CRT `rand()` 状态(渲染器级,跨帧延续)。
    diffusion_seed: &'a mut u32,
    /// 帧内图像加工后的图层纹理(基图副本);只影响本帧。
    texture_overrides: BTreeMap<LayerId, Rc<Texture>>,
    /// `texture_overrides` 每一项对应的**命令时刻基图**。同一层 ID 在一帧内
    /// 被 `CG[FILE]` 换成另一张图(缩略图 `_TMP_OF` 逐槽复用)时,旧加工结果
    /// 不能接到新基图上 —— 否则所有缩略图都会变成第一张。
    override_bases: BTreeMap<LayerId, TextureRef>,
    /// `texture_overrides` 中由文本合成产生的层(DIV-GFX-058):COPY 取源面
    /// 时必须跳过 —— 快照只携带命令时刻冻结的 `copy.texts`,不带帧末实时文本。
    text_override_ids: BTreeSet<LayerId>,
    /// 本帧已做过文本合成的层。同一层可能在一帧内被绘制多次(COPY 的按需
    /// 组重绘 + 它自己的离屏/屏幕 pass);文本只合成一次,避免 `DRAWMODE=1`
    /// 的重复合成加深。
    text_composed: BTreeSet<LayerId>,
    skipped: BTreeMap<(&'static str, String, String), u32>,
    /// 本帧执行失败的图像/复制目标原始字节(回传 gfx 以保留烘焙重试)。
    failed_targets: BTreeSet<Vec<u8>>,
    report: RenderReport,
    /// 文本栅格化/合成(两条文本路径共用)。
    text: &'a mut TextComposer,
    /// 本帧宿主外部画面(E-mote 等);空 = 纯 CG 帧。
    externals: &'a crate::ExternalImages,
}

impl<'a> RenderState<'a> {
    fn new(
        frame: &CompositorFrame,
        text: &'a mut TextComposer,
        diffusion_seed: &'a mut u32,
        externals: &'a crate::ExternalImages,
    ) -> Self {
        let visible_layers = frame.layers.iter().filter(|l| l.visible).count();
        Self {
            offscreens: BTreeMap::new(),
            diffusion_seed,
            texture_overrides: BTreeMap::new(),
            override_bases: BTreeMap::new(),
            text_override_ids: BTreeSet::new(),
            text_composed: BTreeSet::new(),
            skipped: BTreeMap::new(),
            failed_targets: BTreeSet::new(),
            text,
            externals,
            report: RenderReport {
                frame: frame.frame,
                viewport_width: frame.viewport.width,
                viewport_height: frame.viewport.height,
                layers: frame.layers.len(),
                // soft 逐层扫描全表(不消费 `active_layers`),按实际口径上报。
                active_layers: frame.layers.len(),
                visible_layers,
                passes: 0,
                offscreen_passes: 0,
                ops_total: 0,
                ops_drawn: 0,
                skipped_ops_total: 0,
                skipped: Vec::new(),
                failed_targets: Vec::new(),
                missing_assets: Vec::new(),
                skipped_text: frame.text.iter().filter(|t| t.flags.is_none()).count(),
                text_draws: 0,
                text_glyphs: 0,
                text_missing: 0,
                text_diags: Vec::new(),
                filter_mag: frame.filter.mag.as_str(),
                filter_min: frame.filter.min.as_str(),
                filter_mip: frame.filter.mip.as_str(),
                filter_source: frame.filter.source.as_str(),
                color_space: frame.color_space.as_str(),
            },
        }
    }

    fn skip_op(&mut self, op: &Op, reason: impl Into<String>) {
        self.report.skipped_ops_total += 1;
        if let Some(target) = texture_target_bytes(op) {
            self.failed_targets.insert(target.to_vec());
        }
        let key = (op_kind(op), reason.into(), op_target(op));
        *self.skipped.entry(key).or_insert(0) += 1;
    }

    fn finish(mut self) -> RenderReport {
        self.report.skipped = self
            .skipped
            .into_iter()
            .map(|((kind, reason, target), count)| SkippedOp {
                kind,
                reason,
                target,
                count,
            })
            .collect();
        self.report.failed_targets = self.failed_targets.into_iter().collect();
        self.report
    }
}

/// 预测 `frame_has_drawable_output`:按当前后端能力判断屏幕 pass 是否至少
/// 有一个可执行绘制操作。用于 headless 循环选择“首个可绘制帧”,不做像素工作。
///
/// 文本也算可见输出:自动文本层(`text_layout`)或图层文本(`text_draws`)
/// 非空时,即使没有任何可执行图层 op,画面也不是黑屏。

fn op_predict_drawable(op: &Op, offscreens: &BTreeMap<&LayerId, bool>) -> bool {
    if !matches!(op.status(), OpStatus::Executable) {
        return false;
    }
    match op {
        Op::Layer(layer) => layer_predict_drawable(layer, offscreens),
        Op::Group(group) => {
            group.layer.visible
                && group.layer.parts.is_empty()
                && supported_blend(group.layer.blend).is_some()
                && offscreens.get(&group.offscreen).copied().unwrap_or(false)
        }
        // 过渡把本层纹理画出来;配对缺失时 gfx 已回退普通层。
        Op::Transition(transition) => {
            transition.layer.visible
                && transition.layer.parts.is_empty()
                && supported_blend(transition.layer.blend).is_some()
                && matches!(
                    transition.from,
                    TextureRef::Asset(_) | TextureRef::SolidBlack1x1 | TextureRef::Movie { .. }
                )
        }
        // Copy/Image 在 Texture pass 内执行,不直接产出屏幕像素。
        Op::Mask(_) | Op::Copy(_) | Op::Image(_) => false,
    }
}

fn layer_predict_drawable(layer: &Layer, offscreens: &BTreeMap<&LayerId, bool>) -> bool {
    if !layer.visible || !layer.parts.is_empty() || supported_blend(layer.blend).is_none() {
        return false;
    }
    match &layer.texture {
        // 影片帧与资源图同规则:显式 SX/SY 是缩放目标(手册 `cgact.html`
        // 例 3),照样可绘制;缺省按纹理自然尺寸。
        TextureRef::Asset(_) | TextureRef::Movie { .. } => true,
        TextureRef::SolidBlack1x1 => true,
        TextureRef::Offscreen(id) => offscreens.get(id).copied().unwrap_or(false),
        TextureRef::Snapshot(_) | TextureRef::None => false,
    }
}

fn group_surface_size(frame: &CompositorFrame, id: &LayerId) -> (u32, u32) {
    frame
        .layers
        .iter()
        .find(|layer| &layer.id == id)
        .and_then(|layer| layer.group_size())
        .map_or((frame.viewport.width, frame.viewport.height), |size| {
            (size.width, size.height)
        })
}

fn status_reason(op: &Op) -> Option<&'static str> {
    match op.status() {
        OpStatus::Executable => None,
        OpStatus::Unimplemented(why) => Some(why),
    }
}

fn supported_blend(mode: BlendMode) -> Option<BlendMode> {
    // 归约到官方固定管线**实际执行**的模式:分派链只比 1/2/3/5/6/7/9,
    // 4/8/10..18 没有 case(手册名仅文档)⇒ 按通常路径绘制,不丢层。
    // 见 `yu_gfx::BlendMode::engine_effective` 与 `docs/render-parity.md` §5.2。
    Some(mode.engine_effective())
}

fn layer_alpha(alpha: i16) -> u8 {
    alpha.clamp(0, 255) as u8
}

fn pick_filter(
    frame: &CompositorFrame,
    source_width: u32,
    source_height: u32,
    dest_width: u32,
    dest_height: u32,
) -> FilterMode {
    if dest_width > source_width || dest_height > source_height {
        frame.filter.mag
    } else {
        frame.filter.min
    }
}

fn op_kind(op: &Op) -> &'static str {
    match op {
        Op::Layer(_) => "layer",
        Op::Group(_) => "group",
        Op::Transition(_) => "transition",
        Op::Mask(_) => "mask",
        Op::Copy(_) => "copy",
        Op::Image(_) => "image",
    }
}

fn op_target(op: &Op) -> String {
    match op {
        Op::Layer(layer) => layer.id.display(),
        Op::Group(group) => group.layer.id.display(),
        Op::Transition(transition) => transition.layer.id.display(),
        Op::Mask(mask) => mask.layer.id.display(),
        Op::Copy(copy) => copy.dest.display(),
        Op::Image(image) => image.target.as_ref().unwrap_or(&image.source).display(),
    }
}

/// 只有图像/复制会写层表面;失败时把目标原始字节回传 gfx,撤回烘焙。
fn texture_target_bytes(op: &Op) -> Option<&[u8]> {
    match op {
        Op::Copy(copy) => Some(copy.dest.as_bytes()),
        Op::Image(image) => Some(image.target.as_ref().unwrap_or(&image.source).as_bytes()),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct ImageRef<'a> {
    width: u32,
    height: u32,
    rgba: &'a [u8],
}

impl<'a> ImageRef<'a> {
    fn from_texture(texture: &'a Texture) -> Self {
        Self {
            width: texture.width,
            height: texture.height,
            rgba: &texture.rgba,
        }
    }

    fn from_surface(surface: &'a Surface) -> Self {
        Self {
            width: surface.width,
            height: surface.height,
            rgba: &surface.rgba,
        }
    }

    fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y as usize) * (self.width as usize) + x as usize) * 4;
        [
            self.rgba[i],
            self.rgba[i + 1],
            self.rgba[i + 2],
            self.rgba[i + 3],
        ]
    }
}

#[derive(Clone, Copy)]
struct TransitionMask<'a> {
    /// 配对纹理基图。psC 取 **R** 通道。
    image: ImageRef<'a>,
    /// `YS_FadeVal`。
    fade: f64,
    /// `YS_FadeVal2` = `TA`。
    fade2: f64,
    /// mask 采样前的显示变换(REVERSE/镜像)。
    transform: yu_gfx::MaskTransform,
}

/// 图层绘制尺寸:引擎 `FBX/FBY` 缩放 × 基础宽高。
///
/// 缩放公式见 [`Layer::affine_scale`];`0` 保持为 0(零尺寸不画)。
fn scaled_dims(layer: &Layer, width: u32, height: u32) -> (f64, f64) {
    let (sx, sy) = layer.affine_scale();
    (f64::from(width) * sx, f64::from(height) * sy)
}

#[allow(clippy::too_many_arguments)]
fn draw_image(
    dst: &mut Surface,
    image: ImageRef<'_>,
    x: f64,
    y: f64,
    dest_width: f64,
    dest_height: f64,
    alpha: u8,
    blend: BlendMode,
    filter: FilterMode,
    transition: Option<TransitionMask<'_>>,
) {
    if dest_width == 0.0
        || dest_height == 0.0
        || image.width == 0
        || image.height == 0
        || dst.width == 0
        || dst.height == 0
    {
        return;
    }
    // 负缩放(`FBX/FBY<0`)是镜像:官方顶点 `x1=x0+(FBX/10000)*w` 会
    // 反向,纹理 u 也反向。这里把负尺寸折成「左边界 + 正宽」并在取样
    // 时翻相位,保持与正缩放同一套光栅化。
    let flip_x = dest_width < 0.0;
    let flip_y = dest_height < 0.0;
    let (left, top) = if flip_x { (x + dest_width, y) } else { (x, y) };
    let (left, top) = if flip_y {
        (left, top + dest_height)
    } else {
        (left, top)
    };
    let width = dest_width.abs();
    let height = dest_height.abs();
    // 位置/尺寸是**亚像素**(引擎顶点为 float/16.16)。覆盖的整数像素
    // 范围取 `[left, left+width)` 向上取整;取样相位由 `left/top` 与
    // `width/height` 的小数部分共同承担。
    let clip_x0 = (left.floor() as i64).max(0);
    let clip_y0 = (top.floor() as i64).max(0);
    let clip_x1 = ((left + width).ceil() as i64).min(i64::from(dst.width));
    let clip_y1 = ((top + height).ceil() as i64).min(i64::from(dst.height));
    if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
        return;
    }
    // 整数位置 + 整数尺寸才走旧的整像素路径(逐位与旧实现相同);
    // 任一维度带小数则走 `sample_subpixel`。
    let integral =
        left.fract() == 0.0 && top.fract() == 0.0 && width.fract() == 0.0 && height.fract() == 0.0;
    let dest_w_u = width as u32;
    let dest_h_u = height as u32;
    let direct = integral && dest_w_u == image.width && dest_h_u == image.height;
    // psC/psD 由像素着色器接管源色;固定管线才做 stage0/stage1 归约。
    let shader_stage = transition.is_some();
    for py in clip_y0..clip_y1 {
        for px in clip_x0..clip_x1 {
            // 目标像素中心相对层原点的**浮点**偏移(可能为负,取样时钳到 0);
            // 负缩放时从右/下边界反算,使 u/v 镜像。
            let dxf = if flip_x {
                x - (px as f64 + 0.5)
            } else {
                (px as f64 + 0.5) - x
            };
            let dyf = if flip_y {
                y - (py as f64 + 0.5)
            } else {
                (py as f64 + 0.5) - y
            };
            let src = if direct {
                let sx = (dxf.max(0.0) as u32).min(image.width - 1);
                let sy = (dyf.max(0.0) as u32).min(image.height - 1);
                image.pixel(sx, sy)
            } else if integral {
                sample(
                    image,
                    dxf.max(0.0) as u32,
                    dyf.max(0.0) as u32,
                    dest_w_u,
                    dest_h_u,
                    filter,
                )
            } else {
                sample_subpixel(image, dxf, dyf, dest_width, dest_height, filter)
            };
            let layer_a = alpha;
            let alpha = match transition {
                Some(mask) => {
                    // mask 的 `REVERSE`/镜像在取样处应用:不可见缓冲层的
                    // CGACT 不进入 display list,但 psC 读到的是加工后的像素。
                    let (mask_dxf, mask_dyf) =
                        if mask.transform.flip_h || mask.transform.flip_v {
                            if integral {
                                (
                                    if mask.transform.flip_h {
                                        f64::from(dest_w_u) - 1.0 - dxf
                                    } else {
                                        dxf
                                    },
                                    if mask.transform.flip_v {
                                        f64::from(dest_h_u) - 1.0 - dyf
                                    } else {
                                        dyf
                                    },
                                )
                            } else {
                                (
                                    if mask.transform.flip_h {
                                        dest_width - dxf
                                    } else {
                                        dxf
                                    },
                                    if mask.transform.flip_v {
                                        dest_height - dyf
                                    } else {
                                        dyf
                                    },
                                )
                            }
                        } else {
                            (dxf, dyf)
                        };
                    let mut mask_px = if integral
                        && dest_w_u == mask.image.width
                        && dest_h_u == mask.image.height
                    {
                        let mx = (mask_dxf.max(0.0) as u32).min(mask.image.width - 1);
                        let my = (mask_dyf.max(0.0) as u32).min(mask.image.height - 1);
                        mask.image.pixel(mx, my)
                    } else if integral {
                        sample(
                            mask.image,
                            mask_dxf.max(0.0) as u32,
                            mask_dyf.max(0.0) as u32,
                            dest_w_u,
                            dest_h_u,
                            filter,
                        )
                    } else {
                        sample_subpixel(
                            mask.image,
                            mask_dxf,
                            mask_dyf,
                            dest_width,
                            dest_height,
                            filter,
                        )
                    };
                    if mask.transform.reverse {
                        mask_px[0] = 255 - mask_px[0];
                    }
                    // 官方 effect Pass1(psC):
                    // `saturate((FadeVal - 0.5*tex2.r) * TA)`。
                    //
                    // 遮罩采样约定:`(texel + 1) / 256`,不是 UNORM 的
                    // `/255`。官方 `j2-micro-trans8/6` 的 40 格 α 表只有该
                    // 约定能逐点落进 2/255(TA=128,T=128,mask=0x80 →
                    // 0.5;TA=128,T=255,mask=0 → 0.75)。
                    let mask_value = (f64::from(mask_px[0]) + 1.0) / 256.0;
                    let coverage = (mask.fade - 0.5 * mask_value)
                        .mul_add(mask.fade2, 0.0)
                        .clamp(0.0, 1.0);
                    let coverage = (coverage * 255.0).round().clamp(0.0, 255.0) as u8;
                    mul255(alpha, coverage)
                }
                None => alpha,
            };
            let src_alpha = mul255(src[3], alpha);
            let dst_x = px as u32;
            let dst_y = py as u32;
            let dst_px = dst
                .pixel(dst_x, dst_y)
                .expect("clipped destination is inside surface");
            let out = if shader_stage {
                blend_pixel_shader(dst_px, src, layer_a, src_alpha, blend)
            } else {
                blend_pixel(dst_px, src, layer_a, src_alpha, blend)
            };
            dst.set_pixel(dst_x, dst_y, out);
        }
    }
}

fn sample(
    image: ImageRef<'_>,
    dx: u32,
    dy: u32,
    dest_width: u32,
    dest_height: u32,
    filter: FilterMode,
) -> [u8; 4] {
    match filter {
        FilterMode::Point => {
            let sx = (i64::from(dx) * 2 + 1).saturating_mul(i64::from(image.width))
                / (i64::from(dest_width) * 2);
            let sy = (i64::from(dy) * 2 + 1).saturating_mul(i64::from(image.height))
                / (i64::from(dest_height) * 2);
            image.pixel(
                (sx as u32).min(image.width - 1),
                (sy as u32).min(image.height - 1),
            )
        }
        FilterMode::Linear | FilterMode::Anisotropic => {
            let (x0, fx) = axis_sample(dx, dest_width, image.width);
            let (y0, fy) = axis_sample(dy, dest_height, image.height);
            let x1 = (x0 + 1).min(image.width - 1);
            let y1 = (y0 + 1).min(image.height - 1);
            let c00 = image.pixel(x0, y0);
            let c10 = image.pixel(x1, y0);
            let c01 = image.pixel(x0, y1);
            let c11 = image.pixel(x1, y1);
            let fx = u64::from(fx);
            let fy = u64::from(fy);
            let w00 = (65536 - fx) * (65536 - fy);
            let w10 = fx * (65536 - fy);
            let w01 = (65536 - fx) * fy;
            let w11 = fx * fy;
            let mix = |a: u8, b: u8, c: u8, d: u8| -> u8 {
                let sum = u64::from(a) * w00
                    + u64::from(b) * w10
                    + u64::from(c) * w01
                    + u64::from(d) * w11
                    + (1 << 31);
                (sum >> 32).min(255) as u8
            };
            [
                mix(c00[0], c10[0], c01[0], c11[0]),
                mix(c00[1], c10[1], c01[1], c11[1]),
                mix(c00[2], c10[2], c01[2], c11[2]),
                mix(c00[3], c10[3], c01[3], c11[3]),
            ]
        }
    }
}

/// 亚像素取样(D3D9 纹理坐标口径)。
///
/// `dxf/dyf` 是「目标像素中心相对层原点」的浮点偏移。映射到源纹理:
/// `sx = dxf * src_w / dst_w - 0.5`(D3D9 texel 中心在 +0.5);`Point` 取
/// 最近 texel,`Linear` 取相邻 4 texel 按小数部分加权 —— 与官方
/// `D3DTEXF_POINT`/`D3DTEXF_LINEAR` 采样状态同义。
fn sample_subpixel(
    image: ImageRef<'_>,
    dxf: f64,
    dyf: f64,
    dest_width: f64,
    dest_height: f64,
    filter: FilterMode,
) -> [u8; 4] {
    if image.width == 0 || image.height == 0 || dest_width <= 0.0 || dest_height <= 0.0 {
        return [0, 0, 0, 0];
    }
    let sx = dxf * f64::from(image.width) / dest_width - 0.5;
    let sy = dyf * f64::from(image.height) / dest_height - 0.5;
    let max_x = (image.width - 1) as f64;
    let max_y = (image.height - 1) as f64;
    match filter {
        FilterMode::Point => {
            let x = sx.round().clamp(0.0, max_x) as u32;
            let y = sy.round().clamp(0.0, max_y) as u32;
            image.pixel(x, y)
        }
        FilterMode::Linear | FilterMode::Anisotropic => {
            let xf = sx.clamp(0.0, max_x);
            let yf = sy.clamp(0.0, max_y);
            let x0f = xf.floor();
            let y0f = yf.floor();
            let fx = xf - x0f;
            let fy = yf - y0f;
            let x0 = x0f as u32;
            let y0 = y0f as u32;
            let x1 = (x0 + 1).min(image.width - 1);
            let y1 = (y0 + 1).min(image.height - 1);
            let c00 = image.pixel(x0, y0);
            let c10 = image.pixel(x1, y0);
            let c01 = image.pixel(x0, y1);
            let c11 = image.pixel(x1, y1);
            let w00 = (1.0 - fx) * (1.0 - fy);
            let w10 = fx * (1.0 - fy);
            let w01 = (1.0 - fx) * fy;
            let w11 = fx * fy;
            let mut out = [0u8; 4];
            for c in 0..4 {
                let v = f64::from(c00[c]) * w00
                    + f64::from(c10[c]) * w10
                    + f64::from(c01[c]) * w01
                    + f64::from(c11[c]) * w11;
                out[c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out
        }
    }
}

/// 一维 16.16 采样:返回(左/上索引, 小数部分 0..65535)。
fn axis_sample(d: u32, dest_len: u32, source_len: u32) -> (u32, u32) {
    let t16 = (i64::from(d) * 2 + 1)
        .saturating_mul(i64::from(source_len))
        .saturating_mul(32768)
        / i64::from(dest_len)
        - 32768;
    let t16 = t16.max(0);
    let index = (t16 >> 16) as u32;
    if index >= source_len {
        (source_len - 1, 0)
    } else {
        (index, (t16 & 0xffff) as u32)
    }
}

fn mul255(value: u8, alpha: u8) -> u8 {
    ((u32::from(value) * u32::from(alpha) + 127) / 255) as u8
}

/// 直通 alpha 的 D3D9 混合(`MODE 0/1/2/3/5/6/7/9`)。
///
/// 状态来源:官方 0.495 `yu-ris.exe`(sha256 `4f5eefa3…`)`FUN_00414ba4`
/// (`0x414ba4`,REA/Ghidra 12.1.4):MODE 0 设 SRCBLEND=5(SRCALPHA)/
/// DESTBLEND=6(INVSRCALPHA)/BLENDOP=1(ADD),MODE 1 为 5/2(ONE)/1,
/// MODE 2 为 5/2/3(REVSUBTRACT);`FUN_00462e40` 只设置
/// `D3DRS_ALPHABLENDENABLE`(0x1B);反编译全树没有
/// `D3DRS_SEPARATEALPHABLENDENABLE`(0xCE)写入,所以 alpha 通道与 RGB
/// 使用同一组因子,alpha 源项是 `a²`(不是 `a`)。
///
/// MODE 2/3/5/6/7/9 的**两阶段纹理运算**(2026-11-25 复核):
/// stage0 的 `MOD(T,D)` 使用顶点 DIFFUSE,引擎把层 alpha `A` 写进四通道
/// (`FUN_00414ba4` asm `0x414d09..0x414d21`),所以 stage0 RGB 与 alpha
/// 都是 `·A`;stage1 只有 MODE 3/5/7 用 `BLENDCURRENTALPHA`:
/// - 0/1: `T`
/// - 2/6/9: `T·A`(stage1 关闭)
/// - 5: `T·A·C.a`(stage1 arg2 = BLACKTEXBUF `DAT_00801d9c`)
/// - 3/7: `T·A·C.a + (1 − C.a)`(arg2 = 白纹理 `DAT_00801d98` / 白 TFACTOR)
///
/// 因此这里先算 stage 源色,再套 D3D9 的 blend 因子。
///
/// 证据:`EVID-J-01`(`docs/fidelity-ledger-j.md`);D3D9 头
/// `D3DBLEND_SRCALPHA=5`、`D3DTOP_BLENDCURRENTALPHA=16`、
/// `D3DRS_SEPARATEALPHABLENDENABLE=206`;`DAT_00801d98/9c` 的错误串
/// “WHITETEXBUF/BLACKTEXBUF ERROR.”(`FUN_00462e40` 行 282-310)。
fn blend_pixel(
    dst: [u8; 4],
    src: [u8; 4],
    layer_alpha: u8,
    src_alpha: u8,
    mode: BlendMode,
) -> [u8; 4] {
    blend_pixel_with_stage(dst, src, layer_alpha, src_alpha, mode, false)
}

/// 引擎 HLSL 转场(psC/psD)的混合:像素着色器已接管源色,
/// 不再套固定管线 stage0/stage1 的 `MOD(D,T)`/`BCA` 归约。
fn blend_pixel_shader(
    dst: [u8; 4],
    src: [u8; 4],
    layer_alpha: u8,
    src_alpha: u8,
    mode: BlendMode,
) -> [u8; 4] {
    blend_pixel_with_stage(dst, src, layer_alpha, src_alpha, mode, true)
}

/// 固定管线的两阶段纹理归约(render-parity §5.2):返回 0..1 的源 RGB。
///
/// - `MODE 0/1`:stage0 `SELECTARG1(T)` = `T`;
/// - `MODE 2/6/9`:stage0 `MOD(D,T)` = `T·A`(顶点 DIFFUSE 的 A 灰度);
/// - `MODE 5`:stage0 同上,stage1 `BLENDCURRENTALPHA(CURRENT, 黑纹理)`
///   再乘当前 alpha ⇒ `T·A·C.a`;
/// - `MODE 3/7`:stage1 `BLENDCURRENTALPHA` 白纹理/TFACTOR 再混一次
///   `T·A·C.a + (1 − C.a)`;
/// - `shader_stage`(psC/psD)由像素着色器直接给出源色,不再归约。
///
/// 单独成函数是因为交叉检查测试(`blend_pixel_matches_generic_d3d9_equation`)
/// 要与 `blend_pixel` 复用同一份归约,避免“第二套手写公式”。
fn stage_reduce(
    src: [u8; 4],
    layer: f64,
    a: f64,
    mode: BlendMode,
    shader_stage: bool,
) -> (f64, f64, f64) {
    let tex = |i: usize| f64::from(src[i]) / 255.0;
    if shader_stage {
        return (tex(0), tex(1), tex(2));
    }
    // 归约到官方固定管线实际执行的模式(4/8/10..18 官方无 case ⇒ 通常路径)。
    match mode.engine_effective() {
        BlendMode::Normal | BlendMode::Add => (tex(0), tex(1), tex(2)),
        // `スクリーン`(MODE 5)官方链:stage0 `MOD(TEXTURE, DIFFUSE)` 且
        // DIFFUSE 四通道都填层 alpha A ⇒ `T·A`;stage0 alpha 同为
        // `MOD(TEXTURE, DIFFUSE)` ⇒ `T.a·A`;stage1 `BLENDCURRENTALPHA
        // (CURRENT, BLACKTEXBUF)` 再乘当前 alpha。故源 RGB
        // = `T·A·(T.a·A)`。少乘一个 A 会在层淡出时偏亮。
        // 素材侧:光照/flare 面是「RGB=白、alpha=形状」,不乘 stage1 的
        // 当前 alpha 会把整块白色矩形 screen 上屏(<v500-relirium> 车窗外
        // 白块:SPL2101 的 `フレア_アマツチ2`)。证据:0.495
        // `FUN_00414ba4` MODE 5 分支 + `FUN_00462e40` 的 BLACKTEXBUF。
        BlendMode::Screen => (tex(0) * a * layer, tex(1) * a * layer, tex(2) * a * layer),
        BlendMode::Multiply | BlendMode::Darken => (
            tex(0) * layer * a + (1.0 - a),
            tex(1) * layer * a + (1.0 - a),
            tex(2) * layer * a + (1.0 - a),
        ),
        _ => (tex(0) * layer, tex(1) * layer, tex(2) * layer),
    }
}

fn blend_pixel_with_stage(
    dst: [u8; 4],
    src: [u8; 4],
    layer_alpha: u8,
    src_alpha: u8,
    mode: BlendMode,
    shader_stage: bool,
) -> [u8; 4] {
    // D3D9 在浮点混合单元里做 `src*factor + dst*factor`,再按 rgba8 unorm
    // 四舍五入写回。J3 起按同一模型用 f64 复算(而不是分项整数取整):
    // 分项 `mul255` 与 GPU 的“先求和再取整”在淡入淡出区间会差 1 LSB,
    // 导致 soft/wgpu 同帧哈希不同。微场景(EVID-J-01/02..05)的取值在
    // 两种模型下相同,见 600 帧逐帧对拍。
    let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
    // 归约到官方固定管线实际执行的模式(4/8/10..18 官方无 case ⇒ 通常路径)。
    let mode = mode.engine_effective();
    // `a` = 片元 alpha(C.a = 纹理 alpha × 层 A),`layer` = 顶点 DIFFUSE 的
    // A 灰度(层 A,不含纹理 alpha)。两者只在 T.a≠1 时不同。
    let a = f64::from(src_alpha) / 255.0;
    let inv = 1.0 - a;
    let layer = f64::from(layer_alpha) / 255.0;
    // stage0/stage1 归约后的源色(0..1)。
    let (s0, s1, s2) = stage_reduce(src, layer, a, mode, shader_stage);
    // 先量化 stage 源色(与 GPU shader 的 `round(...*255)/255` 对齐)。
    let s = [
        f64::from(q(s0 * 255.0)),
        f64::from(q(s1 * 255.0)),
        f64::from(q(s2 * 255.0)),
    ];
    let d = |i: usize| f64::from(dst[i]);
    match mode {
        BlendMode::Normal => [
            q(s[0] * a + d(0) * inv),
            q(s[1] * a + d(1) * inv),
            q(s[2] * a + d(2) * inv),
            q(a * a * 255.0 + d(3) * inv),
        ],
        BlendMode::Add => [
            q(s[0] * a + d(0)),
            q(s[1] * a + d(1)),
            q(s[2] * a + d(2)),
            q(a * a * 255.0 + d(3)),
        ],
        BlendMode::Subtract => [
            q(d(0) - s[0] * a),
            q(d(1) - s[1] * a),
            q(d(2) - s[2] * a),
            q(d(3) - a * a * 255.0),
        ],
        BlendMode::Multiply => [
            q(d(0) * s[0] / 255.0),
            q(d(1) * s[1] / 255.0),
            q(d(2) * s[2] / 255.0),
            q(d(3) * a),
        ],
        BlendMode::Screen => [
            q(s[0] + d(0) - s[0] * d(0) / 255.0),
            q(s[1] + d(1) - s[1] * d(1) / 255.0),
            q(s[2] + d(2) - s[2] * d(2) / 255.0),
            q(a * (1.0 - d(3) / 255.0) * 255.0 + d(3)),
        ],
        BlendMode::Lighten => [
            q(s[0].max(d(0))),
            q(s[1].max(d(1))),
            q(s[2].max(d(2))),
            q((a * 255.0).max(d(3))),
        ],
        BlendMode::Darken => [
            q(s[0].min(d(0))),
            q(s[1].min(d(1))),
            q(s[2].min(d(2))),
            q((a * 255.0).min(d(3))),
        ],
        BlendMode::Exclusion => [
            q(s[0] + d(0) - 2.0 * s[0] * d(0) / 255.0),
            q(s[1] + d(1) - 2.0 * s[1] * d(1) / 255.0),
            q(s[2] + d(2) - 2.0 * s[2] * d(2) / 255.0),
            q(a * 255.0 * (1.0 - d(3) / 255.0) + d(3) * (1.0 - a)),
        ],
        _ => dst,
    }
}

pub fn frame_has_drawable_output(frame: &CompositorFrame) -> bool {
    if frame.text_layout.is_some() || !frame.text_draws.is_empty() {
        return true;
    }
    let mut offscreen_drawable: BTreeMap<&LayerId, bool> = BTreeMap::new();
    for pass in &frame.passes {
        match &pass.target {
            PassTarget::Offscreen(id) => {
                let drawable = pass
                    .ops
                    .iter()
                    .any(|op| op_predict_drawable(op, &offscreen_drawable));
                offscreen_drawable.insert(id, drawable);
            }
            PassTarget::Screen => {
                if pass
                    .ops
                    .iter()
                    .any(|op| op_predict_drawable(op, &offscreen_drawable))
                {
                    return true;
                }
            }
            PassTarget::Texture(_) => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_normal_uses_source_alpha_squared_for_alpha_channel() {
        // RGB 用 As;alpha 同因子 => As² + Ad·(1−As)。
        let out = blend_pixel(
            [0, 0, 0, 255],
            [255, 255, 255, 255],
            128,
            128,
            BlendMode::Normal,
        );
        assert_eq!(out, [128, 128, 128, 191]);
        let over_transparent = blend_pixel(
            [0, 0, 0, 0],
            [255, 255, 255, 255],
            128,
            128,
            BlendMode::Normal,
        );
        assert_eq!(over_transparent, [128, 128, 128, 64]);
    }

    #[test]
    fn blend_add_and_subtract() {
        assert_eq!(
            blend_pixel(
                [10, 20, 30, 255],
                [100, 100, 100, 255],
                128,
                128,
                BlendMode::Add
            ),
            [60, 70, 80, 255]
        );
        assert_eq!(
            blend_pixel(
                [100, 100, 100, 255],
                [200, 200, 200, 255],
                128,
                128,
                BlendMode::Subtract
            ),
            // stage0 = MOD(D,T) = T·A;blend = dst − stage·C.a = 100 − 200·A²,
            // A=128/255 => 100 − 50.4 = 49.6 -> 50;alpha 255 − A² = 191。
            [50, 50, 50, 191]
        );
    }

    #[test]
    fn blend_multiply_screen_lighten_darken_exclusion_opaque() {
        let dst = [100, 150, 200, 255];
        let src = [200, 100, 50, 255];
        assert_eq!(
            blend_pixel(dst, src, 255, 255, BlendMode::Multiply),
            [78, 59, 39, 255]
        );
        assert_eq!(
            blend_pixel(dst, src, 255, 255, BlendMode::Screen),
            [222, 191, 211, 255]
        );
        assert_eq!(
            blend_pixel(dst, src, 255, 255, BlendMode::Lighten),
            [200, 150, 200, 255]
        );
        assert_eq!(
            blend_pixel(dst, src, 255, 255, BlendMode::Darken),
            [100, 100, 50, 255]
        );
        assert_eq!(
            blend_pixel(dst, src, 255, 255, BlendMode::Exclusion),
            // D3D9 对此模式用 INVDSTCOLOR/INVSRCCOLOR 同因子,alpha 也被
            // `1−src` 乘:源 alpha=1 => dst.a×0 = 0(状态表语义,不是笔误)。
            [143, 132, 172, 0]
        );
    }

    #[test]
    fn blend_screen_uses_stage1_current_alpha_for_source_rgb() {
        // 官方 MODE 5:stage0 = T·A,stage1 BLENDCURRENTALPHA(CURRENT,
        // BLACKTEXBUF) 再乘 C.a(= 纹理 alpha × 层 A)⇒ 源 RGB = T·A·C.a。
        // 光照/flare 素材是「RGB=白、alpha=形状」的面,不乘 C.a 会把整块
        // 白矩形刷上屏(<v500-relirium> 车窗外白块)。
        let dst = [100, 150, 200, 255];
        assert_eq!(
            blend_pixel(dst, [255, 255, 255, 0], 255, 0, BlendMode::Screen),
            dst,
            "纹理 alpha=0 的光照面不得改变屏幕"
        );
        // 层 A=255、纹理 alpha=128:源 RGB = 255·1·(128/255) = 128。
        assert_eq!(
            blend_pixel(dst, [255, 255, 255, 128], 255, 128, BlendMode::Screen),
            [178, 203, 228, 255]
        );
        // 层 A=128、纹理 alpha=255:源 RGB = 255·(128/255)·(128/255) ≈ 64,
        // 不是只乘一次 C.a 的 128。
        assert_eq!(
            blend_pixel([0, 0, 0, 0], [255, 255, 255, 255], 128, 128, BlendMode::Screen),
            [64, 64, 64, 128]
        );
    }

    #[test]
    fn blend_multiply_uses_stage1_current_alpha_for_white_mix() {
        // A=128:stage0 = T·A,stage1 = stage0·C.a + 白·(1−C.a)
        // = 200·0.502·0.502 + 0.498 ≈ 0.696;blend = dst·stage ≈ 69。
        // 少乘 C.a 会得到 0.892(旧行为,偏亮)。
        assert_eq!(
            blend_pixel(
                [100, 100, 100, 255],
                [200, 200, 200, 255],
                128,
                128,
                BlendMode::Multiply
            ),
            [69, 69, 69, 128]
        );
    }

    #[test]
    fn alpha_clamps_to_255() {
        assert_eq!(layer_alpha(256), 255);
        assert_eq!(layer_alpha(-3), 0);
        assert_eq!(layer_alpha(128), 128);
    }

    #[test]
    fn point_sample_uses_pixel_centers() {
        let tex = Texture {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        };
        let image = ImageRef::from_texture(&tex);
        let sampled: Vec<u8> = (0..3)
            .map(|dx| sample(image, dx, 0, 3, 1, FilterMode::Point)[1])
            .collect();
        assert_eq!(sampled, vec![0, 255, 255]);
    }

    #[test]
    fn copy_region_blit_places_crop_at_origin() {
        let src = Surface {
            width: 4,
            height: 2,
            rgba: vec![
                1, 0, 0, 255, 1, 0, 0, 255, 2, 0, 0, 255, 2, 0, 0, 255, 1, 0, 0, 255, 1, 0, 0, 255,
                2, 0, 0, 255, 2, 0, 0, 255,
            ],
        };
        let mut dst = Surface::new(4, 2, [0, 0, 0, 0]);
        blit(&src, &mut dst, 2, 0, 3, 1);
        assert_eq!(dst.pixel(0, 0), Some([2, 0, 0, 255]));
        assert_eq!(dst.pixel(1, 0), Some([2, 0, 0, 255]));
        assert_eq!(dst.pixel(2, 0), Some([0, 0, 0, 0]));
    }

    #[test]
    fn shader_transition_bypasses_fixed_stage_reduction() {
        // psC/psD 的像素着色器直接给出源色;固定管线的 MOD(D,T) 不再生效。
        // MODE 2 + A=128:固定路径 = dst − (T·A)·A = 50;
        // HLSL 路径 = dst − T·A = 0。
        assert_eq!(
            blend_pixel(
                [100, 100, 100, 255],
                [200, 200, 200, 255],
                128,
                128,
                BlendMode::Subtract
            ),
            [50, 50, 50, 191]
        );
        assert_eq!(
            blend_pixel_shader(
                [100, 100, 100, 255],
                [200, 200, 200, 255],
                128,
                128,
                BlendMode::Subtract
            ),
            [0, 0, 0, 191]
        );
    }

    /// 网格输入:(dst, src, layer A)。覆盖全 0 / 全满 / 半透明 / 奇数低位,
    /// 以及 `Multiply` 白混、`Exclusion` 同因子 alpha 等分支的敏感点。
    const BLEND_GRID: &[([u8; 4], [u8; 4], u8)] = &[
        ([0, 0, 0, 0], [0, 0, 0, 0], 0),
        ([0, 0, 0, 0], [0, 0, 0, 0], 255),
        ([255, 255, 255, 255], [255, 255, 255, 255], 255),
        ([255, 255, 255, 255], [255, 255, 255, 255], 128),
        ([0, 0, 0, 255], [255, 255, 255, 255], 128),
        ([10, 20, 30, 40], [50, 60, 70, 80], 0),
        ([10, 20, 30, 40], [50, 60, 70, 80], 128),
        ([10, 20, 30, 40], [50, 60, 70, 80], 255),
        ([100, 150, 200, 255], [200, 100, 50, 255], 128),
        ([100, 150, 200, 255], [200, 100, 50, 255], 64),
        ([37, 41, 43, 211], [13, 244, 99, 7], 192),
        ([128, 128, 128, 128], [200, 200, 200, 255], 128),
    ];

    /// 测试用的通用 D3D9 混合方程:因子/运算全部读自
    /// [`yu_gfx::FixedPipelineState`](即 `fixed_state()` 的状态表),
    /// 不含任何按模式手写的公式。源操作数 = stage 归约后的 RGB + 片元
    /// alpha(EVID-J-01:oC0.a = `纹理α × 层A`,无 SEPARATEALPHA)。
    fn d3d9_equation_from_state(
        dst: [u8; 4],
        reduced_src: [u8; 3],
        src_alpha: u8,
        state: &yu_gfx::FixedPipelineState,
    ) -> [u8; 4] {
        let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        let s: [f64; 4] = [
            f64::from(reduced_src[0]),
            f64::from(reduced_src[1]),
            f64::from(reduced_src[2]),
            f64::from(src_alpha),
        ];
        let d: [f64; 4] = dst.map(f64::from);
        // D3D9 的因子是**绝对的**:`SRC*` 永远读源操作数(oC0)、`DEST*`
        // 永远读目标像素,与因子写在 SRCBLEND 还是 DESTBLEND 无关
        // (`d3d9types.h` `D3DBLEND` 语义;MODE 0 的 `a²` 正是 DESTBLEND=
        // INVSRCALPHA 读回同一个源 alpha 的结果)。
        let factor = |kind: yu_gfx::BlendFactor| -> [f64; 4] {
            match kind {
                yu_gfx::BlendFactor::Zero => [0.0; 4],
                yu_gfx::BlendFactor::One => [1.0; 4],
                yu_gfx::BlendFactor::SrcColor => s.map(|c| c / 255.0),
                yu_gfx::BlendFactor::InvSrcColor => s.map(|c| 1.0 - c / 255.0),
                yu_gfx::BlendFactor::SrcAlpha => [s[3] / 255.0; 4],
                yu_gfx::BlendFactor::InvSrcAlpha => [1.0 - s[3] / 255.0; 4],
                yu_gfx::BlendFactor::DestColor => d.map(|c| c / 255.0),
                yu_gfx::BlendFactor::InvDestColor => d.map(|c| 1.0 - c / 255.0),
            }
        };
        let fs = factor(state.src_blend);
        let fd = factor(state.dst_blend);
        let mut out = [0u8; 4];
        for i in 0..4 {
            let v = match state.blend_op {
                yu_gfx::BlendOp::Add => s[i] * fs[i] + d[i] * fd[i],
                yu_gfx::BlendOp::Subtract => s[i] * fs[i] - d[i] * fd[i],
                yu_gfx::BlendOp::RevSubtract => d[i] * fd[i] - s[i] * fs[i],
                yu_gfx::BlendOp::Min => s[i].min(d[i]),
                yu_gfx::BlendOp::Max => s[i].max(d[i]),
            };
            out[i] = q(v);
        }
        out
    }

    /// P2-8(backend-soft-review):手写 blend 公式必须能从 `fixed_state()`
    /// 的 D3D9 状态**机械推出**——状态表与公式任何一侧单独改动都会在此失败,
    /// 而不是漂移到像素里。stage 归约复用 [`stage_reduce`](单一事实来源),
    /// 方程因子/运算由状态表通用求值。
    #[test]
    fn blend_pixel_matches_generic_d3d9_equation_from_state_table() {
        for mode in BlendMode::ALL {
            // 可执行集 = 有状态表的集合:执行门也由状态表驱动。
            assert_eq!(
                supported_blend(mode).is_some(),
                mode.fixed_state().is_some(),
                "mode {} 的可执行集与状态表不一致",
                mode.code()
            );
            let Some(state) = mode.fixed_state() else {
                continue;
            };
            for &(dst, src, layer_alpha) in BLEND_GRID {
                let src_alpha = mul255(src[3], layer_alpha);
                let got = blend_pixel(dst, src, layer_alpha, src_alpha, mode);
                let a = f64::from(src_alpha) / 255.0;
                let layer = f64::from(layer_alpha) / 255.0;
                let q = |v: f64| v.round().clamp(0.0, 255.0) as u8;
                let (s0, s1, s2) = stage_reduce(src, layer, a, mode, false);
                let reduced = [q(s0 * 255.0), q(s1 * 255.0), q(s2 * 255.0)];
                let expected = d3d9_equation_from_state(dst, reduced, src_alpha, &state);
                assert_eq!(
                    got,
                    expected,
                    "mode {} dst={dst:?} src={src:?} A={layer_alpha}",
                    mode.code()
                );
            }
        }
    }
}
