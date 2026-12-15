//! `CompositorFrame.passes` → GPU 绘制计划。
//!
//! 规划阶段只做“读契约 + 解析纹理 + 建管线/bind group + 生成顶点”,
//! 不提交 GPU 命令;执行阶段严格按本模块输出的 pass 顺序录制。
//!
//! 计数与跳过原因逐项复刻 `yu-backend-soft::render`(字段直接用它的
//! [`RenderReport`])。与 J2 之前的差别:
//!
//! - `Op::Transition`:双纹理 pipeline(配对纹理 G 通道为 mask,
//!   `clamp((30+70*fade)*(mask-(1-2*fade)), 0, 1)`,`T>=256` 为满;EVID-T-05);
//! - `Op::Copy` / 快照上的 `Op::Image`:在组离屏 pass 之后、屏幕 pass 之前
//!   执行(GPU `copy_texture_to_texture` + 快照 RECTPAINT 渲染)。快照按
//!   `CopyId` 冻结(EVID-T-12),`CopyId` 只捕获一次。
//!
//! 执行顺序上的重排是契约允许的“不改变可见结果”的缓存/pass 合并:复制读的是
//! 组/图层当前内容,图像加工写的是快照纹理,都与屏幕绘制顺序无关。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

// 共享契约与平台设施(两个后端同源)。
use yu_gfx::{
    fixed_pipeline_alpha, shader_alpha, BlendMode, Clear, CompositorFrame, CopyId, Layer, LayerId,
    Op, OpStatus, TextureRef,
};
use yu_log::Diag;
use yu_render_core::{
    AssetIssue, RenderReport, SkippedOp, TextPaintStats, TextureStore, SOLID_BLACK_PX,
};

use crate::device::{code, GpuContext};
use crate::pipelines::{FilterKind, PipelineCache};
use crate::surfaces::{Contents, TexRef};
use crate::textures::{TargetSet, TextureCache, Vertex};

/// `YU_OP_TRACE` 开关(进程内只读一次)。
///
/// 旧实现在 `plan_op`/`trace_drawn` 里逐 op 调 `std::env::var_os`:
/// Windows 上是 `GetEnvironmentVariableW`,随 op 数(上千/帧)线性增长。
fn op_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("YU_OP_TRACE").is_some())
}

/// 计划中的一个 pass 目标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlannedTarget {
    Screen,
    Offscreen(LayerId),
    /// 常驻层表面的写入目标(按纹理 id;`FramePlan::views` 解析 view)。
    Surface(u64),
    /// 复制/填充命令段(无 draw,不改变渲染目标)。
    Commands,
}

/// 一次 draw:6 个顶点 + 管线/bind group 选择。
#[derive(Clone, Debug)]
pub(crate) enum DrawKind {
    Quad,
    /// 子组 RT:官方 RT alpha 不参与父级合成(EVID-J-08),
    /// quad 采样时按不透明处理。
    GroupQuad,
    /// 引擎 psC(mask R)过渡;配对 + `TA>=1` 的官方路径。
    TransitionPsc {
        bind_index: u32,
    },
    /// 引擎 psD(交叉淡化)过渡(`TA<1`)。
    ///
    /// 当前 gfx 对 `TA<1` 不生成 `Op::Transition`(回退普通层),该路径尚未
    /// 接通;保留管线/着色器作为官方纯淡入淡出的实现位。
    #[allow(dead_code)]
    TransitionPsd {
        bind_index: u32,
    },
    /// 表面写入用全屏三角形(合成/滤镜/重采样):`aux_bind_groups[bind_index]`。
    Aux {
        bind_index: u32,
        pipeline: AuxPipeline,
    },
}

/// 表面写入的附加管线变体(编码期映射到 `PipelineCache` 的管线)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuxPipeline {
    /// `CGACT[MERGE]`(逐位一致专用 shader)。
    LayerMerge,
    /// `CGACT[MERGE2/XOR/AND]`。
    Composite,
    /// `CGACT[TRANSITION]` 双源整数 lerp。
    Lerp,
    /// 带落点的 `TRANSITION` / `TRANSITION2`(base + 两/三源)。
    Transition,
    /// 逐层原地滤镜(REVERSE/镜像/MEIDO/SAIDO/AKARUSA/MONO/SEPIA/MOSAIC/ROTATION)。
    Transform,
    /// 区域重采样(物化 `SIZE` 的采样窗)。
    Resample,
}

#[derive(Clone, Debug)]
pub(crate) struct Draw {
    pub blend: BlendMode,
    pub texture_id: u64,
    pub filter: FilterKind,
    pub kind: DrawKind,
}

/// 常驻表面上的一次矩形填充(RECTPAINT 族)。
#[derive(Clone, Debug)]
pub(crate) struct PaintCmd {
    pub target_id: u64,
    /// 只写 alpha(`RECTPAINT2`)。
    pub alpha_only: bool,
    /// `f32::to_bits`(与 `PipelineCache::paint_groups` 的键一致)。
    pub color: [u32; 4],
    /// 该绘制使用的 6 个顶点在 `FramePlan.vertices` 里的起点。
    pub first_vertex: u32,
}

/// 一个已规划 pass。
#[derive(Clone, Debug, Default)]
pub(crate) struct PlannedPass {
    pub target: Option<PlannedTarget>,
    pub clear: wgpu::Color,
    pub first_vertex: u32,
    pub draws: Vec<Draw>,
    /// 纹理 → 纹理区域复制(COPY 快照/RESIZE/TRIM/保留下层的填充)。
    pub blits: Vec<BlitCmd>,
    /// 表面上的矩形填充(RECTPAINT 族)。
    pub paints: Vec<PaintCmd>,
    /// 需要先清成透明的表面 id(`TargetSet`/`FramePlan::views` 解析)。
    pub clear_targets: Vec<u64>,
    /// 需要**清成指定实色**的表面(`id`, RGBA)。
    ///
    /// `RECTPAINT{RectPaint,RectPaint3}` 在「全图 + 替换写入」时语义就是
    /// 「把整层填成 SET 颜色」——用 `LoadOp::Clear(color)` 与画一个全屏
    /// quad 逐像素等价,但 clear 走硬件快速路径。立绘过渡链每帧要清 4 张
    /// 1332×3351(每张 17.8MB),全屏 quad 写法在这里是纯带宽浪费:实测
    /// `queue.submit` 被 GPU 背压拖到 0.6~1.1ms,正是 `render` 抖动的来源。
    pub clear_colors: Vec<(u64, [f32; 4])>,
    /// `true` = 保留目标现有内容(表面写入);`false` = 按 `clear` 清屏。
    pub load: bool,
}

/// 一次纹理区域复制(源/目标都是已存在的纹理 id)。
#[derive(Clone, Debug)]
pub(crate) struct BlitCmd {
    /// 产生这条复制的路径(`copy`/`resize`/`trim`/`paint`),诊断用。
    pub label: &'static str,
    pub source_id: u64,
    pub dest_id: u64,
    pub src_origin: (u32, u32),
    pub dst_origin: (u32, u32),
    pub width: u32,
    pub height: u32,
}

