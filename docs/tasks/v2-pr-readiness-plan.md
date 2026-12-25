# v2 PR 就绪任务书（阻断项逐项攻克）

> 分支：`v2-rewrite`。目标：把 v2 整理成可提 PR / 可合并的候选，**正确性优先于性能与门禁形式**。
> 原则：语义分歧一律回官方二进制/官方行为/真实样本取证；旧回放模型的 golden 不作为 v2 语义真值；不以随意设上限替代官方取证；不引入游戏特化或运行时双路径。
>
> **范围校正（2026-12-25）**：v2 分支本轮主要改动是表面模型与字体重构；T4 语义残余取证/修复不属本轮范围，已作废。此前基于单版本静态推断做出的 LET/Plan IR 语义改动已全部撤回，本任务不再修改任何未取证语义。

## 现状基线（2026-12-25 审查）

- 旧门禁仍 RED：`<project-eris> case --all` 9/9 FAIL（`display_json_sha256`/`ops_total` 全不等；2/9 `png_sha256`、2/9 `save_state_sha256` 不等）；`yu-gfx::eris_first_screen` 带样本 2 FAIL；`yu-backend-wgpu::v2_surfaces` 3 FAIL。
- 已知语义缺口：`DIV-RT-090` 的 `LET` 跨类型写语义、v555 `SCRIPTPOS` 恢复语义未对拍；`DIV-GFX-108` 的 `SIZE3/4/5`、全透明 `TRIM`、`SAVE/LOAD`、`SWAP` 等微场景未闭合；`TEXCOPY/TEXSSCOPY`、组 `MID`、`RID` 尺寸 provider 仍为降级/未实现。
- 稳定性/内存：`SurfaceStore::filled_texture` 对超大 `SX/SY` 无 checked 分配/上限；`png_libpng` 无 `setjmp` 错误接管；Android 默认 512MiB 资产缓存 + 256MiB scratch 池；`yu-rt` `element_count` 超限回落 2^26 元素仍可能巨量分配。
- Android/配置：`RunConfig` 缺 `plan_ir`/`gpu_adapter`/`emote_key`；`font_lock` 默认值 CLI 与 mobile 不一致；`bilinear_scale` 默认 UI/host 不一致；`png_backend` UI/文档不一致；soft 移除后有多处旧文档/旧测试/旧文案；`host-mobile` 的 `mod tests` 缺 `#[cfg(test)]`；`host-android` session 测试仍断言 `backend=soft` 且带样本运行挂起。
- 已验证可用：`cargo check --workspace --all-targets --offline` 通过；`cargo test -p yu-host-mobile` 35 passed；JNI 25 个导出与 Java `NativeHost` 声明逐一匹配。

## 任务清单（按顺序攻克）

### T1 · 退役旧 golden 硬门禁，建立 v2 语义证据门禁

- [x] 复核导致漂移的语义修复证据：
  - `DIV-GFX-109`（`CG[FILE]` 透明灰归一化；0.495 `FUN_0040c748` / 0.479 `0x428468`）
  - `DIV-GFX-110`（`CGACT` 组/根 `ID` 命令内前置重算；0.495 `0x42c400→0x408b1d`、0.479 `0x4285ec→0x433ac1→0x4228c1`）
  - `TASK`/`RESTART` 语义修正（0.495 `0x450c46/0x450c55`：`RESTART` 槽存在即续帧、新建任务本身不续帧）
  - `eris_first_screen` 缺失 `alpha=0 Normal` 操作：官方 CPU 合成对 `A<=0 + Normal` 不产生有效像素，v2 `transparent_normal` 过滤与 `docs/render-parity.md` 一致；同步更新旧操作数断言
- [x] 处置旧 golden：
  - `cases/*.json` 旧回放模型期望退役，按 v2 命令时刻表面/呈现投影重新锁定 9 个用例（仅 `display_json_sha256` / `ops_total` / 2 个 `png_sha256` / 2 个 `save_state_sha256` 按上述证据更新）；`case --all` **9/9 PASS**
  - `yu-gfx/tests/eris_first_screen.rs` 更新为 4 total ops / 3 screen ops；golden `eris_first_screen_display.json` 重新生成（差异为移除 `A=0 Normal` 占位 op + 记录 Verbose 轮询诊断，无 warning/error/fatal）
  - `yu-backend-wgpu/tests/v2_surfaces.rs` 3 个失败均为 DIV-GFX-110 旧期望：根/组 `CGACT ID` 前置重算应读当前合成结果；transition 用例改为 SHOT 先 `E=0` 复制再显示、避免把目标自身黑色空面纳入根合成；`v2_surfaces` **13/13 PASS**
