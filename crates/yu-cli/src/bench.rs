//! `yu-cli bench`:P0 度量(阈值先声明在 `crates/yu-cli/README.md`)。
//!
//! 度量项:
//! 1. boot(元数据表 + 入口脚本)与首帧 tick(`record_events` on/off);
//! 2. 到首个可绘制帧的累计耗时(信息项);
//! 3. 原生热重启(re-boot 后第 1 个逻辑帧);
//! 4. 稳态 tick+wgpu 合成(fps / p95);
//! 5. wgpu device 初始化;
//! 6. wasm presenter 增量构建 + wasm-bindgen;
//! 7. 本地服务 WebSocket 帧传输(首帧延迟、fps、输入→下一帧 p95)。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::args::ArgReader;
use crate::build_info;
use crate::dev::free_port;
use crate::engine::{Engine, EngineOptions, StartupTimings, TickPhases};
use crate::output;
use crate::project::Project;
use crate::run::parse_u32;
use crate::sha::sha256_hex;
use crate::ws_client::{Message, WsClient};
use crate::{CliResult, Failure};
use yu_render_core::{RenderPhases, SurfacePerfSnapshot, SURFACE_KIND_NAMES};

pub fn from_args(tokens: Vec<String>) -> CliResult<()> {
    let mut args = ArgReader::new(tokens);
    let root = args
        .positional(0)
        .ok_or_else(|| Failure::usage("用法: yu-cli bench <project-root> [--frames N]"))?;
    let steady_frames = match args.flag("frames") {
        Some(value) => parse_u32("frames", &value)?.max(1),
        None => 120,
    };
    let skip_wasm = args.switch("skip-wasm");
    let skip_server = args.switch("skip-server");
    // debug 语料对拍口径(DIV-L-001):官方 debug 构建 `_DEBUGMODE=1`。
    let debug_mode = match args.flag("debug-mode") {
        Some(value) => ArgReader::on_off("debug-mode", &value)?,
        None => false,
    };
    // 渲染开关:`--render=off` 为 VM-only 归因口径(首帧仍渲染一次以产出
    // 可复用呈现面;稳态跳过渲染)。默认 on,行为与旧基准一致。
    let render_enabled = match args.toggle("render") {
        None => true,
        Some(raw) if raw.trim().is_empty() => true,
        Some(raw) => ArgReader::on_off("render", &raw)?,
    };
    let raw_out = args.flag("raw-out").map(PathBuf::from);
    let json_out = args.flag("json-out").map(PathBuf::from);
    let tuning = crate::args::HostTuning::from_args(&mut args)?;
    args.finish()?;

    let discover_started = Instant::now();
    let project = Project::discover(Path::new(&root), None)?;
    let discover_ms = discover_started.elapsed().as_secs_f64() * 1000.0;
    let workspace = workspace_root();
    let mut rows: Vec<Row> = Vec::new();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    output::line(format!(
        "yu-cli bench · profile={profile} marker={} render={} plan_ir={} perf_probe={} data={}:{} ({} bytes)",
        build_info::ENGINE_MARKER,
        if render_enabled { "on" } else { "off" },
        if tuning.plan_ir { "on" } else { "off" },
        if tuning.render.perf_probe { "on" } else { "off" },
        project.describe().kind,
        project.describe().path.display(),
        project.describe().bytes
    ));
    rows.push(Row::new(
        "project_discover_ms",
        discover_ms,
        "ms",
        "Project::discover",
    ));
    rows.push(Row::new(
        "process_to_bench_ms",
        yu_log::console::process_elapsed_ms(),
        "ms",
        "进程启动→bench 入口",
    ));

    // 1/2. boot + 逐帧(off)。
    let off = measure_boot(&project, false, debug_mode, &tuning, render_enabled)?;
    rows.extend(off.rows("record_events=off"));
    rows.extend(startup_rows(&off.startup));
    output::line(format!(
        "boot(off): {:.2} ms; first tick {:.2} ms; first drawable at frame {} after {:.2} ms",
        off.boot_ms, off.first_tick_ms, off.visible_frame, off.visible_total_ms
    ));
    print_startup("off", &off);
    for (frame, tick, render) in &off.per_frame {
        output::line(format!(
            "  frame {frame}: tick {tick:.2} ms render {render:.2} ms"
        ));
    }

    // 同一条链开事件记录再跑一次(信息项 + 输出守恒检查)。
    let on = measure_boot(&project, true, debug_mode, &tuning, render_enabled)?;
    rows.extend(on.rows("record_events=on"));
    output::line(format!(
        "boot(on): {:.2} ms; first tick {:.2} ms; first drawable at frame {} after {:.2} ms",
        on.boot_ms, on.first_tick_ms, on.visible_frame, on.visible_total_ms
    ));
    output::line(format!(
        "on/off 守恒: display_sha256 {} (off {} / on {})",
        if off.display_sha256 == on.display_sha256 {
            "一致"
        } else {
            "不一致"
        },
        short(&off.display_sha256),
        short(&on.display_sha256)
    ));

    // 3. 原生热重启。
    let mut engine = off.engine;
    let restart_started = Instant::now();
    engine.restart()?;
    let restart_ms = restart_started.elapsed().as_secs_f64() * 1000.0;
    let first = engine.tick()?;
    let reboot_ready_ms = restart_started.elapsed().as_secs_f64() * 1000.0;
    rows.push(Row::new(
        "reboot_ms",
        restart_ms,
        "ms",
        "丢 Vm+GfxState 后重新 boot",
    ));
    rows.push(Row::new(
        "reboot_first_tick_ms",
        first.report.tick_ms,
        "ms",
        "重启后第 1 个逻辑帧",
    ));
    rows.push(Row::new(
        "reboot_ready_ms",
        reboot_ready_ms,
        "ms",
        "re-boot 后可 tick(门禁口径)",
    ));
    output::line(format!(
        "reboot: boot {restart_ms:.2} ms; first tick {:.2} ms; ready in {reboot_ready_ms:.2} ms",
        first.report.tick_ms
    ));

    // 4. 稳态(从当前帧继续,不重新 boot)。
    let mut wall = Vec::with_capacity(steady_frames as usize);
    let mut engine_samples = Vec::with_capacity(steady_frames as usize);
    let mut samples: Vec<SteadySample> = Vec::with_capacity(steady_frames as usize);
    let mut slow: Vec<(u64, f64)> = Vec::new();
    engine.reset_perf_counters();
    let commands_before = engine.surface_perf().map(|s| s.commands).unwrap_or(0);
    let misses_before = engine.surface_perf().map(|s| s.asset_misses).unwrap_or(0);
    let plan_before = engine.plan_ir_runtime_counts();
    let steady_started = Instant::now();
    for _ in 0..steady_frames {
        let started = Instant::now();
        let rendered = engine.tick()?;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        wall.push(elapsed);
        engine_samples.push(rendered.report.ms);
        slow.push((rendered.report.frame, elapsed));
        samples.push(SteadySample {
            frame: rendered.report.frame,
            wall_ms: elapsed,
            engine_ms: rendered.report.ms,
            tick_ms: rendered.report.tick_ms,
            render_ms: rendered.report.render_ms,
            commands: rendered.report.commands,
            ops: rendered.report.ops,
            layers: rendered.report.layers,
            visible: rendered.report.visible,
            tick: engine.last_tick_phases(),
            phases: if render_enabled {
                engine.render_phases()
            } else {
                None
            },
        });
    }
    let steady_total = steady_started.elapsed().as_secs_f64() * 1000.0;
    let plan_after = engine.plan_ir_runtime_counts();
    let surface_after = engine.surface_perf();
    let avg_wall = wall.iter().sum::<f64>() / wall.len() as f64;
    let avg_engine = engine_samples.iter().sum::<f64>() / engine_samples.len() as f64;
    let p50 = percentile(&mut wall.clone(), 50.0);
    let p95 = percentile(&mut engine_samples, 95.0);
    let p99 = percentile(&mut wall.clone(), 99.0);
    let max_wall = wall.iter().copied().fold(0.0_f64, f64::max);
    let engine_p50 = percentile(&mut engine_samples.clone(), 50.0);
    let engine_p99 = percentile(&mut engine_samples.clone(), 99.0);
    let engine_max = engine_samples.iter().copied().fold(0.0_f64, f64::max);
    let count_gt = |values: &[f64], threshold: f64| -> usize {
        values.iter().filter(|value| **value > threshold).count()
    };
    let gt16_7 = count_gt(&wall, 16.7);
    let gt20 = count_gt(&wall, 20.0);
    let gt33 = count_gt(&wall, 33.0);
    let gt50 = count_gt(&wall, 50.0);
    let hitch_per_min = if steady_total > 0.0 {
        gt50 as f64 / (steady_total / 60000.0)
    } else {
        0.0
    };
    let fps = if avg_wall > 0.0 {
        1000.0 / avg_wall
    } else {
        0.0
    };
    rows.push(Row::new(
        "steady_frames",
        steady_frames as f64,
        "frames",
        "稳态样本数",
    ));
    rows.push(Row::new("steady_avg_ms", avg_wall, "ms", "tick+合成挂钟"));
    rows.push(Row::new(
        "steady_engine_ms",
        avg_engine,
        "ms",
        "引擎报告 tick+render",
    ));
    rows.push(Row::new("steady_p50_ms", p50, "ms", "挂钟 p50"));
    rows.push(Row::new("steady_p95_ms", p95, "ms", "引擎报告 p95"));
    rows.push(Row::new("steady_p99_ms", p99, "ms", "挂钟 p99"));
    rows.push(Row::new("steady_max_ms", max_wall, "ms", "挂钟 max"));
    rows.push(Row::new("steady_fps", fps, "fps", "1000/平均挂钟"));
    rows.push(Row::new("steady_gt16_7", gt16_7 as f64, "frames", ">16.7ms"));
    rows.push(Row::new("steady_gt20", gt20 as f64, "frames", ">20ms"));
    rows.push(Row::new("steady_gt33", gt33 as f64, "frames", ">33ms"));
    rows.push(Row::new("steady_gt50", gt50 as f64, "frames", ">50ms"));
    rows.push(Row::new(
        "steady_hitch_per_min",
        hitch_per_min,
        "hitches/min",
        ">50ms 帧折合每分钟",
    ));
    slow.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    output::line(format!(
        "steady: {steady_frames} frames in {steady_total:.0} ms -> {fps:.1} fps (avg {avg_wall:.2} ms, engine avg {avg_engine:.2} ms, p50 {p50:.2} p95 {p95:.2} p99 {p99:.2} max {max_wall:.2} ms)"
    ));
    output::line(format!(
        "steady engine: p50 {engine_p50:.2} p95 {p95:.2} p99 {engine_p99:.2} max {engine_max:.2} ms"
    ));
    output::line(format!(
        "steady long(wall): >16.7ms={gt16_7} >20ms={gt20} >33ms={gt33} >50ms={gt50} hitch/min={hitch_per_min:.2}"
    ));
    let slowest = slow
        .iter()
        .take(5)
        .map(|(frame, ms)| format!("frame {frame}: {ms:.1} ms"))
        .collect::<Vec<_>>()
        .join(", ");
    output::line(format!("steady slowest 5: {slowest}"));

    // 稳态分段归因(tick 内部分段 + render phases + 表面/文本探针)。
    if tuning.render.perf_probe || tuning.render.tick_split {
        let n = samples.len().max(1) as f64;
        let avg_tick = |f: fn(&TickPhases) -> u64| -> f64 {
            samples.iter().map(|s| f(&s.tick)).sum::<u64>() as f64 / n / 1000.0
        };
        let vm_ms = avg_tick(|t| t.vm_us);
        let preload_ms = avg_tick(|t| t.preload_us);
        let movie_ms = avg_tick(|t| t.movie_us);
        let text_ms = avg_tick(|t| t.text_us);
        let gfx_ms = avg_tick(|t| t.gfx_frame_us);
        let root_ms = avg_tick(|t| t.root_compose_us);
        let prune_ms = avg_tick(|t| t.prune_us);
        let build_ms = avg_tick(|t| t.build_us);
        output::line(format!(
            "steady tick split: vm={vm_ms:.2} preload={preload_ms:.2} movie={movie_ms:.2} text={text_ms:.2} build={build_ms:.2} (gfx_frame={gfx_ms:.2} root_compose={root_ms:.2} prune={prune_ms:.2}) ms"
        ));
        rows.push(Row::new("steady_tick_vm_ms", vm_ms, "ms", "tick split vm"));
        rows.push(Row::new(
            "steady_tick_preload_ms",
            preload_ms,
            "ms",
            "tick split preload",
        ));
        rows.push(Row::new(
            "steady_tick_movie_ms",
            movie_ms,
            "ms",
            "tick split movie",
        ));
        rows.push(Row::new(
            "steady_tick_text_ms",
            text_ms,
            "ms",
            "tick split text",
        ));
        rows.push(Row::new(
            "steady_tick_gfx_frame_ms",
            gfx_ms,
            "ms",
            "GfxState::frame()",
        ));
        rows.push(Row::new(
            "steady_tick_root_compose_ms",
            root_ms,
            "ms",
            "SurfaceSession::update_root CPU 合成",
        ));
        rows.push(Row::new(
            "steady_tick_prune_ms",
            prune_ms,
            "ms",
            "prune_snapshots",
        ));
        rows.push(Row::new(
            "steady_tick_build_ms",
            build_ms,
            "ms",
            "tick split build 合计",
        ));
    }
    if render_enabled {
        let phases: Vec<RenderPhases> = samples.iter().filter_map(|s| s.phases).collect();
        if !phases.is_empty() {
            let n = phases.len() as f64;
            let avg_u = |f: fn(&RenderPhases) -> u64| -> f64 {
                phases.iter().map(f).sum::<u64>() as f64 / n
            };
            let plan_ms = avg_u(|p| p.plan_us) / 1000.0;
            let encode_ms = avg_u(|p| p.encode_us) / 1000.0;
            let readback_ms = avg_u(|p| p.readback_us) / 1000.0;
            let tail_ms = avg_u(|p| p.tail_us) / 1000.0;
            let uploads = avg_u(|p| p.uploads);
            let upload_bytes = avg_u(|p| p.upload_bytes);
            let layer_uploads = avg_u(|p| p.layer_uploads);
            let layer_upload_bytes = avg_u(|p| p.layer_upload_bytes);
            let draw_calls = avg_u(|p| p.draw_calls);
            let readback_bytes = avg_u(|p| p.readback_bytes);
            let copy_bytes = avg_u(|p| p.copy_bytes);
            let copy_count = avg_u(|p| p.copy_count);
            output::line(format!(
                "steady render: plan={plan_ms:.2} encode={encode_ms:.2} readback={readback_ms:.2} tail={tail_ms:.2} ms; uploads={uploads:.1}/{upload_bytes:.0}B layer={layer_uploads:.1}/{layer_upload_bytes:.0}B draws={draw_calls:.1} readback={readback_bytes:.0}B copy={copy_count:.1}/{copy_bytes:.0}B"
            ));
            rows.push(Row::new("steady_render_plan_ms", plan_ms, "ms", "plan_surfaces"));
            rows.push(Row::new(
                "steady_render_encode_ms",
                encode_ms,
                "ms",
                "encode + submit",
            ));
            rows.push(Row::new(
                "steady_render_readback_ms",
                readback_ms,
                "ms",
                "screen readback",
            ));
            rows.push(Row::new(
                "steady_render_uploads",
                uploads,
                "count/frame",
                "纹理上传数/帧",
            ));
            rows.push(Row::new(
                "steady_render_upload_bytes",
                upload_bytes,
                "bytes/frame",
                "纹理上传字节/帧",
            ));
            rows.push(Row::new(
                "steady_render_layer_uploads",
                layer_uploads,
                "count/frame",
                "图层表面上传数/帧",
            ));
            rows.push(Row::new(
                "steady_render_layer_upload_bytes",
                layer_upload_bytes,
                "bytes/frame",
                "图层表面上传字节/帧",
            ));
            rows.push(Row::new(
                "steady_render_draw_calls",
                draw_calls,
                "count/frame",
                "draw call/帧",
            ));
            rows.push(Row::new(
                "steady_render_readback_bytes",
                readback_bytes,
                "bytes/frame",
                "读回字节/帧",
            ));
            rows.push(Row::new(
                "steady_render_copy_bytes",
                copy_bytes,
                "bytes/frame",
                "GPU 拷贝字节/帧",
            ));
        }
    }
    if let Some(snapshot) = surface_after.as_ref() {
        if tuning.render.perf_probe {
            print_surface_perf(
                snapshot,
                snapshot.commands.saturating_sub(commands_before),
                snapshot.asset_misses.saturating_sub(misses_before),
                &mut rows,
            );
        }
    }
    let fast = plan_after.0.saturating_sub(plan_before.0);
    let slow_count = plan_after.1.saturating_sub(plan_before.1);
    let reference = plan_after.2.saturating_sub(plan_before.2);
    if tuning.plan_ir || fast + slow_count + reference > 0 {
        output::line(format!(
            "plan_ir steady: fast={fast} slow={slow_count} reference={reference}"
        ));
        rows.push(Row::new("plan_ir_fast", fast as f64, "ops", "稳态 Plan IR FastOp"));
        rows.push(Row::new(
            "plan_ir_slow",
            slow_count as f64,
            "ops",
            "稳态 Plan IR Slow",
        ));
        rows.push(Row::new(
            "plan_ir_reference",
            reference as f64,
            "ops",
            "稳态参考解释器命令",
        ));
        for (name, fast_ops, slow_ops, reason) in engine.plan_ir_coverage().into_iter().take(12) {
            output::line(format!(
                "[planir-cov] {name:<14} fast={fast_ops} slow={slow_ops} {reason}"
            ));
        }
    }
    if let Some(path) = raw_out.as_deref() {
        write_steady_csv(path, &samples)?;
        output::line(format!("raw csv: {}", path.display()));
    }

    // 5. wgpu device 初始化(失败显式记录,不阻断其它项)。
    match measure_wgpu() {
        Ok((ms, adapter, backend)) => {
            rows.push(Row::new("wgpu_init_ms", ms, "ms", "GpuContext::new"));
            output::line(format!(
                "wgpu: {ms:.2} ms adapter={adapter} backend={backend}"
            ));
        }
        Err(message) => {
            rows.push(Row::new("wgpu_init_ms", f64::NAN, "ms", &message));
            output::line(format!("wgpu: SKIP {message}"));
        }
    }

    // 6. wasm presenter 增量构建。
    if skip_wasm {
        output::line("wasm build: skipped (--skip-wasm)");
    } else {
        match measure_wasm(&workspace) {
            Ok(stats) => {
                rows.push(Row::new(
                    "wasm_noop_ms",
                    stats.noop_ms,
                    "ms",
                    "cargo build 无改动",
                ));
                rows.push(Row::new(
                    "wasm_incremental_ms",
                    stats.incremental_ms,
                    "ms",
                    "改 lib.rs mtime 后 cargo build",
                ));
                rows.push(Row::new(
                    "wasm_bindgen_ms",
                    stats.bindgen_ms,
                    "ms",
                    "wasm-bindgen --target web",
                ));
                output::line(format!(
                    "wasm: no-op {:.0} ms; incremental {:.0} ms; bindgen {:.0} ms",
                    stats.noop_ms, stats.incremental_ms, stats.bindgen_ms
                ));
            }
            Err(message) => output::line(format!("wasm: SKIP {message}")),
        }
    }

    // 7. 本地服务帧传输。
    if skip_server {
        output::line("server: skipped (--skip-server)");
    } else {
        match measure_server(Path::new(&root)) {
            Ok(stats) => {
                rows.push(Row::new(
                    "ws_first_frame_ms",
                    stats.first_frame_ms,
                    "ms",
                    "WebSocket 连上→首帧",
                ));
                rows.push(Row::new("ws_fps", stats.fps, "fps", "收到二进制帧的频率"));
                rows.push(Row::new(
                    "ws_input_p95_ms",
                    stats.input_p95_ms,
                    "ms",
                    "输入→下一帧(服务端侧)",
                ));
                rows.push(Row::new(
                    "ws_dropped",
                    stats.dropped as f64,
                    "frames",
                    "/api/status 的 dropped_frames",
                ));
                output::line(format!(
                    "server: first frame {:.0} ms; {:.1} fps; input p95 {:.1} ms; dropped {}",
                    stats.first_frame_ms, stats.fps, stats.input_p95_ms, stats.dropped
                ));
            }
            Err(message) => output::line(format!("server: SKIP {message}")),
        }
    }

    // 门禁(只对照 README 已声明阈值)。
    let mut gates = Vec::new();
    gates.push(gate("boot(off) < 500 ms", off.boot_ms, 500.0, "<="));
    gates.push(gate(
        "re-boot 后可 tick < 1000 ms",
        reboot_ready_ms,
        1000.0,
        "<=",
    ));
    if profile == "release" {
        gates.push(gate("稳态 >= 30 fps", fps, 30.0, ">="));
    }
    let mut all_ok = true;
    for line in &gates {
        if line.contains("FAIL") {
            all_ok = false;
        }
        output::line(line.clone());
    }
    output::line(if all_ok {
        "gates: PASS"
    } else {
        "gates: FAIL(记录实况,不改阈值)"
    });

    let report = report_json(profile, &rows);
    let out_path = match json_out {
        Some(path) => path,
        None => workspace.join("target").join("tmp").join("yu-cli-bench.json"),
    };
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    std::fs::write(&out_path, report)
        .map_err(|e| Failure::runtime(format!("写 {} 失败: {e}", out_path.display())))?;
    output::line(format!("bench json: {}", out_path.display()));
    Ok(())
}

