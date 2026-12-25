# v2 表面模型与字体重构收口

> 占位符约定见 `AGENTS.md`。

## 变更摘要

- **表面模型 v2**：命令时刻表面 / 根 `:/W0` 与组合成、呈现投影；旧回放模型 golden 退役，按 v2 命令时刻表面模型重新锁定 `cases/*.json`、`eris_first_screen`、`v2_surfaces` 期望。
- **字体重构**：`yu-font-freetype` 显式后端接入，命令时刻文本绘制路径收敛；清理旧回放 / 旧兼容文本缓存与死字段。
- **尺寸 / 失败边界**：按官方 `0x2000` 取证口径检查（解码器宽高双检；通用分配 / `RESIZE` / `TRIM` 按官方只查宽度）；checked 分配与 `try_reserve` 失败路径，失败保留旧表面；`png_libpng` 改 C shim `setjmp` 错误接管；`yu-rt` 数组维度 checked 乘积 / 分配失败显式诊断。不引入非官方自设内存 / 元素上限。
- **Android / 移动端配置**：`RunConfig` 透传 `plan_ir` / `gpu_adapter` / `emote_key` 并补 Intent Extra；统一 / 明确 `font_lock`、`bilinear_scale` 默认值；移除 soft 产品后端后的文案、文档与测试对齐；`png_backend` 文档对齐。
- **范围说明**：本轮范围为表面模型与字体重构；`DIV-RT-090` / `DIV-GFX-108` 等语义残余取证与修复不属本轮范围，未保留任何未取证的 LET / Plan IR 语义改动。

## 正确性证据

- v2 门禁与 golden 重新锁定：
  - `yu-cli case <project-eris> --all` → **9 passed / 0 failed**
  - `yu-gfx --test eris_first_screen`（带样本）→ **4 passed**
  - `yu-backend-wgpu --test v2_surfaces` → **13 passed**
  - 期望变更对应已记录证据：`DIV-GFX-109`（透明灰归一化）、`DIV-GFX-110`（根 / 组 `CGACT ID` 命令内前置重算）、`TASK/RESTART` 续帧修正、`A<=0 + Normal` 不发射有效像素。
- 尺寸 / 失败边界（`DIV-GFX-111`）：官方 `0x2000` 上限与失败保留旧面证据；`yu-gfx` lib **137 passed**、集成测试全绿；`yu-rt` value **13 passed**；C shim 通过 MSVC 单独编译检查。
- 全量验证：`cargo test --workspace --all-targets --locked --offline --no-fail-fast` → **290 suites / 1654 passed / 23 ignored / 0 failed**（带样本 env 与官方存档快照）；`yu-host-mobile --lib` **36 passed**；`yu-host-android --test session` 无样本 2 passed（显式 SKIP）/ 带样本 2 passed；`yu-host-ios --test session` **4 passed**；`logging_guards` **3 passed**。
- 真实样本冒烟：release `yu-cli case <project-eris> --all` **9/9 PASS**；headless 60 帧成功（800×600，ops 4，rgba sha256 `9cb4dbcb…`）；desktop 60 帧 `--no-sound` 成功（avg_fps 44.1，steady p50 16.69ms / p95 17.22ms）。

## 破坏性变更

- **soft 产品后端移除**：`--backend soft` / `backend=soft` 显式报错；仅保留 `yu-backend-soft` 作为 tests-only 参考，不再作为运行时 fallback。
- **尺寸上限**：按官方 `0x2000`（8192）取证口径检查：解码器宽高双检，通用分配 / `RESIZE` / `TRIM` 只查宽度；超限报错并保留旧表面 / 旧尺寸。
- **PNG 配置**：旧 `png_fast` 移除；`png_backend` 默认 `image`，`libpng` 需 run-config / CLI 显式开启；Android 壳无对应 UI 开关。

## 已知边界 / 未验证平台

- **Android 真机、NDK / APK 构建与 `png_libpng` Android NEON 路径未在本机验证**（Windows 上 `png_libpng` 模块不编译；C shim 仅做 MSVC 编译检查）。Android 可做的静态 / 宿主测试已完成。
- 既有第三方 / 构建 warning 未改：`third_party/freetype-sys` 14 条 FFI warning；`dump_script_paths` example 跨 crate 同名输出文件名 collision warning。项目代码 `cargo check --workspace --all-targets --offline` 无项目 warning。
- 缺样本用例保持显式 SKIP（如 `yu-format` 官方 `.sd` 语料缺 `save50001.sd` 时、`yu-host-android` 无样本时）；严格模式需设置 `YURIS_REQUIRE_SAMPLES=1` 并提供对应语料。
- 测试 / 夹具收口补充：`yu-trace/tests/golden/synthetic_frame.jsonl` 版本字段更新；`yu-sound` OGG 测试按当前命令时刻预取语义更新；`logging_guards` silent-fallback 白名单按 v2 表面 / 字体重构现状重锁。

## 验证命令（原始结果）

```text
cargo check --workspace --all-targets --offline -> PASS (项目代码 0 warning；仅 third_party/freetype-sys 14 条既有 warning)
cargo build --workspace --all-targets --offline -> PASS (另有既有 example 同名 collision warning)
cargo test --workspace --all-targets --locked --offline --no-fail-fast -> 290 suites / 1654 passed / 23 ignored / 0 failed
cargo test -p yu-host-mobile --lib --offline -> 36 passed
cargo test -p yu-host-android --test session --offline -> 无样本 2 passed (SKIP 显式打印)
cargo test -p yu-host-android --test session --offline (带 <project-eris> 样本) -> 2 passed
cargo test -p yu-host-ios --test session --offline (带样本) -> 4 passed
cargo test -p yu-cli --test logging_guards --offline -> 3 passed
cargo build --release -p yu-cli --offline -> PASS
yu-cli case <project-eris> --all -> 9 passed / 0 failed / 9 total
yu-cli run <project-eris> --mode headless --frames 60 -> PASS (800x600, ops 4, rgba sha256 9cb4dbcb...)
yu-cli run <project-eris> --mode desktop --frames 60 --no-sound -> PASS (avg_fps 44.1)
```
