# Phase 5 · 管线计划与平台（非性能）现状与计划

> 范围：Phase 5 非性能部分。**本阶段不做性能优化/不调 ns、ms、FPS**；
> 只做正确性、平台兼容性与为 Phase 6 做准备的结构。
> 主人决定：**wasm 不做**；**Switch 只制定计划不实现**（见
> `phase5-switch-plan.md`）；iOS 受本机工具链/红线约束，先记录 blocker 与计划。

## 1. 管线计划（issue #13 打底）— 已落地部分

### 1.1 数据 schema 与导出

- 文件：`crates/yu-render/wgpu/src/pipeline_plan.rs`
  - `PipelinePlan { schema_version, target_format, bind_group_layouts,
    pipeline_layouts, shaders, variants, compute_pipelines, plan_hash }`
  - 纯数据、不依赖 `wgpu::Device`；`plan_hash` 为 SHA-256(除 plan_hash 外
    规范 JSON 的完整哈希)，供 GPU/平台缓存键使用。
  - `current_plan()` 从当前已稳定的渲染器矩阵抽出：**12 个 WGSL shader、
    42 个 render pipeline 变体、0 个 compute pipeline**：
    - quad：8 个固定管线混合模式 × `OPAQUE_TEX` 0/1 = 16；
    - transition psC / psD：8 个混合模式各 1 = 16；
    - scale psB / psA = 2；
    - paint rgba / alpha = 2；
    - lerp / layer-merge / composite / anchored transition / transform /
      resample = 6。
  - 所有变体显式列出 layout、shader、入口点、顶点布局、混合/写掩码与
    override 常量（`SRC_MODE`、`OPAQUE_TEX`）。
- CLI：`yu-cli shader-plan [--format json|naga-validate]`
  - `json`：导出完整计划（含 WGSL 源与 SHA-256）。
  - `naga-validate`：无 GPU/无样本校验，失败非零退出。
- 删除死管线：`PipelineCache::ensure_merge_pipeline` /
  `merge_pipelines`（注释自述已废弃、无调用点，只是启动 prewarm 仍会编两条
  shader；本轮从 prewarm 与代码中移除，避免 Phase 5 固化死变体）。

### 1.2 naga 离线校验

- 依赖：`naga = "30.0.1"`（与 wgpu 30.0.1 同版本；启用
  `wgsl-in`、`spv-out`、`glsl-out`、`hlsl-out`、`msl-out`；均为已有离线
  registry 依赖，不新增第三方包名）。
- `validate_plan(&plan)`：
  1. schema/plan_hash/目标格式一致性；
  2. 全部 shader WGSL 解析 + naga 全量验证；
  3. 每个变体引用（shader/入口点/layout/override 常量名/图元/stride）检查；
  4. 用 `naga::back::pipeline_constants::process_overrides` 按变体常量特化
     顶点/片元入口，再对 **SPIR-V / GLSL / HLSL / MSL** 做无设备代码生成。
- 测试：`crates/yu-render/wgpu/tests/pipeline_plan.rs`（矩阵计数、哈希稳定、
  四后端校验、错误引用/哈希拒绝）。
- 实测：`cargo test -p yu-backend-wgpu --test pipeline_plan --offline`
  → 3 passed；`./target/debug/yu-cli.exe shader-plan --format naga-validate`
  → `valid:true ... shaders:12 variants:42 backends:["spirv","glsl","hlsl","msl"]`。

### 1.3 `cache: Some` 接线与持久缓存 blocker

- `PipelineCache::new_with_cache(ctx, Option<wgpu::PipelineCache>)`；
  `set_pipeline_cache` / `has_pipeline_cache`；**全部** render pipeline
  创建描述符统一写 `cache: self.pipeline_cache.as_ref()`（包括
  `fullscreen_pipeline` 辅助函数）。
- `WgpuRenderer::new_with_context_and_tuning_and_cache(..., Option<wgpu::PipelineCache>)`
  与 `WgpuRenderer::set_pipeline_cache` 是宿主注入口；默认构造传 `None`。