- [x] 新增/保留 v2 语义断言：根/组 `CGACT ID` 命令内重算、透明灰归一化、`TASK/RESTART` fixture、首屏呈现投影有效 op 与 Verbose-only 诊断。
- 验收结果：`<project-eris> case --all` 9/9 PASS；`yu-gfx --test eris_first_screen` 4 passed（带真实样本）；`yu-backend-wgpu --test v2_surfaces` 13 passed；所有更新期望均附官方证据锚点。

### T2 · 对齐 Android / 移动端设置与平台文档

- [x] `host-mobile::RunConfig` 增加并透传：
  - `plan_ir`（bool，缺省 true，透传 `EngineOptions.plan_ir`）
  - `gpu_adapter`（字符串，透传 `EngineOptions.gpu_adapter`；MainActivity 增加 Intent Extra）
  - `emote_key`（JSON/Intent 接受十进制或 `0x` 十六进制 u32，透传 `EngineOptions.emote_key`；非法值显式报错）
- [x] 统一/明确默认值：
  - `font_lock`：`RunConfig` JSON 缺省改为 `false`（与 CLI `--font-lock` 一致）；Android UI 仍默认 true 并由 Intent 显式传入；老 JNI `nativeInit` 路径显式保持 true（兼容旧壳）；
  - `bilinear_scale`：host/CLI 缺省 false、Android UI 默认 true 由 Intent 显式传入，文档已写明；
  - `quiet`/`log_level` 行为保持并记录。
- [x] `png_backend`：Android 壳无 UI 开关这一事实写入 `android/README.md`；旧 `png_fast` 迁移说明改为已移除，内核默认 `image`，libpng 需待 T3 完成坏图错误处理后显式启用。
- [x] 清理旧 soft 后端残留：
  - `host-android/README.md`、`docs/cross-platform.md`、`android/README.md`、`HelpScreen.kt`、`MainActivity.java`、`host-mobile` 错误文案/注释已更新；
  - `host-android/tests/session.rs` 旧 `backend=soft` 断言改为 `backend=wgpu`；
  - GPU 失败提示不再建议已删除的 CPU 后端；soft 移除作为破坏性变更记录。
- [x] 配置对齐测试：`host-mobile` 单测增加 `plan_ir` / `gpu_adapter` / `emote_key` / `font_lock` 缺省与解析/拒绝用例；`cargo test -p yu-host-mobile --lib --offline` **36 passed**（含 `mod tests` 的 `#[cfg(test)]` 修复，3 条 warning 消除）。
- 说明：`settings` 词表（patch/save_codec/compat/gpu_backend）保持既有单源解析；Android 加密 PSB 现可由 run-config/Intent 提供 `emote_key`（无 UI 项，按诊断/外部壳配置路径）。

### T3 · 尺寸 / 内存上限与崩溃边界（先取证官方）

- [x] 官方取证超大表面/图像行为（详见 `DIV-GFX-111`）：
  - `FUN_0042bfc4` / `FUN_0040c680` / `FUN_0042f809` / `FUN_0043772c` /
    `FUN_0043c971` / `FUN_0043c539` 分配前比较 `0x2000`；解码器（YCG/PNG/BMP 等）
    宽高双检 0x2000；`SIZE/RESIZE/TRIM` 超限返回 -1 并保留旧表面/尺寸；
    `malloc/realloc` 失败报 `0x1965e` 并返回失败。
  - 仅个别分配器只查宽度，v2 统一为宽高都 ≤0x2000（与解码器一致的安全收敛）。
- [x] `SurfaceStore::filled_texture` / `apply_base`：
  - `yu-gfx::texture` 新增 `MAX_SURFACE_DIM`、`checked_rgba_len`、
    `alloc_texture`（checked 乘法 + `try_reserve_exact` + 显式诊断
    `gfx.surface.too_large` / `gfx.surface.alloc_failed`）；
  - `apply_base/create/reset_base/load/clear/copy` 返回 `Result`，失败保留旧表面；
  - 缓冲池/缩放/过渡/合成/图像动作改 checked 分配；`SIZE/RESIZE` 不再 clamp，
    超限显式失败且旧面不变；
  - 补边界测试：超大尺寸不分配且保留旧面、SIZE 8192 边界、RESIZE 高度超限、
    `u32::MAX` 尺寸溢出。