/// 一帧的 GPU 执行计划。
#[derive(Default)]
pub(crate) struct FramePlan {
    pub passes: Vec<PlannedPass>,
    pub vertices: Vec<Vertex>,
    /// 屏幕过渡 bind group(按 draw 索引)。
    pub transition_bind_groups: Vec<wgpu::BindGroup>,
    /// 过渡 uniform buffer(保活,执行期由 bind group 引用)。
    #[allow(dead_code)]
    pub transition_buffers: Vec<wgpu::Buffer>,
    /// 表面写入的附加 bind group(合成/滤镜/重采样/lerp)。
    pub aux_bind_groups: Vec<wgpu::BindGroup>,
    /// 表面纹理 id → view(编码期解析 `PlannedTarget::Surface` 与清屏目标)。
    pub views: std::collections::BTreeMap<u64, wgpu::TextureView>,
    /// 表面纹理 id → 纹理(编码期做区域复制)。
    pub textures: std::collections::BTreeMap<u64, wgpu::Texture>,
    /// GPU 文本任务(基面拷贝 + 字形 compute;编码期在所有 render pass 前执行)。
    pub text_jobs: Vec<crate::text_gpu::TextGpuJob>,
}

impl FramePlan {
    pub fn draw_calls(&self) -> usize {
        self.passes.iter().map(|p| p.draws.len()).sum()
    }
}

/// 规划一帧,同时产出与软后端字段一致的 [`RenderReport`]。
#[allow(clippy::too_many_arguments)]
pub(crate) struct Planner<'a> {
    pub(crate) ctx: &'a GpuContext,
    pub(crate) frame: &'a CompositorFrame,
    /// 层表索引(`LayerId` → `&Layer`),与 `frame.layers` 在同一次规划内不变。
    ///
    /// 规划阶段多处要「按 ID 找活层」。逐次 `frame.layers.iter().find(...)`
    /// 是 `op 数 × 层数` 的 `LayerId`(含 `Vec<u8>`)逐字节比较:存档界面
    /// 541~1500 层 × 数十 op,实测占 `plan` 阶段的绝大部分。
    pub(crate) layers: &'a HashMap<&'a LayerId, &'a Layer>,
    pub(crate) textures: &'a mut TextureStore,
    pub(crate) gpu: &'a mut TextureCache,
    pub(crate) pipelines: &'a mut PipelineCache,
    pub(crate) targets: &'a mut TargetSet,
    pub(crate) vertices: &'a mut Vec<Vertex>,
    pub(crate) acc: &'a mut Accum,
    /// 当前图层像素(`LayerId → Content`;命令序推进时同步更新)。
    pub(crate) contents: &'a Contents,
    /// 基面解析缓存(资产上传/快照/离屏)。
    pub(crate) bases: &'a mut BTreeMap<(LayerId, u64), Rc<TexRef>>,
    /// 表面纹理 id → view(过渡/合成取样时解析)。
    pub(crate) views: &'a BTreeMap<u64, wgpu::TextureView>,
    pub(crate) transition_bind_groups: &'a mut Vec<wgpu::BindGroup>,
    pub(crate) transition_buffers: &'a mut Vec<wgpu::Buffer>,
    pub(crate) dst_width: u32,
    pub(crate) dst_height: u32,
    /// COPY 源组的按需重绘不进入报告计数(soft 的同名路径同样回滚)。
    pub(crate) counted: bool,
    /// `YU_RENDER_TIMING` 下逐层记录几何(位置/尺寸/UV)。
    pub(crate) trace_geometry: bool,
    /// 本帧宿主外部画面(E-mote 等);`None` = 纯 CG 帧。
    pub(crate) externals: Option<&'a crate::ExternalTextures>,
}

