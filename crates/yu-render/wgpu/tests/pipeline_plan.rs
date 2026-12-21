//! PipelinePlan 契约与 naga 离线校验。
//!
//! 这些测试不需要 GPU/样本:纯数据 schema、变体矩阵引用一致性,以及
//! naga 对 SPIR-V/GLSL/HLSL/MSL 的无设备代码生成。

use yu_backend_wgpu::pipeline_plan::{
    current_plan, validate_plan, PipelinePlan, PLAN_SCHEMA_VERSION,
};

#[test]
fn plan_matches_settled_pipeline_matrix() {
    let plan = current_plan();
    assert_eq!(plan.schema_version, PLAN_SCHEMA_VERSION);
    assert_eq!(plan.target_format, "Rgba8Unorm");
    assert_eq!(plan.shaders.len(), 12, "settled WGSL shader 集合");
    assert_eq!(plan.compute_pipelines.len(), 0, "文本走 SurfaceSession CPU 合成");
    // 8 固定混合 × (quad 2 + psC + psD) + scale 2 + paint 2 + 6 全屏管线
    assert_eq!(plan.variants.len(), 42);
    assert_eq!(plan.plan_hash.len(), 64);
    assert!(plan.plan_hash.chars().all(|ch| ch.is_ascii_hexdigit()));

    let again = current_plan();
    assert_eq!(plan.body_json(), again.body_json());
    assert_eq!(plan.plan_hash, again.plan_hash);
    assert!(plan.to_json().contains(&format!("\"plan_hash\":\"{}\"", plan.plan_hash)));
}

#[test]
fn plan_validates_against_naga_backends() {
    let plan = current_plan();
    let summary = validate_plan(&plan).unwrap_or_else(|errors| {
        panic!("pipeline plan 校验失败:\n{}", errors.join("\n"));
    });
    assert_eq!(summary.shaders, 12);
    assert_eq!(summary.variants, 42);
    assert_eq!(summary.plan_hash, plan.plan_hash);
    assert_eq!(summary.backends, ["spirv", "glsl", "hlsl", "msl"]);
}

#[test]
fn plan_validation_rejects_broken_references_and_hash() {
    let mut plan: PipelinePlan = current_plan();
    plan.plan_hash = "0".repeat(64);
    let errors = validate_plan(&plan).expect_err("hash mismatch must fail");
    assert!(errors.iter().any(|error| error.contains("plan_hash")));

    let mut plan = current_plan();
    plan.variants[0].constants.insert("NO_SUCH_CONSTANT".to_string(), 1.0);
    let errors = validate_plan(&plan).expect_err("unknown override must fail");
    assert!(errors.iter().any(|error| error.contains("NO_SUCH_CONSTANT")));

    let mut plan = current_plan();
    plan.variants[1].label = plan.variants[0].label.clone();
    let errors = validate_plan(&plan).expect_err("duplicate label must fail");
    assert!(errors.iter().any(|error| error.contains("重复的 pipeline label")));
}