- [x] `png_libpng`：
  - 新增 `crates/yu-gfx/csrc/png_shim.c`（C 内 `setjmp(png_jmpbuf)`、
    `png_set_user_limits(8192,8192)`、保留原 transform、longjmp 不跨 Rust 栈帧）
    与 `build.rs`（仅 Android 编译 shim）；Rust 侧预检 IHDR/尺寸 + try_reserve；
  - 补 Android 测试：超大尺寸拒绝、截断 PNG 返回 Err 不 abort、合法 PNG 往返；
    损坏 PNG 由 `decode_asset` 回落 `image` crate。C shim 已用 MSVC 单独编译检查。
- [x] 失败路径与防御（不含非官方自设上限）：
  - 官方各路径按取证口径执行：解码器宽高双检 0x2000；通用分配器/RESIZE/TRIM 只查宽度；
  - 全部缓冲分配改 checked 乘法 + `try_reserve`，OOM/容量溢出显式诊断，不 abort；
  - `yu-rt::value::element_count` 只做 checked 乘积，溢出返回 Fatal `rt.var.shape`，
    不设任意元素数上限；实际分配失败由 `try_reserve_exact` 返回诊断，声明/重置失败不落槽；
  - 撤销本轮自设的非官方内存上限（Android 默认资产缓存改回 512MiB、scratch 池恢复既有
    8 块上限、移除 `element_count` 2^26 上限、移除无取证的高度双检扩展）。
- 验收：`DIV-GFX-111` 记录官方证据与验证结果；`yu-gfx` lib 137 passed / 全部集成测试
  通过；`yu-rt` value 测试 13 passed；Android 真机/交叉编译 libpng 路径未在本机验证
  （Windows 上模块不编译，已列入 PR 未验证平台清单）。

### T4 · 语义残余取证（已作废，不属 v2 表面/字体重构范围）

- [x] 2026-12-25 范围校正：v2 主要改动为表面模型与字体重构；T4 不执行。此前未取证的 LET/Plan IR 语义改动已全部撤回；DIV-RT-090/DIV-GFX-108 的语义待证项不再作为本轮 PR 阻断项，不修改任何语义代码。

### T5 · 测试、警告与文档收口

- [x] `host-mobile` `mod tests` 增加 `#[cfg(test)]`，清除 3 条 warning；清理 `yu-engine` 删除 soft 后的 `irrefutable if let`/unused mut 等既有 warning（按范围）。
  - 2026-12-25 追加：清理 `yu-engine` 8 条、`host-mobile` 1 条及 examples/tests 既有 warning；`cargo check --workspace --all-targets --offline` 仅剩第三方 `third_party/freetype-sys` 14 条既有 FFI warning（不动 vendored 代码）。
- [x] 修复 `host-android/tests/session.rs`：`backend=soft` 旧断言改为 `wgpu`；排查带样本运行挂起；补齐验证记录。
  - 2026-12-25 验证：无样本 2 passed（均显式 SKIP 输出）；带样本默认并行/单线程均 2 passed（约 3–5s，无挂起）；`yu-host-ios --test session` 旧 soft 断言同步改为 wgpu，4 passed。
- [x] 文档对账：
  - `DIV-GFX-108`、`docs/tasks/v2-pre-perf-cleanup-audit.md` 的当前状态唯一化（历史保留但明确“当前”结论）；
  - Android/移动端设置文档、soft 移除说明、png backend、默认值表；`android/README.md` png_backend 文案更新为 T3 已补 setjmp/尺寸上限、Android 真机未验证；
  - `PROGRESS.md` 追加本轮成果与原始验证结果。
  - 2026-12-25 验证：`logging_guards` 3 passed（trace 输出改走 log 门面；silent-fallback 白名单按 v2 实际数重锁）；`yu-format` 存档语料缺失时显式 SKIP；`yu-sound` OGG 预取断言与 `yu-trace` fixture 版本 golden 按现状更新；`yu-host-ios` 4 passed。
- 验收：workspace check/build 无新增 warning；文档不再自相矛盾。

### T6 · 全量验证与 PR 收口