struct Row {
    name: String,
    value: f64,
    unit: String,
    note: String,
}

impl Row {
    fn new(name: &str, value: f64, unit: &str, note: &str) -> Self {
        Self {
            name: name.to_string(),
            value,
            unit: unit.to_string(),
            note: note.to_string(),
        }
    }
}

struct BootStats {
    engine: Engine,
    boot_ms: f64,
    first_tick_ms: f64,
    visible_frame: u64,
    visible_total_ms: f64,
    process_after_new_ms: f64,
    process_visible_ms: f64,
    startup: StartupTimings,
    per_frame: Vec<(u64, f64, f64)>,
    display_sha256: String,
}

impl BootStats {
    fn rows(&self, tag: &str) -> Vec<Row> {
        vec![
            Row::new(
                &format!("boot_ms[{tag}]"),
                self.boot_ms,
                "ms",
                "表+入口脚本",
            ),
            Row::new(
                &format!("first_tick_ms[{tag}]"),
                self.first_tick_ms,
                "ms",
                "第 1 个逻辑帧",
            ),
            Row::new(
                &format!("visible_total_ms[{tag}]"),
                self.visible_total_ms,
                "ms",
                "到首个可绘制帧(信息项)",
            ),
            Row::new(
                &format!("visible_frame[{tag}]"),
                self.visible_frame as f64,
                "frame",
                "首个可绘制帧号",
            ),
        ]
    }
}