impl Planner<'_> {
    pub(crate) fn skip(&mut self, op: &Op, reason: impl Into<String>) {
        if self.counted {
            self.acc.skip(op, reason);
        }
    }

    fn drawn(&mut self) {
        if self.counted {
            self.acc.ops_drawn += 1;
        }
    }

    /// 取证(`YU_OP_TRACE=1`):记录"这一帧到底画了哪些层"。
    /// 转场闪黑这类"op 集合相同、像素不同"的现象,只有把成功绘制的层
    /// 逐条列出来才能对比;报告里的 `ops_drawn` 只是个总数。
    fn trace_drawn(&self, op: &Op) {
        if !op_trace() {
            return;
        }
        let desc = match op {
            Op::Layer(l) => format!(
                "LY {} z={} a={} vis={} tex={} fill={:?} content={}",
                l.id.display(),
                l.z,
                l.alpha,
                u8::from(l.visible),
                match &l.texture {
                    yu_gfx::TextureRef::Asset(_) => "asset",
                    yu_gfx::TextureRef::Snapshot(_) => "snap",
                    yu_gfx::TextureRef::SolidBlack1x1 => "solid",
                    yu_gfx::TextureRef::Offscreen(_) => "offs",
                    yu_gfx::TextureRef::Movie { .. } => "movie",
                    yu_gfx::TextureRef::None => "none",
                },
                l.fill,
                self.contents
                    .get(&l.id)
                    .map(|c| format!("{}x{}@{:x}", c.width, c.height, c.tex.id))
                    .unwrap_or_else(|| "base".to_string()),
            ),
            Op::Group(g) => format!(
                "GR {} off={} z={} a={}",
                g.layer.id.display(),
                g.offscreen.display(),
                g.layer.z,
                g.layer.alpha
            ),
            Op::Transition(t) => format!(
                "TR {} z={} a={} t={} ta={} to={}",
                t.layer.id.display(),
                t.layer.z,
                t.layer.alpha,
                t.t,
                t.ta,
                t.to.is_some()
            ),
            Op::Copy(c) => format!("CP {}", c.dest.display()),
            Op::Image(i) => format!("IM {}", i.target.as_ref().map(|t| t.display()).unwrap_or_else(|| i.source.display())),
            Op::Mask(m) => format!("MK {} mask={}", m.layer.id.display(), m.mask.display()),
        };
        eprintln!(
            "[op] f={} dw={} h={} {}",
            self.frame.frame,
            self.dst_width,
            self.dst_height,
            desc
        );
    }

    pub(crate) fn plan_op(&mut self, op: &Op, out: &mut PlannedPass) -> Result<(), Diag> {
        if self.counted {
            self.acc.ops_total += 1;
        }
        // 取证(`YU_OP_TRACE=1`):用 `out.draws` 的增量判定这一 op 是否真的
        // 产出了绘制指令(被 skip 的分支不会 push)。逐帧对比绘制集合是定位
        // "同输入不同像素"类闪屏的唯一直接手段。
        let trace = op_trace();
        let draws_before = out.draws.len();
        let r = self.plan_op_inner(op, out);
        if trace && out.draws.len() > draws_before {
            self.trace_drawn(op);
        }
        r
    }

    fn plan_op_inner(&mut self, op: &Op, out: &mut PlannedPass) -> Result<(), Diag> {
        match op {
            Op::Layer(layer) => self.plan_layer(op, layer, out),
            Op::Group(group) => {
                if !group.layer.visible {
                    self.skip(op, "invisible");
                    return Ok(());
                }
                if let Some(why) = status_reason(op) {
                    self.skip(op, why);
                    return Ok(());
                }
                let Some(blend) = supported_blend(group.layer.blend) else {
                    self.skip(op, format!("blend.{}", group.layer.blend.name()));
                    return Ok(());
                };
                let Some(target) = self.targets.offscreen(&group.offscreen) else {
                    self.skip(op, "offscreen.missing");
                    return Ok(());
                };
                let (width, height) = (target.width, target.height);
                if width == 0 || height == 0 {
                    self.skip(op, "group.size.zero");
                    return Ok(());
                }
                let view = target.view.clone();
                let (x, y) = (group.layer.transform.x, group.layer.transform.y);
                let (scale_x, scale_y) = group.layer.affine_scale();
                let alpha = fixed_pipeline_alpha(group.layer.alpha) as f32;
                let filter = FilterKind::from_mode(self.frame.filter.mag);
                self.draw(
                    out,
                    blend,
                    target.id,
                    &view,
                    filter,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    alpha,
                    DrawKind::GroupQuad,
                )
            }
            Op::Transition(transition) => self.plan_transition(op, transition, out),
            Op::Mask(_) => {
                let reason = status_reason(op).unwrap_or("mask.unsupported");
                self.skip(op, reason);
                Ok(())
            }
            Op::Copy(_) => {
                let reason = status_reason(op).unwrap_or("copy.unsupported");
                self.skip(op, reason);
                Ok(())
            }
            Op::Image(_) => {
                let reason = status_reason(op).unwrap_or("imageop.unsupported");
                self.skip(op, reason);
                Ok(())
            }
        }
    }

    /// 双纹理过渡:本层纹理 + 配对 mask 的独立 pipeline。
    fn plan_transition(
        &mut self,
        op: &Op,
        transition: &yu_gfx::TransitionDraw,
        out: &mut PlannedPass,
    ) -> Result<(), Diag> {
        let layer = &transition.layer;
        if !layer.visible {
            self.skip(op, "invisible");
            return Ok(());
        }
        if let Some(why) = status_reason(op) {
            self.skip(op, why);
            return Ok(());
        }
        let Some(blend) = supported_blend(layer.blend) else {
            self.skip(op, format!("blend.{}", layer.blend.name()));
            return Ok(());
        };
        // `from`/`mask` 的当前像素:常驻内容优先(含 UV 采样窗),否则基图。
        let from = match self.transition_source(transition.from_layer.as_ref(), &transition.from) {
            Ok(value) => value,
            Err(reason) => {
                self.skip(op, reason);
                return Ok(());
            }
        };
        let mask = match &transition.to {
            Some(to) => {
                // 官方 `YS_Texture2` 取配对层**基图**(层 `+0x21c`),
                // 不是 `CGACT` 加工表面(`+0x90`)。
                let resolved = match transition.to_base.as_ref() {
                    Some(base) => self.transition_source(None, base),
                    None => match transition.to_layer.as_ref() {
                        Some(id) => self.transition_source(Some(id), to),
                        None => self.transition_source(None, to),
                    },
                };
                match resolved {
                    Ok(value) => value,
                    Err(reason) => {
                        self.skip(op, reason);
                        return Ok(());
                    }
                }
            }
            None => {
                // 配对缺失(不应到达;gfx 已在 op_for_layer 回退普通层)。
                return self.plan_layer(op, layer, out);
            }
        };
        let (width, height) = match layer.image_size() {
            Some(size) => (size.width, size.height),
            None => (from.1, from.2),
        };
        let filter = pick_filter(self.frame, from.1, from.2, width, height);
        // 官方 effect Pass1(psC):配对且 `TA>=1` 即走此路径,与 `_DXMODE`
        // 无关(`FUN_00414ba4` `0x414dfa` BeginPass(1))。`Op::Transition`
        // 只在 `TA>=1` 时生成。
        let ok = self.pipelines.ensure_psc_pipeline(self.ctx, blend)?;
        if !ok {
            self.skip(op, format!("blend.{}", layer.blend.name()));
            return Ok(());
        }
        let sa = shader_alpha(layer.alpha) as f32;
        // 内容自身的显示尺寸(`SIZE` 的浮点目标)与采样窗。
        let (draw_w, draw_h) = match self.contents.for_layer(&layer.id, &layer.texture) {
            Some(content) => match content.display {
                Some((w, h)) => (w, h),
                None => (f64::from(width), f64::from(height)),
            },
            None => (f64::from(width), f64::from(height)),
        };
        // 顶点 UV = 本层内容的采样窗;遮罩按层内 [0,1] 映射到自己的窗。
        //
        // **不能用 `clamp_uv_max`**:普通层路径 (`plan_layer`) 直接把
        // `content.uv` 交给顶点;当 `SIZE` 的显示尺寸比源纹理大 1px 时
        // (本作 SPL201: `1153x721` over `1152x720`),普通层的 uv 是
        // `1.000868/1.001389`,采样器按 ClampToEdge 把最后一列/行重复,
        // 画面是 1:1;过渡层若把 uv 钳回 `[0,1]`,同一张 1152x720 纹理会
        // 被拉伸到 1153x721,过渡结束交接给普通层的瞬间背景就跳 1px。
        // 证据(本作 `<v481-natsu>`, engine 3120/3122 逐帧):
        // 普通层 SPL201 UV=1.000868/1.001389,过渡层 `from` 1152x720 原先
        // 被钳成 [0,0,1,1];钳制导致过渡期间整幅背景被拉伸 1px。
        let (draw_uv, mask_uv) = (from.3, mask.3);
        let mask_flags = i32::from(transition.mask_transform.reverse)
            | (i32::from(transition.mask_transform.flip_h) << 1)
            | (i32::from(transition.mask_transform.flip_v) << 2);
        let uniform_values: Vec<f32> = vec![
            transition.fade as f32,
            f32::from(transition.ta),
            sa,
            mask_flags as f32,
            draw_uv[0],
            draw_uv[1],
            draw_uv[2],
            draw_uv[3],
            mask_uv[0],
            mask_uv[1],
            mask_uv[2],
            mask_uv[3],
        ];
        let uniform = wgpu::util::DeviceExt::create_buffer_init(
            &self.ctx.device,
            &wgpu::util::BufferInitDescriptor {
                label: Some("yu-backend-wgpu transition fade"),
                contents: bytemuck::cast_slice(&uniform_values),
                usage: wgpu::BufferUsages::UNIFORM,
            },
        );
        let from_texture = from.4.clone();
        let mask_texture = mask.4.clone();
        let group = self.pipelines.create_transition_bind_group(
            self.ctx,
            &from_texture,
            &mask_texture,
            filter,
            &uniform,
        )?;
        let bind_index = self.transition_bind_groups.len() as u32;
        self.transition_bind_groups.push(group);
        self.transition_buffers.push(uniform);
        let (x, y) = (layer.transform.x, layer.transform.y);
        let (scale_x, scale_y) = layer.affine_scale();
        let draw_w = draw_w * scale_x;
        let draw_h = draw_h * scale_y;
        if draw_w != 0.0 && draw_h != 0.0 {
            push_quad_uv(
                self.vertices,
                self.dst_width,
                self.dst_height,
                x,
                y,
                draw_w,
                draw_h,
                sa,
                draw_uv,
            );
            out.draws.push(Draw {
                blend,
                texture_id: from.0,
                filter,
                kind: DrawKind::TransitionPsc { bind_index },
            });
        }
        self.trace_drawn(op);
        self.drawn();
        Ok(())
    }

    fn plan_layer(&mut self, op: &Op, layer: &Layer, out: &mut PlannedPass) -> Result<(), Diag> {
        if !layer.visible {
            self.skip(op, "invisible");
            return Ok(());
        }
        if let Some(why) = status_reason(op) {
            self.skip(op, why);
            return Ok(());
        }
        if !layer.parts.is_empty() {
            self.skip(op, "gfx.parts.unsupported");
            return Ok(());
        }
        let Some(blend) = supported_blend(layer.blend) else {
            self.skip(op, format!("blend.{}", layer.blend.name()));
            return Ok(());
        };
        let explicit_size = layer.image_size();
        let (x, y) = (layer.transform.x, layer.transform.y);
        // 普通图层缩放(`FBX/FBY` ÷10000);0 维度由 `draw_uv` 跳过。
        let (scale_x, scale_y) = layer.affine_scale();
        let alpha = fixed_pipeline_alpha(layer.alpha) as f32;
        if self.trace_geometry {
            log::trace!(
                target: "yu-render",
                "[geo] f={} layer={} xy=({:.4},{:.4}) explicit_size={:?} content={} alpha={}",
                self.frame.frame,
                layer.id.display(),
                x,
                y,
                explicit_size.map(|s| (s.width, s.height)),
                self.contents
                    .get(&layer.id)
                    .map(|c| format!(
                        "{}x{} uv=[{:.3},{:.3},{:.3},{:.3}] display={:?}",
                        c.width, c.height, c.uv[0], c.uv[1], c.uv[2], c.uv[3], c.display
                    ))
                    .unwrap_or_else(|| "base".to_string()),
                alpha,
            );
        }

        // 常驻内容:直接画(采样窗用 UV;显示尺寸用 `SIZE` 的浮点目标)。
        // 只认基面仍是该层当前纹理的内容:旧快照版本仅供命令时刻读者。
        if let Some(content) = self.contents.for_layer(&layer.id, &layer.texture).cloned() {
            if content.width == 0 || content.height == 0 {
                self.skip(op, "layer.size.zero");
                return Ok(());
            }
            let (draw_w, draw_h) = match content.display {
                Some((w, h)) => (w, h),
                None => match explicit_size {
                    Some(size) => (f64::from(size.width), f64::from(size.height)),
                    None => (f64::from(content.width), f64::from(content.height)),
                },
            };
            let filter = if content.display.is_some() {
                if content.bilinear {
                    FilterKind::Linear
                } else {
                    FilterKind::Point
                }
            } else if !content.is_identity() {
                FilterKind::Point
            } else {
                pick_filter(
                    self.frame,
                    content.width,
                    content.height,
                    draw_w.round() as u32,
                    draw_h.round() as u32,
                )
            };
            let tex_id = content.tex.id;
            let view = content.tex.view.clone();
            return self.draw_uv(
                out,
                blend,
                tex_id,
                &view,
                filter,
                (x, y),
                (draw_w * scale_x, draw_h * scale_y),
                alpha,
                DrawKind::Quad,
                content.uv,
            );
        }

        // 宿主外部画面(E-mote):资产键仍是 `.psb`,像素按图层注册。
        // 官方 E-mote 层(kind==2)在 `FUN_00414ba4` 忽略自身
        // FX/FY/FBX/FBY/FRZ,按屏幕尺寸 RT 1:1 全屏绘制(宿主按
        // `FUN_004148e4` 的 `_11` 负号已把方向翻好)。
        if let Some(texture) = self
            .externals
            .and_then(|externals| externals.resolve(Some(&layer.id), &layer.texture))
        {
            let texture_id = crate::EXTERNAL_TEXTURE_BASE | texture.id;
            let view = texture.view.clone();
            let (natural_width, natural_height) = (texture.width, texture.height);
            // Official E-mote layers always carry a screen-sized player render
            // target; only then is the kind-2 identity blit applicable.
            if layer.emote
                && natural_width == self.dst_width
                && natural_height == self.dst_height
            {
                let dst_w = f64::from(self.dst_width);
                let dst_h = f64::from(self.dst_height);
                let filter = pick_filter(
                    self.frame,
                    natural_width,
                    natural_height,
                    self.dst_width,
                    self.dst_height,
                );
                return self.draw(
                    out,
                    blend,
                    texture_id,
                    &view,
                    filter,
                    0.0,
                    0.0,
                    dst_w,
                    dst_h,
                    alpha,
                    DrawKind::Quad,
                );
            }
            let width = explicit_size.map_or(natural_width, |size| size.width);
            let height = explicit_size.map_or(natural_height, |size| size.height);
            let filter = pick_filter(self.frame, natural_width, natural_height, width, height);
            return self.draw(
                out,
                blend,
                texture_id,
                &view,
                filter,
                x,
                y,
                f64::from(width) * scale_x,
                f64::from(height) * scale_y,
                alpha,
                DrawKind::Quad,
            );
        }

        if layer.emote {
            // `.psb` 层没有宿主画面 = E-mote 装载/渲染失败;资产管线解不了
            // PSB,按外部画面缺失显式跳过。
            self.skip(op, "external.missing");
            return Ok(());
        }

        match &layer.texture {
            // `YMV[FRAME]`:与快照同型 —— 显式 `CGACT[SIZE]` 存在时按图层矩形
            // 缩放绘制(官方把影片表面画进图层矩形),否则按自然尺寸。
            TextureRef::Movie { asset, frame } => {
                let gpu = &mut *self.gpu;
                let textures = &mut *self.textures;
                let resolved = gpu.ensure_movie(self.ctx, textures, asset, *frame);
                match resolved {
                    Ok(texture_id) => {
                        let texture = gpu.get(texture_id).expect("uploaded movie frame exists");
                        let (natural_width, natural_height) = (texture.width, texture.height);
                        let view = texture.view.clone();
                        let width = explicit_size.map_or(natural_width, |size| size.width);
                        let height = explicit_size.map_or(natural_height, |size| size.height);
                        let filter =
                            pick_filter(self.frame, natural_width, natural_height, width, height);
                        self.draw(
                            out,
                            blend,
                            texture_id,
                            &view,
                            filter,
                            x,
                            y,
                            f64::from(width) * scale_x,
                            f64::from(height) * scale_y,
                            alpha,
                            DrawKind::Quad,
                        )
                    }
                    Err(diag) if diag.code.starts_with("asset.") => {
                        self.skip(op, diag.code.to_string());
                        Ok(())
                    }
                    Err(diag) => Err(diag),
                }
            }
            TextureRef::Asset(key) => {
                let gpu = &mut *self.gpu;
                let textures = &mut *self.textures;
                match gpu.ensure_asset(self.ctx, textures, key) {
                    Ok(texture_id) => {
                        let texture = gpu.get(texture_id).expect("uploaded texture exists");
                        let (natural_width, natural_height) = (texture.width, texture.height);
                        let view = texture.view.clone();
                        // 显式目标尺寸(`CGACT[SIZE]`/`MOVIE` 投影矩形)⇒
                        // 按矩形缩放绘制;缺省用纹理自然尺寸。
                        let width = explicit_size.map_or(natural_width, |size| size.width);
                        let height = explicit_size.map_or(natural_height, |size| size.height);
                        let filter =
                            pick_filter(self.frame, natural_width, natural_height, width, height);
                        self.draw(
                            out,
                            blend,
                            texture_id,
                            &view,
                            filter,
                            x,
                            y,
                            f64::from(width) * scale_x,
                            f64::from(height) * scale_y,
                            alpha,
                            DrawKind::Quad,
                        )
                    }
                    Err(diag) if diag.code.starts_with("asset.") => {
                        self.skip(op, diag.code.to_string());
                        Ok(())
                    }
                    Err(diag) => Err(diag),
                }
            }
            TextureRef::SolidBlack1x1 => {
                let texture_id = self
                    .gpu
                    .ensure_solid_color(self.ctx, layer.fill.unwrap_or(SOLID_BLACK_PX))?;
                let texture = self.gpu.get(texture_id).expect("solid texture exists");
                let (natural_width, natural_height) = (texture.width, texture.height);
                let view = texture.view.clone();
                let width = explicit_size.map_or(natural_width, |size| size.width);
                let height = explicit_size.map_or(natural_height, |size| size.height);
                let filter = pick_filter(self.frame, natural_width, natural_height, width, height);
                self.draw(
                    out,
                    blend,
                    texture_id,
                    &view,
                    filter,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    alpha,
                    DrawKind::Quad,
                )
            }
            TextureRef::Offscreen(id) => {
                let Some(target) = self.targets.offscreen(id) else {
                    self.skip(op, "offscreen.missing");
                    return Ok(());
                };
                let (width, height) = (target.width, target.height);
                let view = target.view.clone();
                let filter = FilterKind::from_mode(self.frame.filter.mag);
                self.draw(
                    out,
                    blend,
                    target.id,
                    &view,
                    filter,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    alpha,
                    DrawKind::Quad,
                )
            }
            TextureRef::Snapshot(copy_id) => {
                // 零拷贝区域切片:直接用采样窗绘制(快照合成时 `contents`
                // 未必含该层,例如同帧稍后会被 `BT.END` 删除的菜单按钮)。
                if let Some(content) = self.targets.snapshot_content(*copy_id).cloned() {
                    let (draw_w, draw_h) = match explicit_size {
                        Some(size) => (f64::from(size.width), f64::from(size.height)),
                        None => (f64::from(content.width), f64::from(content.height)),
                    };
                    let view = content.tex.view.clone();
                    return self.draw_uv(
                        out,
                        blend,
                        content.tex.id,
                        &view,
                        FilterKind::Point,
                        (x, y),
                        (draw_w * scale_x, draw_h * scale_y),
                        alpha,
                        DrawKind::Quad,
                        content.uv,
                    );
                }
                let Some(target) = self.targets.snapshot(*copy_id) else {
                    self.skip(op, "snapshot.unsupported");
                    return Ok(());
                };
                let (natural_width, natural_height) = (target.width, target.height);
                let (width, height) = match explicit_size {
                    Some(size) => (size.width, size.height),
                    None => (natural_width, natural_height),
                };
                let view = target.view.clone();
                let filter = pick_filter(self.frame, natural_width, natural_height, width, height);
                self.draw(
                    out,
                    blend,
                    target.id,
                    &view,
                    filter,
                    x,
                    y,
                    f64::from(width) * scale_x,
                    f64::from(height) * scale_y,
                    alpha,
                    DrawKind::Quad,
                )
            }
            TextureRef::None => {
                self.skip(op, "texture.none");
                Ok(())
            }
        }
    }

    /// 纹理 id → view(表面先在 `FramePlan::views` 里找)。
    fn view_of(&self, id: u64) -> Option<&wgpu::TextureView> {
        self.views
            .get(&id)
            .or_else(|| view_by_id(self.gpu, self.targets, id))
    }

    /// 过渡源:常驻内容优先(返回纹理 + 采样窗 + 视图),否则按纹理引用解析。
    ///
    /// 必须直接带出 `TextureView`:常驻表面纹理可能**本帧未被写入**
    /// (稳定的立绘/背景),不在逐帧 `views` 表里;若再按 id 反查会误判
    /// `transition.mask_missing` ⇒ 整条过渡被跳过(演出淡入淡出直接消失)。
    fn transition_source(
        &mut self,
        id: Option<&LayerId>,
        fallback: &TextureRef,
    ) -> Result<(u64, u32, u32, [f32; 4], wgpu::TextureView), String> {
        if let Some(id) = id {
            // 常驻内容必须是命令时刻纹理的版本;换图后旧内容不能被当作
            // 过渡输入(否则淡出的是上一张图)。
            if let Some(content) = self.contents.for_layer(id, fallback).cloned() {
                return Ok((
                    content.tex.id,
                    content.tex.width,
                    content.tex.height,
                    content.uv,
                    content.tex.view.clone(),
                ));
            }
            return match self.layer_image(id, Some(fallback)) {
                Ok((tex_id, width, height)) => {
                    let view = self
                        .view_of(tex_id)
                        .cloned()
                        .ok_or_else(|| "transition.source_missing".to_string())?;
                    Ok((tex_id, width, height, [0.0, 0.0, 1.0, 1.0], view))
                }
                Err(reason) => Err(reason),
            };
        }
        let (tex_id, width, height) = self.image_ref(fallback)?;
        let view = self
            .view_of(tex_id)
            .cloned()
            .ok_or_else(|| "transition.source_missing".to_string())?;
        Ok((tex_id, width, height, [0.0, 0.0, 1.0, 1.0], view))
    }

    fn group_image(&self, id: &LayerId) -> Result<(u64, u32, u32), String> {
        let target = self
            .targets
            .offscreen(id)
            .ok_or_else(|| "gfx.copy.source.offscreen_missing".to_string())?;
        Ok((target.id, target.width, target.height))
    }

    /// 上一帧呈现内容作为复制源(EVID-J3-06;`COPY ID=:/W0/`)。
    ///
    /// 内容未变时复用同一 GPU 纹理,避免逐帧重传。
    /// 某层的 GPU 纹理身份 + 视图 + 像素尺寸(UV 采样用)。
    ///
    /// 与 `layer_image` 的区别:这里返回**视图**而非只有 id —— 绘制期要
    /// 直接拿它建 bind group。源可以是资产/1×1/快照/已加工结果。
    /// 层在本帧命令时刻的基图(源层被删后仍可解析像素)。
    /// 图层源的当前图像。
    ///
    /// 源层可能已被 `CGEND` 删除(`DIV-GFX-053`):此时回退到 `CopyOp` 在命令
    /// 时刻记录的 `source_texture` 重放。
    fn layer_image(
        &mut self,
        id: &LayerId,
        fallback: Option<&TextureRef>,
    ) -> Result<(u64, u32, u32), String> {
        // 命令时刻身份匹配才用常驻内容;换图后的旧内容改走纹理引用解析。
        let identity_ok = fallback.is_none_or(|base| self.contents.base_matches(id, Some(base)));
        if identity_ok {
            if let Some(content) = self.contents.get(id) {
                return Ok((content.tex.id, content.width, content.height));
            }
        }
        let layer = self.layers.get(id).copied();
        if layer.is_some_and(|layer| layer.is_group()) {
            return self.group_image(id);
        }
        // 身份不符时只用命令时刻纹理:活层此时已经是换图后的新生命周期,
        // 读它会拿到新图(过渡淡出的就不是源图了)。
        let texture = match (identity_ok, layer) {
            (true, Some(layer)) => &layer.texture,
            _ => fallback.ok_or_else(|| "gfx.copy.source.gone".to_string())?,
        };
        if matches!(texture, TextureRef::None) {
            return Err("gfx.copy.source.texture_none".to_string());
        }
        let tex = crate::plan::resolve_ref(
            self.ctx,
            self.textures,
            self.gpu,
            self.targets,
            id,
            texture,
            layer.and_then(|layer| layer.fill),
            // 过渡取样 = 直接绘制口径:空白 1×1 是黑(手册),不是像素运算
            // 看到的四零透明(见 `resolve_ref` 的 `blank` 说明)。
            SOLID_BLACK_PX,
            self.bases,
            self.externals,
        )?;
        Ok((tex.id, tex.width, tex.height))
    }

    /// 纹理引用 → `(纹理 id, 宽, 高)`。
    fn image_ref(&mut self, texture: &TextureRef) -> Result<(u64, u32, u32), String> {
        if let Some(external) = self
            .externals
            .and_then(|externals| externals.resolve(None, texture))
        {
            return Ok((
                crate::EXTERNAL_TEXTURE_BASE | external.id,
                external.width,
                external.height,
            ));
        }
        match texture {
            TextureRef::Movie { asset, frame } => {
                let gpu = &mut *self.gpu;
                let textures = &mut *self.textures;
                let id = gpu
                    .ensure_movie(self.ctx, textures, asset, *frame)
                    .map_err(|diag| diag.code.to_string())?;
                let t = gpu.get(id).expect("uploaded movie frame exists");
                Ok((id, t.width, t.height))
            }
            TextureRef::Asset(_) | TextureRef::SolidBlack1x1 => {
                let layer_like = TextureRef::SolidBlack1x1;
                let _ = layer_like;
                match texture {
                    TextureRef::Asset(key) => {
                        let gpu = &mut *self.gpu;
                        let textures = &mut *self.textures;
                        let id = gpu
                            .ensure_asset(self.ctx, textures, key)
                            .map_err(|diag| diag.code.to_string())?;
                        let t = gpu.get(id).expect("uploaded asset exists");
                        Ok((id, t.width, t.height))
                    }
                    _ => {
                        let id = self
                            .gpu
                            .ensure_solid_black(self.ctx)
                            .map_err(|diag| diag.code.to_string())?;
                        Ok((id, 1, 1))
                    }
                }
            }
            TextureRef::Offscreen(id) => self.group_image(id),
            TextureRef::Snapshot(copy_id) => {
                let target = self
                    .targets
                    .snapshot(*copy_id)
                    .ok_or_else(|| "snapshot.unsupported".to_string())?;
                Ok((target.id, target.width, target.height))
            }
            TextureRef::None => Err("texture.none".to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        out: &mut PlannedPass,
        blend: BlendMode,
        texture_id: u64,
        view: &wgpu::TextureView,
        filter: FilterKind,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        alpha: f32,
        kind: DrawKind,
    ) -> Result<(), Diag> {
        self.draw_uv(
            out,
            blend,
            texture_id,
            view,
            filter,
            (x, y),
            (width, height),
            alpha,
            kind,
            [0.0, 0.0, 1.0, 1.0],
        )
    }

    /// 同一 draw,但 UV 取子矩形。`CGACT[SIZE]` 带源区域时,整个"缩放"就是
    /// 一次带 UV 的 quad —— 不需要 CPU 重采样,也不需要中间纹理。
    #[allow(clippy::too_many_arguments)]
    fn draw_uv(
        &mut self,
        out: &mut PlannedPass,
        blend: BlendMode,
        texture_id: u64,
        view: &wgpu::TextureView,
        filter: FilterKind,
        (x, y): (f64, f64),
        (width, height): (f64, f64),
        alpha: f32,
        kind: DrawKind,
        uv: [f32; 4],
    ) -> Result<(), Diag> {
        let opaque_tex = matches!(kind, DrawKind::GroupQuad);
        if !self
            .pipelines
            .ensure_pipeline(self.ctx, blend, opaque_tex)?
        {
            // 调用方已用 `supported_blend` 过滤;走到这里说明计划器与管线
            // 能力表不一致,按环境错误上报而不是静默吞掉。
            return Err(Diag::fatal(code::TARGET, yu_log::Boundary::Platform)
                .with_detail(format!("没有为 blend {} 建立管线", blend.name())));
        }
        self.pipelines
            .ensure_bind_group(self.ctx, texture_id, view, filter)?;
        if width != 0.0 && height != 0.0 {
            push_quad_uv(
                self.vertices,
                self.dst_width,
                self.dst_height,
                x,
                y,
                width,
                height,
                alpha,
                uv,
            );
            out.draws.push(Draw {
                blend,
                texture_id,
                filter,
                kind,
            });
        }
        self.drawn();
        Ok(())
    }
}

/// 生成目标矩形的两个三角形,UV 取子矩形 `[u0, v0, u1, v1]`。
///
/// `CGACT[SIZE]` 的源区域是**闭区间像素范围** `(x0,y0)-(x1,y1)`,与 CPU
/// `scale_region` 的 `cw = x1-x0+1` 同口径,所以右下 UV 落在
/// `(x1+1)/w`;采样器中心对齐后等价于 `sx = x0 + dx*cw/dw`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn note_text_diag(acc: &mut Accum, why: String) {
    if !acc.text_diags.contains(&why) {
        acc.text_diags.push(why);
        acc.text_diags.sort();
    }
}

