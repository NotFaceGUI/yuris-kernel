//! 呈现规划:从命令时刻表面存储(`SurfaceStore`)上传层表面并按层树投影。
//!
//! 不再重放 COPY/IMAGE/TEXT 命令,也不冻结快照/前缀:所有像素动作已在
//! 命令处理体内完成;呈现只做可见层/组/过渡的 GPU 合成。

use std::collections::BTreeMap;
use std::rc::Rc;

use rustc_hash::{FxHashMap, FxHashSet};
use yu_gfx::{Clear, CompositorFrame, Layer, LayerId, Op, TextureRef};
use yu_log::Diag;
use yu_render_core::surface_store::SurfaceStore;
use yu_render_core::{RenderPhases, RenderReport, Texture, TextureStore, SOLID_BLACK_PX};

use crate::device::GpuContext;
use crate::passes::{
    clear_color, group_surface_size, Accum, PlannedPass, PlannedTarget, Planner,
};
use crate::pipelines::PipelineCache;
use crate::surfaces::{Content, Contents, TexRef};
use crate::textures::{TargetSet, TextureCache, Vertex};

/// 持久 GPU 层表面条目:版本 + 命令时刻基面(用于判定是否需要重传/重建内容)。
#[derive(Clone)]
pub(crate) struct UploadedSurface {
    pub version: u64,
    pub tex: Rc<TexRef>,
    pub base: TextureRef,
}