fn measure_boot(
    project: &Project,
    record_events: bool,
    debug_mode: bool,
    tuning: &crate::args::HostTuning,
    render: bool,
) -> CliResult<BootStats> {
    let created = Instant::now();
    let mut engine = Engine::new(
        project.clone(),
        EngineOptions {
            record_events,
            debug_mode,
            plan_ir: tuning.plan_ir,
            render,
            tuning: tuning.render,
            gpu_backend: tuning.gpu_backend,
            gpu_adapter: tuning.gpu_adapter.clone(),
            // 基准/金标必须保持严格校验,不能继承 auto 的宽松回退。
            compat: yu_engine::engine::CompatMode::Strict,
            ..EngineOptions::default()
        },
    )?;
    engine.set_command_hit_counters(true);
    let process_after_new_ms = yu_log::console::process_elapsed_ms();
    let startup = engine.startup_timings();
    let boot_ms = engine.boot_ms();
    let mut per_frame = Vec::new();
    let mut first_tick_ms = 0.0;
    let mut visible_frame = 0;
    let mut visible_total_ms = 0.0;
    for index in 0..12u32 {
        let rendered = engine.tick()?;
        if index == 0 {
            first_tick_ms = rendered.report.tick_ms;
        }
        per_frame.push((
            rendered.report.frame,
            rendered.report.tick_ms,
            rendered.report.render_ms,
        ));
        if rendered.report.drawable {
            visible_frame = rendered.report.frame;
            visible_total_ms = created.elapsed().as_secs_f64() * 1000.0;
            break;
        }
        if index == 11 {
            visible_total_ms = created.elapsed().as_secs_f64() * 1000.0;
            visible_frame = rendered.report.frame;
        }
    }
    let process_visible_ms = yu_log::console::process_elapsed_ms();
    let display = engine.display_json().unwrap_or_default();
    Ok(BootStats {
        boot_ms,
        first_tick_ms,
        visible_frame,
        visible_total_ms,
        process_after_new_ms,
        process_visible_ms,
        startup,
        per_frame,
        display_sha256: sha256_hex(display.as_bytes()),
        engine,
    })
}

