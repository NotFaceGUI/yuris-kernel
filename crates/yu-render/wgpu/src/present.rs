//! 呈现规划:从命令时刻表面存储(`SurfaceStore`)上传层表面并按层树投影。
//!
//! 不再重放 COPY/IMAGE/TEXT 命令,也不冻结快照/前缀:所有像素动作已在
//! 命令处理体内完成;呈现只做可见层/组/过渡的 GPU 合成。

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use yu_gfx::{Clear, CompositorFrame, LayerId, Op, TextureRef};
use yu_log::Diag;
use yu_render_core::surface_store::SurfaceStore;
use yu_render_core::{RenderPhases, RenderReport, TextureStore, SOLID_BLACK_PX};

use crate::device::GpuContext;
use crate::passes::{
    clear_color, group_surface_size, Accum, PlannedPass, PlannedTarget, Planner,
};
use crate::pipelines::PipelineCache;
use crate::surfaces::{Content, Contents, TexRef};
use crate::textures::{TargetSet, TextureCache, Vertex};

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_surfaces(
    ctx: &GpuContext,
    frame: &CompositorFrame,
    surface_store: Option<&SurfaceStore>,
    surface_uploads: &mut BTreeMap<LayerId, (u64, Rc<TexRef>)>,
    textures: &mut TextureStore,
    gpu: &mut TextureCache,
    pipelines: &mut PipelineCache,
    targets: &mut TargetSet,
    surfaces: &mut crate::surfaces::LayerSurfaces,
    force_bilinear_scale: bool,
    tuning: yu_render_core::RenderTuning,
    externals: Option<&crate::ExternalTextures>,
) -> Result<(crate::passes::FramePlan, RenderReport, RenderPhases), Diag> {
    let started = std::time::Instant::now();
    surfaces.begin_frame(frame.frame);
    let timing = tuning.render_timing;
    let trace_geometry = tuning.render_trace_geometry;

    let live_ids: rustc_hash::FxHashSet<&LayerId> =
        frame.layers.iter().map(|layer| &layer.id).collect();
    // 只上传本帧 pass/op 实际引用的层(含过渡源/掩码层;`active_layers`
    // 若是手工构造帧则可能为全量,这里按 op 引用精确收敛)。隐藏/未引用层
    // 不参与 GPU 同步与上传,避免 500–1000 层场景每帧整面重传。
    let mut referenced_ids: rustc_hash::FxHashSet<&LayerId> =
        rustc_hash::FxHashSet::default();
    for pass in &frame.passes {
        for op in &pass.ops {
            match op {
                Op::Layer(layer) => {
                    referenced_ids.insert(&layer.id);
                }
                Op::Group(group) => {
                    referenced_ids.insert(&group.layer.id);
                }
                Op::Transition(transition) => {
                    referenced_ids.insert(&transition.layer.id);
                    if let Some(id) = &transition.from_layer {
                        referenced_ids.insert(id);
                    }
                    if let Some(id) = &transition.to_layer {
                        referenced_ids.insert(id);
                    }
                }
            }
        }
    }

    // 1. 同步图层表面 → GPU 纹理(按 `(layer, version)` 缓存;版本变才重传)。
    let mut contents = Contents::new();
    let mut live_upload_ids: BTreeSet<LayerId> = BTreeSet::new();
    let mut layer_uploads = 0u64;
    let mut layer_upload_bytes = 0u64;
    if let Some(store) = surface_store {
        for layer in &frame.layers {
            if layer.is_group()
                || layer.emote
                || matches!(layer.texture, TextureRef::Movie { .. })
            {
                continue;
            }
            if !referenced_ids.contains(&layer.id) {
                continue;
            }
            let Some((version, pixels, meta)) = store.pixels_by_id(&layer.id) else {
                continue;
            };
            live_upload_ids.insert(layer.id.clone());
            let blank = meta.blank && matches!(layer.texture, TextureRef::SolidBlack1x1);
            let same = surface_uploads
                .get(&layer.id)
                .is_some_and(|(cached, _)| *cached == version.0);
            if !same {
                let (tex_id, width, height) = if blank {
                    // 未加工空白面直接绘制按手册黑;像素运算仍读存储透明灰。
                    let solid = gpu.ensure_solid_color(ctx, layer.fill.unwrap_or(SOLID_BLACK_PX))?;
                    let t = gpu.get(solid).expect("solid texture exists");
                    (solid, t.width, t.height)
                } else {
                    let id = gpu.upload(
                        ctx,
                        pixels.width,
                        pixels.height,
                        &pixels.rgba,
                        "layer surface",
                    )?;
                    layer_uploads += 1;
                    layer_upload_bytes += pixels.rgba.len() as u64;
                    (id, pixels.width, pixels.height)
                };
                let gpu_tex = gpu.get(tex_id).expect("uploaded layer surface exists");
                let tex_ref = Rc::new(TexRef {
                    id: tex_id,
                    width,
                    height,
                    texture: gpu_tex.texture.clone(),
                    view: gpu_tex.view.clone(),
                });
                if let Some((_, old)) =
                    surface_uploads.insert(layer.id.clone(), (version.0, Rc::clone(&tex_ref)))
                {
                    if old.id != tex_id {
                        gpu.remove(old.id, pipelines);
                    }
                }
                contents.insert(
                    layer.id.clone(),
                    Content {
                        tex: tex_ref,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        width,
                        height,
                        bilinear: false,
                        display: None,
                        hash: version.0,
                    },
                );
            } else if let Some((_, tex_ref)) = surface_uploads.get(&layer.id) {
                let width = tex_ref.width;
                let height = tex_ref.height;
                contents.insert(
                    layer.id.clone(),
                    Content {
                        tex: Rc::clone(tex_ref),
                        uv: [0.0, 0.0, 1.0, 1.0],
                        width,
                        height,
                        bilinear: false,
                        display: None,
                        hash: version.0,
                    },
                );
            }
            contents.set_base(&layer.id, layer.texture.clone());
        }
    }
    // 清掉本帧不再有表面的旧上传(显存回收)。
    let stale: Vec<LayerId> = surface_uploads
        .keys()
        .filter(|id| !live_upload_ids.contains(*id))
        .cloned()
        .collect();
    for id in stale {
        if let Some((_, old)) = surface_uploads.remove(&id) {
            gpu.remove(old.id, pipelines);
        }
    }

    let layer_index: std::collections::HashMap<&LayerId, &yu_gfx::Layer> = frame
        .active_layers
        .as_deref()
        .unwrap_or(frame.layers.as_slice())
        .iter()
        .map(|layer| (&layer.id, layer.as_ref()))
        .collect();

    // 2. 组/屏幕 pass 规划(与旧呈现同一条 Planner;层内容来自表面存储)。
    let mut acc = Accum::new(frame);
    let mut vertices: Vec<Vertex> = Vec::new();
    let mut planned_passes: Vec<PlannedPass> = Vec::new();
    let mut transition_bind_groups: Vec<wgpu::BindGroup> = Vec::new();
    let mut transition_buffers: Vec<wgpu::Buffer> = Vec::new();
    let mut bases: BTreeMap<(LayerId, u64), Rc<TexRef>> = BTreeMap::new();
    let mut group_content_hash = 1u64;

    let mut live_offscreen: BTreeSet<LayerId> = BTreeSet::new();
    for pass in &frame.passes {
        let yu_gfx::PassTarget::Offscreen(id) = &pass.target else {
            continue;
        };
        live_offscreen.insert(id.clone());
        acc.passes += 1;
        let (width, height) = group_surface_size(frame, id);
        if width == 0 || height == 0 {
            for op in &pass.ops {
                acc.ops_total += 1;
                acc.skip(op, "group.size.zero");
            }
            continue;
        }
        targets.ensure_offscreen(ctx, id, width, height, pipelines)?;
        let mut planned = PlannedPass {
            target: Some(PlannedTarget::Offscreen(id.clone())),
            clear: clear_color(pass.clear.unwrap_or(Clear::explicit([0, 0, 0, 0]))),
            first_vertex: vertices.len() as u32,
            ..PlannedPass::default()
        };
        {
            let mut planner = Planner {
                ctx,
                frame,
                layers: &layer_index,
                textures,
                gpu,
                pipelines,
                targets,
                vertices: &mut vertices,
                acc: &mut acc,
                contents: &contents,
                bases: &mut bases,
                transition_bind_groups: &mut transition_bind_groups,
                transition_buffers: &mut transition_buffers,
                dst_width: width,
                dst_height: height,
                counted: true,
                trace_geometry,
                externals,
            };
            for op in &pass.ops {
                planner.plan_op(op, &mut planned)?;
            }
        }
        planned_passes.push(planned);
        acc.offscreen_passes += 1;
        if let Some(target) = targets.offscreen(id) {
            let tex_ref = Rc::new(TexRef::from_target(target));
            let width = tex_ref.width;
            let height = tex_ref.height;
            contents.insert(
                id.clone(),
                Content {
                    tex: Rc::clone(&tex_ref),
                    uv: [0.0, 0.0, 1.0, 1.0],
                    width,
                    height,
                    bilinear: false,
                    display: None,
                    hash: group_content_hash,
                },
            );
            group_content_hash = group_content_hash.wrapping_add(1);
            contents.set_base(id, TextureRef::Offscreen(id.clone()));
        }
    }
    let mut screen_planned = false;
    for pass in &frame.passes {
        if !matches!(pass.target, yu_gfx::PassTarget::Screen) {
            continue;
        }
        acc.passes += 1;
        let (width, height) = (frame.viewport.width, frame.viewport.height);
        targets.ensure_screen(ctx, width, height, pipelines)?;
        let mut planned = PlannedPass {
            target: Some(PlannedTarget::Screen),
            clear: clear_color(frame.clear),
            first_vertex: vertices.len() as u32,
            ..PlannedPass::default()
        };
        {
            let mut planner = Planner {
                ctx,
                frame,
                layers: &layer_index,
                textures,
                gpu,
                pipelines,
                targets,
                vertices: &mut vertices,
                acc: &mut acc,
                contents: &contents,
                bases: &mut bases,
                transition_bind_groups: &mut transition_bind_groups,
                transition_buffers: &mut transition_buffers,
                dst_width: width,
                dst_height: height,
                counted: true,
                trace_geometry,
                externals,
            };
            for op in &pass.ops {
                planner.plan_op(op, &mut planned)?;
            }
        }
        planned_passes.push(planned);
        screen_planned = true;
    }
    if !screen_planned {
        let (width, height) = (frame.viewport.width, frame.viewport.height);
        targets.ensure_screen(ctx, width, height, pipelines)?;
        planned_passes.push(PlannedPass {
            target: Some(PlannedTarget::Screen),
            clear: clear_color(frame.clear),
            first_vertex: vertices.len() as u32,
            ..PlannedPass::default()
        });
    }

    targets.prune_composites(&live_ids, pipelines);
    targets.prune_offscreen(&live_offscreen, pipelines);
    let live_layer_bytes: usize = surface_uploads
        .values()
        .map(|(_, tex)| tex.bytes())
        .sum();
    surfaces.end_frame(surface_uploads.len(), live_layer_bytes);

    let missing_assets = textures.issues();
    let total = started.elapsed();
    let stats = surfaces.stats();
    let report = acc.finish(missing_assets);
    let phases = RenderPhases {
        plan_us: total.as_micros() as u64,
        rest_us: total.as_micros() as u64,
        surface_passes: stats.surface_passes,
        layer_uploads,
        layer_upload_bytes,
        ..RenderPhases::default()
    };
    if timing {
        log::trace!(
            target: "yu-render",
            "[rt] frame={} plan={:.2}ms passes={} ops={}/{}",
            frame.frame,
            total.as_secs_f64() * 1e3,
            report.passes,
            report.ops_drawn,
            report.ops_total,
        );
    }
    let _ = force_bilinear_scale;
    Ok((
        crate::passes::FramePlan {
            passes: planned_passes,
            vertices,
            transition_bind_groups,
            transition_buffers,
        },
        report,
        phases,
    ))
}
