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
    BlendMode, Clear, CompositorFrame, CopyId, FilterMode, Layer, LayerId, Op, OpStatus,
    PassTarget, TextureRef,
};

use yu_render_core::TextComposer;
use crate::texture::{Texture, TextureStore};
use yu_render_core::{RenderReport, SkippedOp, Surface, SOLID_BLACK_PX};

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
    /// 文本栅格化/合成器(懒加载系统字体;无文本帧零成本)。
    text: TextComposer,
}

fn freetype_rasterizer_factory() -> yu_render_core::text::RasterizerFactory {
    Box::new(|| Box::new(yu_font_freetype::FreeTypeRasterizer::new()))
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
            text: TextComposer::with_tuning(tuning, freetype_rasterizer_factory()),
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
        self.text = TextComposer::with_source(source, freetype_rasterizer_factory());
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
        let mut st = RenderState::new(frame, externals);
        let mut screen: Option<Surface> = None;

        for pass in &frame.passes {
            st.report.passes += 1;
            match &pass.target {
                PassTarget::Texture(_) => {
                    // 像素动作在命令时刻由 SurfaceStore 执行;帧投影不再
                    // 生成纹理 pass。若出现旧投影,按跳过项显式计数。
                    for op in &pass.ops {
                        st.report.ops_total += 1;
                        st.skip_op(op, "texture_pass.not_executed");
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
            if !frame.layers.iter().any(|l| l.id == layout.target) {
                let why = format!("text.layout_target_missing: {}", layout.target.display());
                if !st.report.text_diags.contains(&why) {
                    st.report.text_diags.push(why);
                    st.report.text_diags.sort();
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
    snapshots.retain(|id, _| live.contains(id));
}




/// 把 `src` 的矩形(含端点)写到 `dst` 的 `(0,0)`;越界裁剪。
///
/// 快照 CPU 镜像的构造(wgpu 端 DIV-GFX-058)复用同一裁剪规则。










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
        Op::Layer(layer) => draw_layer(textures, snapshots, frame, op, layer, dst, st),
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
    /// 帧内图像加工后的图层纹理(基图副本);只影响本帧。
    texture_overrides: BTreeMap<LayerId, Rc<Texture>>,
    /// `texture_overrides` 每一项对应的**命令时刻基图**。同一层 ID 在一帧内
    /// 被 `CG[FILE]` 换成另一张图(缩略图 `_TMP_OF` 逐槽复用)时,旧加工结果
    /// 不能接到新基图上 —— 否则所有缩略图都会变成第一张。
    override_bases: BTreeMap<LayerId, TextureRef>,
    skipped: BTreeMap<(&'static str, String, String), u32>,
    /// 本帧执行失败的图像/复制目标原始字节(回传 gfx 以保留烘焙重试)。
    failed_targets: BTreeSet<Vec<u8>>,
    report: RenderReport,
    /// 本帧宿主外部画面(E-mote 等);空 = 纯 CG 帧。
    externals: &'a crate::ExternalImages,
}

impl<'a> RenderState<'a> {
    fn new(frame: &CompositorFrame, externals: &'a crate::ExternalImages) -> Self {
        let visible_layers = frame.layers.iter().filter(|l| l.visible).count();
        Self {
            offscreens: BTreeMap::new(),
            texture_overrides: BTreeMap::new(),
            override_bases: BTreeMap::new(),
            skipped: BTreeMap::new(),
            failed_targets: BTreeSet::new(),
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
/// 自动文本层(`text_layout`)非空时,即使没有任何可执行图层 op,画面也不是黑屏。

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
    }
}

fn op_target(op: &Op) -> String {
    match op {
        Op::Layer(layer) => layer.id.display(),
        Op::Group(group) => group.layer.id.display(),
        Op::Transition(transition) => transition.layer.id.display(),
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
    // 四舍五入写回。按同一模型用 f64 复算(而不是分项整数取整):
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
    if frame.text_layout.is_some() {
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
        yu_render_core::blit(&src, &mut dst, 2, 0, 3, 1);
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

    /// 手写 blend 公式必须能从 `fixed_state()`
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