struct SteadySample {
    frame: u64,
    wall_ms: f64,
    engine_ms: f64,
    tick_ms: f64,
    render_ms: f64,
    commands: u32,
    ops: u32,
    layers: u32,
    visible: u32,
    tick: TickPhases,
    phases: Option<RenderPhases>,
}

fn startup_rows(startup: &StartupTimings) -> Vec<Row> {
    vec![
        Row::new(
            "startup_boot_tables_ms",
            startup.boot_tables_ms,
            "ms",
            "Vm::boot_with_aux",
        ),
        Row::new(
            "startup_boot_rest_ms",
            startup.boot_rest_ms,
            "ms",
            "gfx/sound/save 装配",
        ),
        Row::new(
            "startup_renderer_create_ms",
            startup.renderer_create_ms,
            "ms",
            "TextureStore + WgpuRenderer 构造",
        ),
        Row::new(
            "startup_gpu_init_ms",
            startup.gpu_init_ms,
            "ms",
            "GpuContext::new",
        ),
        Row::new(
            "startup_pipelines_ms",
            startup.pipelines_ms,
            "ms",
            "PipelineCache::new",
        ),
        Row::new(
            "startup_pipeline_prewarm_ms",
            startup.pipeline_prewarm_ms,
            "ms",
            "PipelineCache::prewarm",
        ),
        Row::new(
            "startup_font_enum_ms",
            startup.font_enum_ms,
            "ms",
            "font_families 系统字体枚举",
        ),
        Row::new(
            "startup_warm_text_ms",
            startup.warm_text_ms,
            "ms",
            "warm_text",
        ),
        Row::new(
            "startup_engine_new_ms",
            startup.engine_new_ms,
            "ms",
            "Engine::new 总耗时",
        ),
    ]
}