pub(crate) fn merge_text_stats(acc: &mut Accum, stats: TextPaintStats) {
    acc.text_draws += stats.draws;
    acc.text_glyphs += stats.glyphs;
    acc.text_missing += stats.missing;
    for why in stats.diags {
        note_text_diag(acc, why);
    }
}

pub(crate) fn group_surface_size(frame: &CompositorFrame, id: &LayerId) -> (u32, u32) {
    frame
        .layers
        .iter()
        .find(|layer| &layer.id == id)
        .and_then(|layer| layer.group_size())
        .map_or((frame.viewport.width, frame.viewport.height), |size| {
            (size.width, size.height)
        })
}

pub(crate) fn status_reason(op: &Op) -> Option<&'static str> {
    match op.status() {
        OpStatus::Executable => None,
        OpStatus::Unimplemented(why) => Some(why),
    }
}

pub(crate) fn supported_blend(mode: BlendMode) -> Option<BlendMode> {
    // 归约到官方固定管线**实际执行**的模式:分派链只比 1/2/3/5/6/7/9,
    // 4/8/10..18 没有 case(手册名仅文档)⇒ 按通常路径绘制,不丢层。
    // 见 `yu_gfx::BlendMode::engine_effective` 与 `docs/render-parity.md` §5.2。
    Some(mode.engine_effective())
}

