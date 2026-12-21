//! `yu-cli shader-plan`:导出设备无关 `PipelinePlan` 或用 naga 离线校验。
//!
//! 不创建设备、不连 GPU、不读游戏样本。`--format json` 输出完整计划 JSON;
//! `--format naga-validate` 对全部着色器与变体常量做 WGSL 解析/验证及
//! SPIR-V/GLSL/HLSL/MSL 无设备代码生成,失败时返回非零退出码。

use crate::args::ArgReader;
use crate::output;
use crate::{CliResult, Failure, EXIT_FAIL};
use yu_backend_wgpu::pipeline_plan::{current_plan, validate_plan};

pub fn from_args(tokens: Vec<String>) -> CliResult<()> {
    let mut args = ArgReader::new(tokens);
    let format = args.flag("format").unwrap_or_else(|| "json".to_string());
    args.finish()?;
    let plan = current_plan();
    match format.trim().to_ascii_lowercase().as_str() {
        "json" => {
            output::raw(plan.to_json());
            Ok(())
        }
        "naga-validate" => match validate_plan(&plan) {
            Ok(summary) => {
                output::raw(format!(
                    "{{\"valid\":true,\"schema_version\":{},\"plan_hash\":\"{}\",\"shaders\":{},\"variants\":{},\"compute_pipelines\":{},\"backends\":[{}]}}",
                    summary.schema_version,
                    summary.plan_hash,
                    summary.shaders,
                    summary.variants,
                    summary.compute_pipelines,
                    summary
                        .backends
                        .iter()
                        .map(|backend| format!("\"{backend}\""))
                        .collect::<Vec<_>>()
                        .join(",")
                ));
                Ok(())
            }
            Err(errors) => Err(Failure::new(
                EXIT_FAIL,
                format!(
                    "PipelinePlan 校验失败({} 条):\n{}",
                    errors.len(),
                    errors.join("\n")
                ),
            )),
        },
        other => Err(Failure::usage(format!(
            "--format 只接受 json|naga-validate,收到 `{other}`"
        ))),
    }
}