fn print_startup(tag: &str, stats: &BootStats) {
    let s = &stats.startup;
    output::line(format!(
        "startup[{tag}]: process→new={:.1}ms process→visible={:.1}ms boot_tables={:.1} boot_rest={:.1} renderer_create={:.1} gpu={:.1} pipelines={:.1} prewarm={:.1} font_enum={:.1} warm_text={:.1} engine_new={:.1} ms",
        stats.process_after_new_ms,
        stats.process_visible_ms,
        s.boot_tables_ms,
        s.boot_rest_ms,
        s.renderer_create_ms,
        s.gpu_init_ms,
        s.pipelines_ms,
        s.pipeline_prewarm_ms,
        s.font_enum_ms,
        s.warm_text_ms,
        s.engine_new_ms,
    ));
}

fn print_surface_perf(
    snap: &SurfacePerfSnapshot,
    commands: u64,
    asset_misses: u64,
    rows: &mut Vec<Row>,
) {
    let apply_total_us: u64 = snap.apply_us.iter().sum();
    let apply_total_calls: u64 = snap.apply_calls.iter().sum();
    output::line(format!(
        "perf surface: window_commands={commands} apply_calls={apply_total_calls} apply_total={:.2}ms",
        apply_total_us as f64 / 1000.0
    ));
    for (index, name) in SURFACE_KIND_NAMES.iter().enumerate() {
        let calls = snap.apply_calls[index];
        let us = snap.apply_us[index];
        if calls == 0 && us == 0 {
            continue;
        }
        output::line(format!(
            "  apply[{name}]: n={calls} total={:.2}ms avg={:.2}us",
            us as f64 / 1000.0,
            if calls > 0 { us as f64 / calls as f64 } else { 0.0 }
        ));
        rows.push(Row::new(
            &format!("surface_apply_calls[{name}]"),
            calls as f64,
            "count",
            "稳态 直接表面命令 次数",
        ));
        rows.push(Row::new(
            &format!("surface_apply_ms[{name}]"),
            us as f64 / 1000.0,
            "ms",
            "稳态 直接表面命令 耗时",
        ));
    }
    let cache = snap.text_cache.unwrap_or_default();
    let cache_hit_rate = if cache.hits + cache.misses > 0 {
        cache.hits as f64 / (cache.hits + cache.misses) as f64
    } else {
        0.0
    };
    output::line(format!(
        "perf text: draws={} glyphs={} missing={} paint_calls={} paint={:.2}ms layout_calls={} layout={:.2}ms cache hits={} misses={} hit_rate={:.3} entries={} bytes={}",
        snap.text_draws,
        snap.text_glyphs,
        snap.text_missing,
        snap.text_paint_calls,
        snap.text_paint_us as f64 / 1000.0,
        snap.text_layout_calls,
        snap.text_layout_us as f64 / 1000.0,
        cache.hits,
        cache.misses,
        cache_hit_rate,
        cache.entries,
        cache.memory_bytes,
    ));
    output::line(format!(
        "perf compose: update_root calls={} total={:.2}ms materialize calls={} total={:.2}ms offscreen={:.2}ms/{}pass/{}B screen={:.2}ms root={}B ops layer={} group={} transition={} time layer={:.2}ms group={:.2}ms transition={:.2}ms fast={} general={}",
        snap.update_root_calls,
        snap.update_root_us as f64 / 1000.0,
        snap.materialize_calls,
        snap.materialize_us as f64 / 1000.0,
        snap.compose.offscreen_us as f64 / 1000.0,
        snap.compose.offscreen_passes,
        snap.compose.offscreen_bytes,
        snap.compose.screen_us as f64 / 1000.0,
        snap.compose.root_bytes,
        snap.compose.layer_ops,
        snap.compose.group_ops,
        snap.compose.transition_ops,
        snap.compose.layer_us as f64 / 1000.0,
        snap.compose.group_us as f64 / 1000.0,
        snap.compose.transition_us as f64 / 1000.0,
        snap.compose.fast_ops,
        snap.compose.general_ops,
    ));
    let store = &snap.store;
    output::line(format!(
        "perf store: installs={} install_bytes={} root_installs={} new_tex={} new_tex_bytes={} rewrite={} cow_clones={} cow_bytes={} asset_provide={} asset_bytes={} asset_base_clone={} asset_base_bytes={} copy={} copy_bytes={} copy_src(root={} group={} layer={} snapshot={} base={}) image={} image_bytes={} retire={}",
        store.install_calls,
        store.install_bytes,
        store.root_installs,
        store.new_tex_calls,
        store.new_tex_bytes,
        store.rewrite_calls,
        store.rewrite_cow_pixel_clones,
        store.rewrite_cow_pixel_bytes,
        store.asset_provide_calls,
        store.asset_provide_bytes,
        store.asset_base_clone_calls,
        store.asset_base_clone_bytes,
        store.copy_calls,
        store.copy_bytes,
        store.copy_source_root,
        store.copy_source_group,
        store.copy_source_layer,
        store.copy_source_snapshot,
        store.copy_source_base,
        store.image_calls,
        store.image_output_bytes,
        store.retire_pushed,
    ));
    output::line(format!(
        "perf assets: resolve_calls={} resolve={:.2}ms misses={}",
        snap.asset_resolve_calls,
        snap.asset_resolve_us as f64 / 1000.0,
        asset_misses
    ));
    rows.push(Row::new(
        "surface_text_paint_ms",
        snap.text_paint_us as f64 / 1000.0,
        "ms",
        "TextComposer::paint_draws",
    ));
    rows.push(Row::new(
        "surface_text_layout_ms",
        snap.text_layout_us as f64 / 1000.0,
        "ms",
        "TextComposer::paint_layout",
    ));
    rows.push(Row::new(
        "surface_text_glyphs",
        snap.text_glyphs as f64,
        "glyphs",
        "文本绘制字形数",
    ));
    rows.push(Row::new(
        "surface_text_cache_hit_rate",
        cache_hit_rate,
        "ratio",
        "字形缓存命中率",
    ));
    rows.push(Row::new(
        "surface_update_root_ms",
        snap.update_root_us as f64 / 1000.0,
        "ms",
        "SurfaceSession::update_root",
    ));
    rows.push(Row::new(
        "surface_materialize_calls",
        snap.materialize_calls as f64,
        "count",
        "根/组延迟合成物化次数",
    ));
    rows.push(Row::new(
        "surface_materialize_ms",
        snap.materialize_us as f64 / 1000.0,
        "ms",
        "根/组延迟合成物化耗时",
    ));
    rows.push(Row::new(
        "surface_compose_offscreen_ms",
        snap.compose.offscreen_us as f64 / 1000.0,
        "ms",
        "compose 离屏组",
    ));
    rows.push(Row::new(
        "surface_compose_screen_ms",
        snap.compose.screen_us as f64 / 1000.0,
        "ms",
        "compose 屏幕根",
    ));
    rows.push(Row::new(
        "surface_compose_offscreen_bytes",
        snap.compose.offscreen_bytes as f64,
        "bytes",
        "compose 离屏组像素字节",
    ));
    rows.push(Row::new(
        "surface_compose_root_bytes",
        snap.compose.root_bytes as f64,
        "bytes",
        "compose 根画布像素字节",
    ));
    rows.push(Row::new(
        "surface_compose_layer_ms",
        snap.compose.layer_us as f64 / 1000.0,
        "ms",
        "compose Layer op 耗时",
    ));
    rows.push(Row::new(
        "surface_compose_transition_ms",
        snap.compose.transition_us as f64 / 1000.0,
        "ms",
        "compose Transition op 耗时",
    ));
    rows.push(Row::new(
        "surface_compose_fast_ops",
        snap.compose.fast_ops as f64,
        "ops",
        "compose 直绘 Normal 快路径 op",
    ));
    rows.push(Row::new(
        "surface_compose_general_ops",
        snap.compose.general_ops as f64,
        "ops",
        "compose 通用 f64 路径 op",
    ));
    rows.push(Row::new(
        "surface_store_cow_clone_bytes",
        store.rewrite_cow_pixel_bytes as f64,
        "bytes",
        "rewrite_pixels COW 克隆字节",
    ));
    rows.push(Row::new(
        "surface_store_asset_base_clone_bytes",
        store.asset_base_clone_bytes as f64,
        "bytes",
        "CG 资产基面整张克隆字节",
    ));
    rows.push(Row::new(
        "surface_store_asset_provide_bytes",
        store.asset_provide_bytes as f64,
        "bytes",
        "资产注入 SurfaceStore 克隆字节",
    ));
    rows.push(Row::new(
        "surface_store_install_bytes",
        store.install_bytes as f64,
        "bytes",
        "install_surface 字节",
    ));
}