pub(crate) fn pick_filter(
    frame: &CompositorFrame,
    source_width: u32,
    source_height: u32,
    dest_width: u32,
    dest_height: u32,
) -> FilterKind {
    let mode = if dest_width > source_width || dest_height > source_height {
        frame.filter.mag
    } else {
        frame.filter.min
    };
    FilterKind::from_mode(mode)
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

pub(crate) struct Accum {
    // 计数由 plan.rs 直接推进(与 soft 的 RenderReport 逐字段对齐)。
    pub(crate) frame: u64,
    pub(crate) viewport_width: u32,
    pub(crate) viewport_height: u32,
    pub(crate) layers: usize,
    pub(crate) active_layers: usize,
    pub(crate) visible_layers: usize,
    pub(crate) passes: usize,
    pub(crate) offscreen_passes: usize,
    pub(crate) ops_total: usize,
    pub(crate) ops_drawn: usize,
    pub(crate) skipped_ops_total: u32,
    pub(crate) skipped: BTreeMap<(&'static str, String, String), u32>,
    /// 失败图像/复制目标原始字节(回传 gfx 撤回烘焙;见 `RenderReport`).
    pub(crate) failed_targets: BTreeSet<Vec<u8>>,
    pub(crate) skipped_text: usize,
    pub(crate) text_draws: usize,
    pub(crate) text_glyphs: usize,
    pub(crate) text_missing: usize,
    pub(crate) text_diags: Vec<String>,
    pub(crate) filter_mag: &'static str,
    pub(crate) filter_min: &'static str,
    pub(crate) filter_mip: &'static str,
    pub(crate) filter_source: &'static str,
    pub(crate) color_space: &'static str,
}

impl Accum {
    pub(crate) fn new(frame: &CompositorFrame) -> Self {
        Self {
            frame: frame.frame,
            viewport_width: frame.viewport.width,
            viewport_height: frame.viewport.height,
            layers: frame.layers.len(),
            active_layers: frame
                .active_layers
                .as_ref()
                .map_or(frame.layers.len(), Vec::len),
            visible_layers: frame.layers.iter().filter(|l| l.visible).count(),
            passes: 0,
            offscreen_passes: 0,
            ops_total: 0,
            ops_drawn: 0,
            skipped_ops_total: 0,
            skipped: BTreeMap::new(),
            failed_targets: BTreeSet::new(),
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
        }
    }

    pub(crate) fn skip(&mut self, op: &Op, reason: impl Into<String>) {
        self.skipped_ops_total += 1;
        if let Some(target) = texture_target_bytes(op) {
            self.failed_targets.insert(target.to_vec());
        }
        let key = (op_kind(op), reason.into(), op_target(op));
        *self.skipped.entry(key).or_insert(0) += 1;
    }

    pub(crate) fn finish(self, missing_assets: Vec<AssetIssue>) -> RenderReport {
        debug_assert_eq!(
            self.ops_total,
            self.ops_drawn + self.skipped_ops_total as usize,
            "每个 op 必须恰好被绘制或跳过"
        );
        RenderReport {
            frame: self.frame,
            viewport_width: self.viewport_width,
            viewport_height: self.viewport_height,
            layers: self.layers,
            active_layers: self.active_layers,
            visible_layers: self.visible_layers,
            passes: self.passes,
            offscreen_passes: self.offscreen_passes,
            ops_total: self.ops_total,
            ops_drawn: self.ops_drawn,
            skipped_ops_total: self.skipped_ops_total,
            skipped: self
                .skipped
                .into_iter()
                .map(|((kind, reason, target), count)| SkippedOp {
                    kind,
                    reason,
                    target,
                    count,
                })
                .collect(),
            failed_targets: self.failed_targets.into_iter().collect(),
            missing_assets,
            skipped_text: self.skipped_text,
            text_draws: self.text_draws,
            text_glyphs: self.text_glyphs,
            text_missing: self.text_missing,
            text_diags: self.text_diags,
            filter_mag: self.filter_mag,
            filter_min: self.filter_min,
            filter_mip: self.filter_mip,
            filter_source: self.filter_source,
            color_space: self.color_space,
        }
    }
}


/// 像素内容指纹(FNV-1a over 尺寸 + RGBA)。
pub(crate) fn hash_rgba(width: u32, height: u32, rgba: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for value in [u64::from(width), u64::from(height)] {
        hash ^= value;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    for byte in rgba {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// 表面写入的产物收集器(计划期把 pass/顶点/bind group 就地登记)。
pub(crate) struct SurfaceWrites<'a> {
    pub(crate) passes: &'a mut Vec<PlannedPass>,
    pub(crate) vertices: &'a mut Vec<Vertex>,
    pub(crate) aux: &'a mut Vec<wgpu::BindGroup>,
    /// 过渡 draw 的绑定:`DrawKind::Transition*` 的 `bind_index` 指向
    /// **最终 Plan** 的这张表。按需合成组(`compose_group_content`)曾用
    /// 临时 `Vec::new()`,组内 `TRANSITION` 会把索引指向一张被丢弃的表 ⇒
    /// 渲染时越界 panic(wgpu/lib.rs:1031,2026-11-02 ERIS demo)。
    pub(crate) transition: &'a mut Vec<wgpu::BindGroup>,
    pub(crate) transition_buffers: &'a mut Vec<wgpu::Buffer>,
    pub(crate) views: &'a mut std::collections::BTreeMap<u64, wgpu::TextureView>,
    pub(crate) textures: &'a mut std::collections::BTreeMap<u64, wgpu::Texture>,
    pub(crate) keepalive: &'a mut std::collections::BTreeMap<u64, std::rc::Rc<TexRef>>,
    /// 本帧宿主外部画面(E-mote 等);嵌套组重绘沿用同一集合。
    pub(crate) externals: Option<&'a crate::ExternalTextures>,
}

impl SurfaceWrites<'_> {
    pub(crate) fn remember(&mut self, tex: &std::rc::Rc<TexRef>) {
        self.views.insert(tex.id, tex.view.clone());
        self.textures.insert(tex.id, tex.texture.clone());
        self.keepalive.insert(tex.id, tex.clone());
    }

    /// 全屏三角形成像(合成/滤镜/重采样):`bind` 已按管线布局建好。
    pub(crate) fn fullscreen(
        &mut self,
        target: &std::rc::Rc<TexRef>,
        bind: wgpu::BindGroup,
        pipeline: AuxPipeline,
    ) {
        self.remember(target);
        let index = self.aux.len() as u32;
        self.aux.push(bind);
        let mut pass = PlannedPass {
            target: Some(PlannedTarget::Surface(target.id)),
            load: true,
            ..PlannedPass::default()
        };
        pass.draws.push(Draw {
            blend: BlendMode::Normal,
            texture_id: target.id,
            filter: FilterKind::Point,
            kind: DrawKind::Aux {
                bind_index: index,
                pipeline,
            },
        });
        self.passes.push(pass);
    }
}

/// 生成目标矩形的两个三角形,UV 取子矩形 `[u0, v0, u1, v1]`。
pub(crate) fn push_quad_uv(
    vertices: &mut Vec<Vertex>,
    dst_width: u32,
    dst_height: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    alpha: f32,
    uv: [f32; 4],
) {
    // 负缩放(`FBX/FBY<0`)= 镜像:折成「左/上边界 + 正宽高」并翻转 UV。
    let (x, width, uv) = if width < 0.0 {
        (x + width, -width, [uv[2], uv[1], uv[0], uv[3]])
    } else {
        (x, width, uv)
    };
    let (y, height, uv) = if height < 0.0 {
        (y + height, -height, [uv[0], uv[3], uv[2], uv[1]])
    } else {
        (y, height, uv)
    };
    if width == 0.0 || height == 0.0 {
        return;
    }
    let target_w = f64::from(dst_width);
    let target_h = f64::from(dst_height);
    let left = 2.0 * x / target_w - 1.0;
    let right = 2.0 * (x + width) / target_w - 1.0;
    let top = 1.0 - 2.0 * y / target_h;
    let bottom = 1.0 - 2.0 * (y + height) / target_h;
    let (left, right) = (left as f32, right as f32);
    let (top, bottom) = (top as f32, bottom as f32);
    let [u0, v0, u1, v1] = uv;

    let tl = Vertex {
        position: [left, top],
        uv: [u0, v0],
        alpha,
    };
    let tr = Vertex {
        position: [right, top],
        uv: [u1, v0],
        alpha,
    };
    let bl = Vertex {
        position: [left, bottom],
        uv: [u0, v1],
        alpha,
    };
    let br = Vertex {
        position: [right, bottom],
        uv: [u1, v1],
        alpha,
    };
    vertices.extend_from_slice(&[tl, tr, bl, tr, br, bl]);
}

pub(crate) fn view_by_id<'a>(
    gpu: &'a TextureCache,
    targets: &'a TargetSet,
    id: u64,
) -> Option<&'a wgpu::TextureView> {
    if let Some(texture) = gpu.get(id) {
        return Some(&texture.view);
    }
    targets.view_by_id(id)
}

pub(crate) fn push_quad(
    vertices: &mut Vec<Vertex>,
    dst_width: u32,
    dst_height: u32,
    x: f64,
    y: f64,
    width: u32,
    height: u32,
    alpha: f32,
) {
    let target_w = f64::from(dst_width);
    let target_h = f64::from(dst_height);
    let left = 2.0 * x / target_w - 1.0;
    let right = 2.0 * (x + f64::from(width)) / target_w - 1.0;
    let top = 1.0 - 2.0 * y / target_h;
    let bottom = 1.0 - 2.0 * (y + f64::from(height)) / target_h;
    let (left, right) = (left as f32, right as f32);
    let (top, bottom) = (top as f32, bottom as f32);

    let tl = Vertex {
        position: [left, top],
        uv: [0.0, 0.0],
        alpha,
    };
    let tr = Vertex {
        position: [right, top],
        uv: [1.0, 0.0],
        alpha,
    };
    let bl = Vertex {
        position: [left, bottom],
        uv: [0.0, 1.0],
        alpha,
    };
    let br = Vertex {
        position: [right, bottom],
        uv: [1.0, 1.0],
        alpha,
    };
    vertices.extend_from_slice(&[tl, tr, bl, tr, br, bl]);
}

pub(crate) fn clear_color(clear: Clear) -> wgpu::Color {
    wgpu::Color {
        r: f64::from(clear.rgba[0]) / 255.0,
        g: f64::from(clear.rgba[1]) / 255.0,
        b: f64::from(clear.rgba[2]) / 255.0,
        a: f64::from(clear.rgba[3]) / 255.0,
    }
}

/// 存活快照的**传递闭包**(层引用 + 本帧 COPY 产出 + COPY 命令时刻的源快照
/// + 命令时刻屏幕快照内部引用的纹理)。
///
/// 最后一项是 2026-11-03 真机取证补上的:旧 CGS 屏幕快照内部还引用着它
/// 录制时刻的层快照(例如 `CGS1 → Snapshot(346)`),这些 id 不在本帧的
/// 层/COPY pass 里,却仍是**已冻结屏幕画面**的一部分。只看前两项会把它们
/// 当垃圾清掉;下一帧 CGS 层重新可见时 `apply_copy` 只能拿当前场景重算
/// 旧 copy,于是淡出幕布里闪出「当前场景并不存在」的立绘/旧画面。
///
/// 闭包只沿 `frame.screen_snapshots` 展开;gfx 已用同一套不动点把不可达的
/// 屏幕快照/复制项裁掉,所以这里不会把长会话里的死快照全部钉住。
pub(crate) fn live_snapshots(
    frame: &CompositorFrame,
    materialized: &BTreeSet<CopyId>,
) -> BTreeSet<CopyId> {
    let mut live = BTreeSet::new();
    for layer in &frame.layers {
        if let TextureRef::Snapshot(id) = &layer.texture {
            live.insert(*id);
        }
    }
    // `CopyId → 它引用的源快照` 边表:每帧建一次,后续不动点只走边。
    // 旧实现在 pending 每弹一个 id 就把全部 pass/op 重扫一遍 ——
    // 快照多时是 `|pending| × |ops|`,存档/菜单反复打开会线性变慢。
    let mut copy_sources: rustc_hash::FxHashMap<CopyId, Vec<CopyId>> =
        rustc_hash::FxHashMap::default();
    for pass in &frame.passes {
        for op in &pass.ops {
            let Op::Copy(copy) = op else { continue };
            live.insert(copy.id);
            if let Some(TextureRef::Snapshot(id)) = &copy.source_texture {
                live.insert(*id);
                copy_sources.entry(copy.id).or_default().push(*id);
            }
        }
    }
    // 最终屏幕快照纹理必须一直存活到 gfx 契约释放它:CGS 栈层可能在很多帧
    // 之后才恢复引用(读档→菜单的 CGS1/CGS2)。内部复制链可以在物化后释放,
    // 但最终那张屏幕纹理不能丢,否则栈恢复时只能拿当前场景重算。
    for id in frame.screen_snapshots.keys() {
        live.insert(*id);
    }
    let mut pending: Vec<CopyId> = live.iter().copied().collect();
    while let Some(id) = pending.pop() {
        // 屏幕快照内部引用的快照纹理(含嵌套屏幕快照),整链保活。
        //
        // **已物化**的屏幕快照跳过展开:它的最终屏幕纹理已经冻结,内部
        // 复制链不再服务显示;继续展开会让每开一次存档/菜单就多钉住约
        // 29 个历史复制,`pin_snap_tex`/`copy_emit` 随次数单调上涨。
        if !materialized.contains(&id) {
            if let Some(snapshot) = frame.screen_snapshots.get(&id) {
                for texture in &snapshot.snapshot_textures {
                    if live.insert(*texture) {
                        pending.push(*texture);
                    }
                }
            }
        }
        // COPY 命令时刻源快照链(中间层被 CGEND 后仍由 source_texture 引用)。
        if let Some(sources) = copy_sources.get(&id) {
            for src in sources {
                if live.insert(*src) {
                    pending.push(*src);
                }
            }
        }
    }
    live
}
