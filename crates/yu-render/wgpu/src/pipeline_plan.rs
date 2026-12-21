//! 设备无关管线计划(`PipelinePlan`)。
//!
//! 本模块只描述**意图**(布局、着色器、变体矩阵、常量、混合/写掩码),
//! 不持有任何 `wgpu::Device`/`RenderPipeline` 对象。当前渲染器从
//! `PipelineCache` 的创建矩阵抽取同一份清单;离线工具用 naga 对
//! SPIR-V/GLSL/HLSL/MSL 做无 GPU 校验;Switch 端口在构建期用同一份清单
//! 产出 DKSH + manifest(计划见 `docs/tasks/phase5-switch-platform-plan.md`)。
//!
//! 注意:本清单冻结当前**已稳定**的 shader 集,不改变渲染行为。后续若
//! 新增/删除管线,必须同步本文件与 `PipelineCache`,并更新计划哈希。

use std::collections::BTreeMap;

use sha2::{Digest, Sha256};
use yu_gfx::BlendMode;

pub const PLAN_SCHEMA_VERSION: u32 = 1;
pub const TARGET_FORMAT: &str = "Rgba8Unorm";
/// `Vertex` 的字节跨度(`position: [f32;2] + uv: [f32;2] + alpha: f32`)。
pub const VERTEX_STRIDE: u32 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct PipelinePlan {
    pub schema_version: u32,
    pub target_format: String,
    pub bind_group_layouts: Vec<BindGroupLayoutSpec>,
    pub pipeline_layouts: Vec<PipelineLayoutSpec>,
    pub shaders: Vec<ShaderSpec>,
    pub variants: Vec<PipelineVariantSpec>,
    pub compute_pipelines: Vec<ComputePipelineSpec>,
    /// 计划内容哈希(SHA-256,小写十六进制;由除本字段外的内容决定)。
    pub plan_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindGroupLayoutSpec {
    pub name: String,
    pub entries: Vec<BindingLayoutSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BindingLayoutSpec {
    pub binding: u32,
    pub visibility: Vec<String>,
    pub kind: BindingKindSpec,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingKindSpec {
    Texture {
        sample_type: String,
        filterable: bool,
        view_dimension: String,
        multisampled: bool,
    },
    Sampler {
        binding_type: String,
    },
    UniformBuffer {
        has_dynamic_offset: bool,
        min_binding_size: Option<u64>,
    },
    StorageBuffer {
        read_only: bool,
        has_dynamic_offset: bool,
        min_binding_size: Option<u64>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineLayoutSpec {
    pub name: String,
    pub groups: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShaderSpec {
    pub name: String,
    pub wgsl: String,
    pub wgsl_sha256: String,
    pub entry_points: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VertexAttributeSpec {
    pub shader_location: u32,
    pub format: String,
    pub offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VertexBufferSpec {
    pub array_stride: u32,
    pub step_mode: String,
    pub attributes: Vec<VertexAttributeSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlendComponentSpec {
    pub src_factor: String,
    pub dst_factor: String,
    pub operation: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlendStateSpec {
    pub color: BlendComponentSpec,
    pub alpha: BlendComponentSpec,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PipelineVariantSpec {
    pub label: String,
    pub shader: String,
    pub vertex_entry: String,
    pub fragment_entry: String,
    pub layout: String,
    pub vertex_buffers: Vec<VertexBufferSpec>,
    pub primitive: String,
    pub blend: Option<BlendStateSpec>,
    pub write_mask: Vec<String>,
    /// 管线 override 常量名 → 数值(按名字排序)。
    pub constants: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ComputePipelineSpec {
    pub label: String,
    pub shader: String,
    pub entry_point: String,
    pub layout: String,
    pub constants: BTreeMap<String, f64>,
}

/// 离线校验摘要(供 CLI 输出;不包含设备/驱动信息)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanValidationSummary {
    pub schema_version: u32,
    pub plan_hash: String,
    pub shaders: usize,
    pub variants: usize,
    pub compute_pipelines: usize,
    pub backends: Vec<String>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn texture_entry(
    binding: u32,
    filterable: bool,
    sample_type: &str,
    view_dimension: &str,
) -> BindingLayoutSpec {
    BindingLayoutSpec {
        binding,
        visibility: vec!["fragment".to_string()],
        kind: BindingKindSpec::Texture {
            sample_type: sample_type.to_string(),
            filterable,
            view_dimension: view_dimension.to_string(),
            multisampled: false,
        },
    }
}

fn sampler_entry(binding: u32, binding_type: &str) -> BindingLayoutSpec {
    BindingLayoutSpec {
        binding,
        visibility: vec!["fragment".to_string()],
        kind: BindingKindSpec::Sampler {
            binding_type: binding_type.to_string(),
        },
    }
}

fn uniform_entry(binding: u32) -> BindingLayoutSpec {
    BindingLayoutSpec {
        binding,
        visibility: vec!["fragment".to_string()],
        kind: BindingKindSpec::UniformBuffer {
            has_dynamic_offset: false,
            min_binding_size: None,
        },
    }
}

fn binding_group(name: &str, entries: Vec<BindingLayoutSpec>) -> BindGroupLayoutSpec {
    BindGroupLayoutSpec {
        name: name.to_string(),
        entries,
    }
}

fn pipeline_layout(name: &str, group: &str) -> PipelineLayoutSpec {
    PipelineLayoutSpec {
        name: name.to_string(),
        groups: vec![group.to_string()],
    }
}

fn shader_spec(name: &str, wgsl: &str, entry_points: &[&str]) -> ShaderSpec {
    ShaderSpec {
        name: name.to_string(),
        wgsl: wgsl.to_string(),
        wgsl_sha256: sha256_hex(wgsl.as_bytes()),
        entry_points: entry_points.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn vertex_buffer() -> Vec<VertexBufferSpec> {
    vec![VertexBufferSpec {
        array_stride: VERTEX_STRIDE,
        step_mode: "vertex".to_string(),
        attributes: vec![
            VertexAttributeSpec {
                shader_location: 0,
                format: "float32x2".to_string(),
                offset: 0,
            },
            VertexAttributeSpec {
                shader_location: 1,
                format: "float32x2".to_string(),
                offset: 8,
            },
            VertexAttributeSpec {
                shader_location: 2,
                format: "float32".to_string(),
                offset: 16,
            },
        ],
    }]
}

fn factor_name(factor: wgpu::BlendFactor) -> String {
    use wgpu::BlendFactor as F;
    let name = match factor {
        F::Zero => "zero",
        F::One => "one",
        F::Src => "src",
        F::OneMinusSrc => "one_minus_src",
        F::SrcAlpha => "src_alpha",
        F::OneMinusSrcAlpha => "one_minus_src_alpha",
        F::Dst => "dst",
        F::OneMinusDst => "one_minus_dst",
        F::DstAlpha => "dst_alpha",
        F::OneMinusDstAlpha => "one_minus_dst_alpha",
        F::SrcAlphaSaturated => "src_alpha_saturated",
        F::Constant => "constant",
        F::OneMinusConstant => "one_minus_constant",
        _ => "other",
    };
    name.to_string()
}

fn operation_name(operation: wgpu::BlendOperation) -> String {
    use wgpu::BlendOperation as O;
    let name = match operation {
        O::Add => "add",
        O::Subtract => "subtract",
        O::ReverseSubtract => "reverse_subtract",
        O::Min => "min",
        O::Max => "max",
    };
    name.to_string()
}

fn component_spec(component: wgpu::BlendComponent) -> BlendComponentSpec {
    BlendComponentSpec {
        src_factor: factor_name(component.src_factor),
        dst_factor: factor_name(component.dst_factor),
        operation: operation_name(component.operation),
    }
}

fn blend_spec(blend: wgpu::BlendState) -> BlendStateSpec {
    BlendStateSpec {
        color: component_spec(blend.color),
        alpha: component_spec(blend.alpha),
    }
}

fn write_mask_spec(mask: wgpu::ColorWrites) -> Vec<String> {
    let mut out = Vec::new();
    if mask.contains(wgpu::ColorWrites::RED) {
        out.push("red".to_string());
    }
    if mask.contains(wgpu::ColorWrites::GREEN) {
        out.push("green".to_string());
    }
    if mask.contains(wgpu::ColorWrites::BLUE) {
        out.push("blue".to_string());
    }
    if mask.contains(wgpu::ColorWrites::ALPHA) {
        out.push("alpha".to_string());
    }
    out
}

fn constants(pairs: &[(&str, f64)]) -> BTreeMap<String, f64> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), *value))
        .collect()
}

fn variant(
    label: String,
    shader: &str,
    layout: &str,
    buffers: Vec<VertexBufferSpec>,
    blend: Option<wgpu::BlendState>,
    mask: wgpu::ColorWrites,
    constant_pairs: &[(&str, f64)],
) -> PipelineVariantSpec {
    PipelineVariantSpec {
        label,
        shader: shader.to_string(),
        vertex_entry: "vs_main".to_string(),
        fragment_entry: "fs_main".to_string(),
        layout: layout.to_string(),
        vertex_buffers: buffers,
        primitive: "triangle_list".to_string(),
        blend: blend.map(blend_spec),
        write_mask: write_mask_spec(mask),
        constants: constants(constant_pairs),
    }
}

/// 当前渲染器的完整管线计划。
///
/// 变体枚举与 `PipelineCache::ensure_*` 的创建条件一一对应:quad 的
/// 8 种固定管线混合 × `OPAQUE_TEX`、psC/psD 的 8 种混合、缩放 2 种、
/// paint 2 种、以及 lerp/merge/composite/transform/resample/anchored
/// transition 各 1 种。
#[must_use]
pub fn current_plan() -> PipelinePlan {
    let shaders = vec![
        shader_spec("quad", crate::shaders::QUAD, &["vs_main", "fs_main"]),
        shader_spec(
            "transition_psc",
            crate::shaders::TRANSITION_PSC,
            &["vs_main", "fs_main"],
        ),
        shader_spec(
            "transition_psd",
            crate::shaders::TRANSITION_PSD,
            &["vs_main", "fs_main"],
        ),
        shader_spec("scale_psb", crate::shaders::SCALE_PSB, &["vs_main", "fs_main"]),
        shader_spec("scale_psa", crate::shaders::SCALE_PSA, &["vs_main", "fs_main"]),
        shader_spec("paint", crate::shaders::PAINT, &["vs_main", "fs_main"]),
        shader_spec("lerp", crate::shaders::LERP, &["vs_main", "fs_main"]),
        shader_spec(
            "transition",
            crate::shaders::TRANSITION,
            &["vs_main", "fs_main"],
        ),
        shader_spec("merge", crate::shaders::MERGE, &["vs_main", "fs_main"]),
        shader_spec("composite", crate::shaders::COMPOSITE, &["vs_main", "fs_main"]),
        shader_spec("transform", crate::shaders::TRANSFORM, &["vs_main", "fs_main"]),
        shader_spec("resample", crate::shaders::RESAMPLE, &["vs_main", "fs_main"]),
    ];

    let bind_group_layouts = vec![
        binding_group(
            "quad",
            vec![
                texture_entry(0, true, "float", "d2"),
                sampler_entry(1, "filtering"),
            ],
        ),
        binding_group(
            "transition",
            vec![
                texture_entry(0, true, "float", "d2"),
                sampler_entry(1, "filtering"),
                texture_entry(2, true, "float", "d2"),
                sampler_entry(3, "filtering"),
                uniform_entry(4),
            ],
        ),
        binding_group("paint", vec![uniform_entry(0)]),
        binding_group(
            "lerp",
            vec![
                texture_entry(0, false, "float", "d2"),
                texture_entry(1, false, "float", "d2"),
                uniform_entry(2),
            ],
        ),
        binding_group(
            "merge",
            vec![
                texture_entry(0, false, "float", "d2"),
                texture_entry(1, false, "float", "d2"),
                uniform_entry(2),
            ],
        ),
        binding_group(
            "composite",
            vec![
                texture_entry(0, false, "float", "d2"),
                texture_entry(1, false, "float", "d2"),
                uniform_entry(2),
            ],
        ),
        binding_group(
            "transform",
            vec![
                texture_entry(0, false, "float", "d2"),
                uniform_entry(1),
            ],
        ),
        binding_group(
            "resample",
            vec![
                texture_entry(0, false, "float", "d2"),
                uniform_entry(1),
            ],
        ),
        binding_group(
            "transition_anchored",
            vec![
                texture_entry(0, false, "float", "d2"),
                texture_entry(1, false, "float", "d2"),
                texture_entry(2, false, "float", "d2"),
                texture_entry(3, false, "float", "d2"),
                uniform_entry(4),
            ],
        ),
        binding_group(
            "scale",
            vec![
                texture_entry(0, true, "float", "d2"),
                sampler_entry(1, "filtering"),
                uniform_entry(2),
            ],
        ),
    ];

    let pipeline_layouts = vec![
        pipeline_layout("quad", "quad"),
        pipeline_layout("transition", "transition"),
        pipeline_layout("paint", "paint"),
        pipeline_layout("lerp", "lerp"),
        pipeline_layout("merge", "merge"),
        pipeline_layout("composite", "composite"),
        pipeline_layout("transform", "transform"),
        pipeline_layout("resample", "resample"),
        pipeline_layout("transition_anchored", "transition_anchored"),
        pipeline_layout("scale", "scale"),
    ];

    let mut variants = Vec::new();
    let supported_modes: Vec<BlendMode> = BlendMode::ALL
        .into_iter()
        .filter(|mode| {
            crate::pipelines::blend_state(*mode).is_some()
                && crate::pipelines::src_mode(*mode).is_some()
        })
        .collect();

    for mode in &supported_modes {
        let blend = crate::pipelines::blend_state(*mode).expect("supported blend");
        let src_mode = crate::pipelines::src_mode(*mode).expect("supported src mode");
        for opaque in [false, true] {
            let label = if opaque {
                format!("yu-backend-wgpu group-opaque blend {}", mode.name())
            } else {
                format!("yu-backend-wgpu blend {}", mode.name())
            };
            variants.push(variant(
                label,
                "quad",
                "quad",
                vertex_buffer(),
                Some(blend),
                wgpu::ColorWrites::ALL,
                &[
                    ("SRC_MODE", f64::from(src_mode)),
                    ("OPAQUE_TEX", if opaque { 1.0 } else { 0.0 }),
                ],
            ));
        }
        variants.push(variant(
            format!("yu-backend-wgpu transition psC {}", mode.name()),
            "transition_psc",
            "transition",
            vertex_buffer(),
            Some(blend),
            wgpu::ColorWrites::ALL,
            &[],
        ));
        variants.push(variant(
            format!("yu-backend-wgpu transition psD {}", mode.name()),
            "transition_psd",
            "transition",
            vertex_buffer(),
            Some(blend),
            wgpu::ColorWrites::ALL,
            &[],
        ));
    }

    for (shader, label) in [
        ("scale_psb", "yu-backend-wgpu scale psB"),
        ("scale_psa", "yu-backend-wgpu scale psA"),
    ] {
        variants.push(variant(
            label.to_string(),
            shader,
            "scale",
            Vec::new(),
            None,
            wgpu::ColorWrites::ALL,
            &[],
        ));
    }

    for (alpha_only, label) in [
        (false, "yu-backend-wgpu paint rgba"),
        (true, "yu-backend-wgpu paint alpha"),
    ] {
        variants.push(variant(
            label.to_string(),
            "paint",
            "paint",
            vertex_buffer(),
            None,
            if alpha_only {
                wgpu::ColorWrites::ALPHA
            } else {
                wgpu::ColorWrites::ALL
            },
            &[],
        ));
    }

    for (label, shader, layout) in [
        ("yu-backend-wgpu lerp", "lerp", "lerp"),
        ("yu-backend-wgpu merge", "merge", "merge"),
        ("yu-backend-wgpu composite", "composite", "composite"),
        (
            "yu-backend-wgpu transition anchored",
            "transition",
            "transition_anchored",
        ),
        ("yu-backend-wgpu transform", "transform", "transform"),
        ("yu-backend-wgpu resample", "resample", "resample"),
    ] {
        variants.push(variant(
            label.to_string(),
            shader,
            layout,
            Vec::new(),
            None,
            wgpu::ColorWrites::ALL,
            &[],
        ));
    }

    let mut plan = PipelinePlan {
        schema_version: PLAN_SCHEMA_VERSION,
        target_format: TARGET_FORMAT.to_string(),
        bind_group_layouts,
        pipeline_layouts,
        shaders,
        variants,
        compute_pipelines: Vec::new(),
        plan_hash: String::new(),
    };
    plan.plan_hash = sha256_hex(plan.body_json().as_bytes());
    plan
}

impl PipelinePlan {
    /// 除 `plan_hash` 外的规范 JSON 文本(哈希与比对使用同一份字节序)。
    #[must_use]
    pub fn body_json(&self) -> String {
        let mut out = String::new();
        out.push('{');
        out.push_str("\"schema_version\":");
        out.push_str(&self.schema_version.to_string());
        out.push_str(",\"target_format\":");
        json_string(&mut out, &self.target_format);
        out.push_str(",\"bind_group_layouts\":[");
        for (i, layout) in self.bind_group_layouts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_bind_group_layout(&mut out, layout);
        }
        out.push_str("],\"pipeline_layouts\":[");
        for (i, layout) in self.pipeline_layouts.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            json_string(&mut out, &layout.name);
            out.push_str(",\"groups\":[");
            for (j, group) in layout.groups.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                json_string(&mut out, group);
            }
            out.push_str("]}");
        }
        out.push_str("],\"shaders\":[");
        for (i, shader) in self.shaders.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            json_string(&mut out, &shader.name);
            out.push_str(",\"wgsl\":");
            json_string(&mut out, &shader.wgsl);
            out.push_str(",\"wgsl_sha256\":");
            json_string(&mut out, &shader.wgsl_sha256);
            out.push_str(",\"entry_points\":[");
            for (j, entry) in shader.entry_points.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                json_string(&mut out, entry);
            }
            out.push_str("]}");
        }
        out.push_str("],\"variants\":[");
        for (i, variant) in self.variants.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_variant(&mut out, variant);
        }
        out.push_str("],\"compute_pipelines\":[");
        for (i, pipeline) in self.compute_pipelines.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"label\":");
            json_string(&mut out, &pipeline.label);
            out.push_str(",\"shader\":");
            json_string(&mut out, &pipeline.shader);
            out.push_str(",\"entry_point\":");
            json_string(&mut out, &pipeline.entry_point);
            out.push_str(",\"layout\":");
            json_string(&mut out, &pipeline.layout);
            out.push_str(",\"constants\":");
            write_constants(&mut out, &pipeline.constants);
            out.push('}');
        }
        out.push_str("]}");
        out
    }

    /// 可导出的完整 JSON(包含 `plan_hash`)。
    #[must_use]
    pub fn to_json(&self) -> String {
        let body = self.body_json();
        let mut out = String::with_capacity(body.len() + 96);
        out.push_str(&body[..body.len() - 1]);
        out.push_str(",\"plan_hash\":");
        json_string(&mut out, &self.plan_hash);
        out.push('}');
        out
    }
}

fn write_bind_group_layout(out: &mut String, layout: &BindGroupLayoutSpec) {
    out.push_str("{\"name\":");
    json_string(out, &layout.name);
    out.push_str(",\"entries\":[");
    for (i, entry) in layout.entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"binding\":");
        out.push_str(&entry.binding.to_string());
        out.push_str(",\"visibility\":[");
        for (j, visibility) in entry.visibility.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            json_string(out, visibility);
        }
        out.push_str("],\"kind\":{");
        match &entry.kind {
            BindingKindSpec::Texture {
                sample_type,
                filterable,
                view_dimension,
                multisampled,
            } => {
                out.push_str("\"type\":\"texture\",\"sample_type\":");
                json_string(out, sample_type);
                out.push_str(",\"filterable\":");
                out.push_str(if *filterable { "true" } else { "false" });
                out.push_str(",\"view_dimension\":");
                json_string(out, view_dimension);
                out.push_str(",\"multisampled\":");
                out.push_str(if *multisampled { "true" } else { "false" });
            }
            BindingKindSpec::Sampler { binding_type } => {
                out.push_str("\"type\":\"sampler\",\"binding_type\":");
                json_string(out, binding_type);
            }
            BindingKindSpec::UniformBuffer {
                has_dynamic_offset,
                min_binding_size,
            } => {
                out.push_str("\"type\":\"uniform_buffer\",\"has_dynamic_offset\":");
                out.push_str(if *has_dynamic_offset { "true" } else { "false" });
                out.push_str(",\"min_binding_size\":");
                match min_binding_size {
                    Some(size) => out.push_str(&size.to_string()),
                    None => out.push_str("null"),
                }
            }
            BindingKindSpec::StorageBuffer {
                read_only,
                has_dynamic_offset,
                min_binding_size,
            } => {
                out.push_str("\"type\":\"storage_buffer\",\"read_only\":");
                out.push_str(if *read_only { "true" } else { "false" });
                out.push_str(",\"has_dynamic_offset\":");
                out.push_str(if *has_dynamic_offset { "true" } else { "false" });
                out.push_str(",\"min_binding_size\":");
                match min_binding_size {
                    Some(size) => out.push_str(&size.to_string()),
                    None => out.push_str("null"),
                }
            }
        }
        out.push_str("}}");
    }
    out.push_str("]}");
}