- **Blocker（不掩盖）**：`wgpu 30.0.1` 的
  `unsafe fn Device::create_pipeline_cache(&PipeCacheDescriptor)`
  要求调用方保证 `data` 来自上次 `get_data`，因此是 `unsafe`。本 crate
  有 `#![forbid(unsafe_code)]`；主人后续仅明确允许字体后端的受限 FFI
  边界（`yu-font-freetype`），未开放通用 unsafe，因此本轮**没有**调用它，
  Android 持久 Vulkan PipelineCache 仍未启用。
  当前状态是：描述符接线完成，等宿主提供 `wgpu::PipelineCache` 时即可
  `cache: Some`；需要主人决定是否：
  - 允许在极小、可审计的装配层边界新增一处 `unsafe`（或独立安全封装
    crate）；或
  - 保持红线，等待 wgpu 提供安全 API；或
  - 由外部宿主（不受本仓库红线约束的装配代码）创建缓存后注入。
- 建议的持久化设计（待 blocker 解除后执行，非本轮性能调优）：
  - 缓存键：`wgpu::util::pipeline_cache_key(&adapter_info)` + `plan_hash`
    （仅 Vulkan 返回 key；非 Vulkan 自动禁用）；
  - 读取：数据来源必须是上一次 `get_data` 的本地文件；损坏/不匹配走
    `fallback: true`，失败不影响启动；
  - 写入：`tmp + rename` 原子替换；仅缓存管线字节，不缓存游戏资产/存档；
  - 只记录首/二次启动的管线编译分段耗时（Phase 6 再作为性能数据验收）。

## 2. Android 平台

### 2.1 16 KiB page size 对齐

- 现状实测（旧产物 `android/app/build/outputs/apk/release/app-release.apk`，
  2026-12-16 构建）：
  - APK 内未压缩 `.so` 的数据偏移均按 16 KiB 对齐（`mod 16384 == 0`）；
  - NDK `libc++_shared.so` 的 `PT_LOAD` Align 为 0x4000；
  - **`libyu_host_android.so` 的 `PT_LOAD` Align 为 0x1000（4096）** —— 不满足
    16 KiB 设备加载要求；
  - 旧 APK 仍残留已废弃的 `libserica.so`（当前 `tools/android/build.sh`
    已 `rm -f` 清理，重建后会消失）。
- 修复：`tools/android/build.sh` 的 Rust 链接参数增加
  `-C link-arg=-Wl,-z,max-page-size=16384` 与
  `-C link-arg=-Wl,-z,common-page-size=16384`（同时补上 Android 构建
  `--locked`）。重新构建 so 后需用 `readelf -l`/ELF 解析确认所有
  `PT_LOAD` Align 为 0x4000；本轮记录命令与结果（见 PROGRESS）。
- 本机验证范围：当前 pinned Rust 1.95 工具链未安装 Android std target，
  未在本机重建 `libyu_host_android.so`；已用 NDK 28 `aarch64-linux-android24-clang`
  探针确认 `-Wl,-z,max-page-size=16384` 产出 `PT_LOAD Align 0x4000`（该 clang
  默认也是 0x4000；旧 2026-12-16 产物的 0x1000 说明旧构建未对齐）。
  重新构建 so 后必须复测 PT_LOAD Align 与 APK 16 KiB 对齐。
- 说明：该修改是平台正确性（16 KiB 设备可加载），不是性能优化；不改
  游戏数据/存档格式。

### 2.2 许可/包体/真机回归

- `THIRD-PARTY-NOTICES.md` 已包含 FreeType 2（经 `third_party/freetype-sys`
  捆绑源码，FTL/GPL 双许可按 FTL 使用）、libpng、naga、FFmpeg（LGPL 静态
  链接说明）、yu-emote/Serica（GPL-3.0-or-later）等条目；已移除 swash fork
  条目。
- 真机矩阵（Android 16 KiB 设备、E-mote、影片全格式、GLES/Vulkan 路由）
  需要实际设备；本环境无法验证，按任务纪律记录为 **SKIP/待真机**，不写成
  通过。

## 3. iOS 平台（计划 + blocker）