fn write_steady_csv(path: &Path, samples: &[SteadySample]) -> CliResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Failure::runtime(format!("创建 {} 失败: {e}", parent.display())))?;
        }
    }
    let file =
        std::fs::File::create(path).map_err(|e| Failure::runtime(format!("创建 {} 失败: {e}", path.display())))?;
    let mut writer = std::io::BufWriter::new(file);
    writeln!(
        writer,
        "frame,wall_ms,engine_ms,tick_ms,render_ms,commands,ops,layers,visible,vm_ms,preload_ms,movie_ms,text_ms,gfx_frame_ms,root_ms,prune_ms,plan_us,encode_us,readback_us,tail_us,uploads,upload_bytes,layer_uploads,layer_upload_bytes,draw_calls,readback_bytes,copy_bytes,copy_count,surface_passes"
    )
    .map_err(|e| Failure::runtime(format!("写 {} 失败: {e}", path.display())))?;
    for s in samples {
        let phases = s.phases.unwrap_or_default();
        writeln!(
            writer,
            "{},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            s.frame,
            s.wall_ms,
            s.engine_ms,
            s.tick_ms,
            s.render_ms,
            s.commands,
            s.ops,
            s.layers,
            s.visible,
            s.tick.vm_us as f64 / 1000.0,
            s.tick.preload_us as f64 / 1000.0,
            s.tick.movie_us as f64 / 1000.0,
            s.tick.text_us as f64 / 1000.0,
            s.tick.gfx_frame_us as f64 / 1000.0,
            s.tick.root_compose_us as f64 / 1000.0,
            s.tick.prune_us as f64 / 1000.0,
            phases.plan_us,
            phases.encode_us,
            phases.readback_us,
            phases.tail_us,
            phases.uploads,
            phases.upload_bytes,
            phases.layer_uploads,
            phases.layer_upload_bytes,
            phases.draw_calls,
            phases.readback_bytes,
            phases.copy_bytes,
            phases.copy_count,
            phases.surface_passes,
        )
        .map_err(|e| Failure::runtime(format!("写 {} 失败: {e}", path.display())))?;
    }
    writer
        .flush()
        .map_err(|e| Failure::runtime(format!("刷新 {} 失败: {e}", path.display())))?;
    Ok(())
}