fn write_variant(out: &mut String, variant: &PipelineVariantSpec) {
    out.push_str("{\"label\":");
    json_string(out, &variant.label);
    out.push_str(",\"shader\":");
    json_string(out, &variant.shader);
    out.push_str(",\"vertex_entry\":");
    json_string(out, &variant.vertex_entry);
    out.push_str(",\"fragment_entry\":");
    json_string(out, &variant.fragment_entry);
    out.push_str(",\"layout\":");
    json_string(out, &variant.layout);
    out.push_str(",\"vertex_buffers\":[");
    for (i, buffer) in variant.vertex_buffers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"array_stride\":");
        out.push_str(&buffer.array_stride.to_string());
        out.push_str(",\"step_mode\":");
        json_string(out, &buffer.step_mode);
        out.push_str(",\"attributes\":[");
        for (j, attribute) in buffer.attributes.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push_str("{\"shader_location\":");
            out.push_str(&attribute.shader_location.to_string());
            out.push_str(",\"format\":");
            json_string(out, &attribute.format);
            out.push_str(",\"offset\":");
            out.push_str(&attribute.offset.to_string());
            out.push('}');
        }
        out.push_str("]}");
    }
    out.push_str("],\"primitive\":");
    json_string(out, &variant.primitive);
    out.push_str(",\"blend\":");
    match &variant.blend {
        Some(blend) => {
            out.push_str("{\"color\":");
            write_component(out, &blend.color);
            out.push_str(",\"alpha\":");
            write_component(out, &blend.alpha);
            out.push('}');
        }
        None => out.push_str("null"),
    }
    out.push_str(",\"write_mask\":[");
    for (i, channel) in variant.write_mask.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(out, channel);
    }
    out.push_str("],\"constants\":");
    write_constants(out, &variant.constants);
    out.push('}');
}