- 现状（`crates/yu-platform/host-ios`）：
  - 会话/输入/存档/日志复用 `yu-host-mobile`；C ABI 骨架可用；
  - `attach_layer` 固定返回 `UNSUPPORTED`（`present.rs` 已列出接线步骤）；
  - crate `#![deny(unsafe_code)]`，而 wgpu 30 的
    `create_surface_unsafe(SurfaceTargetUnsafe::CoreAnimationLayer(...))`
    是 `unsafe` 调用；在“不新增 unsafe”红线未获例外前不能直接在仓库内实现；
  - 无 macOS/Xcode 环境，无法编译/验证 Metal 上屏与音频会话中断。
- 计划（获准后）：
  1. 在宿主平台边界评估唯一受审计的 `unsafe` 入口（或独立的平台封装），
     接入 `CAMetalLayer` surface；复用 Android 的 present-blit 端口，避免
     复制 shader/管线；
  2. 音频：`yu-host-mobile` 的 cpal 路径 + AVAudioSession 中断/恢复
     (`AVAudioSessionInterruptionNotification`) 状态机；挂起时停时钟/音频
     闸门，恢复时丢弃暂停墙钟（与 Android `suspend/resume` 同口径）；
  3. 验证：macOS 上 `tools/ios/build.sh` + 模拟器首帧/输入/存档回归；
     未验证前文档继续明确“非产品骨架”，不写成默认可用。

## 4. wasm 决策

- 主人明确：**wasm 不需要做**。本阶段不投入真 wasm 渲染/字体/OPFS 工作；
  `host-wasm` 维持现状，不作为 Phase 5 验收项。

## 5. 继续普查（本轮发现与残余）

- **字体真实切换**：
  - 已落地：`yu-render-core` 核心只定义 `GlyphRasterizer` 端口；宿主装配层
    `yu-engine` 显式注入独立 crate `yu-font-freetype`
    （`FreeTypeRasterizer`，捆绑 FreeType 2，无运行时 fallback）。`unsafe`
    仅隔离在 `yu-font-freetype` 的 FFI 边界；`yu-font-swash` 与
    `third_party/swash` 已删除，`cargo tree -p yu-cli -e normal` 仅含
    `yu-font-freetype` + `freetype-sys`。
  - 已修复：自动文本 `TextGlyphDraw`/`TextGlyph` 逐字快照 `FONT[NAME/NO]`；
    页内换字体只影响后续提交字形，不再重投影已提交像素（`DIV-FONT-013`）；
  - 残余：VM `TextState` 的字体身份是扁平状态，尚未镜像 gfx 8 槽
    `TextStyle` 的逐槽 NAME/NO；`ROTATION/STROKE` 仍取当前页级样式而非
    逐字快照。
- **PipelinePlan**：`compute_pipelines` 为空（v2 文本走 `SurfaceSession`
  CPU 合成，已无 GPU compute 文本管线）；若以后新增 compute 管线，必须同步
  plan schema/校验/测试。
- **清理记录**：旧 GPU 文本残留 `shaders/text_glyph.wgsl`、`GpuContext.text_storage`
  探测与 `RenderPhases` 的 `text_gpu_*` / 未赋值旧字段已删除；旧帧回放兼容层
  已彻底移除：`Op::Copy/Image`、`CopyOp/ImageOp/ImageTargetBase/CopySource`、
  `TextDraw.image`/`TextImage`、`LayerTexts`/`clear_layer_texts`、
  `frame.text_draws`/`text_revisions`、旧 `TextComposer` 合成缓存/`ComposedLayer`/
  `GlyphPlacement`/`TextDrawCacheKey`/`text_base_cache` 开关、soft 旧 replay 与
  `GfxCapture::observe`/`snapshot_replays` 均已删除；`TextLayoutFrame.target`
  改为必填 `LayerId` 并移除兼容 `origin` 字段。测试只保留本地 `Proj*` 投影
  助手读取 `SurfaceCommand`，不再有产品兼容 DTO。
- **调试 env 开关**：`YU_OP_TRACE`/`YU_TEXT_TRACE`/`YU_CG_FILE_TRACE`/
  `YU_GFX_CMD_TRACE`/`YU_SP_TRACE` 仍留在核心 crate（Phase 1 未完全收口到
  `RenderTuning`）；不影响正确性，作为 Phase 5/后续清理项记录。
- **缓存/性能**：本阶段不做优化；仅新增 plan/校验与平台正确性修改。