fn measure_wgpu() -> Result<(f64, String, String), String> {
    let started = Instant::now();
    let context = yu_backend_wgpu::GpuContext::new(&yu_backend_wgpu::DeviceOptions::default())
        .map_err(|d| format!("GpuContext::new 失败: {d}"))?;
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok((
        ms,
        context.adapter_info.name.clone(),
        context.adapter_info.backend.clone(),
    ))
}

struct WasmStats {
    noop_ms: f64,
    incremental_ms: f64,
    bindgen_ms: f64,
}

fn measure_wasm(workspace: &Path) -> Result<WasmStats, String> {
    let lib = workspace.join("crates/yu-host-wasm/src/lib.rs");
    if !lib.is_file() {
        return Err(format!("{} 不存在", lib.display()));
    }
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let temp = workspace.join("target").join("tmp").join("cargo-temp");
    let _ = std::fs::create_dir_all(&temp);
    let build = |workspace: &Path| -> Result<f64, String> {
        let started = Instant::now();
        let status = Command::new(&cargo)
            .args([
                "build",
                "-p",
                "yu-host-wasm",
                "--target",
                "wasm32-unknown-unknown",
            ])
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .current_dir(workspace)
            .status()
            .map_err(|e| format!("调用 cargo 失败: {e}"))?;
        if !status.success() {
            return Err(format!(
                "wasm 构建失败(status {})",
                status.code().unwrap_or(-1)
            ));
        }
        Ok(started.elapsed().as_secs_f64() * 1000.0)
    };
    let noop_ms = build(workspace)?;
    let original = std::fs::read(&lib).map_err(|e| format!("读 {} 失败: {e}", lib.display()))?;
    std::fs::write(&lib, &original).map_err(|e| format!("写 {} 失败: {e}", lib.display()))?;
    let incremental_ms = build(workspace)?;
    // 内容逐字节还原(只改了 mtime)。
    std::fs::write(&lib, &original).map_err(|e| format!("还原 {} 失败: {e}", lib.display()))?;

    let out_dir = workspace.join("www").join("pkg");
    let _ = std::fs::create_dir_all(&out_dir);
    let wasm = workspace.join("target/wasm32-unknown-unknown/debug/yu_host_wasm.wasm");
    let started = Instant::now();
    let status = Command::new("wasm-bindgen")
        .args([
            "--target",
            "web",
            "--out-dir",
            out_dir.to_string_lossy().as_ref(),
            "--out-name",
            "yu_host_wasm",
            wasm.to_string_lossy().as_ref(),
        ])
        .status()
        .map_err(|e| format!("调用 wasm-bindgen 失败(未安装?): {e}"))?;
    if !status.success() {
        return Err(format!(
            "wasm-bindgen 失败(status {})",
            status.code().unwrap_or(-1)
        ));
    }
    let bindgen_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(WasmStats {
        noop_ms,
        incremental_ms,
        bindgen_ms,
    })
}

struct ServerStats {
    first_frame_ms: f64,
    fps: f64,
    input_p95_ms: f64,
    dropped: u64,
}