fn write_component(out: &mut String, component: &BlendComponentSpec) {
    out.push_str("{\"src_factor\":");
    json_string(out, &component.src_factor);
    out.push_str(",\"dst_factor\":");
    json_string(out, &component.dst_factor);
    out.push_str(",\"operation\":");
    json_string(out, &component.operation);
    out.push('}');
}

fn write_constants(out: &mut String, values: &BTreeMap<String, f64>) {
    out.push('{');
    for (i, (name, value)) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_string(out, name);
        out.push(':');
        // 数值以最短十进制形式输出;非有限数在 schema 中不允许。
        let number = if value.is_finite() {
            format!("{value}")
        } else {
            "null".to_string()
        };
        out.push_str(&number);
    }
    out.push('}');
}

fn json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// 用 naga 对计划做无 GPU 校验:WGSL 解析/验证、变体引用一致性,以及
/// SPIR-V/GLSL/HLSL/MSL 后端代码生成。任何错误以可读字符串列表返回。
pub fn validate_plan(plan: &PipelinePlan) -> Result<PlanValidationSummary, Vec<String>> {
    let mut errors = Vec::new();
    if plan.schema_version != PLAN_SCHEMA_VERSION {
        errors.push(format!(
            "schema_version={} != {}",
            plan.schema_version, PLAN_SCHEMA_VERSION
        ));
    }
    let expected_hash = sha256_hex(plan.body_json().as_bytes());
    if !plan.plan_hash.is_empty() && plan.plan_hash != expected_hash {
        errors.push(format!(
            "plan_hash 不一致: declared={} computed={expected_hash}",
            plan.plan_hash
        ));
    }
    if plan.target_format != TARGET_FORMAT {
        errors.push(format!(
            "target_format={} != {TARGET_FORMAT}",
            plan.target_format
        ));
    }

    let bgl_names: std::collections::BTreeSet<&str> = plan
        .bind_group_layouts
        .iter()
        .map(|layout| layout.name.as_str())
        .collect();
    let layout_names: std::collections::BTreeSet<&str> = plan
        .pipeline_layouts
        .iter()
        .map(|layout| layout.name.as_str())
        .collect();
    for layout in &plan.pipeline_layouts {
        for group in &layout.groups {
            if !bgl_names.contains(group.as_str()) {
                errors.push(format!(
                    "pipeline_layout {} 引用未知 bind_group_layout {}",
                    layout.name, group
                ));
            }
        }
    }

    let mut modules: BTreeMap<&str, (naga::Module, naga::valid::ModuleInfo)> = BTreeMap::new();
    for shader in &plan.shaders {
        if shader.wgsl_sha256 != sha256_hex(shader.wgsl.as_bytes()) {
            errors.push(format!("shader {} 的 wgsl_sha256 不匹配", shader.name));
        }
        let module = match naga::front::wgsl::parse_str(&shader.wgsl) {
            Ok(module) => module,
            Err(err) => {
                errors.push(format!("shader {} WGSL 解析失败: {err:?}", shader.name));
                continue;
            }
        };
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        );
        let info = match validator.validate(&module) {
            Ok(info) => info,
            Err(err) => {
                errors.push(format!("shader {} naga 验证失败: {err:?}", shader.name));
                continue;
            }
        };
        let mut module_entries: Vec<&str> = module
            .entry_points
            .iter()
            .map(|ep| ep.name.as_str())
            .collect();
        module_entries.sort_unstable();
        let mut declared_entries: Vec<&str> =
            shader.entry_points.iter().map(String::as_str).collect();
        declared_entries.sort_unstable();
        if module_entries != declared_entries {
            errors.push(format!(
                "shader {} entry_points 不一致: declared={declared_entries:?} module={module_entries:?}",
                shader.name
            ));
        }
        for entry in &shader.entry_points {
            if !module.entry_points.iter().any(|ep| &ep.name == entry) {
                errors.push(format!(
                    "shader {} 缺少声明的入口点 {entry}",
                    shader.name
                ));
            }
        }
        modules.insert(shader.name.as_str(), (module, info));
    }

    let mut labels = std::collections::BTreeSet::new();
    let mut validated_stages: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();
    for variant in &plan.variants {
        if !labels.insert(variant.label.as_str()) {
            errors.push(format!("重复的 pipeline label: {}", variant.label));
        }
        if !layout_names.contains(variant.layout.as_str()) {
            errors.push(format!(
                "variant {} 引用未知 layout {}",
                variant.label, variant.layout
            ));
        }
        let Some((module, _)) = modules.get(variant.shader.as_str()) else {
            errors.push(format!(
                "variant {} 引用未知 shader {}",
                variant.label, variant.shader
            ));
            continue;
        };
        let vertex_ok = module
            .entry_points
            .iter()
            .any(|ep| ep.name == variant.vertex_entry && ep.stage == naga::ShaderStage::Vertex);
        if !vertex_ok {
            errors.push(format!(
                "variant {} 的 vertex_entry {} 不是该 shader 的顶点入口",
                variant.label, variant.vertex_entry
            ));
        }
        let fragment_ok = module.entry_points.iter().any(|ep| {
            ep.name == variant.fragment_entry && ep.stage == naga::ShaderStage::Fragment
        });
        if !fragment_ok {
            errors.push(format!(
                "variant {} 的 fragment_entry {} 不是该 shader 的片元入口",
                variant.label, variant.fragment_entry
            ));
        }
        let override_names: std::collections::BTreeSet<&str> = module
            .overrides
            .iter()
            .filter_map(|(_, item)| item.name.as_deref())
            .collect();
        for (name, value) in &variant.constants {
            if !override_names.contains(name.as_str()) {
                errors.push(format!(
                    "variant {} 的常量 {name} 未在 shader {} 声明为 override",
                    variant.label, variant.shader
                ));
            }
            if !value.is_finite() {
                errors.push(format!(
                    "variant {} 的常量 {name} 不是有限数值",
                    variant.label
                ));
            }
        }
        // 变体常量必须能解析到实际 shader override;按 (shader, 入口点, 常量)
        // 去重后用 naga 的 process_overrides 特化,再校验四套后端输出。
        let mut pipeline_constants = naga::back::PipelineConstants::new();
        for (name, value) in &variant.constants {
            pipeline_constants.insert(name.clone(), *value);
        }
        for (stage, entry) in [
            (naga::ShaderStage::Vertex, variant.vertex_entry.as_str()),
            (naga::ShaderStage::Fragment, variant.fragment_entry.as_str()),
        ] {
            let key = format!(
                "{}|{}|{:?}|{:?}",
                variant.shader, entry, stage, variant.constants
            );
            if !validated_stages.insert(key) {
                continue;
            }
            match naga::back::pipeline_constants::process_overrides(
                module,
                &modules[variant.shader.as_str()].1,
                Some((stage, entry)),
                &pipeline_constants,
            ) {
                Ok((specialized, specialized_info)) => {
                    if let Err(err) = validate_backend_output(
                        &variant.shader,
                        &variant.label,
                        &specialized,
                        &specialized_info,
                    ) {
                        errors.push(err);
                    }
                }
                Err(err) => errors.push(format!(
                    "variant {} 的 override 特化失败({:?}/{}): {err}",
                    variant.label, stage, entry
                )),
            }
        }
        if variant.primitive != "triangle_list" {
            errors.push(format!(
                "variant {} 使用未支持/未列入计划的图元 {}",
                variant.label, variant.primitive
            ));
        }
        for buffer in &variant.vertex_buffers {
            if buffer.array_stride == 0 {
                errors.push(format!(
                    "variant {} 的 vertex buffer stride 为 0",
                    variant.label
                ));
            }
        }
    }

    for pipeline in &plan.compute_pipelines {
        if !layout_names.contains(pipeline.layout.as_str()) {
            errors.push(format!(
                "compute pipeline {} 引用未知 layout {}",
                pipeline.label, pipeline.layout
            ));
        }
        if !modules.contains_key(pipeline.shader.as_str()) {
            errors.push(format!(
                "compute pipeline {} 引用未知 shader {}",
                pipeline.label, pipeline.shader
            ));
        }
    }

    if errors.is_empty() {
        Ok(PlanValidationSummary {
            schema_version: plan.schema_version,
            plan_hash: plan.plan_hash.clone(),
            shaders: plan.shaders.len(),
            variants: plan.variants.len(),
            compute_pipelines: plan.compute_pipelines.len(),
            backends: vec![
                "spirv".to_string(),
                "glsl".to_string(),
                "hlsl".to_string(),
                "msl".to_string(),
            ],
        })
    } else {
        Err(errors)
    }
}