#[allow(clippy::too_many_arguments)]
fn upload_layer(
    ctx: &GpuContext,
    gpu: &mut TextureCache,
    pipelines: &mut PipelineCache,
    layer: &Layer,
    version: u64,
    pixels: &Texture,
    meta_blank: bool,
    surface_uploads: &mut FxHashMap<LayerId, UploadedSurface>,
    contents: &mut Contents,
) -> Result<(u64, u64), Diag> {
    let blank = meta_blank && matches!(layer.texture, TextureRef::SolidBlack1x1);
    if let Some(cached) = surface_uploads.get(&layer.id) {
        if cached.version == version && cached.base == layer.texture {
            contents.set_base(&layer.id, layer.texture.clone());
            return Ok((0, 0));
        }
    }
    let (tex_id, width, height, uploaded_bytes) = if blank {
        // 未加工空白面直接绘制按手册黑;像素运算仍读存储透明灰。
        let solid = gpu.ensure_solid_color(ctx, layer.fill.unwrap_or(SOLID_BLACK_PX))?;
        let t = gpu.get(solid).expect("solid texture exists");
        (solid, t.width, t.height, 0u64)
    } else {
        let id = gpu.upload(
            ctx,
            pixels.width,
            pixels.height,
            &pixels.rgba,
            "layer surface",
        )?;
        (id, pixels.width, pixels.height, pixels.rgba.len() as u64)
    };
    let gpu_tex = gpu.get(tex_id).expect("uploaded layer surface exists");
    let tex_ref = Rc::new(TexRef {
        id: tex_id,
        width,
        height,
        texture: gpu_tex.texture.clone(),
        view: gpu_tex.view.clone(),
    });
    if let Some(old) = surface_uploads.insert(
        layer.id.clone(),
        UploadedSurface {
            version,
            tex: Rc::clone(&tex_ref),
            base: layer.texture.clone(),
        },
    ) {
        if old.tex.id != tex_id {
            gpu.remove(old.tex.id, pipelines);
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
            hash: version,
        },
    );
    contents.set_base(&layer.id, layer.texture.clone());
    Ok((if blank { 0 } else { 1 }, uploaded_bytes))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_surfaces(
    ctx: &GpuContext,
    frame: &CompositorFrame,
    surface_store: Option<&mut SurfaceStore>,
    surface_uploads: &mut FxHashMap<LayerId, UploadedSurface>,
    contents: &mut Contents,
    textures: &mut TextureStore,
    gpu: &mut TextureCache,
    pipelines: &mut PipelineCache,
    targets: &mut TargetSet,
    surfaces: &mut crate::surfaces::LayerSurfaces,
    force_bilinear_scale: bool,
    tuning: yu_render_core::RenderTuning,
    externals: Option<&crate::ExternalTextures>,
    // 桌面直出:screen pass 写入宿主目标,不创建内部 screen texture。
    skip_screen_target: bool,
) -> Result<(crate::passes::FramePlan, RenderReport, RenderPhases), Diag> {
    let started = std::time::Instant::now();
    surfaces.begin_frame(frame.frame);
    let timing = tuning.render_timing;
    let trace_geometry = tuning.render_trace_geometry;

    let live_ids: FxHashSet<&LayerId> = frame.layers.iter().map(|layer| &layer.id).collect();
    // 只上传本帧 pass/op 实际引用的层(含过渡源/掩码层);隐藏/未引用层
    // 不参与 GPU 同步,避免 500–1000 层场景每帧全量扫描。
    let mut referenced_ids: FxHashSet<&LayerId> = FxHashSet::default();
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

    let layer_index: std::collections::HashMap<&LayerId, &Layer> = frame
        .active_layers
        .as_deref()
        .unwrap_or(frame.layers.as_slice())
        .iter()
        .map(|layer| (&layer.id, layer.as_ref()))
        .collect();

    // 1. 增量同步图层表面 → GPU 纹理:只处理脏层 + 未缓存的引用层。
    let mut live_upload_ids: FxHashSet<LayerId> = FxHashSet::default();
    let mut layer_uploads = 0u64;
    let mut layer_upload_bytes = 0u64;
    if let Some(store) = surface_store {
        let dirty_ids = store.take_dirty_layers();
        for id in dirty_ids {
            if !referenced_ids.contains(&id) {
                // 本帧未引用:保留脏标记,等首次被引用时再上传。
                store.mark_dirty(id);
                continue;
            }
            let Some(layer) = layer_index.get(&id).copied() else {
                continue;
            };
            if layer.is_group()
                || layer.emote
                || matches!(layer.texture, TextureRef::Movie { .. })
            {
                continue;
            }
            let Some((version, pixels, meta)) = store.pixels_by_id(&id) else {
                continue;
            };
            live_upload_ids.insert(id.clone());
            let (u, b) = upload_layer(
                ctx,
                gpu,
                pipelines,
                layer,
                version.0,
                &pixels,
                meta.blank,
                surface_uploads,
                contents,
            )?;
            layer_uploads += u;
            layer_upload_bytes += b;
        }
        for id in referenced_ids.iter().copied() {
            if live_upload_ids.contains(id) {
                continue;
            }
            let Some(layer) = layer_index.get(id).copied() else {
                continue;
            };
            if layer.is_group()
                || layer.emote
                || matches!(layer.texture, TextureRef::Movie { .. })
            {
                continue;
            }
            if let Some(cached) = surface_uploads.get(id) {
                if cached.base == layer.texture && contents.get(id).is_some() {
                    contents.set_base(id, layer.texture.clone());
                    live_upload_ids.insert(id.clone());
                    continue;
                }
            }
            let Some((version, pixels, meta)) = store.pixels_by_id(id) else {
                continue;
            };
            live_upload_ids.insert(id.clone());
            let (u, b) = upload_layer(
                ctx,
                gpu,
                pipelines,
                layer,
                version.0,
                &pixels,
                meta.blank,
                surface_uploads,
                contents,
            )?;
            layer_uploads += u;
            layer_upload_bytes += b;
        }
    }
    // 清掉本帧不再有表面的旧上传(显存回收)。
    let stale: Vec<LayerId> = surface_uploads
        .keys()
        .filter(|id| !live_upload_ids.contains(*id))
        .cloned()
        .collect();
    for id in stale {
        if let Some(old) = surface_uploads.remove(&id) {
            gpu.remove(old.tex.id, pipelines);
        }
        contents.remove(&id);
    }

    // 2. 组/屏幕 pass 规划(与旧呈现同一条 Planner;层内容来自表面存储)。
    let mut acc = Accum::new(frame);
    let mut vertices: Vec<Vertex> = Vec::new();
    let mut planned_passes: Vec<PlannedPass> = Vec::new();
    let mut transition_bind_groups: Vec<wgpu::BindGroup> = Vec::new();
    let mut transition_buffers: Vec<wgpu::Buffer> = Vec::new();
    let mut bases: BTreeMap<(LayerId, u64), Rc<TexRef>> = BTreeMap::new();
    let mut group_content_hash = 1u64;

    let mut live_offscreen: std::collections::BTreeSet<LayerId> =
        std::collections::BTreeSet::new();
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
                contents: &*contents,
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
        if !skip_screen_target {
            targets.ensure_screen(ctx, width, height, pipelines)?;
        }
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
                contents: &*contents,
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
        if !skip_screen_target {
            targets.ensure_screen(ctx, width, height, pipelines)?;
        }
        planned_passes.push(PlannedPass {
            target: Some(PlannedTarget::Screen),
            clear: clear_color(frame.clear),
            first_vertex: vertices.len() as u32,
            ..PlannedPass::default()
        });
    }

    targets.prune_composites(&live_ids, pipelines);
    targets.prune_offscreen(&live_offscreen, pipelines);
    let stale_contents: Vec<LayerId> = contents
        .keys()
        .filter(|id| !live_upload_ids.contains(*id) && !live_offscreen.contains(*id))
        .cloned()
        .collect();
    for id in stale_contents {
        contents.remove(&id);
    }
    let live_layer_bytes: usize = surface_uploads
        .values()
        .map(|entry| entry.tex.bytes())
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
