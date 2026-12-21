# Phase 5 · Switch 移植计划（只制定计划，不实现）

> 主人明确：Switch **只制定计划并不做**；参考 issue #9 中链接的社区 Switch
> 移植仓库（下称 `<switch-community-fork>`；该 fork 自述由本仓库早期提交派生、
> 现独立维护，不保证与本仓库同步）。本文件只记录事实与计划，不改代码、
> 不引入 deko3d/FFI/unsafe、不修改 Cargo.toml。

## 1. 社区 fork 事实（只读参考）

来源：issue #9 链接的公开仓库（2026-12-21 读取其 README / docs/BUILD.md /
docs/UAM.md / docs/PATCHES-libc.md / Cargo.toml / CI）：

- 许可证：GPL-3.0-or-later；README 明确“源于 `yuris-kernel`，已独立维护、
  不跟踪/不合并上游”。其 NOTICE 记录上游基准提交为
  `df9d702a7485641bbe364f65849913ae549b52c8`。
- 目标形态：Switch 原生 NSP（Horizon），独立 host/bin；不是把本仓库
  现有 host 直接改名。
- 工具链：Docker + devkitPro `devkita64:20260219` + 固定 Rust nightly
  (`nightly-2026-11-25`, `-Zbuild-std=std,panic_abort` + 自定义 target spec
  `aarch64-nintendo-switch-newlib.json`）。
- libc 补丁：`[patch.crates-io] libc = { git = "...rust-libc", branch = "switch" }`；
  补 aarch64 Horizon 的 `stat/dirent/pthread` 布局与 `horizon` 模块导出；
  `env.sh` 把该 libc 注入 `-Zbuild-std` 的 `library/` 拷贝。
- 图形后端：自写 `crates/yu-backend-deko3d`（first-party `wgpu-hal` 自定义
  后端，`wgpu 31`/`wgpu-hal 31`/`wgpu-types 31`；通过
  `Instance::from_hal` 注入 wgpu `Instance`；依赖 `yu-shader` 生成 GLSL 并用
  GLSL hash 查 DKSH）；另有 `crates/yu-shader`（naga `glsl-out` + `wgsl-in`，
  构建期/工具期共享）。
- Build-time DKSH 链路（**无运行期 shader 编译器**）：
  1. `yu-shader`/`yu-render` 枚举 `pipeline_programs()` 与 override 常量，
     用 naga 生成每个 stage 的 GLSL；stage key = `SHA-256(generated GLSL)`；
  2. 离线 Docker 镜像（`syhily/libuam` = devkitPro/uam 1.1.0 + SwitchWakerHD
     patches，固定 commit）里 `shader-dksh` 通过 libuam C API 编译全部 stage
     成 `.dksh`，写 `manifest.tsv`（`<key>\t<key>.dksh`）；
  3. 产物提交到仓库并打进 NSP 的 `romfs:/shaders/`；构建前
     `shader-dksh-check` 重新生成 GLSL 校验 manifest 完整/无陈旧/无重复；
  4. 运行时按 GLSL hash 查 `manifest.tsv` 加载 `.dksh`；未命中返回 wgpu
     `Linkage` 错误并写 SD 错误日志，不回落运行时编译器。
- 其文档记录当前集为 27 个 stage（含 quad 变体、transition/scale/paint/
  lerp/merge/composite/transform/resample/present/text_glyph/exact compose
  等）；`uam` 编译需 8 MB 工作线程栈（递归深），且必须带补丁避免堆损坏/
  非确定性输出。
- 其他：SDL2（devkitPro `switch-sdl2`，static link）+ deko3d surface；
  字体用 devkitPro `switch-freetype`（FreeType License）；本地化/许可打包到
  `romfs:/licenses/`；Horizon 存档与错误日志走 SD 路径；视频/音频等随
  host 单独实现。

## 2. 与本仓库的差异/约束（必须由主人拍板）

1. **红线**：本仓库 Phase 0–4 红线是“不新增 `unsafe`”、不改 `AGENTS.md`、
   跟踪文件只用占位符。deko3d `wgpu-hal` 自定义后端、`libc` 补丁、FFI、
   SDL2 绑定、DSH 编译器链都必然包含大量 `unsafe`/外部工具链；该 fork 还
   升级到 wgpu 31 / Rust nightly / edition 2024。若未来在本仓库实现，必须
   先由主人放宽/定义平台边界（独立 crate/子模块/外部构建）的 unsafe 规则。
2. **当前版本**：本仓库 wgpu 30.0.1、stable Rust 1.95.0、workspace
   0.6.2；没有 `yu-backend-deko3d`/`yu-shader`/Horizon host/target spec。
   不能直接复制 fork 的代码（本仓库纪律禁止整套搬代码；且其已大幅分叉）。
3. **字体**：fork 的 FreeType 路径与本仓库一致——产品后端已经是独立
   `yu-font-freetype` 显式 crate（捆绑 FreeType 2，无运行时 fallback；
   `unsafe` 仅隔离在该 crate 的 FFI 边界）。Switch 目标需决定的是 FreeType
   的构建方式（devkitPro `switch-freetype` 系统库 vs 交叉编译 bundled 源码）
   与许可/打包方式，不再保留 swash 路径。
4. **本仓库现状可复用基础**：
   - `PipelinePlan`（本阶段已实现，`yu-cli shader-plan --format json`）：
     设备无关布局/变体/常量清单，可作为未来 DKSH 生成与 manifest 校验的
     唯一输入；
   - 显式 `SurfaceStore`/`SurfaceSession` 与命令时刻表面（Phase 2–4）；
   - 当前无运行期 shader 编译器；`shaders/*.wgsl` 为 naga 输入；
   - E-mote/影片/软后端裁剪可沿用 `yu-engine` feature gate。

## 3. 计划（仅计划，按阶段验收；不设时间承诺）

### S0 · 决策门（先于任何代码）

- 主人明确：是否允许独立的平台移植 crate/子模块包含受审计的 `unsafe`；
  允许的话边界在哪（`yu-backend-deko3d` / Horizon host / libc patch）；
- 是否允许为 Switch 目标升级/双版本 wgpu（本仓库当前 30.x vs 社区 fork 31.x）；
- 字体构建方式：显式 FreeType crate 对接 devkitPro `switch-freetype` 或交叉编译 bundled 源码；
- 是否接受“无真实硬件验证时只保持实验分支/不发布”。

### S1 · 设备无关部分（可先在主仓完成）

1. 固定 `PipelinePlan` schema 与 `plan_hash`；为每个 shader 增加 stage
   枚举/GLSL 生成器（naga `glsl-out`），生成 GLSL SHA-256 key；
2. 实现离线 `shader-dksh-check` 等价工具逻辑（纯 Rust 侧生成期望 manifest，
   不依赖 libuam 即可校验完整性/陈旧/重复）；
3. 把 `PipelinePlan` 与 `RenderTuning`/平台能力分离：plan 声明目标格式、变体
   矩阵、所需 feature；启动期校验当前 device 满足 plan；
4. 扩展 `shader-plan` 工具支持按目标输出 stage 清单（JSON），供外部
   Docker/uam 流水线消费；不把 libuam 引入主仓构建。

### S2 · 外部构建链（独立于主仓，需主人授权）

- 设计独立容器/构建脚本：devkitPro + 固定 Rust nightly + `-Zbuild-std` +
  Horizon target spec + 修补 libc；只在容器内编译，不把外部工具链写进
  主仓 CI 必跑项；
- 生成 DKSH 的 Docker 镜像（固定 libuam commit，记录许可/来源），产物
  路径与 manifest 规范；构建前跑 S1 校验，产物不进入运行时编译；
- 运行期按 GLSL key 加载 DKSH，缺失显式报错并落盘诊断，禁止运行期
  shader 编译器回退。

### S3 · 后端与宿主（需主人授权 unsafe 边界）

- 评估在自己的独立 crate 实现 `wgpu-hal` deko3d 后端（参考社区事实，不
  复制代码），或复用/对接社区 fork 作为外部依赖；验证 wgpu 版本兼容层；
- Horizon host：窗口/触摸/手柄输入、存档（Horizon SaveData 或 SD 文件
  抽象）、错误日志、生命周期；
- 平台端口：`AudioOut`/`Presenter`/`SaveFs`/`Clock` 复用现有 v2 端口，不
  在渲染核里加平台 `cfg` 分支。

### S4 · 验收（无硬件时如实 SKIP/实验）

- 交叉编译 check（容器内）→ 构建期 DKSH manifest 校验 → 真机 smoke
  （启动/标题/对话/文本/缩放/过渡/存档/设置）→ 无 `precompiled DKSH missing`
  错误日志；
- 硬件不可得时明确记录“未真机验证/实验分支”，不写入 README 可用列表、
  不宣称平台验收通过；
- 性能数据只记录，不纳入 Phase 5 调优验收。

## 4. 明确不做

- 本轮不新增/修改任何 Switch 相关代码、依赖、CI job、target spec；
- 不引入 deko3d/uam/libnx/FreeType 构建依赖；
- 不修改 `Cargo.toml`/`Cargo.lock` 适配 Horizon；
- 不把社区 fork 的代码搬入本仓库。