fn validate_backend_output(
    name: &str,
    label: &str,
    module: &naga::Module,
    info: &naga::valid::ModuleInfo,
) -> Result<(), String> {
    // SPIR-V。
    {
        let options = naga::back::spv::Options::default();
        let words = naga::back::spv::write_vec(module, info, &options, None)
            .map_err(|err| format!("{label} ({name}) SPIR-V 输出失败: {err}"))?;
        if words.is_empty() {
            return Err(format!("{label} ({name}) SPIR-V 输出为空"));
        }
    }
    // MSL(Metal)。
    {
        let options = naga::back::msl::Options {
            lang_version: (2, 0),
            ..Default::default()
        };
        let pipeline_options = naga::back::msl::PipelineOptions {
            entry_point: None,
            ..Default::default()
        };
        let (source, _) =
            naga::back::msl::write_string(module, info, &options, &pipeline_options)
                .map_err(|err| format!("{label} ({name}) MSL 输出失败: {err}"))?;
        if source.trim().is_empty() {
            return Err(format!("{label} ({name}) MSL 输出为空"));
        }
    }
    // HLSL。
    {
        let options = naga::back::hlsl::Options::default();
        let pipeline_options = naga::back::hlsl::PipelineOptions {
            entry_point: None,
        };
        let mut writer =
            naga::back::hlsl::Writer::new(String::new(), &options, &pipeline_options);
        let source = writer
            .write(module, info, None)
            .map_err(|err| format!("{label} ({name}) HLSL 输出失败: {err}"))?;
        let _ = source;
    }
    // GLSL(按入口点逐阶段输出)。
    {
        let options = naga::back::glsl::Options::default();
        for entry in &module.entry_points {
            let pipeline_options = naga::back::glsl::PipelineOptions {
                shader_stage: entry.stage,
                entry_point: entry.name.clone(),
                multiview: None,
            };
            let mut writer = naga::back::glsl::Writer::new(
                String::new(),
                module,
                info,
                &options,
                &pipeline_options,
                naga::proc::BoundsCheckPolicies::default(),
            )
            .map_err(|err| format!("{label} ({name}) GLSL writer 初始化失败: {err}"))?;
            let source = writer
                .write()
                .map_err(|err| format!("{label} ({name}) GLSL 输出失败: {err}"))?;
            let _ = source;
        }
    }
    Ok(())
}