- [x] `cargo check --workspace --all-targets --offline`：PASS（项目代码 0 warning；仅 `third_party/freetype-sys` 14 条既有 FFI warning）。`cargo build --workspace --all-targets --offline`：PASS（另有既有 `dump_script_paths` example 跨 crate 同名输出文件名 collision warning，未新增）。
- [x] `cargo test --workspace --all-targets --offline --no-fail-fast`：PASS，**290 suites / 1654 passed / 23 ignored / 0 failed**（带 `<project-eris>` / SDK / v2 样本环境及 `YURIS_SAVE_CORPUS` 官方存档快照；缺样本时用例显式 SKIP）。其中 `eris_first_screen` 4 passed、`v2_surfaces` 13 passed、`plan_ir` 14 passed、`yu-gfx` 集成/库与 workspace 全部通过。
- [x] `cargo test -p yu-host-mobile --lib --offline`：36 passed；`yu-host-android --test session`：无样本 2 passed（显式 SKIP 输出）/ 带样本 2 passed（约 3–5s，无挂起）；`yu-host-ios --test session`：4 passed（wgpu）。
- [x] release `yu-cli` 构建：PASS（`cargo build --release -p yu-cli --offline`）；GPU 环境 `yu-backend-wgpu` 测试已包含在全量测试中通过。
- [x] 真实样本验证：release `yu-cli case <project-eris> --all` **9 passed / 0 failed**；headless `run <project-eris> --frames 60 --shot/--json` 成功（800×600，ops 4，rgba sha256 `9cb4dbcb…`）；desktop `run --mode desktop --frames 60 --no-sound` 成功（avg_fps 44.1，steady p50 16.69ms / p95 17.22ms）。Android 可做的静态/宿主测试验证已完成；Android 真机、NDK/APK 构建与 libpng NEON 路径未在本机验证，列入未验证平台清单。
- [x] 更新 PR 描述草稿：见 `docs/tasks/v2-pr-description.md`（变更摘要、正确性证据、破坏性变更、已知边界、未验证平台）。
- 验收：所有门禁有明确 PASS/FAIL/SKIP 结论，无未解释 RED。

## 执行记录

- 2026-12-25：建立任务书。按 T1 先退役旧 golden，并复核 `DIV-GFX-109` / `DIV-GFX-110` / `TASK-RESTART` 官方证据；重新锁定 `cases/*.json`、`eris_first_screen` golden/断言与 `v2_surfaces` 根/组/过渡期望。T2 已完成 Android/RunConfig 设置补齐与文档清理（`plan_ir`/`gpu_adapter`/`emote_key`/`font_lock` 默认、soft/png 文档、36 passed）。T3 完成：官方 0x2000 尺寸上限/失败保留旧面取证（`DIV-GFX-111`）；`SurfaceStore`/compose/scale/imageop 改 checked+`try_reserve` 失败路径；YCG/YDG/QOI/BMP32/`image`/PNG 解码尺寸上限；`png_libpng` 改 C shim `setjmp`；撤销自设非官方内存上限（Android 默认资产缓存改回 512MiB、scratch 池恢复既有 8 块上限、移除 `element_count` 2^26 上限与无取证高度双检），`yu-rt` `element_count` 改为 checked 乘积/分配失败显式诊断；边界测试与 C shim 编译检查通过（`yu-gfx` lib 137 passed、集成测试全绿、`yu-rt` value 13 passed）。
- 2026-12-25（续）：**T4 按主人范围校正作废**（v2 本轮仅表面模型与字体重构，撤回此前未取证的 LET/Plan IR 语义改动，不改语义代码、不以 DIV-RT-090/DIV-GFX-108 语义项阻断）。T5 完成：清理 `yu-engine`/`host-mobile`/examples/tests warning；`logging_guards` 3 passed；`yu-host-android` 无样本/带样本 session 测试通过；`DIV-GFX-108` 与 `v2-pre-perf-cleanup-audit` 当前状态统一、Android `png_backend` 文档更新；`PROGRESS.md` 追加本轮成果。T6 完成：workspace check/build 通过（仅第三方/既有输出名 collision warning）；workspace 全量测试 290 suites / 1654 passed / 23 ignored / 0 failed；release `yu-cli` 构建；`case --all` 9/9 PASS；headless/desktop 60 帧冒烟通过；PR 描述草稿见 `docs/tasks/v2-pr-description.md`。未验证平台：Android 真机/NDK/APK 与 libpng NEON。