fn measure_server(root: &Path) -> Result<ServerStats, String> {
    let engine_bin = sibling_engine_binary()?;
    let port = free_port();
    let log_path = workspace_root()
        .join("target")
        .join("tmp")
        .join("bench-engine.log");
    let _ = std::fs::create_dir_all(log_path.parent().unwrap_or(Path::new(".")));
    let log = std::fs::File::create(&log_path)
        .map_err(|e| format!("创建 {} 失败: {e}", log_path.display()))?;
    let log_err = log
        .try_clone()
        .map_err(|e| format!("复制日志句柄失败: {e}"))?;
    let mut child = Command::new(&engine_bin)
        .arg("serve")
        .arg(root)
        .arg("--port")
        .arg(port.to_string())
        .arg("--no-open")
        .arg("--supervised")
        .current_dir(workspace_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .map_err(|e| format!("启动 {} 失败: {e}", engine_bin.display()))?;
    let child_stdin = child.stdin.take();
    let result = measure_server_inner(port);
    let exited = child.try_wait().ok().flatten();
    drop(child_stdin);
    let _ = child.kill();
    let _ = child.wait();
    if result.is_err() {
        if let Some(status) = exited {
            return Err(format!(
                "{};engine 已退出 {status};日志见 {}",
                result.err().unwrap_or_default(),
                log_path.display()
            ));
        }
    }
    result
}

fn measure_server_inner(port: u16) -> Result<ServerStats, String> {
    let ready = Instant::now();
    while ready.elapsed() < Duration::from_secs(30) {
        if crate::dev::fetch_status(port).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if crate::dev::fetch_status(port).is_none() {
        return Err("引擎没有在 30 s 内启动".to_string());
    }
    let mut client = WsClient::connect(port)?;
    client.set_timeout(Duration::from_secs(60))?;
    match client.read_message()? {
        Message::Text(_) => {}
        _ => return Err("期望 hello 文本帧".to_string()),
    }
    let connected = Instant::now();
    let _first = read_frame(&mut client, Duration::from_secs(120))?;
    let first_frame_ms = connected.elapsed().as_secs_f64() * 1000.0;

    // 先过掉启动期的大帧(初始化帧/载入转场),再采样 3 s。
    for _ in 0..10 {
        read_frame(&mut client, Duration::from_secs(120))?;
    }

    // 采样 3 s 的帧间隔。
    let sample_started = Instant::now();
    let mut frames = 0u32;
    while sample_started.elapsed() < Duration::from_secs(3) {
        client.set_timeout(Duration::from_secs(5))?;
        read_frame(&mut client, Duration::from_secs(5))?;
        frames += 1;
    }
    let seconds = sample_started.elapsed().as_secs_f64();
    let fps = frames as f64 / seconds;

    // 输入 → 下一帧(20 次)。
    let mut latencies = Vec::new();
    for index in 0..20 {
        let started = Instant::now();
        client.send_text(&format!(
            "{{\"t\":\"cursor\",\"x\":{},\"y\":{}}}",
            100 + index * 10,
            120
        ))?;
        read_frame(&mut client, Duration::from_secs(5))?;
        latencies.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let input_p95 = percentile(&mut latencies, 95.0);
    let dropped = crate::dev::fetch_status(port)
        .and_then(|text| {
            let key = "\"dropped_frames\":";
            let start = text.find(key)? + key.len();
            let rest = &text[start..];
            let end = rest.find(|c: char| !c.is_ascii_digit())?;
            rest[..end].parse::<u64>().ok()
        })
        .unwrap_or(0);
    Ok(ServerStats {
        first_frame_ms,
        fps,
        input_p95_ms: input_p95,
        dropped,
    })
}

fn read_frame(client: &mut WsClient, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() > deadline {
            return Err("等待二进制帧超时".to_string());
        }
        client.set_timeout(Duration::from_secs(5))?;
        match client.read_message()? {
            Message::Binary(payload) => {
                if payload.len() >= 56 && &payload[0..4] == b"YUF1" {
                    return Ok(payload);
                }
            }
            Message::Text(_) => continue,
            Message::Close => return Err("服务端关闭了 WebSocket".to_string()),
        }
    }
}

fn sibling_engine_binary() -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let name = if cfg!(windows) {
        "yu-engine.exe"
    } else {
        "yu-engine"
    };
    let candidate = current
        .parent()
        .map(|dir| dir.join(name))
        .ok_or_else(|| "current_exe 没有父目录".to_string())?;
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(format!(
            "{} 不存在(先 cargo build -p yu-cli --bin yu-engine)",
            candidate.display()
        ))
    }
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/yu-cli -> workspace root")
        .to_path_buf()
}

fn percentile(samples: &mut [f64], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((pct / 100.0) * (samples.len() - 1) as f64).round() as usize;
    samples[index.min(samples.len() - 1)]
}

fn gate(label: &str, value: f64, threshold: f64, op: &str) -> String {
    let pass = match op {
        ">=" => value >= threshold,
        _ => value <= threshold,
    };
    format!(
        "gate {}: {:.2} {} {:.2} -> {}",
        label,
        value,
        op,
        threshold,
        if pass { "PASS" } else { "FAIL" }
    )
}

fn report_json(profile: &str, rows: &[Row]) -> String {
    let mut out = String::from("{\n");
    out.push_str(&format!("  \"profile\": \"{profile}\",\n"));
    out.push_str(&format!(
        "  \"marker\": \"{}\",\n",
        build_info::ENGINE_MARKER
    ));
    out.push_str("  \"rows\": [\n");
    for (index, row) in rows.iter().enumerate() {
        let value = if row.value.is_finite() {
            format!("{:.3}", row.value)
        } else {
            "null".to_string()
        };
        out.push_str(&format!(
            "    {{\"name\":\"{}\",\"value\":{},\"unit\":\"{}\",\"note\":\"{}\"}}{}\n",
            escape(&row.name),
            value,
            escape(&row.unit),
            escape(&row.note),
            if index + 1 < rows.len() { "," } else { "" }
        ));
    }
    out.push_str("  ]\n}\n");
    out
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn short(hash: &str) -> String {
    hash.chars().take(12).collect()
}
