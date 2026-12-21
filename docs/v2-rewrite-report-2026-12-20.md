# yuris-kernel v2 重构架构报告

> 日期：2026-12-20（修订 3：soft 保留模块/去 CPU 模式 + 优化不得先于大范围重构）
> 基线：`master` `28eb8a3`（v0.6.2）；已在分支 **`v2-rewrite`** 上继续规划（由 `master` 切出，未提交；v2 允许大改/删旧代码，不再以“回归恐惧”约束设计）。只读调研 + 并行子代理分析；本报告是规划与决策文档，不改动任何运行语义。
> 证据口径：`【事实】` 来自当前仓库代码/文档、远端 issue/PR 或可直接复核的二进制记录；`【取证】` 来自 0.495 SDK 官方 exe（SHA-256 `4f5eefa3544c7244a907477d89ccee97286f559df5e38b1b1fa674206981138f`）的 Ghidra 反编译/反汇编静态证据；`【判断】/【建议】` 是架构推导与候选方案，尚未实测；`【待测】` 必须真机/官方 trace 验证。
> 真名纪律：本文件为跟踪文档，游戏/路径均用 `AGENTS.md` 定义的占位符（`<repo>`、`<games>`、`<game-a/b>`、`<v481-natsu>`、`<v555-1>`、`<v555-kuro>`、`<v555-spin2>`、`<utf8-localized-build>`、`<project-eris>` 等）；真实名字只在 `AGENTS.md`。
> 术语：`对拍` 按 `CONTEXT.md` 定义指“与官方引擎行为的差异比对”，不同于 diff/golden 回归（`CONTEXT.md:16`）。

### 修订 3 要点（先读；覆盖前两版相关表述）

1. **【主人决策 2026-12-20】`soft` 模块先保留，但不再有 CPU 模式**：保留 `yu-render/soft` 作为**非产品/测试参考**（官方 kind0 图层本来就是 CPU 像素合成，soft 的纯 CPU 像素算法/官方证据回归仍有参照价值），**删除的是 CPU 运行模式与产品路径**：`Backend::Soft` 默认/产品入口、CLI/Android/iOS/headless 默认、`--reconcile`/双后端互拍、`GfxCapture` 的 `SoftRenderer` 回放、`ExternalImages` 产品路径、soft examples/旧机制测试；soft 模块**不整 crate 删除**，只保留 tests-only/reference 所需部分，不进入产品依赖树。
2. **【主人决策 2026-12-20】性能优化不得作为第一步**：先完成大范围重构（删除旧回放/旧 CPU 模式/旧代码、表面模型、文本/字体接口、VM 结构），**重构期间不做性能优化**（§13 清单全部后置为重构后的 Phase 6）；重构阶段只做语义/结构正确性与为验收所必需的最小观测埋点，避免“优化完又被重构推倒”。下面 §0/§10/§13/§14 已按此顺序改写。
3. 以下为修订 2 取证/普查结论（保留有效）。

### 修订 2 要点（取证/普查结论）

1. **官方表面模型已取证纠正**（§2.0）：官方**不是**全局一张表面，而是**每个 Layer 各自一张 CPU 像素表面（`layer+0x90`，malloc 的 BGRA8 缓冲）**；`+0x21c..+0x61c` 是 256 个派生的 D3D tile 纹理指针，`+0x61c` 是 E-mote 实时对象（不是组 RT）。根层 `W0` 也是普通 Layer，有自己的屏幕尺寸 CPU 表面；每帧更新阶段由 `0x408b1d` 递归 CPU 合成 kind0 子层到父/根 `+0x90`，再由 `0x4178c4` GDI `StretchDIBits` 呈现；`COPY2 :/W0/` 读的是**根层 CPU 画布**，不是 D3D 后缓冲/上一帧 `last_screen`。官方**无帧命令日志/回放/前缀/COW**；命令在处理器体内同步改写像素。
2. **旧文档与回放语义被明确纠正**（§12）：`SAVE[ID]` 真链是 `0x44c45c→0x44d73d→0x44db7c`（`0x4477c0` 是 LOAD 反序列化）；`SIZE/SIZE2` 官方是 CPU 重采样/新或复用缓冲并更新宽高，**不是 UV 别名/StretchRect**；`MERGE/TRANSITION/RECTPAINT` 原地写目标 `+0x90`，`COPY/COPY2` 分配独立新目标缓冲；`SWAP` 只换身份/属性不换 `+0x90`；`CGACT[TEXT]` 直接写层表面，无延迟文本列表；alpha=0 像素被 `0x40c748` 归一化为 `0x00808080`（透明灰），不是全零。
3. **字体改为无 fallback 的独立后端 feature/crate**（§3.4）：`yu-font` 核心与 `yu-font-freetype` / 可选 `yu-font-swash` 分开，由宿主/目标**编译期显式选择**；禁止运行时“FreeType 失败自动切 swash”等任何回退链；缺字回退（字体族 fallback）是另一层语义。
4. **Bevy 已按主人决定排除**（§5 仅保留一句结论，不再评估）。
5. **性能具体优化清单与超越官方验收**（§13）：VM、GPU/渲染、启动/资产/字体/音频/帧节奏、内存/SIMD/并发/编译器全部给出可执行优化项、收益估算与风险；没有官方同场基线前只承诺“同机不劣于官方 + v2 自身大幅改善”，不空口承诺全面超越。
6. **帧回放语义普查**：§12 给出全量字段/机制清单、必须保留的元数据、测试迁移、DIV 更正与 P0/P1/P2 优先级。

---

## 0. 执行摘要

### 0.1 一句话结论

v2 应以**一条 GPU 产品路径 + 命令时刻写每层版本化表面**为核心，重写渲染/文本/字体/VM 执行层，外围用端口化与分层验证替换旧的双后端回放与软后端对拍；**不引入 Bevy（已排除）**；VM 采用**先泵内批处理、再可移植 Plan IR 解释器**的务实路径，原生 AOT/JIT 只作为固定内容端口的可选后端，不作为上游默认。

### 0.2 关键判断（给决策者的 13 条）

1. **【事实】当前不是干净的 v1，也不是完整 v2，而是半迁移态。** 仓库实际有 25 个 workspace 成员，`docs/architecture.md:71` 仍写 13 个 crate；2026-10-25 的跨平台 v2 提案（`docs/architecture.md:140-398`）H1–H3 已落地、H4 部分、H5/H6 未做、H7 以 JNI + 真实文件系统而非 `android-activity`/`AAssetManager` 的另一种形态落地；iOS 仍是 `soft` 骨架（`crates/yu-platform/host-ios/README.md:6-9`、`host-ios/src/lib.rs:239-240`）；仓库内没有 Switch 代码。
2. **【事实+取证】官方表面模型是“每层一张当前 CPU 表面 + 根层 W0 合成画布”，不是全局唯一一张表面。** 每个 Layer 有独立 CPU BGRA8 像素缓冲 `D+0x90`（`L+0x34→D`），`+0x21c..+0x61c` 是 256 个派生 D3D tile 纹理指针，`+0x61c` 是 E-mote 实时对象；根层 `W0` 也是普通 Layer，由 `0x408b1d` 每帧更新阶段递归 CPU 合成 kind0 子层到父/根 `+0x90`，再由 `0x4178c4` GDI `StretchDIBits` 呈现；`COPY2 :/W0/` 读根层 CPU 画布（脚本执行期是上一更新阶段的结果），不是 D3D 后缓冲/`last_screen`。官方**没有帧命令日志/回放/前缀/COW**；`CG`/`CGACT`/`CGEND` 在命令处理器内同步读写 `D+0x90`。当前内核的 `copy_log/image_log`、`applied` 前缀、`baked_*`、`screen_snapshots`/屏幕契约、`last_screen`、`TextDraw` 层末合成、`TextDraw.image` 降级、soft 回放全部是**内核优化/补偿**，不是官方模型（见 §2.0/§12）。
3. **【判断】“及时写表面”应定义为“语义即时、物理批量”：** 每条像素命令在命令处理器返回前就确定目标层的持久版本（后续命令/`COPY`/`SAVE`/查询看到的是该命令后的状态）；GPU 侧在当前 tick 的有序 encoder 中只录制一次，不逐命令 `queue.submit`，但**不把命令攒到帧末按顺序重放**。版本化不可变 `SurfaceTex` + COW 是 GPU 内部实现（官方是单当前 CPU 表面、写时分配新缓冲并释放旧缓冲，或原地改写），必须逐动作保持外部像素/查询/存档语义，不能把 COW/UV 别名说成官方行为。
4. **【事实+判断】soft 保留模块但删除 CPU 模式/产品路径（修订 3）。** `EngineOptions::default()` 是 `Backend::Soft`（`crates/yu-engine/src/engine.rs:419-436`），`yu-cli run/dev/serve/case`、`GfxCapture`、Android/iOS 默认、桌面探针与大量 wgpu 测试都依赖 soft；`cases/*.json` 未写 `backend` 时默认走 soft（`crates/yu-cli/src/case.rs:322-325`）。因为**不再有产品 CPU 模式**，需删除 `Backend::Soft` 产品入口/默认、`GfxCapture` 软回放、`--reconcile`、CLI/Android/iOS 默认与大部分 CPU 产品代码；但按主人决定**保留 `yu-render/soft` 模块作为非产品/测试参考**（官方 kind0 是 CPU 合成，纯 CPU 像素/官方证据回归仍有参照价值），先迁抓帧/测试/默认再删产品路径，模块保留为 tests-only/reference（或独立 `yu-render-ref`）。
5. **【判断】“去除对拍”应精确定义为：删除 soft↔wgpu 双后端互拍与 `--reconcile`，把官方 trace/截图比较降级为按需离线证据 campaign；不要删除 `yu-trace` 回放与官方采集工具。** 否则会违背真值层级，失去 1:1 对齐的最后回归网（`docs/oracle.md:3-51`、`CONTEXT.md:16`）。
6. **【事实+取证】当前内核的“帧回放模型”清单：** ① `yu-gfx` 每帧由 `GfxState::frame()` 扫描 `copy_log`/`image_log`，重建完整 `CompositorFrame.passes`；每条 copy/image 生成 `PassTarget::Texture` pass，文本在层末统一合成；② wgpu 虽是每层常驻 GPU 纹理，仍是“常驻 + 后缀回放/前缀跳过”；③ soft 是每帧全量重放，`GfxCapture` 仍持 `SoftRenderer` 做存档缩略图整帧回放（`crates/yu-gfx/src/state.rs:1600-2388`、`crates/yu-render/wgpu/src/surfaces.rs:1-31`、`plan.rs:306-1008`、`crates/yu-engine/src/capture.rs:27-67,330-356`）。**这些都不存在官方对应**（§2.0/§12）。
7. **【事实+判断】字体改为无运行时 fallback 的独立后端 feature/crate：** `yu-font` 核心（发现/度量/`GlyphRasterizer` trait/缓存）与 `yu-font-freetype`、可选 `yu-font-swash` 分开，由宿主/目标**编译期显式选择**；禁止“FreeType 失败自动切 swash”或同平台编两套后端的回退链；缺字族 fallback 是另一层语义。FreeType 方向不变：`FT_Outline_Embolden(ppem*64/24)` + `FT_Matrix` shear、`NO_HINTING|NO_BITMAP`、度量迁 `ttf-parser`。
8. **【事实+判断】文本必须纳入统一表面命令序。** 官方 `CGACT[TEXT]` 在命令时刻把 glyph mask 直接写入目标 `+0x90` 表面（`0x4056b8→0x406184/0x407cf0`），文本与图像共享同一表面；当前实现记 `TextDraw` 到层末合成、图像加工后 `clear_layer_texts` 的启发式会丢失“字前图”，外字链 `CG→SIZE2→MEIDO→MERGE2` 被降级成 `TextDraw.image`。v2 用 `SurfaceOp { seq, kind, bounds }` 或等价的 `SurfaceCommand` 统一。
9. **【事实+判断】VM 的主矛盾是固定每命令成本而非单个 opcode 热路径。** issue #14 当前 master 数据：130 万命令启动突发 88.9ms（68ns/cmd）、12.3 万命令转场 16.8ms（137ns/cmd）；`LET≈69ns`、`IF≈92ns`、`LOOPEND≈21ns`、`IFEND≈18ns`。对 v555/A55 掌机是 25–43 万命令/tick、50–93ms。推荐顺序：**① pump 内批处理循环（低风险独立测量）→ ② 带类型守卫的变量/紧凑调用帧/`SysVar` 表 → ③ 按脚本惰性编译的 portable Plan IR（`FastOp` + `Slow` 回退）→ ④ 超级指令/内联缓存 → ⑤ 可选持久化 IR 缓存**；原生 AOT 只做固定内容端口/每游戏可选（相对优化解释器约 5–11% 增量，不是主收益），运行时 JIT 不进入默认路线。竞争分析显示固定开销只有约 10–15ns/cmd，仅靠 pump 批处理不够，必须叠 IR/数据布局。
10. **【事实】单点 fast path 收益已经递减。** 维护者 2026-12-12 明确说加完 `LET/IF/LOOPEND/INT/GOSUB/RETURN` 热路径和 0.6.0 的 `lvalue_plan`/简单表达式/命令缓存/平铺变量 slab 后收益小于预期，成本分散在调度 vtable 两次调用、effects drain、`exec_slot` take/write、`Rc<Cmd>` clone/drop、boxed `Value`、`GosubFrame`（>1KB）清零、翻译/标签查找。`Rc::clone`、`command_hits` 无条件累加、`prof_calls` 每条递增、v555 命令名 match 都是固定成本（`crates/yu-rt/src/task.rs:625-810`、`vm.rs:3415-3632`、`vm.rs:3293-3295,3578-3580`）。
11. **【已决策】Bevy 已按主人决定彻底排除**：不引入完整 Bevy、不引 ECS 子集、不再做选型评估；继续 `winit + wgpu + cpal/oboe` 薄栈（Android JNI/TextureView/oboe、iOS、Switch 自定义 `wgpu-hal` deko3d 路线不变）。
12. **【事实】性能现状是“桌面稳态已 60，突发仍是主问题”。** 桌面 `<project-eris>` 600 帧 p50 16.65–16.68ms / p95 17.05–17.13ms（60fps）；v555 正文 1500 帧优化后平均 57.4fps，残余长帧 `work≥20ms` 20 帧、tick p99 27.30ms；用户侧 Android 版本非突发稳定 60fps（产品观测，不作 issue 量化数据）；低端 ARM64 掌机（Cortex-A55）第三方移植 0.481 样本在加循环守卫后仍 28.7fps，tick 28.00ms、render 4.61ms、other 2.11ms（issue #14 评论 2026-12-19）。v2 目标需同时覆盖稳态 p50/p95 与突发 ns/cmd，而非只看平均 FPS；具体优化与“超越官方”验收见 §13。
13. **【事实】治理风险真实存在：** `yu-emote` 子模块实际 `GPL-3.0-or-later` 且含 GPL Serica，但 `THIRD-PARTY-NOTICES.md:16` 仍写 MIT/Apache 且“不属于构建”；Android 静态链 FFmpeg（LGPL）不在 notices/license 包；CI 仅 Windows 上 `build --workspace --all-targets` + 7 个 crate `--lib`，不跑 GPU/样本/case/性能；`docs/architecture.md`、`roadmap-batches.md`、`todo-*.md` 多处过期/与终态政策矛盾；`docs/divergences/DIV-RT-085...:5`、`docs/perf-audit-2026-11-25.md:343` 存在真实路径泄漏；`yu-emote-host/Cargo.toml` 版本独立硬编码 0.6.2；无 tracked `rust-toolchain.toml`。

### 0.3 推荐终局架构（文字版）

```text
L4 入口：yu-cli（--mode desktop / headless / case / bench / serve）
         host-web（未来真 wasm 壳）· host-android（JNI+TextureView）· host-ios（Swift C ABI）· Switch 端口（社区/可选）
L3 宿主：host-desktop · host-android/mobile core · host-ios · presenter/audio 端口
L2 装配：yu-engine（Engine/Session/RenderService 共享句柄/宿主端口）
L1 端口：AssetSource · Clock · SaveIo(SaveFs) · AudioOut · PlatformSvc · SurfaceSink · SurfaceReadback · PipelineCacheIo · MovieHost
L0 内核：yu-rt（pump batch + Plan IR）
        yu-gfx（语义状态 + SurfaceCommand 发出 + PresentationFrame）
        yu-render/core（Surface/TextureStore/TextComposer/PNG/scale；不含产品 CPU 后端）
        yu-render/wgpu（RenderService：SurfaceStore/TextureStore/GlyphAtlas/PipelinePlan/Readback/Presenter）
        yu-font（core：发现/度量/GlyphRasterizer/cache；后端独立 crate：yu-font-freetype / 可选 yu-font-swash，编译期显式二选一，无运行时 fallback）
        yu-sound（纯状态机+纯 Rust 解码；设备由 AudioOut）
        yu-save（.yssd 字节兼容 + SaveFs 端口）
        yu-vfs / yu-format / yu-log / yu-trace（旁挂）
测试设施：yu-render-ref（publish=false，tests-only CPU 参考核/解析像素，不叫 backend、不进产品依赖树）
```

### 0.4 需主人提前拍板的 10 个决策点

| # | 决策点 | 选项 | 建议 |
|---|---|---|---|
| D1 | 命名与版本 | 沿用“v2” / 另起“Engine v2 / 架构 3.0” / v2.0.0 | 先在文档中区分“2026-10 跨平台 v2 提案”与“2026-12 rewrite v2”，建议后者叫 `engine-v2 rewrite`；版本号建议 v2.0.0 |
| D2 | soft 去留 | 保留模块 / 降为 dev feature / 删除 | **保留 `yu-render/soft` 模块为非产品/测试参考**（官方 kind0 是 CPU 合成，纯 CPU 像素/证据回归有用）；**删除 CPU 运行模式与产品路径**（`Backend::Soft`/默认/CLI/Android/iOS/`--reconcile`/`GfxCapture` 软回放、大部分 CPU 产品代码），先迁 `GfxCapture`/测试/默认；soft 不进入产品依赖树 |
| D3 | “去对拍”范围 | 删全部比对 / 只删 soft↔wgpu 互拍 | 删 soft↔wgpu `--reconcile`；官方 trace/截图保留为离线证据 campaign，`yu-trace` 回放保留 |
| D4 | 表面语义 | 版本化 COW / 真原地写 / 等证据 | 官方已取证：每层当前 CPU 表面，动作有“分配新缓冲替换”与“原地写”两类；v2 用版本化 GPU 表面 + COW 只是内部实现，逐动作保持外部语义；`SIZE/SIZE2` 必须重采样而非裸 UV 别名（§2.0/§12） |
| D5 | FreeType | 硬切 / 独立 backend crate / 保持 swash | `yu-font` 核心 + 独立 `yu-font-freetype`（非 wasm 默认）；`yu-font-swash` 仅当 wasm/某目标显式选择时保留；禁止运行时自动 fallback；wasm 在 W1–W4 中拍板（§3.4） |
| D6 | VM 路线 | 继续 fast path / Plan IR / JIT / AOT | pump batch → Plan IR 默认；AOT 只做固定内容端口可选；运行时 JIT 不进默认 |
| D7 | Bevy | 已排除 | **已按主人决定彻底排除，不再评估/不引入** |
| D8 | 平台优先级 | Windows+Android / +Linux/macOS / +iOS / +真 wasm / Switch | 先 Windows+Android 主线；Linux/macOS 进 CI check/test；iOS/wasm/Switch 按 Phase 2 证据启用，不写“默认可用” |
| D9 | 发布合规 | 保留静态链 / 改外部依赖 / 裁剪 | 先修 notices/license（Serica/FFmpeg/FreeType）；保留静态链则补源码 offer 与许可文本；Android 16KiB 对齐纳入发布说明 |
| D10 | CI 资源 | hosted only / 自托管样本+GPU runner | 1:1 与真实样本必须有受保护自托管 runner（样本/GPU/官方引擎），否则“全绿”只是无样本假绿 |

---

## 1. 调研范围与基线快照

### 1.1 仓库与文档现状

- **【事实】工作区 25 个 member**：`yu-cli`、`yu-emote-host`、`yu-engine`、`yu-font`、`yu-format`、`yu-gfx`、`yu-log`、`yu-rt`、`yu-save`、`yu-sound`、`yu-trace`、`yu-vfs`、`yu-platform/{host-desktop,host-disk,host-wasm,host-android,host-ios,movie-plmpeg,movie-android,movie-libav,movie-ffmpeg,input}`、`yu-render/{core,soft,wgpu}`；`third_party/swash`、`yu-emote` 被 exclude（`Cargo.toml:3-30`）。
- **【事实】版本/依赖**：workspace `0.6.2`；`wgpu 30.0.1`、`winit 0.30`、`egui 0.37`、`cpal 0.15`；release `opt-level=3, lto="fat", codegen-units=1`，另有 `fast` 迭代档；`libz-sys=1.1.22` 为 `.sd` 逐字节一致固定，dev/test 关闭 `libz-sys`/`mimalloc` debug 规避 MSVC D8050（`Cargo.toml:32-105`、`crates/yu-format/Cargo.toml:9-16`）。
- **【事实】文档漂移清单**：
  - `docs/architecture.md` 仍称 13 crate，§2.5 标“待主人定稿”，且 137/276/372 引用已删除的 `device` feature、`android-activity`/`AAssetManager` 方案；
  - `docs/cross-platform.md:14-16,31` 与 Android 实际（JNI、真实 fs、FFmpeg→MediaCodec 顺序）不一致；`docs/sound-ledger.md:293-297` 仍写默认 `device` feature；
  - `yu-emote/README.md:46,82` 说 kernel wiring pending，实际 0.6.1/0.6.2 已接入；`roadmap-batches.md:41` 仍把 E-mote 写 `deferred(master)`；
  - `docs/font-contract.md:162-170` 写 `embolden((sy*0.04)...)`，代码是 `sy/48`；`font-contract.md:20-22` 说 CP932 唯一解码器在 `yu_font::cp932`，实际显示路径用 `yu_format::TextCodec`；wgpu `text_gpu.rs:13` 残留 `fontdue` 注释；
  - `docs/todo-inventory.md:213`、`docs/todo-format-generic.md:44` 仍把 `Unimplemented` 当保留态，与 `AGENTS.md` 五种终态政策冲突；`DIV-RT-082` 标 `deferred(master)`，而政策里 `deferred(master)` 原为 E-mote 专属；
  - 泄漏真实路径：`docs/divergences/DIV-RT-085-save-flush-reservation-release.md:5`、`docs/perf-audit-2026-11-25.md:343` 等（v2 Phase 0 需扫描清理）。
- **【事实】架构半迁移**：H1 `yu-engine` 已抽、H2 cpal 下沉/`--no-sound` 与 `@_OS_SOUND` 解耦、H3 `yu-cli --mode desktop` 已落地、H4 部分（`AudioOut`/`HostPathOverrides`/`font_bytes` 已有；`SaveFs` 未注入、无 `Clock`/`AssetSource`/`PlatformSvc`，`yu-engine`/`yu-rt` 仍直接 `std::fs`/`Instant`/环境变量，例如 `yu-rt/src/vm/handlers/file_io.rs:460`、`yu-engine/src/engine.rs:60-117`、`project.rs:126-267`、`patch.rs:712-734`）；H5 真 wasm 未做（`host-wasm` 只是 WS 呈现端，`crates/yu-platform/host-wasm/src/lib.rs:1-33`、`docs/cross-platform.md:286-295`）；H6 WS 链路未退役；H7 Android JNI 已真机可用，iOS 仅 C ABI+soft+CGImage 骨架。
- **【事实】分支/工具链卫生**：`master` 干净（未跟踪 `.vscode/`）；`next` 比 master 多 8 提交（含未合入 VM 表达式/命令预编译 `5d665bb`），`perf/vm-unified`、`feat/wasm-host` 陈旧；存在 prunable worktree；无 tracked `rust-toolchain.toml`，CI/release 用 `stable`；Android build.sh 无 `gradlew` 时依赖 PATH gradle、cargo build 无 `--locked`、settings 优先腾讯云 Maven 镜像（`tools/android/build.sh:189-191,254-257`、`android/settings.gradle.kts:3-8`）。v2 动工前需决定分支基线与 worktree 清理。

### 1.2 性能基线（不同设备/日期口径，禁止直接相加）

| 场景 | 环境/来源 | 关键数字 | 备注 |
|---|---|---|---|
| 桌面稳态 600 帧 | Windows RTX 5070 release，`docs/perf-report.md:7-10,56-67` | p50 16.65–16.68ms、p95 17.05–17.13ms，59.1–60.0fps；frame 600 host_tick 4.3ms、engine_tick 3.3ms、render 0.8ms、draw 0.3ms | 旧 40fps 根因是 Windows 定时器粒度/等待，不是 VM/渲染 |
| 桌面 T0 600 帧 | 2026-11-12，`docs/tasks/task-perf-2026-11-11.md:575-607` | work p50 1.86/p95 2.71ms；tick 1.03/1.69；render 0.58/0.75；菜单 p95 4.41、max 76.96；存档 p95 3.56、max 38.04 | 绝对值受机器状态漂移，只能同机 A/B |
| 桌面 `<v555-1>` | 2026-11-25，`docs/perf-audit-2026-11-25.md:35-61`、`PROGRESS.md:18132-18149` | 标题 59.5fps；正文 1500 帧优化后 57.4fps，tick p50 0.968ms，p99 27.30ms，`work≥20ms` 20 帧、spike 23 条；单 tick 25–43 万命令、50–93ms | 稳态 p50 已达 60Hz，平均 FPS 被长帧拉低 |
| 当前 master ERIS 语料 | issue #14 维护者 2026-12-12 | 1,299,799 命令启动突发 88.9ms（68ns/cmd）；122,954 命令转场 16.8ms（137ns/cmd）；LET 69、IF 92、LOOPEND 21、IFEND 18 ns/cmd | 已扣约 9ns profiler |
| Apple Silicon 第三方 fork | issue #14 正文 | idle 23,045 cmd/帧、3.81ms（~165ns/cmd）；fast-forward 峰值 284,512（53.8ms）；save-page 峰值 486,006、83ms；warm-boot 峰值 100 万–197 万、177–413ms | 旧/不同 master，以量级参考 |
| Android 真机（debug+profiling） | 历史记录 `PROGRESS.md:13876-13888` | 2000 条 spike total p50 10.2ms / p95 16.4 / p99 49.2 / max 322.2ms；最大帧 tick 281.8ms、811,375 命令 | 含 debug/profiling，不能作 release 基线 |
| Android 影片 | Redmi K80 120fps，`PROGRESS.md:19408-19443` | tick 2–3ms、movie 0–0.1ms、render 5–15ms；首 PCM 102ms（原 1835ms）；音画 -7ms；迟到丢帧 0；1080p60 VC-1 软解 4–9ms | 专项基线 |
| 低端 ARM64 掌机 | RK3566 Cortex-A55/Mali-G52/Rocknix Linux，`<v481-natsu>`，issue #14 2026-12-19 评论 | Vulkan zero-copy 基线 23.1fps；加 `es_sprite`/`es_button` 内容哈希守卫 28.7fps；tick 28.00ms、render 4.61ms、other 2.11ms；interval p50 34.55/p95 36.83ms；残量 `IF/IFEND≈3159、INT≈1722、LET≈1706、LOOPEND≈948、GOSUB/RETURN≈737` 条/帧 | VM tick 占 33.3ms 预算 ~84% |
| 用户 Android 产品观测 | 主人自述 2026-12-20 | 非突发场景稳定 60fps | 与掌机数字不矛盾：硬件档次/移植实现不同；issue 无 Android 60fps 原始表格，报告按“产品观测”记录 |
| 启动时间 | `docs/perf-report.md:145-158` | 窗口前 boot 98.9ms + renderer 570.3ms = 669.3ms（text_warm 143.9ms）；首可播放画面 ~1.04–1.22s；首帧脚本 0.37–0.55s | 当前 0.6.2 需重做完整冷启动分解 |
| 存档/抓帧 | `PROGRESS.md:10385-10436,13885-13886` | 历史 e754 capture 163.1ms、e1014 76.1ms → 按需读取后 0；同帧新建回退 0.4s/次；真机 SAVE ~2.4ms（debug） | 当前仍保留 soft 回放兜底 |
| 首次资产/文本 | `PROGRESS.md:10373-10433,10184-10262,14343-14358` | 入口帧 work 167.8→51.7ms、render 46.1→4.6ms；4×17.85MB 并行解码 57.5→21–24ms；170 字形菜单首烘 10.445ms；365 字形/949 draws text≈0.9ms；2000–2500 placement ~1.117ms | 新字形上传单帧 3.70ms；`prefetch` 默认关 |
| 内存/显存/APK | `PROGRESS.md:13718-13733,18968-18970,20672-20693` | 22500 帧标题循环 assets 509MB/57files、live 111MB、vram 224MB；另一轮 367/77/190MB；FFmpeg 后 arm64 APK ≈28.8MiB，so ≈19.8MiB；Serica 静态链后 so 26M（arm64）/30M（x86_64），libc++_shared 1.4M | 0.6.2 最新总包体未单列 |

### 1.3 现有 profiling 工具与口径

- **【事实】**`--frame-stats` 逐帧 CSV（最多 20 万帧，进程退出落盘）有 interval/work/tick/render/draw、wgpu 子阶段、readback/copy/upload、文本计数，但**无 GPU 实际时间、RSS/PSS、分配次数**，且 soft 阶段列全空（`crates/yu-platform/host-desktop/src/lib.rs:2213-2539`）。
- **【事实】**`--profile-frames` 只在 `dispatch` 包计时（1/32 抽样），不含取指/缓存/调度/effect drain；`--vm-profile` 强制每命令两次 `Instant::now()`（Android 注释估 40–50ns/条），只适合相对占比；`--spike-log` 每帧扫描命令增量 + 格式化 I/O；`--tick-split` 只拆大块；`--res-probe` 每 60 帧计数采样。
- **【事实】**`yu-cli bench` 的 `boot_ms` 只量表+入口脚本、不含 renderer/GPU；稳态是 120 帧紧循环无真实呈现，旧门槛 `boot<500ms、steady≥30fps` 已严重过时（`crates/yu-cli/src/bench.rs:62-170,253-275,347-391`、`crates/yu-cli/README.md:169-248`）。
- **【事实】**`yu-trace` 仅 dev-dependency，旁挂 JSONL；`--record-events` 是显式 opt-in；trace 的 M3 Platform 边界仍缺（`crates/yu-trace/src/record.rs:43-45,95`）。
- **【建议】** v2 基准必须新增：GPU timestamp query（每 pass/总帧 ms）、进程 RSS/PSS 与 GPU 分配峰值、feature-gated 计数分配器（每帧/每命令次数与字节）、进程启动打点（process start→boot→renderer init→font warm→first present→title interactive）、Android 硬件输入时间戳→present 延迟；并把 VM-only（`render:false`）、wgpu-no-present、e2e-present 三种口径分开。

### 1.4 远端 issue / PR 外部信号（全部 14 issue + 3 open PR）

| Issue/PR | 状态 | 核心信号 / 对 v2 的要求 |
|---|---|---|
| #14 | OPEN | VM Plan IR、单表面/命令时写、六个未决语义、跨版本 opcode 重排、A55 掌机数据、360 度性能基线、soft 去留路线（维护者说 v2 删除，社区移植者把 soft 当 correctness playground，需协调） |
| #13 | OPEN | 设备无关 PipelinePlan，构建期 shader 预编译（Switch DKSH/Android Vulkan PipelineCache/iOS Metal AOT/CI naga 校验）；`cache: None` 遗漏；等 settled renderer 后抽 |
| #10 | OPEN | swash→FreeType：删 fork/魔术数，Wine/GDI 合成粗斜体语义；wasm32 feature gate；遮罩/度量不变 |
| #11 | CLOSED | 两段名签/ruby 是游戏 `es_*` 脚本语义，不是引擎 builtin；已采用 `translate.json` v2 拆分 `match/name` + profile 驱动校验；`name-policy`/`ruby-policy` 不是官方语义，另开 feature request |
| #12 | CLOSED | `SAVE[ID]` 缩略图必须读命令时刻真实屏幕表面，不是 `last_screen`/上一帧；`SnapshotSource::read_screen()` 修复，Switch 验证 |
| #9 | OPEN | Switch 端口：需要 libc 补丁、deko3d `wgpu-hal` 后端、#13 pipeline plan、FreeType；维护者无真机，接受“未硬件验证”状态需谨慎 |
| #8 | CLOSED | `IF` 嵌套上限按版本 16/64；`GO #End` 要截断 `if_stack/loops`；旧存档可能携带污染 IF 帧，需校验/修复/拒绝策略 |
| #7 | CLOSED | 0.474 HD 构建 1.28 缩放是 build-specific 常量；144 个 exe 仅 3 个命中“唯一 double 1.28 + 恰好 6 处引用”指纹；默认保持 1.0，显式覆盖可优；旧数据清理影响 FPS |
| #6 | CLOSED | 第三方补丁 replace `bn.ypf` 不重算 payloadHash；`ChecksumPolicy::Strict/Loose` + `CompatMode::Auto` 先严后宽；宽松需告警并记录数据源 |
| #5 | CLOSED | 影片容器/编码兼容；Android 5xx ASF/VC-1/WMA 只有 libav 能播，`auto` 必须 libav 优先→MediaCodec→内置 plmpeg；WMA2 音频帧缓冲固定容量过小导致整帧丢弃（改为按解码器 `swr_get_out_samples` 上界动态分配）；A/V 同步、设备矩阵 |
| #4 | CLOSED | 读档后 FPS 下降：存档 UI 上千层未 `CGEND` 导致每帧全量层投影；按读者闭包裁剪 active_layers，1435 层→active 53，render 3.7–4.2→2.0–2.2ms |
| #3 | CLOSED | UTF-8 本地化商业发行版启动；移动端 Latin 字符崩溃/重读文本卡顿仍残留 |
| #2 | CLOSED | 非官方 Android 移植：独立启动窗口、资源解包、Vulkan 配置、16KiB 页对齐；许可问答存在口头宽松表述与 GPL-3.0/README 单独许可条款冲突风险，需书面澄清 |
| #1 | CLOSED | 官方本地化版对话框无文字（非字体问题），0.5.4 修复；回归需覆盖官方本地化版本与 backlog 路径 |
| PR #15 | OPEN | Linux 大小写敏感 `PAC/`/`YSBIN/` 目录识别 + `pac` 符号链接跟随；表明跨平台文件发现需统一/测试 |
| PR #16 | OPEN | 缺影片文件时 `MOVIEINFO[PLAY]` 永远返回 1 导致脚本死等；`MOVIE[FILE]` 未装载时 `playing=false`；需 VM fixture |
| PR #17 | OPEN | Mali Vulkan 驱动对 `transition.wgsl` 把 `texture_2d<f32>` 作辅助函数参数崩溃；拆直接全局绑定采样恢复；说明移动 GPU shader 兼容性需回归矩阵 |

跨 issue 汇总要点：
- **【事实】性能/VM**：真实语料回归强于合成 micro-test；各版本/build 差异应走 version family + data fingerprint + build fingerprint，不按游戏名硬编码；AOT 只作为固定内容端口可选；跨版本 IR/superinstruction/fast-path 按命令名+规范化结构匹配，不能依赖 opcode ID/script ID。
- **【事实】渲染**：官方命令时刻写表面；`CG[FILE]` 同步重载（每次重载发布新逻辑/可写版本，alpha=0 归一化为 `(128,128,128)`）；隐藏占位层 `A` 存在性规则；文本图像同表面；缩略图读命令时刻屏幕。
- **【事实】字体/文本**：外字链、位图字页、GDI 半角 advance 仍 `Likely`；翻译运行期 hook 只替换字节/参数，名签/ruby 交给游戏脚本；profile 是工具链产物；UTF-8 本地化私有码流 `deferred`。
- **【事实】平台/测试**：官方逐帧像素 oracle 必须针对该游戏 shipped exe runtime build，SDK 仅结构参考（同一 0.474 标签的 2014 HD build 与 2012 SDK 三处混合 kernel 不同）；1-LSB 差异可能来自 BGRA 进位/物理通道映射；透明像素归一化必须模拟官方 `0x4265b0`；帧像素对拍前先确认零 replay fault、零 layer-table row 差异。

---

## 2. 表面与渲染模型重构（核心）

### 2.0 官方表面模型取证结论（0.495 SDK，先于一切设计）

> 取证对象：0.495 SDK 官方 `yu-ris.exe`（SHA-256 `4f5eefa3544c7244a907477d89ccee97286f559df5e38b1b1fa674206981138f`，Ghidra 12.1.4 静态反编译/反汇编）。地址仅对 0.495 该构建负责，跨版本需重定位；证据等级：Confirmed/Likely/Unverified（详表见 §12/§14）。

**1）数据结构（Confirmed）**
- Layer 由 `node(0x38) + layer(0x640)` 组成，`node+0x34` 指向 layer；构造器 `0x465730` 清零并设默认 `+0x78/+0x7c=1x1`、`+0x80=0x100`、`+0x82=0x100`、`+0x89=1`、`+0xa4` kind 等；引用计数 `+0x50/+0x54` 初值 1。
- **`layer+0x90` 是每层独立的 CPU 像素缓冲指针（BGRA8，`width*4` 行步长，malloc 管理）**；`0x42bfc4` 分配/重分配并清零、设置 dirty rect。**不是 D3D 纹理句柄。**
- `layer+0x21c..+0x61c` 是 256 个**派生的 D3D tile 纹理指针**（`+0x21c + i*4`；`0x40a804` 释放循环、`0x40af1c` 从 `+0x90` 上传、`0x414ba4` 采样绘制）。**`+0x61c` 是 E-mote 实时对象指针**（kind==2，`0x40e02c` 置 2、`0x40a38c` 释放、`0x413dc8` kind2 分支），**不是组 RT**。
- 其余关键字段：`+0x78/+0x7c` 宽高、`+0x68/+0x70` X/Y、`+0x80` alpha、`+0x82` T、`+0x84` TA、`+0x86` 脏/混合标志、`+0x87` MODE、`+0x89` 可见、`+0xa4` kind（0=普通 CPU 合成层，1=静态纹理层，2=E-mote 实时层）、`+0x210` MID、`+0x218` 文件名、`+0x4c` TID、`+0x58..+0x74` 变换/位置、`+0x1b0..+0x20c` 仿射/滤镜/变换状态。

**2）表面模型（Confirmed）**
- **不存在“全局唯一脚本像素画布”**：每个 Layer 各有自己的 `+0x90`；根层 `W0` 也是普通 Layer（`0x4621d0` 创建，屏幕尺寸 `+0x90` 清零）。`COPY/COPY2`、`MERGE/MERGE2`、`TRANSITION/TRANSITION2`、`RECTPAINT*`、`TEXT`、`SIZE/SIZE2/RESIZE/TRIM`、`CG[FILE]` 都通过各自层 `D+0x90` 读写。
- **根层 W0 是软件合成画布**：每帧更新阶段 `0x408a1c` → `0x408b1d` 递归遍历组/子层，把 kind==0 可见子层（按 TID/TA/T/alpha/MODE 等）**CPU 合成**到父/组/根 `W0+0x90`；窗口呈现 `0x4178c4` 用 GDI `StretchDIBits` 把根 `+0x90` 画到窗口 DC。D3D 路径 `0x409cd8 → 0x413dc8` **跳过 kind==0**，只绘制 kind==1 纹理层 / kind==2 E-mote 层，使用 `+0x21c` tile 纹理；`0x408b1d` 的批处理 worker 队列（0x65..0x68）执行 CPU 混合。
- **组不是独立 GPU RT**：组是带 `+0x90` 的普通 Layer，由 `0x408b1d` 递归 CPU 合成到组自己的 CPU 表面；隐藏组不参与可见合成，但其 `+0x90` 仍可被 `COPY/SIZE` 等命令读写。
- **`COPY2 :/W0/` 的真实来源是根层 W0 的 CPU 画布 `+0x90`**：脚本执行期，根表面保存的是**上次更新阶段**的合成结果（新一帧更新尚未发生），所以自然形成“上一帧冻结画面”；不是 `DAT_00801dac` 后缓冲、不是 `last_screen`、也没有独立 `ScreenSnapshot`。首帧更新前 `W0+0x90` 是 `0x42bfc4` 清零的全零表面（alpha=0）。

**3）命令时刻写表面（Confirmed，按动作区分）**

| 命令/动作 | 对目标层 `+0x90` 的实际操作 | 证据函数/地址 |
|---|---|---|
| `CG[FILE=非空]` | 命令内同步解码 → 新分配/替换目标 `+0x90`，改宽高 | `0x42a514→0x42c2a8→0x40c7c9`；失败 `-1` 前不改旧 `+0x90`（Likely） |
| `CG[FILE=""]` | 建 1×1、先写 4 个零字节；随后 `0x40c748` 将 alpha=0 像素写为 `0x00808080`（BGRA `80 80 80 00`，透明灰） | `0x40c5f8`、`0x40c748` |
| `CG[MID]` | 把 mask 层 `+0x90` 的 alpha 字节写入目标 `+0x90` | `0x42a801..0x42a8a4` |
| `CGACT[COPY]`（action 8） | `0x42f809`：分配新目标缓冲（尺寸=`X2-X+1,Y2-Y+1`），`0x43c8d4` 行拷贝源 `+0x90`，释放旧目标面，替换 `+0x90`、改宽高、标脏；额外复制源层属性块 | `0x42e5bf→0x42f809`、`0x43c8d4` |
| `CGACT[COPY2]`（action 9） | 同上像素拷贝与目标替换，但**不**执行 action 8 的属性复制（E-mote 状态转移除外） | `0x42e641→0x42f809` |
| 通用滤镜/`MEIDO`/`SEPIA` 等 | `0x42f809` 分配新缓冲 → CPU 算法写新缓冲 → 释放旧 `+0x90` → 替换、改尺寸、标脏 | `0x42f809`、`0x435e4c` 等 |
| `SIZE/SIZE2/SIZE3..` | `0x43772c`：CPU 重采样；通常 `malloc` 新缓冲后替换，唯一复用分支是“同层同尺寸”（仍重采样写像素）；更新 `+0x78/+0x7c` | `0x43772c` |
| `RESIZE` | `newW=srcW+X+X2`、`newH=srcH+Y+Y2`；`malloc` 新面、拷贝/扩展、释放旧面、替换、改宽高 | `0x43c971`、`0x43cbe4` |
| `TRIM` | 按源 alpha bbox 裁切；必要时新分配/复用目标并写回 `+0x90`、宽高 | `0x43c539` |
| `MERGE/MERGE2` | 直接读源/目标 `+0x90`，在目标**原地**混合写入；不分配新面 | `0x43b33c` / `0x43b8ec` |
| `TRANSITION/TRANSITION2` | 读源/目标/mask 各层 `+0x90`，**原地**写目标 `+0x90` | `0x43bad0` / `0x43bca0` |
| `RECTPAINT/2/3` | 在目标现有 `+0x90` 上按模式写像素；有独立目标路径时按 `0x42f809` 规则处理 | `0x43185c`（`0x42f809`） |
| `CGACT[TEXT]` | **命令内直接逐字写入目标 `+0x90`**；`SET` 0→1 次、1..10→9 次、≥11→3 次；无文本绘制列表/层末合成 | `0x42e22f→0x4056b8→0x406184/0x407cf0` |
| `SWAP/SWAP2` | 只交换两层名称/哈希/属性（mode1 换 X/Y；mode2 另换 E/A/T/TA/MODE）；**不交换 `+0x90`**、不复制像素（查找身份互换） | `0x42f57d` |
| `CGEND` | 删除 node/layer；引用计数归零时立即释放 `+0x90`、tile 纹理 `+0x21c..`、E-mote `+0x61c`；不撤销已 COPY 到别层的像素 | `0x43d334→0x43d4bc`、`0x40a38c`、`0x40a804` |
| `TEXSSCOPY/GETSS` | 例外：命令内走 D3D 绘制 + `FUN_00417384` 读回到新分配的屏幕尺寸 CPU 面；具体目标 RT 待完全确认（见 §12 待证） | `0x43cd6c`、`0x417384` |
| `SAVE[ID]` | `0x44c45c`（opcode84）→`0x44d73d`→`0x44db7c`：写入 `0x640` layer 描述符 + `memcpy(w*h*4)` 自 `D+0x90`；**不是屏幕/后缓冲** | `0x44c45c`、`0x44db7c` |
| `LOAD[ID]` | `0x44708c`（opcode55）→`0x44758f`→`0x4477c0`：反序列化 `0x640` 头+像素，新建/恢复 layer `+0x90` | `0x44708c`、`0x4477c0` |

**4）没有的东西（Confirmed）**
- 官方没有帧命令日志、没有 action 重放/undo/prefix、没有 `copy_log`/`image_log`/`baked_*`、没有每层多版本/COW/双缓冲；旧表面在命令内被释放或原地改写。显式副本只有 `COPY/COPY2` 到另一个 Layer 的独立 `+0x90` 与 `SAVE[ID]` 写存档；`SWAP` 只换身份。
- 当前内核的整套回放/回退/快照逻辑（`GfxState::frame()` 帧末 pass 投影、wgpu `applied/retry_prefix`/`Contents`、`screen_snapshots`/`screen_contract_key`/`last_screen`、`TextDraw` 层末合成/去重/`TextDraw.image`、`GfxCapture::replay_snapshot`、soft 重放）均须按 §12 普查删除或下沉为私有缓存。

**5）对既有文档/报告的直接更正（后续统一改档）**
- `SAVE[ID]` 读取端不是 `0x4477c0`（那是 LOAD 反序列化器）；正确为 `0x44db7c`。
- `DIV-GFX-063` 中“`SIZE/SIZE2/RESIZE` 是 D3D StretchRect / `TRANSITION` 是延迟 D3D 混合”与 0.495 CPU 重采样/混合函数不符。
- `DIV-GFX-051/046/072` 的“`COPY :/W0/` 读后缓冲/上一帧后缓冲/含清屏色”不成立：读根层 W0 CPU 画布（更新阶段结果）；`0x408b1d` 合成 kind0；`0x413dc8` 只画 kind1/2。
- `DIV-GFX-085` 的“四字节全 0”不准确：最终由 `0x40c748` 归一化为 `0x00808080`（alpha 0，RGB 0x808080）。
- `gfx-verification-ledger.md:69` 的 `+0x90`=纹理句柄、`+0x61c`=组 RT、`+0x21c`=单纹理对象 均错；`fidelity-ledger-j.md:97`/`render-parity.md:45,389` 的“主组直绘/组 RT alpha”需按 kind0 CPU 合成 vs kind1/2 D3D 重写。
- `DIV-GFX-084` 的“缺文件→同尺寸空白表面”未获证明：`0x40c7c9` 失败返回 -1 前不重建/清空旧 `+0x90`（旧层仍留旧像素，Likely）。
- `DIV-GFX-090` 重复编号、`DIV-GFX-058` 档案缺失，需 Phase 0 修正编号/补档。
- 待证项：官方第一帧更新前 `COPY2 :/W0/` 全零 alpha=0 的可见结果；`GETSS` 精确 RT；`SIZE3..` 各变体公式/槽映射；`CG[FILE]` 失败/缺资产的旧层保留行为；跨版本（0.474/v555）地址重定位；`0x40c748` 归一化设计目的；详细见 §12 与 §14。

### 2.1 现状拆解：到底哪里在“回放”

| 层 | 当前行为 | 证据 |
|---|---|---|
| `yu-gfx` 命令时刻 | `GfxHost::apply_domain` 同步调用 `GfxState::on_domain`，只更新**元数据**（层参数、`CGINFO` 尺寸、文本状态、lib 命令日志）；像素操作记录为 `CopyOp`/`ImageOp`/`TextDraw`，不立即执行像素 | `crates/yu-gfx/src/op.rs:190-231,441-497`、`crates/yu-gfx/src/text.rs:286-314`、`crates/yu-gfx/src/host.rs:105-125` |
| `GfxState::frame()` | 每帧扫描 `copy_log`/`image_log`（各上限 16,384），计算 `image_prefixes`、`needed_snapshots`、读者闭包；为每条 copy/image 生成 `PassTarget::Texture` pass；生成组离屏/屏幕 pass；全量投影 `layers`/`active_layers`/`text_draws`/`text_revisions`/`screen_snapshots`；更新 `last_screen_key` | `crates/yu-gfx/src/state.rs:1600-2388`、`frame.rs:291-383`、`pass.rs:16-23` |
| `yu-gfx` 文本 | `CGACT[TEXT]` 记入持久 `LayerTexts`，同层同参按 `TextDrawKey` 去重；自动文本 `TextSurface` 保存 step 投影；图像加工后 `clear_layer_texts(target)`（颜色滤镜/局部叠加有例外保留文字）；外字链降级为 `TextDraw.image` | `crates/yu-gfx/src/state.rs:227-283,1305-1368,6292-6333,6392-6510,7229-7495`、`text.rs:399-416` |
| `yu-render/wgpu` | 每层常驻 `LayerSurfaces`（`base/applied/retry_prefix/content/text_rev/text_sig/raw/raw_hash`）；`plan()` 每帧核对 `base_token`/`sync_base`/`seq` 前缀，复用已确认前缀，执行未确认后缀；**像素写入永不原地**（申请新纹理，池复用）；文本在全部 Texture/Image/Copy 后的独立 `apply_text` 阶段合成；屏幕快照重建一个 `CompositorFrame` 重新文本+合成；`render_inner` 每帧 `capture_screen_surface` 全屏拷贝 | `crates/yu-render/wgpu/src/surfaces.rs:1-31,70-190`、`plan.rs:306-1008,724-749,3192-3349,3917-4382`、`lib.rs:962-1037` |
| `yu-render/soft` | 每帧新建 `RenderState`，按 `frame.passes` 全量执行所有 op；帧内 `texture_overrides`，不跨帧保留加工结果 | `crates/yu-render/soft/src/render.rs:245-405`、`soft/src/lib.rs:6-19` |
| `yu-engine` / `capture` | `GfxCapture` 自持 `SoftRenderer + TextureStore`；`SAVE[ID]` 同 tick 缺快照时 `replay_snapshot` 整帧软回放；历史屏幕缩略图 `compose_frozen_screen`；soft 分支每帧丢弃候选、下帧继续全量重放 | `crates/yu-engine/src/capture.rs:27-67,174-190,330-356`、`engine.rs:2588-2596` |
| 当前优化归因 | `SURFACE-RESIDENT` 已把明显 GPU 重合成降掉：`<game-b>` render p95 24.5→2.1–3.7ms，plan p95 22.2→0.3–2.4ms，上传 8.6→0.23MB/帧；但结构上仍每帧日志投影、前缀规划、层末文本与快照重放，且 `SIZE2` 同尺寸别名令 `Rc` 常 ≥2 使原地复用 guard 从不命中、每帧分配、VRAM 峰值翻倍（issue #14 维护者 2026-12-12 评论、`DIV-GFX-082`） | `docs/divergences/DIV-GFX-066-frame-contract.md:82-97`、`docs/divergences/DIV-GFX-082-render-internal-optimizations.md:7-16`、`PROGRESS.md:249-343` |

**结论【判断】**：当前 wgpu 是“常驻表面 + 后缀回放/前缀跳过 + 层末文本”，不是纯每帧全量；但**帧契约、规划与文本层末合成仍围绕回放模型**。v2 的目标应是把“命令时刻语义”下沉到 `GfxState`/`SurfaceStore`，让帧只剩可见层的呈现组合。

### 2.2 “及时写表面”的定义与边界

**推荐定义（语义即时 + 物理批量）**：

- 每条影响像素的命令（`COPY/COPY2`、`CGACT` 各动作、`MEIDO/RESIZE/FILTER/MERGE/MERGE2/TRIM/XOR/MASK`、`CGACT[TEXT]`、自动文本 step、`LOAD[ID]`、`SWAP`、屏幕快照 `:/W0/`、外字图片链）在命令处理器返回前决定目标层的**新逻辑版本**并登记/录制对应 GPU pass；后续命令、`COPY2`、`SAVE[ID]`、`ONMOUSE`/查询看到的是该命令之后状态。
- 物理上不逐命令 `queue.submit`：当前 tick 维护有序 `CommandBatch`（encoder/pass），命令按到达顺序录制；仅在 `SAVE`/同步像素查询/显式读回前 flush+等栅栏；tick 末提交剩余命令并呈现。
- **禁止**把命令攒到帧末再重放；`SAVE[ID]`、同 tick `COPY2→SAVE`、`COPY2→JSON`、`ONMOUSE` 等依赖同 tick 立即读；攒到帧末会退化回现模型。

**核心对象（建议）**：

```rust
// yu-gfx::surface —— 纯语义 DTO，不含 GPU 类型
pub struct SurfaceKey { pub layer: LayerId, pub epoch: u64 }
pub struct SurfaceVersion(pub u64);
pub enum BasePixels { Asset(TextureRef), Movie { asset: Vec<u8>, frame: u32 },
                       Solid { fill: Option<[u8;4]>, size: Option<SizeU32> }, Snapshot(CopyId), Empty }
pub enum SurfaceSource { Layer(SurfaceKey), Group(Box<GroupView>), Screen(Box<ScreenView>),
                         Snapshot(CopyId), Base(BasePixels) }
pub enum SurfaceCommandKind {
    Create { key, base, size, fill }, ResetBase { key, base, size, fill },
    Destroy { key }, Swap { a: SurfaceKey, b: SurfaceKey, mode: i64 },
    Copy { id: CopyId, dest: SurfaceKey, source: SurfaceSource, region: CopyRegion, kind: CopyKind },
    Image { target: SurfaceKey, source: SurfaceSource, action: ImageAction, params: ImageParams },
    Text { target: SurfaceKey, draw: TextDraw }, // TextDraw 带 seq；逐命令执行
}
pub struct SurfaceCommand { pub frame: u64, pub seq: u64, pub kind: SurfaceCommandKind }

pub trait SurfaceSink {
    fn apply(&mut self, cmd: &SurfaceCommand) -> Result<SurfaceAck, Diag>;
    fn capture_screen(&mut self, id: CopyId, view: &ScreenView) -> Result<(), Diag>;
    fn flush(&mut self) -> Result<(), Diag>;
}
pub trait SurfaceReadback {
    fn read_layer(&mut self, key: &SurfaceKey, v: SurfaceVersion) -> Result<Option<PixelSurface>, Diag>;
    fn read_snapshot(&mut self, id: CopyId) -> Result<Option<PixelSurface>, Diag>;
    fn sample_layer(&mut self, key: &SurfaceKey, x: i64, y: i64) -> Option<[u8;4]>;
}
```

**wgpu 侧数据模型【建议】**：

```rust
struct LayerSurface {
    base: BasePixels,                  // v2 内部显示/基面缓存（注意：官方没有独立 base 字段；`+0x21c` 实为 D3D tile 纹理数组）
    current: Option<Arc<SurfaceTex>>,  // 语义对应官方 +0x90：最近一次命令后的像素
    logical_size: Option<SizeU32>,
    display: Option<(f64,f64)>,
    fill: Option<[u8;4]>,
    epoch: u64,
    last_frame: u64,
}
struct SurfaceTex {
    id: u64, tex: TexRef, width: u32, height: u32,
    uv: [f32;4],                       // 仅内部采样视图；官方 SIZE/SIZE2 是重采样，裸 UV 别名需逐像素等价证明才可用
    display: Option<(f64,f64)>,
    kind: PixelKind,                   // Base/Processed/Snapshot/Screen
}
struct SurfaceStore {
    layers: BTreeMap<SurfaceKey, LayerSurface>,
    snapshots: BTreeMap<CopyId, Arc<SurfaceTex>>,
    retired: Vec<Arc<SurfaceTex>>,     // 至少到本 tick 提交/栅栏结束才回池
    pool: SurfacePool,                 // 保留现有尺寸/字节预算
}
```

**不变量（按官方取证修订）**：

1. `SurfaceTex` 是不可变 GPU 版本（**v2 内部实现**；官方是单当前 CPU 表面，写入时新分配并释放旧面或原地改写）。任何快照/上一屏幕版本持有 `Arc` 时，写路径必须 COW 到新纹理，不写坏已冻结版本。
2. 官方没有“每层 `base + current` 两套官方字段”；`+0x21c` 不是 base 而是 D3D tile 纹理数组。v2 若保留 `base`/`current` 分离，仅作为内部显示缓存/过渡输入，必须由官方 RE 重新证明 sampling 语义（`DIV-GFX-065/088` 的旧 `+0x21c=基图` 说法与 0.495 静态冲突，见 §2.0/§12）。
3. 命令参数在到达 `SurfaceSink` 前由 `GfxState` 解析为不可变键/版本；`GfxState` 不再保存 `copy_log`/`image_log` 供下帧重放（仅保留有界诊断/元数据环）。
4. 纹理回收不得早于当前 encoder 提交；流式多帧在途时等 fence/队列顺序。
5. **`SIZE/SIZE2` 必须实现官方重采样语义（CPU/GPU 重采样到新版本并更新宽高）**；官方 `0x43772c` 分配/复用目标缓冲后执行 CPU 重采样。不能以“裸 UV 采样别名”冒充官方；只有逐像素等价且不改 `CGINFO/COPY/SAVE/ONMOUSE/TRIM` 结果的内部优化才允许使用采样视图。
6. 每个命令在 `GfxState` 的状态转移与 GPU 录制要么都在 guard 通过后提交；失败时保留旧版本表面并记诊断，不能把半更新元数据写回。动作语义按官方分两类：`COPY/COPY2`/滤镜/`MEIDO`/`SIZE`/`RESIZE` 生成新目标面（旧面可回收）；`MERGE/MERGE2`/`TRANSITION`/`RECTPAINT` 原地写目标（v2 仍可用 COW 版本实现，但外部结果必须等价于官方原地读写）。

### 2.3 六个原未决语义问题：官方取证结论与 v2 实现要求

> 说明：原 Q1–Q6 是“按当前内核计划待定”的问题；0.495 官方二进制已把多数问题的官方答案钉死，以下以【取证】为准；原计划的错误假设同步更正。

| 问题 | 官方取证结论（0.495） | v2 实现要求（内部可优化，外部语义必须等价） | 必须的回归测试 |
|---|---|---|---|
| Q1 `SIZE/SIZE2` 别名 vs 重采样 | **官方是 CPU 重采样**：`0x43772c` 计算新宽高、`malloc`/复用目标缓冲、执行 CPU 缩放写入、更新 `+0x78/+0x7c`；仅“同层同尺寸”分支复用旧目标缓冲，但仍重采样写像素。**不是 UV 别名，不是 StretchRect**（`FUN_0043772c`） | 必须实现真实重采样（GPU render pass 到新版本亦可）；不能把裸 UV 采样别名当官方语义；`CGINFO[SX/SY]`/`COPY/COPY2`/`ONMOUSE`/`SAVE`/`TRIM` 必须看到重采样后尺寸与像素。内部若用采样视图优化，须覆盖所有消费者且逐像素等价验证 | `SIZE2→COPY→写源`、`SIZE2→CGINFO[SX/SY]`、`SIZE2→ONMOUSE`、`SIZE2→SAVE/TRIM/RESIZE`；`SIZE/SIZE2` 每个 slot 变体对拍 |
| Q2 `COPY2` 与写顺序 | **官方 `COPY/COPY2` 在命令体内分配独立新目标缓冲、行拷贝源 `+0x90` 区域、释放旧目标并替换**；`COPY`(action8) 另复制源层属性块，`COPY2`(action9) 不复制属性；源随后修改/`CGEND` 不影响独立副本；源 `+0x90==0` 时入口直接返回不损坏目标 | 命令时刻读取源版本并产出独立目标版本；不能用会随后续写源改变的裸纹理别名；`COPY2` 不做属性复制；区域尺寸=`X2-X+1`,`Y2-Y+1`；源空时保持目标原样 | `COPY2→写源/删源→SAVE`、`COPY2→RECTPAINT→MERGE`、同 tick `COPY2→SAVE`、源空/缺源、区域/端点、属性差异（COPY vs COPY2） |
| Q3 `MERGE/MERGE2` 读写顺序 | **官方在目标现有 `+0x90` 上原地读/混合写入**：`0x43b33c`/`0x43b8ec` 读源层与目标层 `+0x90` 像素/alpha 直接写目标；**不分配新缓冲**；同层自混合时按循环顺序直接读写同一缓冲 | 输出像素必须等价于官方原地混合公式；v2 可用 COW 版本避免 GPU 同纹理读写 hazard，但结果逐像素一致；`MERGE` 读源 `+0x80`、`MERGE2` 读双方 `+0x80` 的差异保留 | `MERGE/MERGE2` 原地图/半透明/`write_alpha`/`XOR/AND`；同层 `ID=ID2`；`MERGE2` 后接 `COPY/SAVE` |
| Q4 文本基面/层末合成 | **官方无延迟文本列表**：`CGACT[TEXT]` 通过 `0x4056b8→0x406184/0x407cf0` 直接写目标 `+0x90`；`SET` 0→1 次、1..10→9 次、≥11→3 次；自动文本 `'P'` 对整层表面 `zero_fill`；`TEXT[CLEAR]` 只清 pending 缓冲；图像/文本共享同一表面 | 删除层末 `apply_text`、`clear_layer_texts`、`TextDraw` 跨帧去重、`TextDraw.image` 外字降级作为语义；文本命令进入有序 `SurfaceCommand`/`SurfaceOp`，与 `COPY/MERGE/SIZE/MERGE2` 按真实命令序执行；`'P'` 清整面 | 重复 `CGACT[TEXT](DRAWMODE=1)` 两次；`TEXT→MERGE2/MEIDO/SIZE/RECTPAINT3`；`SET=0/1/11`；`'P'` 清基图；外字链 `CG→SIZE2→MEIDO→MERGE2`；隐藏缓冲/跨层文本 |
| Q5 缩略图/屏幕读取时刻 | **`SAVE[ID]` 直接读目标层 `+0x90`**：`0x44c45c→0x44d73d→0x44db7c` 序列化 `0x640` layer 头 + `w*h*4` 像素；**不是** `0x4477c0`（那是 `LOAD` 反序列化器 `0x44708c→0x44758f→0x4477c0`）；`COPY2 :/W0/` 读根层 W0 的 CPU 合成画布 `+0x90`（脚本期=上次更新阶段结果），不是 D3D 后缓冲/`last_screen` | `SAVE[ID]` 从命令时刻目标层版本/冻结快照读像素；`COPY2 :/W0/` 从根组版本读取（更新阶段后的合成画布）；禁止 `last_screen`/当前存档 UI 兜底；历史画面要求先有 `COPY2` 物化或`#`显式版本 | 同 tick `COPY2→SAVE`；历史屏幕缩略图；存档页停留后 SAVE；`SAVE` 尺寸缩放；`COPY2 :/W0/` 首帧/更新前后；官方 `.sd` 字节/像素对比 |
| Q6 `CGACT` 是否新分配表面 | **按动作**：通用滤镜/`MEIDO`/`COPY/COPY2`/`SIZE*`/`RESIZE`/`TRIM` 等新分配缓冲→替换 `+0x90`、释放旧缓冲（`0x42f809`/`0x43772c`/`0x43c971` 等）；`MERGE/MERGE2`/`TRANSITION*`/`RECTPAINT*` 原地写目标 `+0x90`；`SWAP/SWAP2` 不交换 `+0x90`；`CG[FILE=""]` 建 1×1 后 `0x40c748` 将 alpha=0 归一化为 `0x00808080` | v2 内部统一版本化 COW 可以，但必须逐动作保持“新独立表面/原地覆盖/临时释放旧面/身份交换”的外部结果与失败边界；旧版本仅在仍有快照/别名引用时保留，不把官方单面模型说成多版本。`CG[FILE]` 成功替换、空串 1×1 透明灰、失败保留旧层（待进一步微场景确认） | 同尺寸连续 `CGACT`/滤镜/`COPY2`；`SWAP` 后按新旧 ID 查询像素/属性；`CGEND` 后另一层已复制像素保持；失败资产/非法参数保留旧表面；`CG[FILE=""]` 像素值/放大结果；`SIZE` 同尺寸分支 |

### 2.4 命令时语义对照（按官方取证修订）

- **每层各自一张当前 CPU 表面**：`layer+0x34→D`，`D+0x90` 为 `malloc` 的 BGRA8 像素缓冲，`D+0x78/+0x7c` 宽高；`D+0x21c..+0x61c` 是 256 个派生 D3D tile 纹理，`D+0x61c` 是 E-mote 实时对象（不是组 RT）。正常 `CG` 层为 kind=0，由 `0x408b1d` 在帧更新阶段 CPU 合成到父/组/根层 `+0x90`；根 `W0` 也是普通 Layer（屏幕尺寸 CPU 表面），窗口呈现由 `0x4178c4` GDI `StretchDIBits` 画根表面；D3D 路径 `0x413dc8` 跳过 kind=0，只画 kind=1 纹理层/kind=2 E-mote。`COPY/COPY2`/`SAVE` 读取对应层的 `+0x90` 当前表面，不读 D3D 后缓冲。
- **`CG[FILE]`**：命令内同步解析并解码，成功时替换/重分配 `+0x90` 与宽高；`FILE=""` 建 1×1，四个零字节经 `0x40c748` 变为 `0x00808080`（BGRA 下 B=0x80,G=0x80,R=0x80,A=0，透明灰）；失败/缺失路径 `0x40c7c9` 返回 -1 前不改旧 `+0x90`（旧层保留旧像素，Likely，仍需官方微场景确认 `CGINFO[EXIST]/后续 COPY`）。隐藏占位层规则（`CG[ID]` 无 FILE/RID 且无现存层不建节点；无 FILE 带 `A` 建 1×1）继续保留并回归。
- **`COPY/COPY2`**：命令内新分配目标缓冲→`0x43c8d4` 行拷贝源区域（区域=`X2-X+1`×`Y2-Y+1`）→释放旧目标→替换 `+0x90` →改宽高→标脏。`COPY`(action 8) 复制源层属性块；`COPY2`(action 9) 只复制像素（E-mote kind2 状态转移除外）。源 `+0x90==0` 时无操作返回（不破坏目标）。后续修改源/删除源不影响已复制目标。`COPY2 :/W0/` 读根层 W0 CPU 画布（脚本执行期自然为上次更新阶段结果；官方无独立 `ScreenSnapshot` 日志/后缓冲读取）。
- **`SAVE[ID]`**：`0x44c45c`（opcode84）→`0x44d73d`→`0x44db7c`，写 `0x640` layer 描述符 + `w*h*4` 像素自目标层 `+0x90`。历史屏幕层（如 `SLTEMP`）只有在先前 `COPY2 :/W0/` 物化过才有旧画面；不是读当前呈现场景/存档 UI。`LOAD[ID]`（opcode55 `0x44708c`）走 `0x4477c0` 反序列化重建 layer `+0x90`（`0x4477c0` 不是 SAVE 读取端）。
- **`MERGE/MERGE2`、`TRANSITION/TRANSITION2`、`RECTPAINT*`**：在目标现有 `+0x90` 上原地写（v2 可用 COW 版本内部实现，但输出必须等价于原地语义）。`CGACT[TRANSITION]` 是命令时刻 CPU 混合（`0x43bad0`/`0x43bca0`），不是延迟 D3D 混合。显示型过渡 `T/TA/TID` 是层属性，最终呈现由绘制路径使用；其 mask/取样语义旧 `DIV-GFX-065/088` 的 `+0x21c` 基图说法与 0.495 静态冲突，**需重新取证**，不要直接照搬。
- **`CGACT[TEXT]`**：`0x42e22f→0x4056b8→0x406184/0x407cf0` 直接写目标 `+0x90`；无延迟文本列表/层末合成。`SET` 0→1 次、1..10→9 次、≥11→3 次（重复合成按 `DRAWMODE` 语义可加深）；`'P'` 清整层表面；`TEXT[CLEAR]` 只清待显示缓冲。外字/位图页走普通图像命令链（`CG→SIZE2→MEIDO→MERGE2` 等），不应再降级成 `TextDraw.image`。
- **`SIZE/SIZE2/...`、`RESIZE`、`TRIM`**：`SIZE*` 由 `0x43772c` 重采样并更新宽高；`RESIZE` 由 `0x43c971` 计算 `srcW+X+X2`/`srcH+Y+Y2`、新缓冲拷贝/扩展；`TRIM` 由 `0x43c539` 按 alpha bbox 裁切并写回（非零 `SET`/全透明等边界仍需 micro-scene 补证）。不再声称官方是共享指针/UV 别名。
- **`SWAP/SWAP2`**：`0x42f57d` 交换两层名称/哈希/属性，**不交换 `+0x90`**；按脚本 ID 查找时是对象身份互换，像素随原 layer 对象保留，不做像素搬运。
- **`CGEND`**：删除 node/layer，引用计数归零即释放 `+0x90`、tile 纹理与字符串；不撤销先前 COPY 到其他层的像素。`LOAD[ID]` 重建表面，旧层派生文本/加工/日志（内核侧）必须统一清理（对应统一 `reset_layer_surface`/epoch）。
- **`ONMOUSE/COLOR`、`CGINFO` 查询**：官方查询读取当前图层/表面像素；v2 必须按命令时刻表面版本采样（可缓存），不能继续用“原始资产纹理 + 逐层近似 + `StoreSampler` 只支持 Asset/Movie”的旧实现充当官方语义。
- **`SolidBlack1x1`/`fill`**：保留“直接绘制按黑、像素运算源按透明”的双口径（`DIV-GFX-085` 的视觉结论部分成立，但空 `FILE=""` 像素实际为 `0x00808080` 透明灰，不是四字节全零；`SolidBlack1x1` 内核双口径仍要按官方直接绘制/像素源两路径测试）。
- **组/根层/隐藏层**：组是普通 Layer（有 `+0x90`），由 `0x408b1d` 递归 CPU 合成；不是独立 GPU RT。隐藏层不参与可见合成但 `+0x90` 仍可被 `COPY/SIZE` 等读写。v2 必须保持“组源命令时刻状态”“隐藏层可读”“根 W0 充当合成画布”的语义。
- **`E-mote/Movie`**：官方 kind=2 有 `+0x61c` 实时对象；`YMV` 整帧写层表面，`MOVIE` 全屏宿主层；v2 须把外部表面纳入命令时刻版本/冻结契约，不再用 `update_emote` 帧后推进 + 跳过 `COPY/COPY2`/滤镜的散点特判当最终模型。
- **`TEXSSCOPY/GETSS`**：唯一明确的 D3D 绘制+读回路径（`0x43cd6c`→`0x417384` 读回到新 CPU 缓冲）；目标 RT 细节仍待完全消歧（§14）。

### 2.5 屏幕双缓冲与读回策略

- **【建议】屏幕呈现目标轮换 2–3 张纹理**：上一帧屏幕纹理作为 `last_screen` 版本保留，必要时被快照 `Arc` 钉住；去掉每帧 `capture_screen_surface` 全屏 `copy_texture_to_texture`（720p ~3.7MB/帧、1080p ~8.3MB/帧 GPU 流量）。
- **读回分级**：
  - 桌面/Android 实时呈现：GPU `screen_texture` 零拷贝上屏，不逐帧 CPU 读回；仅显式截图/调试 `read_screen_now`。
  - `SAVE[ID]`/历史缩略图：命令时版本句柄 → flush encoder → `copy_texture_to_buffer` + map（历史 1–8ms）→ 按 `(key/version/size)` 缓存；未加工 Asset/Movie 可直接 CPU 解码；重复读取命中缓存。
  - `ONMOUSE`：按层/版本小区域缓存，首次同版本区域读回；避免每查询一次整帧同步。
  - `TRIM`：可继续 GPU 读回求 alpha bbox 但按版本缓存结果，或未来 GPU reduction。
  - 离线/headless 每帧哈希：仅调用方请求的终帧/采样帧读回，不作为产品热路径。
- **同步点原则**：只有 `SAVE`、首次像素查询、显式截图/导出需阻塞等待 GPU；`COPY/COPY2`、屏幕快照、组复制只录制 GPU pass，不触发 CPU 读回。
- **失败/丢帧策略**：逻辑帧/命令绝不跳过（实时时钟继续推进，不截断 `@_OS_TIME`）；GPU 跟不上时只允许合并/跳过中间屏幕呈现并计数诊断；GPU 初始化失败显式 Fatal，不自动回退 CPU（`docs/architecture.md:22-26`、`backends.md:145-160`）；设备丢失后无法从无日志恢复历史加工像素，应显式失败/提示重建会话，不能假装恢复；`--no-render` 只能跳过呈现，不能跳过 `SurfaceCommand`。

### 2.6 要删除/薄化的对象

- **删除产品 CPU 模式路径（修订 3：保留 soft 模块本身）**：删除 `Backend::Soft`/`Renderer::Soft` 产品入口、`EngineOptions::default()=Soft`、CLI/Android/iOS/headless/cases 的 soft 默认、`--reconcile`/`compare_reports`/`wgpu_reconciled`、`GfxCapture` 的 `SoftRenderer`/`replay_snapshot`/`compose_frozen_screen` 回放、`ExternalImages` 产品路径、`soft` examples/旧机制测试与大部分 CPU 模式代码；**保留 `yu-render/soft` 模块作为非产品/测试参考**（tests-only CPU 像素参考/官方 kind0 CPU 合成证据回归；不进产品依赖树，可由 CI `cargo tree` 守卫）。
- **薄化/删除的旧模型字段与机制**：`CompositorFrame.passes` 中 `PassTarget::Texture`/`Op::Copy`/`Op::Image`、`image_prefixes`、`baked_images/pending_baked/baked_copies`、`CopyOp.source_texture/dest_texture_before/texts`、`ImageOp.source_texture/target_base/texts/texts_signature/resize_base`、`screen_snapshots` 整套 layer/pass 重放、`TextDrawKey` 跨帧去重、`clear_layer_texts` 启发式、layer 末 `apply_text`/`raw` 文本基面缓存、`GfxCapture` 的 `SoftRenderer/replay_snapshot/compose_frozen_screen`。
- **保留**：`yu-render/core`（`Surface`/`TextureStore`/`TextComposer`/`GlyphPlacement`/PNG/`scale_region`/`RenderReport` 契约与纯 CPU 辅助）；`CompositorFrame`/`PresentationFrame` 的可见层/组/过渡/遮罩呈现树、`display JSON` 兼容层（若工具仍需）、`CGINFO` 所需快照/尺寸/来源元数据（改成写时登记 `SnapshotMeta` 表，不从日志倒推）。
- **独立 tests-only CPU reference（建议 `crates/yu-render-ref`，publish=false）**：只放纯像素公式/解析期望/确定性检查助手（blend 回归、`RECTPAINT`、filter/warp、区域几何、文本度量）；不叫 `backend`、不提供产品渲染入口、不进发布依赖树（CI `cargo tree` 守卫）。

### 2.7 性能预期（现实估计）

| 开销 | v2 后变化 | 估计【判断】 |
|---|---|---|
| `GfxState::frame()` 日志扫描 + `CompositorFrame` 构造 | 删除投影；只产轻量 `PresentationFrame`，可缓存未变呈现树 | 大菜单层数场景省 ~0.5–1.5ms；普通对话 ~0.1–0.5ms |
| wgpu `plan()` 逐 op 前缀/源解析/文本层扫描 | 删除；命令直接写表面 | 当前 plan p50 0.18ms / 菜单 1.5–1.8ms → 呈现 planner 约 0.05–0.8ms |
| 文本每帧尾处理/缓存判定/CPU 回退 | 仅文本命令发生时执行 + 字形图集批量 draw | 文本变化帧省 1–3ms 级尾处理，潜在 25–30ms CPU 回退读回消失；新增每字形 draw 成本需图集/批处理抵消 |
| 屏幕每帧全屏拷贝 | 双缓冲/版本句柄 | 省 3.7MB（720p）/8.3MB（1080p）每帧 GPU copy |
| 存档缩略图 | 直接 GPU readback + 缓存 | 软回放 0.3–1.5s/次消失；常规 1–8ms/次 |
| 资产/内存重复 | 删 `GfxCapture` 独立 store/reconcile store/日志克隆 | 长会话/存档 RAM 明显下降；VRAM 峰值由版本池/预算控制不高于当前 |
| 隐藏层立即执行 | 语义必须执行但可合并/dead-write 消除 | 可能增加菜单构造帧 GPU pass，需前后实测，目标 `surface_passes/created` 不上升 |

**不要以“立即写表面必然让 GPU 帧率翻倍”为目标**；当前 wgpu 已拿掉全量 CPU 重合成，v2 收益主要是 CPU 规划/内存/延迟/大菜单/文本变化/存档缩略图与代码复杂度下降。

### 2.8 落地顺序（表面线）

1. **证据与回归先行**：用官方 trace/REA/截图钉死 §2.3 六问（尤其 `SIZE` 别名/冻结、`SAVE` 尺寸/缩略图链、重复 `CGACT[TEXT]` 是否重复合成）；把 `DIV-GFX-066/068/072/075/076/082/085/097/098/105` 微场景转成命令时刻语义测试。
2. **端口 + Mock**：`yu-gfx` 增加 `surface.rs`（DTO/`SurfaceSink`/`SurfaceReadback`）；`MockSurfaceSink` 记录命令序，旧 planner 仍作为临时对照；不立即切产品语义。
3. **实现 `RenderService`/`SurfaceStore`**：按 `Create/Reset/Destroy/Swap/Copy/Image` → 文本/自动文本 step → 组/屏幕快照/读回顺序落地；复用现有 `PipelineCache`/过渡 shader/组 alpha 规则；每步跑 `<game-b>`、`<v555-1>`、`<v555-pc>`、存档/缩略图/菜单基准。
4. **迁移存档抓帧**：`capture.rs` 移除 `SoftRenderer`，接 `SurfaceReadback` + 版本缓存 + overlay `LOAD[ID]`；验证同 tick `COPY2→SAVE`、历史屏幕缩略图、官方 `.sd` 字节。
5. **收口呈现/删除旧路径**：`CompositorFrame` → `PresentationFrame`，删除 `PassTarget::Texture`/回放字段/`reconcile`/`Backend::Soft` 等 CPU 产品路径；**保留 `soft` 模块作非产品参考并删其大部分 CPU 模式代码**；更新 CLI/Android/headless 默认与 cases golden。
6. **性能验收**：稳定挡位无回归、菜单/文本/存档收益、无 OOM；新 `RenderPhases` 指标（`command_us`、`present_us`、`readback_us`、`surface_passes`、`created/reused/retired`、`snapshot_alias`）接入帧统计。

---

## 3. 字体、文本与外字/字符特性

### 3.1 现状文本管线

```text
.ybn WORD / 场景 TXT / 字面量
 → 运行时 translate 表按坐标字节替换（WORD / GOSUB 参数 / TEXT[FILE] 行单元 / 0x4D 常量）
 → TextCodec 解码 + SJIS 隧道 + UIF TextTransform
 → 排版：自动文本（VM TextState→gfx TextSurface→text_layout）或手动（脚本逐字 CGACT[TEXT]→TextDraw/image 链）
 → yu-font（swash）字形栅格 / 外字位图页采样
 → CPU TextComposer 合成到图层基面（wgpu 对纯字形手动 draws 走 GPU compute；含图像字形则整层 CPU 合成再上传）
 → 帧后端合成
```

关键事实：

- **【事实】字节边界**：`yu-format::Codec` 支持 CP932/GBK/Big5/CP949/CP1252/UTF-8；`TunnelTable` 保持官方 `sjis_ext.bin` 与运行时扩展码对；`TextTransform` 做 UIF 逐字/整串替换（`crates/yu-format/src/codec/mod.rs:170-198`、`text.rs:210-420,415-520`）；`TextComposer::decode_display` 按 `(Codec, 字节指纹)` 缓存并逐字节核对（`crates/yu-render/core/src/text.rs:759-812`）。文档称 `yu_font::cp932` 是唯一解码器是旧描述，显示路径实际走 `yu_format::TextCodec`。
- **【事实】翻译替换点**：`yu-engine` 装载 translate.json 后构造 `TranslationTable`，分别写 `word`/`scenario`/`call`/`literal` 坐标表（`crates/yu-engine/src/translation.rs:115-300`、`crates/yu-rt/src/translation.rs:98-106`）；v2 schema 拆 `match/match_translation`（arg0 行首匹配串）与 `name/name_translation`（arg1 名字窗显示），v1 兼容；不再 trim 匹配串、空串/CG-only/变量名签不移位。`\LOG.W.NM` 是 `macro.yst` 展开的 `GOSUB`，不是缺失 builtin。
- **【事实】文本状态**：`TextStyle` 含 NAME/NO/COLOR/COLOR2/SX/SY/BOLD/AA/DRAWMODE/GRADATION/ROTATION 等；`BNO` 是 8 槽样式选择器（`crates/yu-gfx/src/text.rs:28-59,165-179`）；自动文本 `TextSurface` 保存已提交 `TextStep::Glyph/PageClear`；手动正文 `LayerTexts` 按 `TextDrawKey` 去重，上限 16,384 丢最旧（`state.rs:227-283,6292-6333`）；`TextDraw.composite_offsets()` 复刻 `FUN_004056b8` 的 `SET` 1/9/3 次偏移（`crates/yu-gfx/src/text.rs:338-381`）。
- **【事实】字体来源/解析**：官方 0.495 用系统 GDI 字体，默认回退顺序 `ＭＳ ゴシック→標準ゴシック→ＭＳ Ｐゴシック→ＭＳ 明朝→標準明朝`（`docs/font-provenance.md:12-17`、`crates/yu-font/src/source.rs:39-45`）；桌面/Android `fontdb`，Android 上游 `load_system_fonts` 空操作，另扫 `/system/fonts`、`/product/fonts` + 宿主注入字体（`source.rs:47-52,367-519`、`DIV-AND-001`）；iOS CoreText；wasm 无系统字体，需宿主字体字节；补丁字体 `hook.ini [FONT]` 在 renderer 初始化前强制注入全部请求（`crates/yu-engine/src/patch.rs:184-220,1025-1120`、`docs/patch-font-remap.md`）。
- **【事实】样式与栅格**：swash `FontRef::from_index` + `charmap().map` + `glyph_metrics(&[])` + `Render::new(&[Source::Outline])`、`hint(false)`（`crates/yu-font/src/raster.rs:93-239`）；BOLD 先找真实粗体 face 否则 `synthetic_bold` 用 `render.embolden(sy/48.0)` + advance +1px；Italic 真实 face 或 shear；非等比 SX/SY 用 zeno `Transform{xx:sx/sy,yy:1}`；基线/ascent `Likely`；合成顺序 outline 膨胀→shadow 整数偏移→颜色/渐变→旋转，再由调用方按 DRAWMODE 合成（`raster.rs:119-182`、`render.rs:323-481`、`DIV-GFX-056`）；`GlyphCache` 以完整样式为键 (face/ch/sx/sy/bold/italic/aa/outline/shadow/rotation/color/color2/gradation/drawmode)，默认 4096 条/8M px 严格 LRU（`crates/yu-font/src/cache.rs:17-139`）；生产合成目前显式 `StylePolicy::Reference`，与 `font-contract.md:35-39`“Strict 默认”漂移。
- **【事实】`FONT[NAME/NO]`、缺字回退**：默认逐字形回退关（官方 GDI SystemLink 无法 1:1），`font_fallback` 是产品补偿；缺字回退按 `Embedded→System` catalog 序，`pick_fallback_face` 只处理 `font.glyph_missing`（`crates/yu-font/src/render.rs:120-200`、`DIV-FONT-012`）；候选探测 `face_has_char` 会重读系统字体文件（`source.rs:863-889`）。
- **【事实】外字/位图字形页**：不是 `yu-font` 的字体格式，而是 gfx 图像字形链：
  - 0.495 ERIS 外字链 `CG[FILE=g01_XX] → CG[FILE=""] → SIZE2 → MEIDO → MERGE2 到文本层`（`FUN_0042f809` 层表面操作）；`lower_glyph_chain` 跟踪单资产缩放到空层→MEIDO 着色→MERGE/MERGE2 到目标层，最终降级 `TextDraw.image = TextImage{asset, cell:None, width, height, tint}`（`crates/yu-gfx/src/state.rs:6392-6510,6707-6895`、`text.rs:310-336`）。
  - v555/0.500 预烘焙页：`CG[FILE=页] → CGACT[COPY2 抠格] → MEIDO → MERGE2`；`glyph_cell_candidate` 按源区 `X/Y/X2/Y2`（含端点，区域 1..=512 px，目标暂存层须为空/已知）识别 `cell`（`state.rs:6385-6510`，30px 字格/31×31 纹理）；页号/格号来自游戏脚本 `全角文字表示処理.txt`（`VARINFO[SJISCODE]` 计算 `64064 + @2828 - 32` 等偏移）；v555 原生 `SJISCODE` 返回 `(lead<<8)|trail`（`crates/yu-rt/src/vm/handlers/variables.rs:719-752`），某些汉化 exe 用 `B8 4F 82 00 00`（`mov eax,0x824F`）固定码，内核按 exe 字节指纹注入伪码（`crates/yu-engine/src/sjis_remap.rs:1-66`、`<v555-spin2>` 是反例：官方 exe 不含该指令，需真实字节码）。
  - 图像字形绘制 `paint_image` 从资产纹理按 cell 采样，`MEIDO` 每通道 `×(byte/128)` 截断整数乘，固定 source-over，target alpha <256 时不加入字形链；缺资产记 `text.image_missing` 且不落缓存（`crates/yu-render/core/src/text.rs:1538-1657`、`state.rs:6788-6795`）。
  - 已知坑：通用原地命令序未统一（文本层末合成+图像加工清文字）；`<v555-kuro>` 正文图像像素未降级（`text_draws` 空、`lower_glyph_chain` 0 命中，`PROGRESS.md:18182-18205`）；预烘焙页不可扩展（译文字形必须在原页中存在）；图像字形强制 CPU 合成（wgpu `has_image_glyph` 时 `apply_text` 整层回退 CPU，`plan.rs:4035-4050,4247-4380`）；半透明盖章被拒加入字形链。
  - 跨层读取/隐藏缓冲：`DIV-GFX-076` 的 `ImageOp.texts` 冻结源层 `text_draws`，后端先 `TextComposer` 合成源文本再执行加工（`state.rs:5600-5630`、`text.rs:1500-1538`）；仅主源 `ID` 被冻结，`source2/source3` 未覆盖（`DIV-GFX-076:243-259`），`<v476-prince>` 开场字幕 `es.SP.LOADCGT→SPLBUF→SIZE→SPL` 依赖该路径。
- **【事实】两段名签/ruby/OpenType feature**：名签/ruby 全在游戏 `es_CharName.yst`/`es_Text.yst`/`macro.yst` 脚本层（`es.CHAR.NAME`、`es.CHAR.NAME.SEARCH`、`es.TX.CHARNAME.CHK`、`es.TX.RUBY.CHK`、`es.TX.RUBY.STR.SET`），0.474 引擎二进制/手册无 ruby 逻辑；`name-policy`/`ruby-policy` 不是官方语义，未实现且建议作为独立 feature request。`yu-font` 当前**不消费任何 OpenType GSUB/GPOS feature、variation 轴、ligature、kerning/shaping**，逐字符 `TextOutA` 语义，与官方一致；不要默认开启 HarfBuzz shaping。

### 3.2 FreeType 迁移评估（issue #10）

**核心收益【事实】**：删 `third_party/swash` fork（唯一实质补丁 `compute_winding` 按 MoveTo/Close 分轮廓累算面积；上游 0.2.10/master 未修，多轮廓字形如「就」winding 反向导致 embolden 向内缩）、删 `sy/48` 魔术数、删 `[patch.crates-io]` 与 NOTICE 双维护；FreeType 原语与 Wine/GDI 同源：
- `Rasterizer` 持有一个 `Library` + `HashMap<FaceId, Face<SharedBytes>>` face cache；`FontSource::shared_face_data()` 提供 `Arc<dyn AsRef<[u8]> + Send + Sync>`；保留 `style_memo`/`missing_memo`。
- 逐 glyph：`get_char_index` → `set_pixel_sizes(sx, sy)`（原生非等比）→ 合成 italic `FT_Matrix` shear（`xy = shear×65536`）→ `load_glyph(NO_HINTING | NO_BITMAP)` → 轮廓字形 `FT_Outline_Embolden(outline, ppem×64/24)`（与 Wine 完全相同，内部减半）→ `render_glyph(NORMAL)` → 复制 8-bit gray coverage 到 `GlyphBitmap`；advance 用 `linearHoriAdvance`，保留 faux-bold +1px 对齐；度量路径（`glyph_index`/advance/`units_per_em`/ascent/kern format-0）迁 `ttf-parser`（已是依赖）。
- 覆盖模型不变：证据是 GDI `CreateFontIndirectA` + `TextOutA` 到 8-bit DIB（`FUN_00445421`/`FUN_004450c0`）；FreeType `NO_HINTING` 输出同类 8-bit coverage mask；**不声称 byte-exact GDI 一致**。

**结论【已决策，修订 2】无运行时 fallback 的独立后端 feature/crate；不做双后端自动降级**：

- **结构**：`yu-font` 只保留核心（字体发现/`FaceId`/目录/`ttf-parser` 度量/`SharedFaceData`/`GlyphRasterizer` trait/`GlyphBitmap`/样式合成与缓存），**不直接依赖 swash 或 freetype-rs**；具体光栅后端拆独立 crate：
  - `yu-font-freetype`：Windows/Linux/macOS/Android/iOS/Switch 等显式选择的后端；
  - `yu-font-swash`：仅当主人明确选择某目标（如 wasm32）使用 swash 时保留，作为独立 crate/显式依赖，不是一个平台失败后的自动回退目标；
  - 不建议在 `yu-font` 内做互斥 Cargo feature（workspace feature unification 易同开，需 `compile_error!` 负向测试且 cfg 分支多），独立 crate 更干净、许可边界清晰（FTL 只在 `yu-font-freetype`，swash fork 只在 `yu-font-swash`）。
- **禁止**：`if freetype_init().is_err() { swash }`、缺 feature 自动启用另一个、同目标同时编两套后在运行时择一。后端初始化失败返回显式 `Diag`（`font.backend_init` / `font.bad_face` 等），让字体不可用/失败，**不切后端**。缺字族 fallback（`font_fallback`/`--font-fallback`、`FaceFallback::Name`）是另一层产品语义，与字体后端选择完全分开。
- **平台选择**：在宿主/装配层按编译目标显式注入后端（`yu-engine`/宿主依赖一个后端 crate 并构造 `Box<dyn GlyphRasterizer>` 或工厂）；wasm 选项待主人拍板（W1 显式 `yu-font-swash`；W2 FreeType WASM 改工具链；W3 wasm 明确不支持字体并报错；W4 其他纯 Rust 后端独立 crate）。`third_party/swash` 只有在没有任何构建选择 swash 后才能删除；若 wasm 显式选 swash，则保留 fork 并把 `third_party/swash` 作为 `yu-font-swash` 的 path 依赖（不再用全局 `[patch.crates-io]`）。当前 `yu-cli/engine` 依赖需显式选择后端 crate（禁止隐式 default fallback）。
- 不要默认开启 HarfBuzz shaping、OpenType feature、variation 轴、hinting；官方逐字符 GDI 路径没有这些语义。`SIZE` 半角 advance、`ascent`/`lfHeight` 取整仍 `Likely`，迁移后用 GDI/Wine 语义与官方截图重测；补 `DIV-GFX-056` 基线。
- **平台/许可成本**：`yu-font-freetype` 的 C 库构建（Windows vcpkg/pkg-config 或 `cc` 源码；Android NDK 无公开 libfreetype，通常源码构建；iOS 源码；Switch devkitPro `switch-freetype`）；`freetype-rs`/FTL 许可需进 NOTICE；Android/APK 体积增量需实测（数百 KB–~1MB 量级，未在本仓测）；不把 fontconfig 引入 Android/wasm；`fontdb` 仍负责发现/枚举，`ttf-parser` 负责度量与探测。
- **线程安全**：`Library`/`Face` 非线程安全，每渲染器/每线程 own `Library`；`FontSource` 共享字节只读；face cache 以 `(source_id generation, FaceId, face index)` 为键，`add_font_bytes`/`set_default_font`/字体切换/session reset 时清理。`FaceId` 是 source-local，不能跨 source 混用。
- 不建议以 `fontdue` 为主后端：纯 Rust/wasm 友好但无 Wine/GDI 合成粗斜体与成熟 hinting/度量语义，解决不了 #10 核心诉求；除非 wasm 极小依赖另有强需求才作为独立后端 crate 评估。
- **验证清单**：`cargo run --release -p yu-font --example raster_bench`/`render_reference` 迁移前后基线；多轮廓字「就」等 embolden 扩张方向；TTC/多 face；fake bold/italic 的 advance；CP932/GBK/Big5/CP949/CP1252 缺字回退；Android/桌面包体与构建时长；wasm32 目标按 W 选项显式 check；FTL/NOTICE/license 包；`cargo tree` 守卫确保单一后端进入产品依赖图。

### 3.3 文本表面 v2 方案

1. **统一命令序**：`SurfaceCommandKind::Text { target, draw }`（或复用 `SurfaceOp` 序列）进入与 `Copy/Image` 相同的命令时钟；`TextDraw` 补 `seq/bounds`，**逐条真实执行**，删除跨帧 `TextDrawKey` 去重（去重是“脚本每帧重发同集合”的 Likely 等价假设，需官方逐像素验证；`text.rs:399-404`、`state.rs:233-235`）；`'P'` 清整层（含基图/加工像素），`SET` 1/9/3 次偏移逐次执行。
2. **字形缓存分层**：把“8-bit coverage mask（R8，按 face/char/SX/SY/bold/italic/AA/outline/shadow/rotation 等）”与“着色/渐变合成层”拆开；R8 图集大小约为 RGBA 的 1/4，可直接供 GPU compute/quad 着色；图集键用强身份 `(font source identity/strong hash, face index, char, raster params)` 或校验后的内容地址，避免当前 `GlyphAtlasKey { width, height, pixels: u64 }` 只存像素哈希的碰撞隐患（`text_gpu.rs:54-66`）。
3. **自动文本**：`TextLayoutFrame` 的刷新条件显式化：`TextSurface` 内容代次（新 step / PageClear / 切层）、`FONT` 状态（NAME/NO/COLOR/SX/SY/行高/原点等）、显示 codec、tunnel/transform、字体源重建（`add_font_bytes`/`set_default_font`/强制字体）、目标层创建/尺寸/重建、`TEXT[ID]` 切换；当前 `text_layout_now` 只按 `text_surface.rev` 缓存（`state.rs:2488-2514`）。
4. **图像字形 GPU 化**：位图页/外字不再强制 CPU 合成整层；页纹理/图集采样 + cell 子矩形 UV + tint shader 写入目标层版本；1:1 cell 采样可直接 texel 拷贝，缩放时按官方 `SIZE2` 语义；`TextImage.cell` 的最近邻/截断 tint 近似需对拍；缺资产保持不缓存/诊断。外字页作为不可变资产按 `(asset key, 内容哈希/代次)` 缓存 `Arc` 共享，生命周期与页引用计数化，独立于创建它的临时层。
5. **翻译/多语言**：运行期 hook 保持纯传输层（字节/参数替换），不解析标记/名签/ruby；`text_pipeline` profile 随翻译工件（`name_api`/`mark_api`/`arg_mapping`/`marks`/`two_part`/`ruby{open,mid,close}` 等），导出器写、validator/skill 读，无 profile 时原样保留标记并跳过语义检查；自定义 ruby 标记从 `es.TX.RUBY.STR.SET`/`T(...)` 收集或 CLI 提供；`name-policy`/`ruby-policy` 如需要，作为独立 opt-in 显示策略（不在内核假装官方语义）。三域 codec 显式分离：执行/脚本 codec、显示 codec、资源名 codec（目前 `CodecConfig`/`PatchProfile` 已有雏形，翻译运行时仍偏单一 `text_default`）；语言切换重建相关缓存。
6. **外字页扩展限制**：译文字形必须在预烘焙页中存在；v2 可保持显式限制并让 validator/文档提前提示，或提供显式“补丁字体页/页面覆盖表”注入口；不要在核心里按游戏路径猜页或硬编码页布局；`<v555-kuro>` 未识别链需要补证据与链识别；v555 `SJISCODE` 必须按 version/data/build 指纹判决，不按游戏名硬编码（`<v555-spin2>` 没有 `mov eax,0x824F`）。
7. **待清理/优先级**：P0 通用文本/图像命令序（DIV-GFX-076）、单表面/文本基面、FreeType 迁移、v555/0.500 图像字形完整性与译文限制；P1 基线/GDI advance（DIV-GFX-056）、`'P'` 清屏/自动文本行（075）、跨层多源冻结（076 残余）、翻译 profile 校验、UTF-8 私有码流（DIV-RT-082，deferred）；P2 缓存/回退性能、文档漂移、平台字体事务。

### 3.4 后端接口与 `TextComposer` 解耦（修订 2）

- `yu-font` 核心导出 `FontSource`、`FaceId`、`SharedFaceData`、`GlyphRasterizer`、`RasterParams`、`GlyphBitmap`（R8 coverage + bearing/advance 1/256px）、度量（ttf-parser）、`GlyphCache`/`style_memo`/`missing_memo`；**Backend 类型（`freetype::Library`/`Face`、`swash::ScaleContext` 等）不得进入公共 API**。
- 推荐 `TextComposer` 通过注入 `Box<dyn GlyphRasterizer>`（或工厂）获得后端；`GlyphPlacement` 改为 `Arc<GlyphCoverage>` + 布局/样式参数，GPU 图集用强身份键 `(source_id, face_index, char, raster params)`；`GlyphImage`/`GlyphKey`（完整样式 RGBA）保留给 CPU 参考/复杂样式，GPU 默认走 R8 coverage + shader 着色。
- 外字/位图字形页（`TextImage`、`paint_image`、`MEIDO` tint 截断整数乘）留在 gfx/渲染表面命令层，**不移入 `yu-font` 或 FreeType 后端**；`is_skippable_glyph_error` 改按 `Diag.code` 而非错误字符串判定。
- 上文字体后端重构与表面大重构可**独立推进**：先拆 `yu-font` 核心/后端 crate、迁度量与 FreeType 后端并保持既有文本渲染调用；再在表面/文本命令序落地时替换 `TextComposer` 输出/图集。两者只在 `Yu-GlyphRasterizer`/`GlyphBitmap`/coverage 接口交汇，接口冻结前不要互相绑定。

---

## 4. VM 与编译器重构

### 4.1 现状与成本结构

**执行链【事实】**：

```text
Vm::tick/tick_at → Scheduler::tick_frame → step_frame → pump_node
  → Vm::step_command → exec_slot.take()/ExecState
  → step_one → cached_cmd(script,pc) → dispatch(handler_of/other_intercept_command)
  → drain_other_read_diags → drain_effects → TaskView 同步
```

- 每条命令：`&mut dyn TaskExecutor::step_command` + `drain_effects()` 两次虚调用（`crates/yu-rt/src/task.rs:625-810`）；`exec_slot.take()`/写回（`vm.rs:3418-3443`）；`cmd_cache` 查表+`Rc::clone/drop`（`vm.rs:3610-3632`）；`dispatch` 通用参数/诊断/`other_intercept_command` 命令名 match（`vm.rs:3597`、`handlers/mod.rs:567-607`、`other/handlers/mod.rs:16-37`）；`record_events=false` 仍累加 `command_hits`（`vm.rs:3293-3295`）；`step_one` 无条件递增 `prof_calls` 并抽样模运算（`vm.rs:3578-3580`）。
- 表达式：`SimpleExpr` 仅常量/单标量变量/一次整数二元运算（`expr.rs:136-168`）；数组取值、复合比较、多步算术、一元、浮点/字符串回退通用栈机 `Evaluator::step`（`expr.rs:663-839`）；`eval_lvalue_plan` 仍先 `SmallVec<[Value;4]>` 再转 `SmallVec<[i64;4]>`（`expr.rs:626-644`）。
- 值与变量：`Value::{Int,Float,Str(Vec<u8>)}`（`value.rs:146-152`）；`VarSlot.data: Vec<Value>`（`value.rs:492-498`），扁平 slab 已去哈希但元素仍带标签/堆字符串；`write` 每次 `coerce_to` + `bump()` generation（`value.rs:1041-1063`）；`shift_1d` 已原地 rotate 修 O(n²)。
- 调用帧：`GosubFrame` 含 `args: [Option<Value>;16]`、`ret: [Option<Value>;16]`、两组 flags 与 `if_depth/loop_depth`（`vm.rs:346-369`）；v555 另有 `other::State::gosub_frames` 三组 args/ret 数组（`other/gosub.rs:15-25`），两套帧分离；`GOSUB` 每次参数查 `translate_call_arg`（`control.rs:30-35`、`translation.rs:263-283`）。
- 系统变量：`sysvar::read` 按 `decl.name.as_str()` 大 match；v555 先 `other_sysvar_get`，任务名查 `BTreeMap` 的 `gosub_frames`（`sysvar.rs:28-41`、`other/sysvar.rs:15-56`）；`_PINT/_RINT` 等不断 clone `Value`。
- 控制流已有官方证据：`IF` 先压帧再求值、`base_a=if_stack.len()`；`GO` 按 label `base_a/base_b + 当前 GOSUB 深度` 截断 `if_stack/loops`；`RETURN` 按帧 `if_depth/loop_depth` 截断；`LOOP` 的 SET 用整数口味、`limit==0` 跳 `LOOPEND`、`LOOPEND` 先 `counter+1` 再回跳（`control.rs:112-186,213-262,417-486`）；版本上限 0.292=16、0.450+=64（DIV-RT-086），当前实现仍硬编码 64 且 IF/GOSUB 边界检查比官方宽松一层。
- 存档/状态：`ExecState` = `(script_id, pc, base_a, frames, if_stack, loops, task_ints/floats/strs)`（`vm.rs:405-430`）；`TASKINFO[SCRIPTPOS]` 编码 `pc`/帧位为 code 段字节偏移（V2 `code_offset_at`/`pc_covering_code_offset`），GOSUB 线格式按存档容器分 `WIRE_GOSUB_U16`/`WIRE_GOSUB_U8`（`variables.rs:1924-2001,2056-2084`、`scriptpos.rs:19-40,134-161`、`tables.rs:721-749`）；v555 `other::State::gosub_frames` 不进入 `apply_scriptpos`，是潜在保存/读档一致性问题。
- v555 拦截：`other_intercept_command` 仅在 `SemanticProfile` 精确 `is_v555()` 生效，按命令名把 `GOSUB/RETURN/PRODUCT/TEXT/TEXTINFO` 分类（`other/handlers/mod.rs:16-37`、`semantics.rs:80-148`）；`RefIntParamMode::SlotId` 整数参数槽语义不能按普通值编译。

**已有优化【事实】**：命令缓存/窗口预解码+翻译常量重写（`vm.rs:2630-2819`）、`Const` 折叠/`LValuePlan`/`SimpleExpr`/`scalar_int`（`expr.rs:136-310,587-661`、`value.rs:800-809`）、扁平变量 slab + `reset_declared` 复用 + `write_owned` 字符串移动 + `shift_1d` 原地 rotate（`value.rs:719-748,875-886,944-972,1076-1103`）、`exec_slot`/`handler_of` 按 ysc 名建表/`param_plans`/`pump_node` 当前节点缓存/`record_events` 门控（`vm.rs:597-604,665-675`、`handlers/mod.rs:295-416`、`task.rs:635-643`）、常量标签缓存（`control.rs:718-777`）、v555 GOSUB/RETURN 任务名借用/`op_info` SmallVec（`other/gosub.rs:122-171`）、`VARACT[INIT]` generation 跳过（`vm.rs:2495-2504`）、v555 `PERF-A/B` 环境查询 `OnceLock` 惰性化/CGEND 快照集合代次缓存/文本字形页 `Rc` 共享（`PROGRESS.md:18110-18199`）。这些优化已把桌面稳态拉到 60fps；突发仍受固定成本和表达式/帧/系统变量路径制约。

**为什么单点 fast path 不够【判断】**：微优化已量测否证（`docs/tasks/task-perf-zero-risk-2026-11-28.md:130-143` 的 Z1-01 实测无收益撤回）；A55 在加循环守卫后残量仍是混合命令；`IFEND=18ns/LOOPEND=21ns` 仍包含 vtable/exec_slot/Rc/命中计数等固定成本；AOT 相对已优化解释器只 5–11%（维护者转述外部 AOT 结果），说明主要收益在可移植 Plan/IR 层而非机器码。

### 4.2 候选方案对比

| 方案 | 收益 | 成本/风险 | 跨平台 | 结论 |
|---|---|---|---|---|
| a 继续解释器 + 更多 fast path | 局部热点可降，兼容最易 | 组合爆炸、语义分叉、固定成本仍在、边际收益递减；已出现无收益撤回案例 | 全部 | 仅作过渡/基线，不作终态 |
| **b 加载期编译扁平 Plan IR，解释执行** | **主要收益来源**；目标 170–200ns→15–35ns（或当前 68ns→28–34ns 约 2x）；不改变脚本资产/存档 | 需严格保持命令边界/栈/存档/动态标签/翻译/诊断 | 纯 Rust，Windows/Android/iOS/Switch/wasm 全适用，无 W^X | **推荐默认** |
| c 原生 AOT（离线/首次启动） | 相对 Plan 仅 5–11%（外部结果）；可离线固定内容 | 每目标/每游戏/翻译补丁重编译；PC 映射/调试/签名/代码缓存；Android/iOS/零售 Switch 限制 | 仅固定内容端口 | 可选 per-game/port 特性，不设默认 |
| d 运行时 JIT（Cranelift/自定义/dynasm） | 理论最高 | W^X/代码缓存/崩溃面/调试/依赖体积；iOS 禁通用 JIT、Android W^X、wasm 无本地 JIT、Switch 零售无 | 桌面有限 | 不进入 v2 默认，除非 Plan 实测远不达标再评估 |
| e 超级指令/模板 JIT/混合 | 超级指令低风险；模板 JIT 等同 JIT | 超级指令必须保留命令边界/调试映射 | 超级指令全平台 | 推荐 b + 超级指令；AOT 可选 |

**关于 profile-guided Plan specialization**（维护者 issue #14 评论）：可行且比带头部原生码的 profile 更值。定义可移植 `ProfileArtifact { schema/compiler_version, script_fingerprint, pc_range, operand types, loop trip buckets, superop selection }`，不存绝对 PC/指针/路径/译文；加载时逐 block 校验 `script_fingerprint`，不匹配忽略回退通用 Plan IR。原生 AOT 失效粒度保守到整个脚本指纹 + 目标三元组 + 工具链版本，不能用 per-block 匹配掩盖地址移动。

### 4.3 Plan IR 设计要点

**编译单元/生命周期【建议】**：每个脚本一个 `CompiledScript`，在 `ensure_script`/首次执行时惰性编译（不要求启动一次性编译 137 个脚本，避免启动 I/O/内存峰值）。示意：

```rust
struct CompiledScript {
    source_fp: ScriptFingerprint,
    ops: Vec<FastOp>,
    ir_to_pc: Vec<u32>,          // IR 位置 -> 原始组下标（命令边界）
    pc_to_ir: Vec<Option<u32>>,
    targets: Vec<IrTarget>,
    exprs: Vec<ExprProgram>,
    debug: Vec<DebugSite>,       // 原 opcode/命令名/参数槽/源码行（可裁剪）
}
enum FastOp {
    Let { pc: u32, dst: LValueRef, op: AssignOp, rhs: ExprId },
    If  { pc: u32, cond: ExprId, else_ir: u32, end_ir: u32, end_pc: u32 },
    Else { pc: u32, ... },
    IfEnd { pc: u32 },
    Loop { pc: u32, limit: Option<ExprId>, body_ir: u32, end_ir: u32, end_pc: u32 },
    LoopEnd { pc: u32, body_ir: u32, body_pc: u32 },
    IntDecl { pc: u32, dst: VarSlotRef, dims: Dims, init: Option<ExprId> }, // 带 shape guard
    Gosub { pc: u32, target: IrTarget, args: ArgsPlan },
    Return { pc: u32, values: RetPlan },
    Go { pc: u32, label_base: (u8,u8), target: IrTarget },
    Slow { pc: u32 },            // 唯一解释器回退口，调用现有 Cmd/handler
}
```

**必守约束【事实+建议】**：

1. **命令边界 canonical state**：每个原始命令边界必须可还原 `(script_id, pc, base_a, frames, if_stack, loops, task_ints/floats/strs, text_line, next_voice)`；IR 寄存器只在单条表达式求值内存在，不跨命令、不进存档；不得用影子栈替代 `ExecState` 字段。v1 每条原始命令对应一个 IR op（除纯控制流跳转外不融合），后续超级指令不得隐藏可观察命令边界并保留 `ir_to_pc`。
2. **PC 语义**：`step_one` 先取后加（`st.pc = P+1` 在 handler 前，`vm.rs:3572-3573`）；IR 普通命令出口、静态跳转、`Slow`、异常/让出/回退必须保持同一 `st.pc`/`task.pc/task.script_id` 语义（`vm.rs:3431-3433`）。`Slow` 失败/guard 失配时恢复 `st.pc=P` 再走原 handler；诊断 `cur_script/cur_pc` 与 `step_one` 一致。
3. **`SCRIPTPOS`/存档**：`pc` 与 IF/GOSUB/LOOP 帧位是 V2 code 段字节偏移，经 `code_offset_at`/`pc_covering_code_offset` 换算；GOSUB 线格式随存档容器 `U16/U8`；**IR 位置绝不进入 `ExecState.pc` 或存档**；读档后由 `pc_to_ir` 找回下一条 IR（未编译则按当前表编译）。缓存版本升级不影响旧存档。
4. **控制流共享 helper**：`IF/ELSE/IFEND/LOOP/LOOPEND/GO/GOSUB/RETURN` 的状态更新公式必须与慢路径共用同一 helper（`base_a`、块深度、`Go` 重置、`Return` 截断、`LoopEnd` counter+1），不得各复制一份。版本相关 IF 嵌套上限（0.292=16、0.450+=64）按版本/ABI 配置，不硬编码 64；旧存档污染 IF 帧需读档校验/修复/拒绝策略。
5. **调用帧收敛**：合并共享 `GosubFrame` 与 v555 `other::State::gosub_frames` 为单一 `CallFrame`（按 `SemanticProfile` 选择 `Legacy | V555` 参数布局；只存实际传入/返回槽的紧凑形式，保留 `return_script/pc/base_a/if_depth/loop_depth`、未传参数读回 0/0.0/空串、`_PFLG/_RFLG`、`_PINT/_RINT` 三组参数语义）。这同时修复 v555 帧不进 `apply_scriptpos` 的一致性风险。
6. **系统变量**：boot 时从 ysv/ycd/ABI 表构建项目内 `SysVarTable`，`SysVarId(u16)` 稠密槽 + `SysOp` 枚举按名绑定（`LoopCounter/ParamInt(n)/ParamFloat/ParamStr/TaskInt(n)/TaskFloat/InputCounter/DropFileNum/Product/Time/Random/Slow`）；v555 `other_sysvar_get` 先按名覆盖再走共享 `SysOp`。编译期把 `SysVarId` 变成数组索引，高频 `_LC` 直接读 `st.loops.last()`；`_TIME/_RND/输入/宿主查询` 保持 Slow/运行时，不 hoist/缓存跨命令结果。
7. **类型化变量与 guard**：`VarSlot { ty, dims, data: VarData }`（`Int(Vec<i64>)/Float(Vec<f64>)/Str(Vec<Vec<u8>>)`）替换 `Vec<Value>`；每条 fast op 带期望类型/rank/维数 guard，失配整条命令 deopt 到原 Slow（无部分写入）。**先钉死语义冲突**：`value.rs:10-19` 文档称“写时改类型标签并重填数组”，而 `value.rs:1037-1063` 实际 `coerce_to(ty, value)`，`DIV-RT-077` 也按 `coerce_to(Int)`；两种语义在“已声明变量跨类型赋值后读取”可能不同，必须先用官方 trace 取证；未定前只做带 tag guard 的保守存储。`DECLARE/INT/FLT/STR/VARACT[DIMSIZE]/LOAD` 改变形状后须使 guard 失效/deopt。
8. **表达式程序**：每个窗口编译 `ExprProgram`（固定值寄存器/小栈，无 `Value` 标签/`Rc<RawInstr>`/`SmallVec<Value>`）；不支持的 opcode、字符串复杂表达式、`RecordDelimited` 自定界修复窗口、动态/宿主查询保留 `Fallback` 走原 `Evaluator`；`LOOP` 的 `SET` 单独整数口味入口；回退是整条命令级，不能在表达式求值中途部分写入。
9. **`Slow` 命令集合**：领域/宿主交互 `CG*`、`SAVE/LOAD/SAVEEND/FILEACT/FILEINFO`、`SOUND*`、`EMOTE*`、`TEXT/WORD/RETURNCODE`、`DIALOG`、`CLIP*`、`MOVIE*`、`PRODUCT`、`CSV*`、`SYSTEMINFO/REGINFO`、`TASK/TASKEND/TASKINFO`、`WAIT/FPS/END`；动态标签、未解析/未知/畸形命令、`record_events=true`/`prof_commands`/trace/调试模式强制走参考解释器（保留 golden 逐字节对比）。
10. **v555 `other` 折叠**：启动期静态分类 `GosubV555/TextFile/Product/TextInfoInert` 或编译成 `FastOp` 变体，删每命令命令名 match；`RefIntParamMode::SlotId` 整数参数槽语义保持；`_DROPFILE/_INT/_PINT/_STR` 写侧与动态槽访问保持慢/带诊断，`read_diags` 在命令边界发；宿主能力（Graphics/Sound/Save/Emote 是否安装）不烘焙进可移植 IR，运行时判断/Slow。
11. **`record_events` 之外仍要维护 `command_hits`/命中统计**：可按原始 opcode 直接 `Vec` 加一，避免破坏 spike/覆盖统计；调试/IR dump `--dump-ir` 显示原 pc/语义 op/跳转/槽位/Slow 原因；诊断堆栈不泄漏 IR 内部索引。
12. **动态 label/GOTO**：静态常量标签编译期解析为 `IrTarget`（`script_id/pc`），跨脚本目标按需 `ensure_script`+编译，越界/缺 label 保留原 `rt.label` 诊断；含变量/动态表达式标签走 `Slow`/inline cache，表达式只求值一次；`GOSUB` 空标签 `rt.label` Fatal、`GO` 空标签 no-op 语义保持；V2 `code/expr` 两段/6 字节指令头与 V5 四区段差异进入编译上下文，不跨 V2/V5 复用。
13. **不跨越 yield/effect**：`StepOutcome::{Yield,TextYield,Finish,ExitProgram}`、`Effect::{RequestExtraFrame,SpawnTask,SetEnabled,SetActive,FinishTask}`、`WAIT` deadline、`RETURNCODE` 原样交回调度器；IR 批处理只在原命令边界停止；不得默认 `--pump-cap`（已证明破坏脚本帧内顺序）。

### 4.4 缓存、翻译与失效

- **翻译无关结构编译 vs 翻译站点**：当前 `fill_cmd` 首次建 `(script_id,pc)` 缓存时把 `0x4D` 文本常量按 `literals_for` 重写进 `payload`，`set_translation` 只清 `cmd_cache`（`vm.rs:2634-2761,1846-1850`）；`WORD` 每条查 `lookup_word`，`GOSUB` 每参数查 `translate_call_arg`，`TEXT[FILE]` 逐行重写（`text.rs:330-337`、`control.rs:30-35`、`other/handlers/text.rs:212-257`）。**建议** IR 结构编译尽量翻译无关；译文/M 常量通过站点级 `TranslationSite` 运行时提供，或无译文站点预标记 `has_call_translation=false` 跳过哈希；若为性能把译文烘焙进 `FastOp`，缓存键必须含规范化翻译表 fingerprint，`set_translation` 必须清 IR/站点缓存，防止换语言后菜单/按钮/角色名旧译文静默残留。
- **持久化 IR 缓存（可选）**：纯数据（`FastOp`/符号表/目标/调试 side table），不依赖架构 ABI，可作可选缓存/移植分发物（维护者说“optional precompiled IR archive keyed by script fingerprints, fallback to interpreter”）。通过宿主 `CacheIo` 端口写目录（桌面缓存目录/Android 内部 cache/iOS Caches/Switch 移植指定；wasm 禁用）；目录名由 `schema/compiler/project-hash/script-fingerprint` 派生，不含游戏名；原子 tmp+rename、校验和、预算/LRU；损坏/权限失败静默回退编译并计数。
- **缓存键维度【建议】**：IR schema/compiler version + 编译选项；`script_id`+路径+原始/解密脚本字节指纹+YSTB 布局版本；YSCM 命令表 fingerprint（命令名/参数表/slot 类型顺序）；YSV/ABI 系统变量 fingerprint；YSLB 标签表 fingerprint；`SemanticProfile` 字段；执行 codec/`sjis_lead_remap`/`data_loose`；`translate.json` fingerprint（仅当烘焙）；宿主能力不烘焙。保存容器版本不是 IR 缓存键（`SCRIPTPOS` 线格式由宿主按存档容器注入）。
- **缓存收益口径**：首次按 `ensure_script` 按需编译并写缓存，预热只预读热点脚本（入口/预取声明链），**不要在首帧阻塞编译全部脚本**；后续运行省 `fill_cmd` 解码/表达式解析/常量折叠/IR lowering，不能把 25–43 万命令突发归因于编译。验收需观测 `ir_compile_ms/cache_load_ms/hit/miss`，缓存大小/内存上限。

### 4.5 VM 目标与分阶段

| 阶段 | 内容 | 验收目标（建议，需原型校准） | 回滚 |
|---|---|---|---|
| 0 基线设施 | 固定参考解释器；统一 bench（ERIS 1.3M/123k、v555 250–430k/1500 帧、A55 数据）；命令/事件/像素/存档 hash；`--vm-ir` 占位 | 复现当前 master 数据；`cargo test -p yu-rt` 全绿；无基线优化不合入 | 不改语义 |
| 1 pump 批处理循环（无 IR） | 同任务连续 Continue 批量执行，跳过逐命令 `dyn TaskExecutor` vtable/`drain_effects` 空 Vec；仅 Yield/Finish/Exit/Error/有 effect 时返回；保留 `TASKINFO`/TaskView 同步、`--pump-cap` 诊断边界 | 1.3M burst 与 v555 430k tick 可测下降（目标先降 10–20%）；事件/像素/存档逐字节一致；`record_events=true` 走旧路径 | feature flag；异常回退 `step_command` |
| 2 数据布局前置 | LET 跨类型语义钉死；`VarSlot` 类型化带 guard；紧凑 `CallFrame`/合并 v555 帧；`SysVarTable/SysOp`；GOSUB 翻译站点预标记；共享 `param_names`；清命令名 match/固定计数开销 | 诊断/维数/越界/未声明/存档字节一致；v555 `_PINT/_RINT`、`SCRIPTPOS`、roundtrip 回归；LET 分配/内存下降 | 每项独立开关；坏则回退 `Vec<Value>`/原帧 |
| 3 Plan IR v1 | 按脚本惰性编译 `FastOp`；首批 `LET/IF/ELSE/IFEND/LOOP/LOOPEND/INT/GOSUB/RETURN/GO(静态)`；其他 `Slow`；解释器默认/IR 可选 + 解释器差分 | 1.3M burst 68→≤35ns/cmd（冲刺≤25ns）；123k transition 显著降；v555 430k tick 50–93ms→≤15ms（冲刺≤11ms）；事件/像素/存档一致；profile/trace/debug 走解释器 | 每脚本/全局 IR 开关；差分失败即时回退；不改存档格式 |
| 4 优化/超级指令 | `IF(false)→跳过相邻 IFEND`、循环计数/`LOOPEND`、标量常量/累加、数组一维下标、无译文 GOSUB 跳过、可选 profile-guided Plan 特化 | v555 1500 帧 avg≥59fps、长帧显著降；A55 tick 28→≤16ms（冲刺≤10ms）；每站点 deopt 计数；翻译失效全绿 | 每个 superop 独立开关；profile 失配忽略 |
| 5 可选持久化 IR | `CacheIo` 端口、schema/fingerprint/原子写/LRU/预算/按需加载 | 冷/热 `ensure_script` 编译耗时下降；篡改每维 fingerprint 必 miss；损坏自动重编译；不改 tick/像素 | 缓存默认 off；删目录即回退；wasm 自动禁用 |
| 6 可选原生 AOT | 仅固定内容移植端离线编译；保留 Plan IR/解释器 fallback、存档 PC 侧表、翻译/补丁重编译；Android 静态打包/ iOS 静态 AOT/Switch 移植验证 | 比 Plan IR 有实测收益；PC 映射/存档/调试回归；无动态代码/W^X 违规 | 默认不启用；无显著收益不做运行时 JIT |

**模块删除/合并（Phase 3/4 证明等价之后）**：合并 `control.rs` 与 `other/gosub.rs` 帧逻辑；折叠 `other/handlers/mod.rs:16-37` 命令名拦截；`SimpleExpr`/`LValuePlan`/`CmdWindow.const_value/simple/lvalue_plan/eval_fails` 运行时角色收敛到编译器/参考解释器；命令窗口重复 `Vec<u8>` 改为共享脚本 pool slice（`RawInstr`/`CmdWindow` 不再各自持有）；`param_names` 共享核实（当前 `fill_cmd:2657-2664` 每站重建 Vec<String> 与文档不符）；`drain_effects` 改内部 effect 队列/回调，不为热路径 `mem::take` 空 Vec。

---

## 5. Bevy / 引擎框架选型（已排除）

**已按主人决定于 2026-12-20 彻底排除：不引入 Bevy，不引入其 ECS/子 crate，不再做选型评估/原型。** 继续现有 `winit + wgpu + cpal/oboe` 薄栈与平台宿主路线（Android JNI/TextureView/oboe；iOS C ABI/Metal 待接；Switch 社区 `wgpu-hal` deko3d）。保留的只是此前已确认的架构结论：命令序/确定性、D3D9 固定管线段逐像素对齐、Switch 自定义 HAL 兼容与现有 Android/iOS 资产链路均应保持自研栈。后续报告与任务书不再讨论 Bevy。

---

## 6. 设备无关管线计划与 Shader 预编译（issue #13）

### 6.1 现状【事实】

- `PipelineCache::new/ensure_*` 把**意图**（bind group layout entries、bindings、visibility、override-constant matrix、blend/vertex/target state）与**设备对象**（`create_bind_group_layout`/`create_pipeline_layout`/`create_shader_module`/`create_render_pipeline`）交织在 `crates/yu-render/wgpu/src/pipelines.rs:163-236`；变体矩阵由运行时 `ensure_*` 隐式枚举：最多 19 `BlendMode` × `OPAQUE_TEX` × `SRC_MODE` overrides + transitions + merge `write_alpha` + paint `alpha_only` + scale filters + text-glyph compute。
- 全部 `create_render_pipeline`/`create_compute_pipeline` 传 `cache: None`（`pipelines.rs:812,871,931,1091,1174,1604,1711,1898`、`text_gpu.rs:739-746`）；`RenderTuning.pipeline_prewarm` 默认 true，每次启动重建 12 shader module + 相关 layout、预热 14 条常用管线（`pipelines.rs:237-275`、`tuning.rs:97-135`）；`TextGpuRenderer::new` 建 compute 管线并做一次 compute+读回像素探针（`text_gpu.rs:672-750`）。
- WGSL 源 `include_str!` 编进二进制（`shaders/mod.rs:1-50`），运行期由 naga 编译校验；无离线 naga 步骤/无构建期 WGSL→目标二进制；无 Android 持久 Vulkan PipelineCache；启动摘要仅总 `boot_ms`，没有 pipeline 编译分段耗时。
- Switch 社区：运行时链 `WGSL → naga(override) → GLSL → uam(deko3d GLSL→DKSH, linked in NRO) → DKSH → code memory`，SD 卡缓存按主机；目标主机侧构建期产 `romfs:/shaders/*.dksh` + manifest 按 hash 加载。

### 6.2 PipelinePlan 设计【建议】

纯数据、不依赖 wgpu device：

```rust
struct PipelinePlan {
    schema_version: u32,
    bind_group_layouts: Vec<BindGroupLayoutSpec>, // entries: binding/visibility/type/count...
    pipeline_layouts: Vec<PipelineLayoutSpec>,    // group compositions
    shaders: Vec<ShaderSpec>,                     // name, wgsl, entry_points, source hash
    variants: Vec<PipelineVariantSpec>,           // constants matrix, vertex buffers, primitive,
                                                  // blend/depth/target formats, labels
    compute_pipelines: Vec<ComputePipelineSpec>,  // text glyph compute...
    plan_hash: [u8;32],
}
```

- 变体矩阵**显式枚举**（`variant_matrix()` 生成/校验完整集合）；`PipelineCache` 改为从 plan 实例化：`PipelineCache::from_plan(device, &plan, cache: Option<&wgpu::PipelineCache>)`；`cache: Some(...)`；`prewarm` 变成“按 plan 列表预热”，可配置关闭用于对比启动；所有运行期所需 format/feature 也由 plan 声明并在实例化时校验。
- 离线工具（`yu-cli shader-plan --format json|naga-validate` 或独立 bin）：导出 plan；用 naga 对每个目标后端（SPIR-V/GLSL/HLSL/MSL）无 GPU 校验所有变体；CI 可跑 `cargo test -p yu-backend-wgpu --test wgsl_check`；Android 持久化 `wgpu::PipelineCache`（Vulkan）按 plan hash 作键；Switch 端口工具同一 plan 产 DKSH + manifest；iOS/Metal 可 AOT WGSL→MSL/二进制 archive。
- **落地顺序**：先 prototype `PipelinePlan` 数据 schema + 导出/naga 校验工具（不依赖完整渲染器冻结）；最终枚举矩阵与 hash 等单表面/文本/外发后 shader 集稳定再冻结（issue #14 维护者：“extract plan from settled renderer”）。
- **测量**：在 boot 阶段分别记 `wgpu_init`、`shader_module_ms`、`pipeline_prewarm_ms`、`text_gpu_probe_ms`、`warm_text`；Android 真机记录首次/二次启动；`--tune pipeline-prewarm=off` 对比；延迟变体按需创建尖峰也要记录。
- **移动 GPU 兼容回归**：PR #17 的 Mali Vulkan `transition.wgsl` 辅助函数参数崩溃需进 shader 兼容性测试矩阵（GLES/Vulkan、Mali/Adreno/Apple/桌面）；拆分直接全局绑定采样，语义不变，记录驱动/设备 profile。

---

## 7. 平台、宿主与外围子系统

### 7.1 跨平台架构 v2 提案的落地状态与缺口

- **【事实】H1–H3 已完成**：`yu-engine` 已抽；`yu-cli` 默认 features 只有 `desktop`/`mimalloc`，无 `device`；`--no-sound` 与 `@_OS_SOUND` 解耦（`crates/yu-cli/src/desktop.rs:7-8,231-232,292-294`、`engine.rs:42-59`）；`--mode desktop` 识别/分派正常（`main.rs:100-112`、`run.rs:12-40`）。
- **【事实】H4 端口部分**：已有 `AudioOut`（`engine.rs:42-59`）、`HostPathOverrides`（`host_paths.rs:29-43`）、`font_bytes`（`engine.rs:303-480`）、`SaveFs` 定义（`yu-save/src/fs.rs:37-62`，含 `SaveState::with_fs` `yu-save/src/state.rs:221`）但**未从 `Engine` 注入**（boot 固定 `SaveState::new` `engine.rs:4592`，`NativeSaveFs` 固定 `save/state.rs:216-218`）；无 `Clock`、`AssetSource/Project`、`PlatformSvc`、`Presenter` 端口；`Feature` 缺失 R1：`yu-rt/src/vm/handlers/file_io.rs:460` 直接 `std::fs::metadata`，`yu-engine` 多处 `std::fs`/`Instant`/`env::var_os`（`project.rs:126-230,256-267`、`patch.rs:712-734`、`math3d_scale.rs:26-44`、`translation.rs:122`、`engine.rs:60-117,4744-4801`），`yu-gfx`/`wgpu`/`core`/`rt` 残留 env 调试开关（`yu-gfx/src/state.rs:166-184,743`、`wgpu/src/plan.rs:46-52`、`passes.rs:38-42`、`core/src/text.rs:543`、`handlers/helpers.rs:10-16`）。
- **【事实】H5 真 wasm 未做，H6 未退役**：`host-wasm` 只转发 WS RGBA 呈现端；真 wasm 缺 `YpfSource::from_bytes`、浏览器 `SaveFs`/OPFS、字体字节注入、`Clock`、engine feature gating、`wgpu`/E-mote/影片裁剪；`www/app.js` 仍 WebSocket 连 `yu-cli serve`。
- **【事实】H7 Android 实际形态**：JNI `cdylib` + Java/Kotlin 壳；Java `TextureView Surface → ANativeWindow → wgpu surface` 零拷贝；资源用真实文件系统不用 `AAssetManager`；Android 目标直接用 `oboe` LowLatency 共享流 + 30ms 环水位 + 无锁 SPSC；`nativeTick==1`/`nativeLifecycle`/`nativeSuspend/Resume` 原子请求 + 音频闸门；非 Android 构建保留 cpal 分支（`crates/yu-platform/host-android/src/{lib,sound,present}.rs`、`android/NATIVE_API.md`）。
- **【事实】iOS 骨架**：Swift 壳 + C ABI + soft 后端 + `CGImage` 上屏；Metal `CAMetalLayer` 未接（`attach_layer` 返回 `UNSUPPORTED`，`host-ios/src/lib.rs:16-22,239-240`）；`host-ios/Cargo.toml:20-22` 依赖 `yu-host-android` 作为临时桥；README 自述需抽 `Presenter` 端口；音频会话中断、渲染线程待办；无 CI 构建。
- **【事实】Switch 仓库内无实现**：issue #9/#13/#12 的社区 fork 基于 `8b48cf1` 的 `wgpu-hal` deko3d 后端（`Instance::from_hal`）+ libc 补丁 + FreeType + 构建期 DKSH；#13 唯一缺口是设备无关 pipeline plan；维护者接受无硬件验证状态但不应把未验证平台写成默认可用。

### 7.2 引擎装配解耦建议【建议】

- **Phase 1 先做结构解耦（行为零变化）**：把 `yu-engine` 的 `backend-soft`/`backend-wgpu`/`movie`/`emote`/`tools-export` 变成可选 feature；确保 headless 构建不链 winit/egui/cpal 与不需要的影片/E-mote；`yu-cli desktop` 改显式 feature 或提供 headless slim 产物；`yu-backend-wgpu` 的 `yu-backend-soft` 正式依赖移到 dev；去掉 `host-desktop` dev 对 `yu-cli` 的反向依赖；抽 `yu-host-mobile`（Android/iOS 会话核心、DIALOG 队列、生命周期、帧获取）让 iOS 不再依赖 Android crate，JNI/C ABI 留薄壳；抽 `present-blit` 共享呈现 shader/管线（`host-ios/src/present.rs:17-20` 已有同建议）。
- **端口补齐**：`EngineOptions` 增 `save_fs`、`clock`、`asset_source/project`、`platform_svc`；把 `yu-rt` `FILEINFO[SIZE]` 磁盘查询改宿主端口；把剩余 `env::var_os` 调试开关集中 `RenderTuning`/编译 feature；wasm 页面隐藏接管 `visibilitychange → suspend/resume`；`SaveFs` 注入后浏览器用内存/OPFS 实现；服务端/桌面仍 `NativeSaveFs`。
- **平台策略统一**：桌面/Android 明确只走 wgpu，GPU 初始化失败显式 Fatal（当前 Android 壳捕获失败让用户手动切 soft 的分支需随 soft 删除一起清理）；若未来保留显式软件适配器，必须用户/CI 显式指定，不能静默回退。`Engine::suspend/resume` 时钟复位语义统一（Android 已有 `suspend/resume` 丢弃暂停墙钟/音频闸门，`engine.rs:2836-2870`）；存档不在挂起时 flush（SAVE 命令时刻已落盘是官方语义）。
- **文档收敛**：`docs/architecture.md` 更新为“既有 v2 提案部分落地 vs 本次 rewrite v2”，链接 `cross-platform.md`/本报告；清理 `roadmap-batches.md`/`todo-*.md`/`emote-parity.md`/`sound-ledger.md` 过期状态与终态矛盾；把 E-mote 由 `deferred(master)` 重新定状态。

### 7.3 存档与快照

- **【事实】**`.yssd` 字节容器归 `yu-format::yssd`；`SaveState::flush` 在渲染线程同步 `build_container`（zlib/Snappy）+ `fs.write`；SF 全同步；`SAVE[DNO]` 在预约命令时刻取变量快照，`SAVE[FILE]` 刷盘字节为预约时快照，预约表不被 `flush` 清、`SAVEEND` 才清；`SaveHost` 事件事实 `FILEACT/SAVEINFO/FILEINFO` 命令时刻喂入（`crates/yu-save/src/state.rs:1-32,700-775`、`host.rs:1-16`）。
- **【事实】跨版本布局**：btype 1 = A 描述符 + B BGRA 像素（内部 RGBA8，编解码 R/B 互换）；0xC0 A=1520/w/h@+0x68；0x138 A=1536/+0x70；0x1E0 A=1600/+0x78；0x1E1/0x1E6 同族；0x107 legacy A=0x2B0/+0x258；5xx 商业族沿用 0x1E0 容器但 `SemanticProfile` 注入 `LAYOUT_V555` A=1680/+0x88；`TASKINFO[SCRIPTPOS]` 线格式随版本（0.450–0.479.13 u16，0.480+ u8）；未取证版本拒绝写图像块挂 `sv.image.layout`；500 槽内存包 `SAVE[MEM=99999]`→DNO=1024；读盘端不依赖写盘表，由 A 长度+B 大小自证/从同目录 .sd 学习版本布局（`image_block.rs:10-55`、`profile.rs:58-126`、`engine.rs:4600-4630`、`DIV-RT-089`）。
- **【建议】** 保持 `.yssd` 字节 1:1 不变；`save_fs` 端口注入；临时文件+rename 可选可靠性增强需验证官方/现有字节语义；命令时刻冻结解耦压缩/编码/落盘要谨慎——不能改变 `SAVE[FILE]` 在 VM 返回前的可观察写盘/错误语义，只能做缩略图编码预热/非脚本可见的后台准备；缩略图改走 §2.5 `SurfaceReadback`；去掉整帧 `replay_snapshot`；B13 的 YSSD 边界（SNP、btype1 配置块 A/B、btype2 pad 0x0100）继续补；测试需覆盖官方 .sd parse→rebuild 字节一致、跨版本 profile、500 槽、旧档 IF 污染。

### 7.4 音频与影片

- **【事实】**`yu-sound` 纯状态机 + 纯 Rust 解码（OGG `lewton`/Opus `opus-pure`/WAVE `hound`/win32 ACM），不链 cpal/FFmpeg/MediaCodec；官方 0.5s 环，内核预取 1.5s 为时序取舍（`crates/yu-sound/src/{lib,stream,decode}.rs`）。输出设备由宿主 `AudioOut`：桌面 cpal，Android 目标 oboe LowLatency（30ms 环水位+SPSC），iOS 走会话核心 cpal 但会话中断未处理；wasm 无声。
- **【事实】影片**：`movie-plmpeg` 内置 MPEG-1 PS+MP2；Android `auto` 顺序 **FFmpeg libav 软解 → MediaCodec → 内置 pl_mpeg**（`host-android/src/movie.rs:6-12,60-95`），FFmpeg 静态库由 `tools/android/build-ffmpeg.sh` 预建；桌面注入 `yu-movie-ffmpeg`（系统 `ffmpeg/ffprobe` 子进程，缺失回落内置）；影片音轨交给 `yu-sound::movie` 环+重采样+官方 COM 音量曲线（`yu-sound/src/movie.rs:1-25`）。
- **【事实】教训/缺口**：WMA2 48kHz 最大帧 30,720/28,672 采样，旧 Android shim 固定 `cap_i16=16384` 丢弃整帧且 Rust 无日志 → 改为 `swr_get_out_samples()` 上界 + `av_realloc` 只增不减；ASF 容器包顺序首段无音频；A/V 时钟阶梯；解码移 worker；影片帧缓冲复用；剩余：AVI 作为 CG 图层、FLASH 无 SWF 宿主、`MOVIE[PLAY=0]` 冻结末帧、视频/音频钟<60fps 漂移、整段影片字节双份内存、Android 真机逐格式验证（`docs/todo-inventory.md:180-206`）。
- **【建议】** 保留 `MovieHost` 端口与 `auto` 路由（libav 优先覆盖 5xx）；每个 decoder 输出动态 buffer 上界/背压/水位；A/V 同步以可听 PTS 为准并处理首包延迟/缺音轨/EOF/暂停/seek；媒体诊断字段标准化（decoder、track、sample rate、delivered、underrun、route fallback），进入 `yu-log` 的 `/diag`/trace；影片性能专项纳入 v2 benchmark。

### 7.5 E-mote 子系统

- **【事实】**`yu-emote/` 是独立 git submodule（当前 `a25a164` branch `feat/emote-runtime-serica`，workspace exclude），含 vendored Serica C++17（`vendor/serica`，GPL-3.0-or-later）、`serica-sys` C ABI 桥、CPU 合成、player、`yu-ris` 协议、stage、GPU wgpu 类型/原生执行器；主仓 `yu-emote-host` 适配层做图层键/PSB 探测/画布尺寸/EMOTE/EMOTEINFO 具名参数/外部画面交接（`crates/yu-emote-host/src/lib.rs:1-14`）。
- **【事实】接入点**：`yu-rt` `EmoteHost` trait + 命令时刻 `EMOTE`/同步 `EMOTEINFO` + `SYSTEMINFO[EMOTE]` 能力位（`event.rs:731-735`、`system.rs:82-88`、`handlers/media_info.rs`）；`yu-gfx` `PsbProbe` 在 `CG[FILE]` 命令时刻识别 `.psb`、设 `Layer.emote`、`CGINFO[TEX]=2`、回填画布尺寸（`host.rs:53-60`、`state.rs:640-643,963-1010,4722-4723,3025`）；`yu-engine` `build_emote_host`（GPU `new_gpu` 复用 wgpu device/queue，soft `new_cpu`）并 `install_emote_host`、`update_emote` 在 frame 构建后/合成前推进并注册外部纹理（`engine.rs:783-850,1508-1509,1703-1790,2485-2495`）；wgpu 直接采样外部 view，soft CPU RGBA（`passes.rs:607-670`、`plan.rs:1441,1530`、`soft/src/render.rs:1450,2167-2220`）。
- **【事实】证据/残余**：`docs/emote-parity.md` 记录官方 `YSEmote.dll`/`emotedriver.dll`、58 D3D9 shader、PSB body key 为 `emotedriver.dll` 内嵌十进制串；残余：`PLAY=2`/`RATIO` 映射对拍、`EMOTEINFO[DATA]` 往返字段、`_DXMODE=1` 的 `DXBUF` 复制层（DIV-RT-087 §5）、wgpu 原生不支持时回退 CPU 合成保留作者清屏色（透明背景待对拍）、同一 `.psb` 多图层复用资产回退表歧义；Android 静态链 Serica 但 0.6.x 无真机 E-mote 全量验证。
- **【建议】** 不合并 `yu-emote` 进主 workspace；保持独立子模块 + 主仓 adapter，但把 `yu-emote-host` feature-gate（无 C++ 工具链的 wasm/Switch/自定义构建可关）；把 E-mote 实时外部表面纳入 §2 单表面命令时契约（命令时刻物化/刷新/`COPY2`/`SAVE` 可见性）；明确产品路径只走 GPU，软合成回退降为参考/诊断；补 `serica-sys` Switch/iOS 交叉构建显式配置（当前只有 Android 分支）；修 `THIRD-PARTY-NOTICES.md` 与 Release 许可证打包；更新 README/台账/deferred 状态。

### 7.6 翻译/补丁/资源预载/日志诊断

- **【事实】翻译/补丁**：`PatchKind{Auto|Original|Gbk|Big5|Cp949|Cp1252|Tunnel|Utf8}`，最终 `PatchProfile{execution,text_default,name,tunnel,font,uif,source/evidence}`；auto 顺序 `codecs.json→sjis_ext.bin→YURIS_TOOLS 产物签名→原版`，显式 `--patch` 优先，不猜 Big5/CP949/CP1252（由用户/宿主/codecs.json/exe lead 表签名）；UIF `uif_config.json`/`hook.ini`；CP932 隧道 `sjis_ext.bin`；`sjis_remap` 扫 `B8 4F 82 00 00`；`math3d_scale` 扫唯一 double 1.28+6 引用指纹；`CompatMode::Auto` 先 Strict 再 Loose（容忍未重算 payloadHash/旧窗口长度/window 自定界补读），Loose 告警+记录数据源（`crates/yu-engine/src/{patch,sjis_remap,math3d_scale}.rs`、`engine.rs:1246-1275,4334-4385`）。v2 不改对外 schema；IR/管线/字体持久化缓存 key 必须含补丁 profile + 翻译表 hash（或最终字节）；不得硬编码翻译键/游戏名。
- **【事实】资产预取**：官方无并行资产解码（`CreateThread` 只用于软件合成/影片；`CG[FILE]` 命令同步解码）。内核现状：`CG[FILE]` 命令时刻登记资产 key，tick 末 `preload_assets`；`preload_parallel` 主线程顺序读 VFS，`std::thread::scope` 并行 `image::load_from_memory`（线程数 available_parallelism-1 clamp 1..=4），按输入序写回、每项 `catch_unwind`，上传仍主线程（`texture.rs:1554-1655`）；可选 `tuning.prefetch` 默认 false：后台单 worker + 每 60 帧 `Vm::prefetch_declarations` 前瞻 + `CG[FILE]` 声明预取（预算 `prefetch_mb=128`、窗口 2048）；历史曾把线程池挪 render 阶段失败回退。大立绘 >10M 像素 RGBA 约 38MiB、首次解码 19–36ms/帧上传 36–57MB（issue #14 维护者评论、`PROGRESS.md:10395-10433`）。
- **【建议】** 保留官方同步语义为默认（`threads=1` 可退回串行）；`preload_parallel` 线程/预算/场景边界策略纳入 `RenderTuning`/feature；`prefetch` 改为按场景/章节加载边界或已知大资产声明前瞻，不在 render 阶段解码，预算同时统计压缩字节与解码位图峰值；大立绘延迟/分级解码需先证据，不得改变命令时像素可见性；`snapshot_defer` 在 DIV-GFX-097 修复前保持默认关。
- **【事实】日志/诊断/trace**：`yu-log::Diag` 稳定码域+严重级+边界+位置；`JsonlSink` 后台缓冲线程，stderr 64KB `BufWriter`，WARN+ 即时 flush，同 key 聚合在格式化前；内核诊断全面走 Diag，`yu-engine` 每帧收集，声音诊断 8192 上限；`host-desktop` 诊断面板隐藏时 egui 管线跳过；`yu-trace` 仅 dev-dependency 旁挂（VFS/VM 事件/frame description/fault ring），`--record-events` opt-in。残余：核心 crate 残留 `env::var_os` 调试开关（列见 7.1）、`host-desktop` 面板隐藏仍每帧 `DiagnosticsHost::observe`/`FrameReport` clone/skipped 聚合 map 分配、`MemorySink` clone；`logging_guards` 测试不在 CI。
- **【建议】** 保持 trace 旁挂零成本；调试 env 开关集中 `RenderTuning`/feature；`Diag` 轻量化（`&'static str`）+ 进入 sink 前合并重复；热循环无 `log!`；诊断快照与 egui 可见性绑定，面板隐藏且无冻结/对话框时不 snapshot；`logging-guards`/`audit_hardcode` 进 CI；trace M3 Platform 边界补齐进回归；所有性能/启动阶段计时走 `yu-log`/帧报告结构化字段。

### 7.7 构建、发布、许可与 CI 治理

- **【事实】构建**：release fat LTO/CGU=1 很慢（本地迭代用 `fast`）；Android 需 Linux/WSL 预建 FFmpeg 静态库（每 ABI 22/24MB）；build.sh `touch yu-emote/crates/serica-sys/build.rs` 绕 cargo fingerprint 误判；`RUSTFLAGS=-lc++_shared`；`libc++_shared.so` 随 APK strip；桌面外置影片依赖 PATH ffmpeg，Windows zip 不是全功能自足；iOS 只有 macOS `tools/ios/build.sh` 产静态库，无 CI；wasm `host-wasm` 仅呈现端；无 tracked `rust-toolchain.toml`，`--locked` 未用于 Android。
- **【事实】发布**：`release.yml` 只有 Windows CLI zip + Android APK/so + licenses/translation-skill；无 Linux/macOS 桌面、iOS、wasm、Switch；`meta` 只查根 `Cargo.toml` 版本；`yu-emote-host/Cargo.toml` 单独硬编码 `0.6.2` 会漂移；`release_notes.py` 支持版本表需同步 README。
- **【事实】许可缺口**：
  - 根项目 GPL-3.0-or-later（`Cargo.toml:32-35`、`NOTICE`）；
  - `THIRD-PARTY-NOTICES.md:16` 写 `yu-emote` MIT/Apache 且“不属于本工作区构建”，实际 `yu-emote/Cargo.toml:4-6`、`yu-emote/NOTICE:4-14` 为 **GPL-3.0-or-later + GPL Serica（`vendor/serica`）**，且 `yu-engine → yu-emote-host → yu-emote` 是实际构建依赖（`crates/yu-engine/Cargo.toml:34-36`），Android 静态链 Serica；Release license 包只含 `LICENSE/NOTICE/THIRD-PARTY-NOTICES.md/third_party/licenses/`，不含 `yu-emote` 的 LICENSE-*/NOTICE；
  - Android 内嵌 FFmpeg 静态库 LGPL 组件不在 notices/license 包，无 LGPL 文本/源码 offer/FFmpeg 源码提供声明（`tools/android/build-ffmpeg.sh:24-25`、`release.yml:364-376`）；
  - README 许可段称“第三方 crate 均宽松许可”，但 notices 已有 `southstar-codecs` NSL/GPL、`self_cell` GPL-2.0-only、`r-efi` LGPL 等选项（`THIRD-PARTY-NOTICES.md:274-319,750`）；
  - issue #2 的口头“按 GPL-3.0 就行/只署名+第三方许可证、不向 APK 用户提供源码”与 GPLv3 源码义务/README 单独许可条款冲突，需书面澄清。
- **【事实】CI**：`ci.yml` 单 Windows job，`cargo build --workspace --all-targets` + 7 crate `--lib`（`yu-log/format/render-core/gfx/rt/engine/sound`）；不跑 `yu-backend-wgpu`、`yu-save/vfs/trace/cli`、各 host、fmt/clippy、`--no-default-features`、Android/wasm/iOS check、`case --all`、`logging_guards`、性能基准；`release.yml` 只在 tag/手动跑构建不跑测试。
- **【建议】**：
  - **Phase 0 立即修许可/版本/泄漏**：重建第三方组件清单（Rust crates + yu-emote/Serica + FFmpeg + swash/FreeType + 系统库），notices 生成器加 `--check`，Release license bundle 纳入 Serica/FFmpeg 许可与源码 offer；统一 `yu-emote-host` 版本/检查所有 manifest；扫描真实路径/真名泄漏；README 许可表述修正；固定 Rust/NDK/Gradle/FFmpeg 版本、Android `--locked`/Gradle wrapper；确认分支基线/清理陈旧分支 worktree。
  - **CI 多平台矩阵**：PR 必跑 Windows+Ubuntu+macOS `fmt --check`/`clippy`/`cargo build --workspace --all-targets --locked`/无样本 lib+integration/`yu-cli --no-default-features` headless 纯净/`logging_guards`/`audit_hardcode`；nightly 或 PR `cross-target`：Android arm64/x86_64 `check`/`YURIS_SO_ONLY`、wasm32 host/wasm check、macOS 上 iOS check；GPU runner：`yu-backend-wgpu --all-targets`、soft/wgpu/golden（过渡期）；受保护样本 runner：`YURIS_REQUIRE_SAMPLES=1 cargo test --workspace`、`yu-cli case --all`、save roundtrip、官方 trace/screenshot campaign；性能 runner：固定硬件 A/B 原始 CSV/JSON 入 artifact；release gate：全平台构建、版本/notices diff、许可包完整性、产物 checksum。
  - **样本策略**：游戏数据/样本/官方截图不入公开仓库；公开 CI 跑无样本显式 SKIP 计数，受保护 runner `YURIS_REQUIRE_SAMPLES=1` 把缺样本变硬失败（`real_sample.rs` 等已支持）；修 `ycg_corpus.rs`/`png_libpng_parity.rs` 缺样本仅 `return` 不读 `YURIS_REQUIRE_SAMPLES`、`open-findings-2026-11-28.md:20` D6 空跑违例；新增 `YURIS_REQUIRE_GPU`。

---

## 8. 测试、对拍与验证 v2

### 8.1 当前四层“对拍”与薄 CI

- **【事实】**① 官方 trace 采集 + `yu-trace` diff/replay：`tools/official_trace/{capture_screen.py,capture_run.py,probe_dispatch.py,task_phase_diff.py}`；screen sha canonical `SHA-256(b"RGBA8"+width:u32 LE+height:u32 LE+RGBA)`；事件级 L1 `probe_dispatch.py` 在 `0x4044db`/`0x404547` 只记 `(script,pc,handler→cmd/name)`、`args=[]`、共享 handler 名可能空、官方 tick 计数 ≠ 内核逻辑帧；`yu-trace` schema v5 header 记 clock/rng_seed，`FaultDump::replay` 是内核自身复现，严格 diff 无容差；官方首屏与内核 first_frame 比较已按 DIV-H-001 撤回（锚点不同）。
  ② soft↔wgpu 双后端互拍：`Engine::reconcile`（默认关，打开后 wgpu 额外持 `SoftRenderer`，首帧比 `RenderReport` 计数，不一致 exit 2）；CLI `--reconcile`；wgpu tests 大量 `SoftRenderer` 期望；`wgpu_first_frame`/`wgpu_frame_walk`/`wgpu_text_probe`/`scenario_probe --hash-csv` 成对对比；soft 70 单测+48 集成、wgpu 99 集成。
  ③ `yu-cli case` 单后端 golden：`display_json_sha256/png_sha256/ops_total/skipped_ops_total/save_state_sha256/fatal_codes`；**case 解析未写 backend 默认 soft**，当前顶层 cases 多无 backend 字段；`--update` 重新生成并打印 diff 但无强制人工审阅/证据绑定；顶层 9 个含 expect，`cases/host/` 8 个不进 `case --all`。
  ④ 官方证据常量/解析单测：`blend_table.rs` 逐字段断言、soft `transition_alpha.rs` 从官方微场景参考帧断言 `≤2/255`（虽在 soft tests 中但证据来源是官方，不能随 soft 删除）、大量纯函数单测、`png_libpng_parity`、`ycg_corpus`、`yu-trace` golden、`yu-gfx` display JSON golden、真样本 tests 中部分 `YURIS_REQUIRE_SAMPLES` gate 不统一。
- **【事实】**`cargo test --workspace` 会跑依赖 soft/GPU 的测试；CI 只跑 Windows 7 crate `--lib`；`case --all`/GPU 实际等于无门禁（`docs/audit-2026-10-22.md:189-193`）。

### 8.2 “去除对拍”的边界建议

**删除**：soft↔wgpu 双后端互拍/`--reconcile`/`compare_reports`/`SoftRenderer` 作为测试期望；**CPU 运行模式与产品路径**（不是要求整 crate 删除：保留 soft 模块作非产品参考，但大部分 CPU 模式/回放代码删除，不进产品依赖树）。

**保留/改造**：`yu-trace` 回放/故障复现/事件 diff、`tools/official_trace` 离线官方采集、官方截图/微场景参考数据、save bytes/缩略图 golden、`cases` 语义/像素 golden。理由：删除全部官方证据会违反真值层级，无法发现“实现一致但 golden 被误更新”。

**技术分层（L0–L8）**：

| 层 | 目的 | 手段 | 门禁 |
|---|---|---|---|
| L0 编译/结构 | 无 CPU 产品模式/防 cfg 回归 | `build --workspace --all-targets`；产品依赖树不链 soft CPU 模式（CI `cargo tree` 扫描）；`--backend soft` 明确报错；Android/wasm check | PR |
| L1 语义/契约不变量 | 替代机制型对拍 | `SurfaceSink` `MockSurfaceSink` 验证命令序；pass 拓扑；`ops_total=drawn+skipped`；copy producer 唯一；路径规范化幂等；诊断/Fatal 统计；单表面版本/hazard/冻结不变量 | PR CPU |
| L2 单元/性质 | 纯算法/格式/VM 语义 | 解析期望、边界/端值、随机固定种子命令序列、tests-only CPU reference（`yu-render-ref` 纯公式，不叫 backend、不提供产品入口） | PR CPU |
| L3 合成 GPU 集成 | 真实 GPU 行为 | wgpu 测试对显式 RGBA/alpha/层序/组 RT/过渡/文本/表面快照/生命周期断言；禁止 `SoftRenderer` 期望；缺适配器 `YURIS_REQUIRE_GPU` 硬失败 | GPU job/合并门禁 |
| L4 真实语料回归 | 真实脚本/存档/文本 | 受保护样本 runner `YURIS_REQUIRE_SAMPLES=1`，确定性 `cases`（固定 seed/时间线；`display_json_sha256`/`save_state_sha256`/`fatal_codes`/诊断计数）；样本 SHA manifest | 受保护 job |
| L5 录制回放 | 确定性/排障 | `yu-trace` synthetic golden、FaultDump replay、输入/时钟篡改拒绝、真样本二次录制零 diff；官方 trace 只离线 | 合成 PR；真样本周期 |
| L6 像素/截图基线 | 视觉回归而不做双后端互拍 | 单后端 canonical frame digest + 按 adapter/driver/profile 归档锚点 PNG/manifest；声明容差（跨设备用语义像素断言/容差，参考适配器可精确哈希） | 参考 GPU 每日/发布 |
| L7 官方 oracle campaign | 外部真值 | 对新增语义/渲染变更用官方屏幕截图/事件顺序/任务相位定向取证；结论建 DIV/写锚点/归档 manifest；不伪装成每 PR 逐帧 gate | 功能变更/发布 |
| L8 性能基准 | 防性能/资源回退 | VM-only/wgpu-no-present/e2e-present 三口径 + 帧 p50/p95/p99 + 分配/RSS/VRAM/APK；同机 A/B 原始 CSV/JSON | 固定硬件 nightly/发布 |

**规则建议**：
- 语义 golden 与像素 golden 分离：`display_json_sha256`/`save_state_sha256`/`yu-trace` 跨平台稳定可硬门禁；`png_sha256`/raw 帧哈希只在声明 adapter/profile 精确比较，跨设备用容差/像素断言。
- `--update`/`UPDATE_*` 只在本地显式使用并打印 diff，CI 只检查，不自动接受；任何 golden 更新若为掩盖官方分歧必须建 `docs/divergences/DIV-*` 与证据锚点。
- Canonical 帧哈希统一为带 `"RGBA8"` 标签 + 宽高 LE + 字节的 SHA-256（当前 `wgpu_frame_walk`/`case.rs`/`scenario_probe` 有不带尺寸的哈希不一致）；manifest 记录 sample SHA、engine marker、feature、codec、patch、fps、seed、输入 timeline SHA、adapter/backend/driver、viewport、golden 类型、容差。
- 确定性：`BootConfig` 默认 `rng_seed=5489`、trace header 已记 `rng_seed`；case/CLI 显式 seed；`case` 默认 `local_time=None` 而桌面实时模式会注入真实 `local_time`（`desktop.rs:270-274`），基准/哈希必须统一固定步长/虚拟时钟或明确记录。
- **新增必测**：surface 六问/Q1–Q6 回归；`COPY2→写源→SAVE`；重复 `CGACT[TEXT]`/`SET=1`/9 次偏移/`'P'` 清整层；跨层多源字幕；`SIZE2` 后写源；`CG[FILE]`/`CGEND` 复用槽位不串图；组源复制/子组 alpha；缺资产保留旧表面；预取开关像素一致；`SAVE` 缩略图同 tick/历史屏幕/尺寸链；E-mote 外部表面命令时可见；`TASKINFO[SCRIPTPOS]`/V2 code offset/U16/U8/v555 `_PINT/_RINT` 存档；LET 跨类型写语义；翻译表热切换/失效；跨版本 opcode 重排；官方本地化版本与 backlog；IF 嵌套旧档污染；UTF-8/GBK/Big5/CP949/CP1252 文本。

### 8.3 现有测试/工具迁移清单

- `wgpu` tests/examples 中依赖 `SoftRenderer` 的文件（`tests/wgpu.rs`、`surfaces.rs`、`screen_surface.rs`、`plan_scaling.rs`、`examples/{wgpu_first_frame,wgpu_frame_walk,wgpu_text_probe}`）逐测试分类：行为/不变量/资源生命周期保留并改显式期望/静态快照；纯“和 soft 一样”的改固定像素 fixture/官方微场景期望或删除；新增 `YURIS_REQUIRE_GPU` 硬失败。
- soft 独有官方证据测试（`transition_alpha.rs` 参考帧 alpha 网格等）迁移为 tests-only reference/解析断言；soft 的 70 单测里纯运算/边界保留到 `yu-render-ref`，重复全帧测试删除；`yu-render-core` 的 `Surface`/`TextureStore`/`TextComposer`/PNG/`scale_region` 保留。
- `yu-engine`/`yu-cli`/host tests 中的 `Backend::Soft` 改 `render:false` 或迁 GPU；`capture_snapshot` 按新 `SurfaceReadback` 契约重写；`yu-cli bench` 改显式 wgpu 并拆三口径；`cases` 默认 backend 改 wgpu 后重建语义/像素 golden 并人工审阅。
- 迁移旧回放/池/前缀机制型测试（如 `repeated_frame_reuses_resident_surface`、`resident_surface_sequence_is_deterministic`、`snapshot_pins_target_surface_against_reuse`、`deferred_snapshot_materializes_when_read`、`live_target_replay_*` 等）到单表面版本/COW/hazard/冻结不变量测试；不要保留旧池命中率作为新模型验收。
- `tools/official_trace`、`yu-trace` 保留；文档 `backend-soft-review.md` 归档标注历史。

---

## 9. 性能基线与 v2 目标

### 9.1 三档目标（建议，需同机基线校准；**没有官方同场基线前不得对外宣称超越官方**，对比协议见 §13.6）

| 指标 | 桌面档（Apple Silicon/RTX 级 1080p/720p） | Android 中端档（A78/A715 级 1080p Vulkan） | 弱 ARM 掌机档（Cortex-A55/A57 级 720p） |
|---|---:|---:|---:|
| 稳态帧间隔 p50/p95/p99 | 16.7 / 17.5 / 20ms | 16.7 / 20 / 33ms | 16.7 / 20 / 33ms（最低 45fps p95≤22ms） |
| 帧 work p50/p95（不含冷加载） | ≤2.0 / ≤4.0ms | ≤10 / ≤16ms | ≤12 / ≤15ms |
| tick/render/host+draw p50 | tick≤1.5 / render≤1.5 / 其他≤1ms | tick≤5 / render≤5 / 其他≤3ms | tick≤9 / render≤4 / other≤2ms |
| VM 25k 命令稳态（idle） | ≤0.8ms（≤32ns/cmd） | ≤3ms（≤120ns/cmd） | ≤7ms（≤280ns/cmd） |
| VM 500k 命令突发 | ≤15ms（≤30ns/cmd） | ≤40ms（≤80ns/cmd） | ≤120ms（≤240ns/cmd）；与官方同场景 hitch 持平或更好 |
| 130 万启动突发 | ≤45ms | ≤120ms | ≤300ms |
| 冷启动到可交互标题 | ≤1.0s | ≤2.5s | ≤5.0s |
| 暖启动到标题 | ≤0.6s | ≤1.2s | ≤2.5s |
| 输入→画面更新 p95 | ≤17ms，逻辑帧差≤1 | ≤33ms，逻辑帧差≤1 | ≤50ms，逻辑帧差≤1（避免多等一帧） |
| 10 分钟长跑 | 无 >33ms 帧（资源/IO 冷启动除外），无 OOM/崩溃 | 95% 帧在预算内，无 OOM，热降频后 p50 劣化≤15% | 无 OOM，热降频后 p50 劣化≤20%；等待帧跳过像素一致 |

专项目标：存档页进入 burst p95 桌面≤20ms / Android≤40ms / 弱 ARM≤120ms；`SAVE` 缩略图端到端 p95 ≤8/16/40ms 且热路径不触发软回放；菜单首开 170 字形首烘 ≤5/10/20ms、二次 ≤1/2/4ms；2000–2500 placement 文本帧 `text_ms` ≤1.0/2.5/5.0ms；10M 像素立绘首现解码 ≤12/25/45ms、首帧 work ≤20/33/66ms；1080p60 影片音画差 ≤20ms 桌面/中端、迟到丢帧<0.5%、首 PCM≤200ms、中端≥55fps；未变帧跳过命中 ≥80% 且等待图标/文本不漏画（A55 掌机现状 84% 等待帧不变但 15.95% 仅 16×16 图标变化，必须完整 plan/state hash，稀疏像素指纹不可用）。
内存/体积建议：稳态/冷峰值 RSS 桌面≤450/600MB、Android≤350/450MB、弱 ARM≤250/320MB；峰值 VRAM ≤256/192/128MB；10 分钟漂移≤5/10/10%；稳态帧堆分配目标≤128 次/≤256KB（先测后收紧）；每命令 0 分配；桌面 exe 增长≤10%；arm64 APK≤32MiB、so≤26MiB；弱 ARM 可执行≤40MiB；分层默认资源预算（桌面资产 256–384MiB/预取128/文本 GPU128/图集32/池64；中端 128–192/64/64–96/16/32；弱 ARM 64–96/32–48/32–64/8–16/16–32）。

### 9.2 基准套件与测量方法（建议）

- **场景脚本**：`idle-title`(1800 帧)、`idle-dialogue`(1800)、`dialogue-advance`(600–1200，每 30/60 帧点击)、`fast-forward`(600)、`menu-config`(5 次进出、各 300+ 帧)、`save-page`(10 次进/存/读/返)、`warm-boot`(进程内 restart/读档回正文/关开进程分开)、`title`(600)、`text-heavy`(自动长文本/逐字揭幕 + v555 位图页)、`movie`(720p60 与 1080p60 各 60s，有/无音轨)、`emote`(模型装载+30s 动画/物理/多模型切换)、`transition-scene`(全屏 CG 淡入、立绘差分、COPY2/SIZE2)、`stress-resource`(10 分钟循环)。
- **固定测量**：`--release` 验收（迭代 `--profile fast` 不与 release 混比）；记录 commit/profile/OS/GPU 驱动/分辨率/刷新率/音效/日志开关；语义/VM/渲染分解用 `--fixed-step`、关声音或单独有声音版本；节拍/输入延迟用实时模式记录 interval/逻辑帧差；`--frame-stats`/`--spike-log`/`--tick-split` 只做相对归因；`--no-render` 只测 VM，不冒充产品帧率；每场景预热 30s 后测 3–10 分钟；冷/热启动、干净/旧 save-root 分开；至少 3 轮交替 A/B 取中位；输出 p50/p95/p99/max 与 >16.7/20/33/50ms 帧数占比，不只报平均 FPS。
- **CI 门槛**：每 PR 短跑 300 帧像素/事件/存档 hash 一致 + tick p50 同 runner 回归≤10%；夜间固定硬件三档场景 work p50 +10% 或 p95 +15% 失败、长帧率翻倍失败、启动 +20% 失败、RSS/VRAM +10% 失败、10 分钟内存单调增长失败；发布门全部场景+冷启动+稳定性+体积，APK/二进制增长>5% 审批；基准原始数据入 artifact 并绑定硬件/profile/参数。
- **旧优化命运**：`SimpleExpr/LValuePlan/IndexExpr/scalar_int` 被 IR 取代（复杂/动态回退保留）；`cmd_cache/decode_cache/param_plans/VaractPlan/label_cache/exec_slot/eval_scratch` 大部分由 IR 取代或仅慢路径保留；`pump_node`/`drain_effects` 重写为批处理；无条件 `command_hits`/`prof_calls`/`other_intercept_command` 移出稳态热路径；`GosubFrame` 大帧被紧凑调用帧/IR 取代；回放/前缀/`baked_*`/`image_prefixes`/`screen_snapshots`/text 层末合成/soft 被单表面取代；异步日志/固定节拍/零拷贝上屏/音频流式/影片 worker/并行资产预载保留并加分层预算；`--pump-cap` 仅诊断、禁止默认优化。

---

## 10. 阶段路线图、风险与决策清单

> 实施执行清单见启动任务书：`docs/tasks/v2-refactor-phase0-4-task-book.md`（Phase 0–4 一口气执行版，含硬性约束、取证门禁、自检/自省模板与 JIT/AOT/VM 打底检查表）。

### 10.1 推荐阶段（每阶段可独立交付/回滚）

| 阶段 | 内容 | 依赖 | 退出/验收 | 回滚 |
|---|---|---|---|---|
| **Phase 0 基线与治理** | 冻结 0.6.2 基线；多平台构建/测试记录；修 notices/license（yu-emote/Serica/FFmpeg）、统一版本、清真实路径泄漏、README 许可表述；固定 Rust/NDK/Gradle/FFmpeg 版本、Android `--locked`/wrapper；整理分支/worktree 与 `next` 5d665bb 去留；主人拍板 D1–D10；建立 `docs/tasks/v2-*.md` 路线图 | 无 | 基线 tag；4 平台构建/体积记录归档；notices diff 为零；`YURIS_REQUIRE_SAMPLES=1` 样本 runner 至少验证一次；CI 无样本门禁通过；**不做性能优化** | 文档/脚本/元数据可独立 revert |
| **Phase 1 结构与端口解耦** | `yu-engine` backend/movie/emote/export feature-gate；删 wgpu 正式 soft 依赖、host-desktop dev 反依赖；抽 `yu-host-mobile` + `Presenter` 端口 + present-blit；补 `save_fs/clock/asset_source/platform_svc` 端口；清 `std::fs`/`Instant`/env 调试开关（R1）；`yu-cli desktop` 显式 feature/headless slim；`host-wasm` 定位/真 wasm 缺口决策；补 CI 多平台 check/test | Phase 0 | 行为零变化：旧 golden/无样本测试逐字节不变；`cargo tree` 证明 headless 不链 winit/egui/cpal/不需要的 movie/emote；Windows/Linux/macOS/WASM/Android check 通过；包体≤基线+阈值 | 每项 feature/拆分独立，旧默认保持 |
| **Phase 2 大范围重构 I：表面模型 + 文本/字体接口** | 2a 按 §2.0 官方取证/§12 普查落实 `SurfaceCommand/SurfaceSink/SurfaceReadback`+`Mock`、`RenderService/SurfaceStore` 版本化 COW、删 `copy_log/image_log`/`baked_*`/`screen_snapshots`/`last_screen`/`TextDraw` 层末合成/外字降级；屏幕双缓冲/`SAVE` 读回迁 `SurfaceReadback`；`GfxCapture` 去 `SoftRenderer`；2b 文本命令序/R8 图集/图像字形 GPU/自动文本；2c 字体接口：`yu-font` 核心 + 独立后端 crate（`yu-font-freetype`，可选显式 `yu-font-swash`；无运行时 fallback）；2d E-mote 外部表面契约（若 E-mote 主线并行则先补 parity/许可） | Phase 1；§2.0 官方取证 + §12 普查（跨版本/微场景按 §14 补证） | 同输入旧/新事件、RenderReport（按新契约）、存档字节、像素与官方证据回归一致；无 `SoftRenderer` 生产链路/旧回放字段；**只验证正确性与架构，不做性能调优** | 新后端/字体 feature 可关；可切回旧 planner；不改存档格式 |
| **Phase 3 大范围重构 II：VM 结构** | 3a pump/批量执行接口 + 命令边界重构（语义等价，不做 ns/cmd 调优）；3b 类型化 VarSlot/紧凑统一 CallFrame/SysVarTable/翻译站点结构；3c 惰性 Plan IR v1（`FastOp`+`Slow`、命令边界/`SCRIPTPOS`/动态标签/翻译失效）；3d 超级指令/持久化缓存先留作结构接口，不在重构阶段调优 | Phase 1；正式合入等待 Phase 2 表面/文本语义稳定（issue #14 维护者顺序） | 每阶段命令边界/事件/像素/存档逐字节一致；`record_events`/trace 走解释器；翻译切换失效测试全绿；**不做性能验收/优化** | 每脚本/全局 IR feature off；异常回退旧解释器 |
| **Phase 4 重构收口：旧路径清理 + soft 瘦身** | 删除旧回放/前缀/烘焙/屏幕契约代码、`Backend::Soft` 默认与产品入口、`--reconcile`/双端互拍、CLI/Android/iOS/headless/cases 的 soft 默认、`GfxCapture` 软回放；**保留 `yu-render/soft` 模块作为非产品/测试参考（tests-only，不进产品依赖树），删除其大部分 CPU 模式代码/旧机制测试/examples**；更新 `cases` 显式 backend 与 golden 人工审阅 | Phase 2 + 3 语义等价 | 产品依赖树不含 soft CPU 模式；`cargo test`/无样本/GPU/样本 job 全绿；cases/golden 人工审核；soft 仅 tests-only 参考保留；**不做性能优化** | 保留 0.6.x 分支与旧 tag；重构 feature 回退 |
| **Phase 5 管线计划与平台（非性能）** | `PipelinePlan` schema + naga 离线校验 + `cache: Some` + Android 持久 cache；Switch 社区签收构建期 DKSH；Android 16KiB/许可/真机回归；iOS Metal/音频；真 wasm（按 D8/W1–W4 决策）；各平台架构验收 | Phase 2–4；最终 plan 等表面/文本 shader 集稳定后冻结 | 各平台构建/功能验收；Switch 无运行期 uam；文档与 `Cargo.toml` 一致；**性能数据只记录不作为调优验收** | 平台独立开关 |
| **Phase 6 性能优化（Post-Refactor；必须最后做）** | **仅在 Phase 2–5 完成、架构/语义门禁全绿后启动 §13 全部优化**：先补 GPU timestamp/RSS/VRAM/分配/启动/输入/热测量与官方同场基线，再按 §13.2 VM、§13.3 GPU/文本、§13.4 启动/资产/音频/帧节奏/存档/内存、§13.5 横向混项分阶段实施；每项独立开关/可回滚 | Phase 2–5 稳定；官方同场基线 | 语义/像素/存档/事件 100% 保持；按 §13.6 目标/官方对比门槛逐项验收；噪声内无收益停止；热降频后收益不成立回退 | 每项 feature/开关回退；重构前禁止实施优化 |
| **Phase 7 发布与长期治理** | 版本/许可证/发布包全平台；性能/稳定性长跑；文档最终审计；`PROGRESS.md` 追加成果/证据；分支归档 | Phase 0–6 | 发布门全绿；无 `Unimplemented` 终态（除主人批准过渡）；无真实路径/真名泄漏；文档无过期承诺 | legacy 分支维护窗口 |

### 10.2 关键依赖关系

```text
Phase 0 治理/许可/基线（不做性能优化）
  └─> Phase 1 端口/feature 解耦（行为零变化）
        ├─> Phase 2 大范围重构 I：表面模型 + 文本/字体接口
        │     └─> Phase 3 大范围重构 II：VM 结构/Plan IR（语义等价，不做调优）
        │           └─> Phase 4 重构收口：删旧路径/CPU 模式 + soft 瘦身（保留模块为 tests-only 参考）
        │                 └─> Phase 5 PipelinePlan/平台（非性能）
        │                       └─> Phase 6 性能优化（Post-Refactor；仅此阶段做 §13 优化）
        │                             └─> Phase 7 发布/长期治理
        └─> Phase 5 平台可部分与 Phase 2–4 并行（按端口/设备矩阵）
Phase 0/1 的许可、CI、文档治理持续可做
```

**主人 2026-12-20 顺序约束**：性能优化不得作为第一步/不得在重构前做（重构会取代大量旧优化对象）；先完成 Phase 2–4 的大范围重构与语义门禁，Phase 6 才进入性能优化。Phase 2/3 的工程验收只看正确性/像素/存档/事件/接口，不看 ns/cmd/ms 收益；重构阶段只允许为正确性/回归所需的最小观测（如测试计数/确定性校验），完整性能测量/官方基线 campaign 放 Phase 6。

**维护者已表态的顺序约束（必须尊重）**：当前优先 E-mote；之后文字/字体接口重构（#10 第一块）；#13 管线计划等渲染器稳定后“extract from settled renderer”；VM Plan IR 在渲染器迁移（单表面/命令时刻写）后进行，避免为旧模型写两遍 IR；E-mote 与 Switch 端口互不阻塞；Switch 端口不阻塞 #9 保持 open。

### 10.3 风险登记表

| 风险 | 等级 | 证据/触发 | 缓解 |
|---|---|---|---|
| 表面语义：误用旧计划/旧 DIV 的 `+0x21c=基图`、UV 别名、上一帧后缓冲假设 → 稀有单帧差异 | 高 | 0.495 静态已推翻/纠正多处；跨版本地址与微场景仍有待证项（§14） | 以 §2.0 官方取证 + 逐动作（新分配 vs 原地写）表实现；`MockSurfaceSink` 命令序/版本回归 + 参考 adapter 像素 + 官方微场景补证；禁止把旧计划假设直接编译 |
| 删除 CPU 产品模式/soft 默认破坏存档缩略图/headless/cases | 高 | `GfxCapture` 持 `SoftRenderer`；`EngineOptions::default=Soft`；cases 默认 soft | Phase 2 先迁移抓帧/测试/默认；Phase 4 删产品 CPU 模式；`yu-render/soft` 保留为 tests-only 参考（不进产品依赖树） |
| 立即写隐藏层 → GPU pass 爆炸/移动端发热 | 高 | 菜单 1400+ 层、几十万命令；A55 已 tick 28ms | 同 tick 命令合并、dead-write 安全省略、去每帧 screen copy；用 `<v555-1>`/A55 基准验证 |
| E-mote 外部表面与命令时语义冲突 | 中高 | 当前 `update_emote` 在 frame 后；emote 层跳过 COPY/滤镜 | 正式 ExternalSurface 端口/命令时刻物化契约；fill-in parity；默认 GPU，CPU 参考只测试 |
| VM IR 与存档 `SCRIPTPOS`/v555 双帧不一致 | 高 | `other::State::gosub_frames` 不进 `apply_scriptpos`；PC 是 code offset | 单 `ExecState`、紧凑统一 `CallFrame`、`ir_to_pc` 不进存档；专门 roundtrip/跨版本测试 |
| Let 跨类型写语义冲突 | 高 | `value.rs:10-19` vs `1041-1063`/`DIV-RT-077` | 官方 trace 取证前 guard/deopt；不贸然固定类型化存储 |
| 翻译/补丁使 IR/缓存 key 失效不全 | 中高 | `fill_cmd` 烘焙译文；`set_translation` 仅清 cmd_cache；版本/build 指纹多样 | 缓存 key 全维度 fingerprint；翻译站点或清 IR；篡改指纹测试 |
| 平台构建/许可治理失控（Serica/FFmpeg/FreeType） | 高 | notices 与子模块不符；FFmpeg 未入包；issue #2 口头许可 | Phase 0 立即修清单/打包；书面许可澄清；feature-gate E-mote；固定工具链 |
| 性能目标受不同机器/噪声污染 | 中高 | 历史基线日期/机器漂移；只有平均 FPS | 三口径 + 同机 A/B + p50/p95/p99 + 原始 artifact；参考机固定频率/清理后台 |
| Wgpu 移动 GPU shader 兼容 | 中 | PR #17 Mali Vulkan 崩溃 | shader 兼容矩阵 + Mali/Adreno/GLES 真机回归；naga 离线校验 |
| 样本缺失/CI 假绿 | 中高 | CI 不跑 GPU/样本；`ycg`/`png_libpng` 缺样本空跑；无 `YURIS_REQUIRE_GPU` | 受保护样本/GPU runner；统一硬 gate；SKIP 计数显式 |
| Bevy 等框架误引入导致平台/构建倒退 | 已消除 | 决策 D7：主人已排除 | 不再评估/不引入；保留薄栈（§5） |
| 文档/台账过期导致误判 | 中 | architecture.md/roadmap/todo 多条矛盾 | Phase 0/4 文档对账；新路线图独立 `docs/tasks/v2-*.md`，`PROGRESS.md` 只追加 |

### 10.4 尚未覆盖/需主人补充取证的点

1. 官方完整每帧命令数（v555 菜单/按钮/A55 样本）——用于把“对齐官方”而非“零突发”作为目标；当前只有第三方移植统计。
2. `SIZE/SIZE2` 各变体/`SAVE` 尺寸缩放/缩略图/跨 0.479/0.474/v555 地址重定位的官方逐像素微场景确认（§14.1；0.495 主结论已取证）。
3. Let 跨类型写入的官方语义（决定类型化存储形态）。
4. v555 `other::State::gosub_frames` 在 `TASK SCRIPTPOS`/旧档下的行为证据。
5. Android 16KiB 设备/E-mote/影片全格式真机矩阵；iOS Metal/音频会话。
6. Switch 社区移植的实际补丁/构建链签收文档（是否回流水上游端口 crate）。
7. `docs/architecture.md` §2.5 的旧 v2 提案哪些仍作为目标（旧“wasm 基线=soft”与“无 CPU 产品模式”冲突；需主人拍板真 wasm 走 wgpu-web 还是不再承诺 wasm 渲染）。
8. 是否允许/需要把游戏数据/官方截图放入受保护内部 artifact（公开仓库明确不入库）。
9. 版本号语义（v2.0.0 vs 继续 0.6.x）；是否保留 0.6.x 维护线并行。

---

## 11. 证据索引（主要文件/行号）

- 渲染/表面：`crates/yu-gfx/src/{state.rs:1600-2388,227-283,1305-1368,6292-6510,6707-7495}`、`crates/yu-gfx/src/{frame.rs:291-383,op.rs:190-231,441-497,pass.rs:16-23,text.rs:286-416}`、`crates/yu-render/wgpu/src/{surfaces.rs:1-207,plan.rs:306-1008,3192-3349,3917-4382,lib.rs:962-1187}`、`crates/yu-render/soft/src/{lib.rs:6-19,render.rs:245-405}`、`crates/yu-engine/src/{engine.rs:419-436,1333-1375,2475-2670,4536-4634,capture.rs:27-67,174-190,330-393}`
- 分歧/任务：`docs/divergences/DIV-GFX-{066,068,072,075,076,082,085,097,098,105}.md`、`docs/text-surface-seq.md`、`docs/tasks/task-surface-single-model-plan.md`、`docs/tasks/task-render-surface-resident.md`、`docs/architecture/backends.md`
- 字体/文本：`crates/yu-font/src/{raster.rs:93-239,source.rs:39-52,208-286,748-889,render.rs:120-200,323-481,cache.rs:17-139}`、`crates/yu-render/core/src/text.rs:759-812,1099-1210,1325-1657,1962-2420`、`docs/font-contract.md`、`docs/font-provenance.md`、`docs/patch-font-remap.md`、`docs/divergences/DIV-GFX-056-text-layout-metrics.md`、`DIV-FONT-012-host-font-selector.md`、`DIV-AND-001-android-system-fonts.md`、`crates/yu-engine/src/{translation.rs:115-380,807-835,patch.rs:184-220,1025-1120,sjis_remap.rs:1-66}`、`crates/yu-format/src/{codec/mod.rs:170-198,text.rs:210-520}`
- VM/内核：`crates/yu-rt/src/{task.rs:103-117,449-481,625-810,vm.rs:346-430,577-604,1846-1850,2410-2504,2630-2819,3293-3333,3415-3632,scriptpos.rs:19-40,134-161,expr.rs:64-168,246-374,626-839,value.rs:10-52,146-152,492-498,719-748,800-809,875-1103,control.rs:13-186,213-262,332-344,417-486,587-609,694-819,sysvar.rs:28-41,other/{mod.rs:119-132,gosub.rs:15-25,38,122-200,sysvar.rs:15-80,handlers/mod.rs:16-37,handlers/variables.rs:719-752}}`、`crates/yu-rt/src/vm/handlers/{mod.rs:295-607,variables.rs:15-125,1924-2151,file_io.rs:460,789-1067}`
- 平台/装配：`docs/architecture.md`、`docs/cross-platform.md`、`docs/architecture/optimization-2026-11-20.md`、`crates/yu-platform/{host-desktop,host-android,host-ios,host-wasm}/src/*`、`crates/yu-save/src/{state.rs,fs.rs,image_block.rs,profile.rs,host.rs}`、`crates/yu-sound/src/{lib,stream,decode,movie}.rs`、`crates/yu-emote-host/src/lib.rs`、`yu-emote/{README.md,Cargo.toml,NOTICE,crates/serica-sys/build.rs}`、`docs/emote-parity.md`、`docs/sound-ledger.md`
- 工程/发布：`Cargo.toml`、`.github/workflows/{ci,release}.yml`、`tools/android/{build.sh,build-ffmpeg.sh}`、`tools/ios/build.sh`、`tools/release/{release_notes.py,gen_third_party_notices.py}`、`THIRD-PARTY-NOTICES.md`、`docs/release.md`、`docs/logging-contract.md`、`docs/oracle.md`、`tools/official_trace/README.md`、`crates/yu-trace/{README.md,src/diff.rs,tests/real_sample.rs}`、`crates/yu-cli/src/{case.rs,bench.rs,run.rs,desktop.rs,serve.rs,dev.rs}`、`crates/yu-cli/README.md`、`crates/yu-gfx/tests/blend_table.rs`、`crates/yu-render/soft/tests/transition_alpha.rs`、`PROGRESS.md`（0.6.x 成果）、`docs/audit-2026-10-22.md`、`docs/tasks/roadmap-batches.md`、`docs/todo-*.md`
- 远端 issue/PR：`#1–#14`（尤其 `#14` 18 条评论、`#13`、`#12`、`#11`、`#10`、`#9`、`#8`、`#7`、`#5`、`#4`、`#2`）、PR `#15/#16/#17`

---

## 12. 帧回放语义全量普查与改动清单（修订 2）

### 12.1 根因与普查口径

- **【事实+取证】根因不是一堆孤立 bug，而是“命令时刻表面”缺失后长出的整套替代栈**：官方 `CG`/`CGACT`/`CGEND` 在处理器内同步操作 `layer+0x90` CPU 表面；当前 `yu-gfx` 命令处理器只更新元数据并记录 `copy_log`/`image_log`/`TextDraw`，`GfxState::frame()` 每帧重建 `CompositorFrame.passes`，wgpu 再做常驻表面 + 前缀回放，soft 全量重放，`GfxCapture` 做整帧回放。日志折叠、冻结字段、`baked_*`、屏幕契约、文本去重/外字降级、过渡反向推导全部是为了弥补这一缺口。
- **【事实】检索确认**：当前树没有名为 `FrameReplay` 的类型/函数；`HIDDEN` 不是 VM 命令（隐藏层由 `CG[...E=0]`/`Layer.visible`）；`ONMOUSE` 不是独立命令，而是 `CGINFO[ONMOUSE/ONMOUSE2/ONMOUSE3/COLOR]` 查询字段；v555 `TEXT` 是另一个同名命令（`TEXT[FILE,LET,CLEAR]`），别与自动文本 `TEXT` 混用。
- 下表的优先级：**P0 = 直接造成错误像素/查询/存档/命令序，必须随表面模型第一批替换**；**P1 = 旧回放模型的结构/生命周期，第一批后拆除**；**P2 = 遗留 DTO/诊断/文档/死代码清理**。

### 12.2 `yu-gfx` 回放语义清单

| 优先级 | 类别 | 旧字段 / 代码位置 | 当前行为 | 官方语义 / 证据 | v2 处置 | 风险 / 备注 |
|---|---|---|---|---|---|---|
| **P0** | 文本命令序 | `LayerTexts`/`TextDrawKey`/`clear_layer_texts`/`TextDraw.image`；`crates/yu-gfx/src/state.rs:231-287,6214-6290,7449-7493,7643-7687`、`text.rs:286-454` | 命令时刻仅登记 `TextDraw`，层末/绘制时合成；图像加工后按动作例外清文字；同层同参去重；外字链降级 `TextDraw.image` | 官方 `CGACT[TEXT]` 直接写目标 `+0x90`（`0x4056b8→0x406184/0x407cf0`）；文本与图像同表面同序；`'P'` 清整面；`SET` 1/9/3 次 | 文本进入有序 `SurfaceCommandKind::Text` 逐条执行；删去重/清文字例外/`TextDraw.image` 降级；外字走普通图像命令链 | 高：`TEXT→MERGE2/MEIDO/SIZE/RECTPAINT` 顺序错、重复文字被吞、滤镜不作用于文字 |
| **P0** | COPY/IMAGE 帧末重放 | `copy_log`/`image_log`、`CopyOp.{source_texture,dest_texture_before,blank_if_source_missing,texts,timing}`、`ImageOp.{source_texture,target_base,texts,texts_signature,resize_base,region_from_fixed}`、`ImageTargetBase`；`op.rs:188-231,426-569`、`state.rs:420-421,1655-2180,5395-5462,6902-6908,7945-8182` | 命令时刻只更新层属性并记 DTO；像素帧末由日志/冻结基面重放；目标仍存活时用最终活层、目标被删才用 `target_base`；`source2/source3`、组源未冻结；日志上限 16384 并裁剪/折叠 | 官方 `COPY/COPY2` 分配独立新目标面并复制源 `+0x90`（`0x42f809`/`0x43c8d4`）；`MERGE/MERGE2`/`TRANSITION`/`RECTPAINT` 原地写目标 `+0x90`；`CGEND` 不撤销已复制像素；`SWAP` 不交换 `+0x90` | 以命令时刻 `SurfaceCommand` + `SurfaceStore` 版本为权威；`COPY/COPY2` 独立目标版本；`MERGE/TRANSITION/RECTPAINT` 输出等价原地混合结果；删除 `target_base` 活层启发式、源冻结字段、日志折叠/重放 | 极高：旧图/闪白/消失/同 tick 复用错；当前大量 DIV-GFX 修复均为此栈补丁 |
| **P0** | `ONMOUSE/COLOR` 采样 | `query_onmouse`/`sample_beneath`；`state.rs:3030-3063,3074-3337`；`yu-render/core/src/texture.rs:939-958`；`engine.rs:4242-4275` | 只采样 `layer.texture` 原始资产（Snapshot 且有 `snapshot_files` 时直采资产源）；忽略图像加工/文字/帧内合成/组/遮罩/混合；`StoreSampler` 只支持 Asset/Movie/SolidBlack1x1，快照/离屏常返回 Unsupported；不可见层用 `(z,seq)` 逐层近似；pointer 只在 `begin_logical_frame` 推送 | 官方查询读当前层/表面像素（`0x43de01/0x43dec8/0x43df7f`，`COLOR 0x43ddc0`）；`DIV-GFX-106` 的 `BT.MASK` 依赖下层合成可见 | 查询路由到命令时刻表面版本像素 oracle（可缓存小区域）；无能力时显式 `Unimplemented`；pointer 同 tick 有效；删除原始资产+逐层近似作为语义 | 高：按钮命中/hover/颜色判断整块错误；派生快照 ONMOUSE 可能 `-1` |
| **P0** | 屏幕快照/契约 | `screen_snapshots`/`ScreenSnapshot`/`capture_screen_snapshot`/`screen_contract_key`/`last_screen_key`/`last_screen_capture`；`state.rs:525-551,2376-2386,2548-2750`；`frame.rs:353-383` | 主窗口 COPY 才捕获层表/passes/text；契约哈希等于 `last_screen_key` 时返回 `None` 不保存；`frame()` 末尾写 `last_screen_key`/`pending_*`（非纯投影）；`GfxCapture::replay_snapshot` 调 `state.frame()` 可能污染后续 `COPY2` 判断；`movie_only_frame` 提前返回不更新 key；哈希漏 `TextDraw.codec`、`ImageOp.target_base/resize_base/texts`、`CopyOp.dest_texture_before/texts_signature`、`Layer.emote/movie/display_rect` 等 | `COPY2 :/W0/` 读根层 W0 的 CPU 合成画布 `+0x90`（更新阶段由 `0x408b1d` 合成，脚本期自然为上次更新结果）；`SAVE[ID]` 读目标层 `+0x90`；官方无 `ScreenSnapshot` 重放/后缓冲读取 | 删除 `screen_contract_key` 短路与整帧快照重放；根层 W0 作为普通层纳入 `SurfaceStore` 并保留命令时刻版本；`SAVE` 直接读目标层版本/显式冻结快照；`frame()` 必须变纯投影，不得写状态 | 高：历史缩略图取到当前存档 UI、旧 CGS 闪当前场景、同帧两次截屏相同/错误 |
| **P0** | 自动文本应用相位 | `TextSurface`/`apply_text_frame`/`text_layout_now`；`state.rs:1297-1367,2482-2515`；`engine.rs:2357-2367,2448-2473` | `Engine` 在 VM tick 后、`frame()` 前才应用 `TextFrame.steps`；`'P'` 只清 `text_surface.glyphs` + `text_draws`，不清层基图/图像加工；`text_layout_now` 只按 `text_surface.rev` 缓存并 clone 全 glyph 向量 | 官方 `FUN_00404914` 在调度帧内逐字写 `TEXT[ID]` 层表面；`'P'` 对整层 `zero_fill`；`TEXT[CLEAR]` 只清 pending 缓冲（`DIV-GFX-075`） | 自动文本 step 进入命令时刻表面写入序列；`'P'` 清整层表面；布局缓存键加入 `FONT` 样式/字体源代次/codec/tunnel/层 epoch；返回 `Arc<TextLayoutFrame>` 避免 clone | 高：同 tick `COPY2/CGINFO/SAVE` 看到旧文本；`'P'` 背景残留 |
| **P1** | `SIZE/SIZE2` 逻辑别名 | `ImageOp.sx/sy`、`region_from_fixed`、`LayerKind::Image.size`、`capture.rs::intended_size`/CPU `scale_region`；`state.rs:5054-5113,7401-7427`、`plan.rs:1767-1805`、`soft/render.rs:605-699`、`capture.rs:474-497,618-646` | 命令时刻只改逻辑尺寸/UV 采样视图，零像素；soft 无区域复用源纹理；`SAVE` 时再 CPU 缩放；`region_from_fixed` 用最终目标位置修正源区域 | 官方 `0x43772c` 是 CPU 重采样执行体：分配/复用目标缓冲、重采样写像素、更新 `+0x78/+0x7c`；同层同尺寸复用分支仍写重采样结果。**不是 UV 别名/StretchRect** | 实现真实重采样到新版本（GPU pass 也可）；`CGINFO[SX/SY]/COPY/ONMOUSE/SAVE/TRIM/RESIZE` 全部消费重采样后表面；内部采样视图仅作等价优化且需全消费对拍 | 中高：尺寸/像素/缩略图/命中区域差 1px 或重采样不同 |
| **P1** | `TRIM` 尺寸未回写 | `ImageAction::Trim`、`changes_extent()`；`op.rs:385-388`；`state.rs` 无矩形回写 | 只记录/裁像素，不更新 `+0x78/+0x7c`；全透明保守保留原尺寸；`changes_extent` 无消费者 | 官方 `0x43c539` 按 alpha bbox 裁切，必要时新面/复用并回写尺寸；全透明 `SET=15` 可 0×0/最小面（`task-02` 取证） | 补 TRIM 命令时刻 bbox 回写与全透明语义；未实现前显式挂号，禁止静默按旧尺寸 | 中：一旦出现非零 TRIM，`CGINFO/ONMOUSE/后续绘制` 尺寸错 |
| **P1** | 过渡反向推导 | `TransitionDraw.to_base/mask_transform`；`transition.rs:57-96`；`state.rs:8594-8769` | `frame()` 时倒序扫 `image_log` 猜配对基图，对 `tid` 的 REVERSE/镜像做奇偶归约；忽略其它加工/时间序 | 官方 `0x43bad0/0x43bca0` 直接读写各层 `+0x90`；显示型 `T/TID/TA` 绘制路径待重新取证（旧 `+0x21c=基图` 说法与 0.495 冲突） | 删除日志推导；过渡输入直接引用命令/绘制时刻各层版本与显式参数；mask 采样语义按官方重新取证后定案 | 中高：配对 mask 方向/反色/多步加工错误；旧文档证据需更正 |
| **P1** | 烘焙/前缀/日志维护 | `baked_images`/`pending_baked`/`baked_copies`/`pending_copies`/`image_prefixes`/`commit_baked`、`drop_ops_for`/`prune_copy_log`/`supersede_image_op`/`supersede_full_paint`/`compact_baked_image_log`；`state.rs:570-596,1489-1498,1614-1619,1840-1902,2006-2123,2390-2438,2440-2474,7945-8182,8843-9361`；`frame.rs:330` | 后端成功 ack 后跳过旧图像/复制重放；`image_prefixes` 驱动 wgpu 前缀续写；日志可裁剪/折叠，超 16384 丢最旧一半并清烘焙；`frame()` 写候选表 | 官方无日志/前缀/烘焙；动作在命令内一次完成，像素留在 `+0x90`；唯一显式副本是 COPY/SAVE | 删除公共 `baked_*`/`image_prefixes`/日志折叠作为语义；渲染器如保留增量缓存必须私有且以版本/epoch 为键；删 `compact_baked_image_log`/`MAX_OP_LOG` 语义裁剪；`drop_ops_for` 至少先加 `no_image_ops` 提前返回（性能） | 中：长会话/临界 CGEND 丢历史、闪帧；`compact_baked_image_log` 历史已复现立绘消失回归 |
| **P1** | `SAVE` 捕获链/回放 | `GfxCapture::{chain_snapshot,screen_frame_for,frozen_screen_pixels,replay_snapshot,capture}`；`crates/yu-engine/src/capture.rs:27-67,163-356,359-503`；软 `compose_frozen_screen` | 缺失镜像时按链裁剪→上一屏→整帧 `SoftRenderer` 回放；同 tick/历史屏幕缺快照时可能读 `last_screen`/当前状态；历史约 0.3–1.5s/次；`replay_snapshot` 调用当前 `state.frame()`（非命令时刻状态） | `SAVE[ID]` 命令内读目标层 `+0x90`（`0x44db7c`）；历史屏幕需先有 `COPY2 :/W0/` 物化到独立层；`LOAD[ID]` 反序列化重建层 | `GfxCapture` 去 `SoftRenderer`/独立 `TextureStore`，改 `SurfaceReadback`：按版本/`SurfaceKey` 读取命令时刻像素；同 tick `COPY2→SAVE` 走 COW 版本；历史屏幕读根 W0 旧版本/先前 COPY2 副本；删除整帧软回放作为常规路径 | 中高：缩略图黑/旧 UI、存档长尾；删除 soft 产品路径首要阻塞之一 |
| **P1** | `LOAD[ID]` 生命周期 | `set_layer_asset`/`restore_layer`；`state.rs:1100-1152`、`file_io.rs:1171-1267`、`capture.rs:505-541` | 只改 texture/kind/display_rect/fill/alpha/visible，不清 `text_draws`/`text_surface`/`image_log`/`copy_log`/`baked_*`/`glyph_chains`/`layer_tail` | 官方 `LOAD[ID]` 经 `0x4477c0` 重建 layer 表面与尺寸；旧派生数据随新层/表面失效 | 统一 `reset_layer_surface`（等价 `CG[FILE]`/`CGEND` 生命周期）按 epoch 清所有派生文本/加工/日志/缓存后再装入 | 中高：读档后旧文字/旧滤镜叠在新图上 |
| **P1** | 缺源复制启发式 | `blank_if_source_missing`、`copy_target_is_clear`；`op.rs:214-217`、`state.rs:5297-5380,5475-5500` | 仅整图 COPY2 且目标最近全透明 RECTPAINT3 且无后续写入时把缺源冻结成空；其它缺源失败重试；`DIV-GFX-098` 承认“缺源读到无像素”是推断 | 官方 `0x42f809` 入口源 `+0x90==0` 直接返回、不损坏目标；其余缺源细节 `Unverified` | 保留“源空不覆写目标”为硬语义；`blank_if_source_missing` 降级为显式兼容规则并挂账，不扩散；缺源行为补官方微场景/样本 | 中：可能把异常缺源误当透明、遮住后续真实源 |
| **P1** | 文本去重/上限 | `LayerTexts.seen`、`TextDrawKey`、`MAX_TEXT_DRAWS_PER_LAYER=16_384`；`state.rs:231-287`、`text.rs:399-454` | 同层同参重复 `CGACT[TEXT]` 丢弃；超上限丢最旧；按同集合每帧重发假设做等价优化 | 官方 `CGACT[TEXT]` 非幂等（`DRAWMODE=1` 重复合成可加深）；无文本绘制列表；`0x4056b8` 下令内反复写 | 删跨帧去重与固定上限作为语义；文本命令逐条真实执行；若需兼容优化必须逐命令等价并保留重复加深对拍 | 中：重复字/阴影被吞、长文本截断 |
| **P2** | 遗留文本 DTO | `TextPending`/`current_text`/`CompositorFrame.text: Vec<TextRun>`/`text_state()`；`state.rs:394-397,655-665,1384-1414,1503-1512`、`frame.rs:331-332`、`json.rs:587-669` | 仅诊断/探针镜像；`VmEvent::Text` 无 flags，Engine 手动模式清空；soft `RenderState` 把 `flags=None` 计入 `skipped_text` | 官方文本像素在层表面；`DIV-GFX-057` 已删屏幕覆盖层 | 移出渲染 DTO（或独立诊断 API）；修正 `skipped_text` 统计；不再把 `TextRun` 当文本像素来源 | 低：诊断噪声/误报 |
| **P2** | 契约哈希遗漏 / 编解码 | `hash_text_draw` 漏 `TextDraw.codec`；`hash_image_op` 漏 `texts/target_base/resize_base`；`hash_copy_op` 漏 `dest_texture_before/texts_signature`；`hash_layer` 漏 `emote/movie/display_rect/extra`；`set_text_codec` 不清所有相关缓存风险；`state.rs:9829-10194,1287-1295` | 基于 `DefaultHasher` 的屏幕契约/缓存键可能碰撞/漏字段；切换显示 codec 时旧布局/文本缓存可能未失效 | 官方无契约哈希；以实际像素/版本为准 | 删除 `screen_contract_key`（改用真实表面版本/内容身份）；所有保留的缓存键纳入 codec/字体源代次/布局/epoch；补切换 codec 回归 | 中：缓存误命中导致文本/画面静止或错语言 |
| **P2** | JSON `TextImage.cell` 缺失 | `TextImage` 有 `cell`（`text.rs:322-328`），`json.rs:749-762` 不输出 | 调试/回放 JSON 丢失字形页子矩形，无法区分同页不同字形 | 官方/渲染语义中 cell 是字形身份（`DIV-GFX-076 §7.2`） | 若保留 JSON 兼容层则补 `cell` 字段并更新 golden；若 v2 新 schema 直接包含 | 低：工具诊断不完整 |
| **P2** | 双 FONT 状态 | VM `TextFontState`（`yu-rt/src/text.rs:147-178,793-830`、`vm/handlers/text.rs:36-52`）与 gfx `TextStyle`/8 样式槽（`text.rs:23-117`）；`apply_text_frame` 忽略 `TextFrame.font` | 两套默认值不同（VM gradation=0/bno=1；gfx gradation=1/slot 0）；`BNO` 语义分裂；逐字字体/行内字体变化未完全建模 | 官方 `FONT` 写层 `+0x20..+0x34` 并有 8 样式槽；`DIV-GFX-075 §6.5` 承认逐字身份未建模 | 以官方 `FONT`/`FUN_00404914` 统一状态所有权，补逐字字体/颜色/槽切换证据；短期在 `TextFrame` 同步字体身份并记录默认值差异 | 中：自动文本与 `CGACT[TEXT]` 字体/颜色/加粗不一致 |
| **P2** | 死字段/残骸 | `CopyTiming::CommandCurrent`（`op.rs:177-186`、`json.rs:498-503`）；`Op::Mask` 永不发射（`op.rs:22-24`、`state.rs:8647-8651`）；`CopyId` 注释称仅本帧但实际跨帧快照持有；`gfx-verification-ledger B3` 字段错读 | 无信息量/死路径/文档冲突 | 官方无 timing 字段；MID 为层 mask 尺寸/alpha 语义（仍待完全取证） | 删除 `CopyTiming` 及 JSON 字段（更新 golden）、删除 `Op::Mask` 或实现真正 mask；`CopyId` 改 `SurfaceHandle`/epoch 或更新注释 | 低：代码噪声/golden 负担 |
| **P2** | 快照元数据继承缺口 | `cgact_copy` 的 `display_rect` 分支不写 `snapshot_files`（`state.rs:5764-5776`）；`query_onmouse` 只查直接 `snapshot_files`（`3106-3115`）；`snapshot_sources` 尺寸链 `1019-1052` | 派生快照（快照的裁剪/全幅复制）可能丢源资产键，`CGINFO[MFILE]`/ONMOUSE 无法回源采样 | 官方复制表面/矩形语义（`0x42f809`/`0x43c8d4`）；`DIV-GFX-087/089` 要求派生尺寸链 | 元数据随 surface/epoch 继承（源文件、区域、原点、源链、显示尺寸）；补派生快照 `MFILE/ONMOUSE` 回归 | 中：按钮/缩略图派生快照查询异常 |
| **P2** | 文档/实现漂移 | `state.rs:1595-1600` 说 `frame()` 不做整帧缓存，但 `DIV-GFX-072 §4.2` 说批次缓存整帧；多处 DIV 仍把内核 trace/旧补丁当官方证据 | 交接易误导；需要按 0.495 取证统一改写 | 见 §2.0/§12.5 | 统一以官方二进制/微场景证据标注；内核 trace 标明“内核自身”，不是官方 | 低：维护误判 |

**必须保留/等价保留的元数据（删除回放字段时不能连带丢掉）**
- `Layer` 字段：`id/z/alpha/blend/visible/emote/kind/texture/transform/mask/transition/clip/tex/alpha_aware/movie/extra/status`、`display_rect`（对应官方 `+0x78/+0x7c` 的显示/命中矩形，`CGINFO[SX/SY]`/`ONMOUSE`/`COPY` 区域/`RESIZE` 基数依赖）、`Layer.fill`（`FILE=""` 直接绘制黑 vs 像素运算透明双口径，见 `DIV-GFX-085`；像素实际 1×1 归一化见 §2.0）。
- 快照元数据：`snapshot_sizes/origins/files/sources/regions`（`CGINFO[MFILE/SX/SY]`、`ONMOUSE` 坐标换算、历史快照尺寸链、`SAVE` 捕获）；须改为随 `SurfaceVersion/epoch` 携带并补派生继承。
- `WindowState` 全部字段、`MovieState/MovieOverlay/MovieInfo/movie_metas`、`emote` 标志/`emote_assets`/`external_rev`/`PsbProbe`、`asset_sizes`/`font_families`/`font_meta`。
- `TextStyle`/8 样式槽/`FONT` 字段与 `FONTINFO`；`TextLayoutFrame`/`TextDraw`/`TextImage` 数据内容（作为 renderer/字体输入保留数据，替换调度与去重语义）。
- 端口：`GraphicsHost`（`GfxHost::apply_domain/query/capture_layer/restore_layer`）、`LayerCapture`、`PsbProbe`、`Vm::emit` 的同步查询语义（`CGINFO/FONTINFO/WINDOWINFO/YMVINFO` 等仍须命令时刻返回正确值）。

### 12.3 `yu-render` / `yu-engine` / soft / 工具侧普查

| 优先级 | 旧对象/位置 | 现状 | v2 处置 |
|---|---|---|---|
| **P0** | `LayerSurfaces`/`LayerState`（`base/applied/retry_prefix/content/text_rev/text_sig/raw_hash/raw/last_frame`）、`Contents`/`bases`、`base_token/sync_base`、`prepare_image_suffix/truncate_applied/force_materialize/invalidate_external`（`wgpu/src/surfaces.rs:1-31,70-190,364-569,807-858`；`plan.rs`） | 常驻 GPU 纹理 + 逐帧前缀核对/后缀回放/文本基面；`SIZE2` 别名使 `Rc` 常≥2、原地复用未命中/VRAM 峰值的来源 | 替换为 `SurfaceStore` 版本化 COW 表面：版本键替代 `base_token/applied/raw`；删除 `base_token/sync_base/applied/retry_prefix/raw/text_rev/text_sig`；旧版本按引用生命周期回收/池复用 |
| **P0** | `plan.rs` 全帧回放/规划：`MergePatches`/`dead_full_writes`/`apply_image` 签名+前缀/`apply_text`/`screen_snapshot_content`/`compose_group_content`/`backbuffer_content`/`content_cpu`/`trim_bounds`（4537 行） | 每帧按 passes 重建计划；文本在所有 Texture/Image/Copy 后统一处理；屏幕快照 clone 整层表/文本重放；组源/后缓冲重绘 | 拆为 `RenderService`：`command_exec`（命令时刻有序录制）/`present`（仅可见层/组/过渡/遮罩）/`readback`；删除屏幕快照重放/组回放/后缓冲回退/层末文本；保留像素公式 shader（`quad/composite/merge/lerp/transition/transform/resample/paint/scale/text_glyph`）作为纯实现 |
| **P0** | `text_gpu.rs`：`GlyphAtlasKey{width,height,pixels:u64}` 像素 FNV、按层 `Entry` 缓存/目标复用、单个 `@workgroup_size(64)` workgroup 逐 draw + `workgroupBarrier`、每次 build 整层 `copy_base` + 全字形重画（`text_gpu.rs:54-77,95-132,802-985`；`shaders/text_glyph.wgsl:34-39`） | 文本修订全量重绘 O(N²)；图集 RGBA8 32MB；64-bit 像素哈希无碰撞复核且每次 build 重算；目标复用存在旧版本/快照被后续文本改写的风险 | 命令时刻文本命令写新 draft 版本；R8 coverage 图集 + 强身份键（source/face/char/params）；微信封图集批量 draw/按 tile 并行保序（或 frame-ordered compute），不再整层 copy/reuse；保留逐位整数混合 |
| **P0** | `lib.rs`：`capture_screen_surface()` 每帧全屏 `copy_texture_to_texture`（720p≈3.7MB、1080p≈8.3MB/帧）、`screen_surface` 单纹理、`prev.clone()` 整屏 CPU 克隆/`force_opaque` 全像素扫描、`read_now` 同步读回、`WgpuSnapshotSource`、`ExternalTextures` 散点（`wgpu/src/lib.rs:255-336,962-1200,1631-1843`） | 每帧额外整屏 GPU copy；streaming 仍可能 CPU 整屏 clone/scans；非 streaming 每帧同步 readback；`:/W0/`/SAVE/历史屏依赖旧 `last_screen`/GPU 快照表 | 屏幕目标双缓冲/版本轮换，上一帧成为 `:/W0/` 版本；删除逐帧 copy；仅显式 `SurfaceReadback`（SAVE/首次像素查询/截图）flush+读回；版本缓存；外部表面注册为带 epoch 的 GPU view，命令消费前物化/采样 |
| **P0** | `GfxCapture`/`Engine::Renderer`：`SoftRenderer` 字段/`replay_snapshot`/`compose_frozen_screen`、`GfxCapture` 独立 `TextureStore`、`StoreSampler` 无帧预算、`Backend::Soft` 默认、CLI/Android/iOS 默认、`cases` 缺省 soft、wgpu 测试/示例大量 `SoftRenderer` 期望 | soft 同时是产品/测试/捕获/默认路径；同一资产最多 3–4 份解码（主 store/sampler/capture/reconcile）；存档/ONMOUSE 首用重复解码；删 soft 会断这些路径 | Phase 2 先迁 `GfxCapture`→`SurfaceReadback`、`frame_has_drawable_output`→gfx/engine、测试固定像素/解析期望、`cases` 显式 backend；Phase 4 删除 CPU 产品模式/`reconcile`/`GfxCapture` soft 字段并瘦身 soft（保留 tests-only 参考）；统一 `AssetStore` 共享缓存；CI `cargo tree` 守卫产品不链 soft CPU 模式 |
| **P1** | `TargetSet`：`snapshots/snapshot_contents/snapshot_surfaces/deferred/composites/ensure_composite`；`SnapshotDedupKey`（`textures.rs:491-529,536-550,886-915,982-1013`） | 有些是已死路径（`set_snapshot_content` 无生产者、`ensure_composite` 无生产调用）；快照延迟物化与旧 `CopyId` 深度绑定；`snapshot_defer` 默认关且历史导致立绘消失 | 删除死表；保留目标池/`SurfaceStore` 版本管理；快照就是 `SurfaceVersionId`；不再用 `CopyId` 注册表/延迟物化；`snapshot_defer` 不默认开启；`save` 都读版本 |
| **P1** | `RenderPhases`/`SurfaceStats` 大量旧字段（`snap_us/copy_text_us/image_paint_us/image_pixel_us/image_composite_us/image_*_ops/memo_*` 永远 0；`reused_layers/materialized/cpu_fallbacks` 等）与错误命名（`layer_composites` 实填 surface_passes） | 指标失真/噪声，无法验证 v2 收益；`--frame-stats` 缺 GPU timestamp/RSS/VRAM/分配 | 删除永不赋值/伪指标；重新定义 `CommandReport`/`PresentationReport`/`ReadbackReport`/`SurfaceStoreStats`（见 §13.1），兼容期可旧字段别名映射，并加 GPU timestamp 等 |
| **P1** | `TextComposer` 缓存与图像字形：`compose_cache/base_cache`（BTreeMap<LayerId> remove+insert、314MB 预算）、`Draws` 前缀、`paint_image` CPU 路径、`has_image_glyph` 强制整层 CPU 合成（`core/src/text.rs:148-260,1962-2470,1538-1657`；`plan.rs:4035-4050`） | 文本层按层 key 重入/克隆；符号块/外字整层 CPU 合成+上传；R8 化后仍可用覆盖缓存；首次新字形上传尖峰 | `TextComposer` 去 `LayerId` 键/修订协议（改版本输入）；R8 coverage 图集 + GPU 图像字形；保留纯 CPU 合成仅作为 tests/fallback；缓存键加入 source generation/参数，淘汰改堆/强身份 |
| **P2** | `soft` 自身 48+70 测试/10 examples 与 wgpu 99 测试中的 soft 期望；旧机制测试（`resident_surface_sequence...`、`reused_copy_surface...`、`deferred_snapshot_materializes...` 等） | 大多数验证旧前缀/池/别名语义；部分官方证据测试混在 soft tests（如 `transition_alpha` 40 格参考帧、`DIV-GFX-085` blank） | 官方证据测试迁 tests-only `yu-render-ref`/显式像素断言；行为/不变量测试改版本/COW/hazard；纯“和 soft 一样”的删除或替换；旧机制验收不可作为 v2 指标 |

### 12.5 文档/DIV/测试处置要点（按普查结果）

- **必须保留的官方证据测试**：`yu-gfx/tests/blend_table.rs`；`soft/tests/transition_alpha.rs`（官方 `j2-micro-trans8` 40 格 alpha 参考帧，≤2/255）；`soft/tests/render.rs` 中 `FILE=""`/透明度、`RECTPAINT`、`MID`、外字链等像素回归；`yu-format/tests/yssd_roundtrip.rs`；`yu-rt/tests/golden.rs`；`yu-trace/tests/{golden,roundtrip,diff,event_trace,fault}.rs`；`yu-gfx/tests/display_list_golden.rs` + `eris_first_screen.rs`；`yu-gfx/tests/info_query.rs`（ONMOUSE）；`yu-engine/tests/capture_snapshot.rs`（6 条 SAVE/tick/历史屏幕断言）；`yu-gfx/tests/parity_fixes.rs`；`wgpu/tests/wgsl_check.rs`；`yu-cli/tests/logging_guards.rs`；`yu-render/core/tests/{png_libpng_parity,ycg_corpus}.rs`。迁移后端期望但**不得删除证据断言**。
- **测试改写类别**：
  - `soft/src` 删除产品但官方证据迁 `tests-only`；`wgpu/tests/{wgpu,surfaces,screen_surface,plan_scaling}.rs` 中 `SoftRenderer` 对照改固定像素 fixture/显式期望/参考公式；`test names` 里旧机制前缀/池/延迟物化/别名验收改为版本化 COW/hazard/冻结不变量。
  - `yu-gfx/tests/{frame_cost,group,layer_order,transition,ymv_movie,text_pipeline}` 中 `PassTarget::Texture`/`Op::Copy/Image`/`screen_snapshots`/`baked_copies`/`text_draws`/`lower_glyph_chain` 断言改 `SurfaceCommand`/版本/呈现结果断言；`yu-engine/tests`、`yu-cli/{case,bench}`、`cases/*.json` 默认 backend 显式化（当前全部缺省=soft）并重生成人工审核；`--reconcile`/`compare_reports` 删除或 dev-only。
  - 保留 `tools/official_trace`、`yu-trace`、`docs/oracle.md` 方法论：它们是离线官方采集/事件回放，不是渲染帧回放；`--reconcile`/soft↔wgpu 双端互拍才删除。
- **DIV/文档更正**：`DIV-GFX-066` 标旧模型历史并新建 `PresentationFrame` 契约；`068/072/075/076/082/097/098/105` reopen/标历史实现；`046/051/063/084/085/051/088` 按 §2.0 更正锚点和 `+0x21c/+0x61c` 误读；`DIV-GFX-090` 重号拆成两份（ONMOUSE 篇重编号）、`DIV-GFX-058` 补建或合并引用；`gfx-verification-ledger B3` 撤销（`+0x90` CPU 表面、`+0x21c..` tile 纹理、`+0x61c` E-mote 对象）；`fidelity-ledger-j EVID-J-08`/`render-parity.md` 的“主组直接 D3D 画 kind0/组 RT”按官方空层 CPU 合成修正；`docs/architecture.md`（13 crate/旧 v2 提案/device feature）、`docs/architecture/backends.md`、CLI help/`README`、`docs/font-contract.md`、`docs/sound-ledger.md`、`yu-emote/README.md`、`roadmap-batches.md`、`todo-*.md` 同步清理。

### 12.6 新增/迁移回归用例（至少覆盖）

1. 同层重复 `CGACT[TEXT](DRAWMODE=1)` 两次 vs 一次（应重复合成加深）；`SET=0/1/11` 的 1/9/3 次行为；`TEXT→MERGE2/MEIDO/SIZE/RECTPAINT3 SET=0`。
2. 文本源含自动文本/隐藏缓冲文本的 `COPY2`：快照必须含命令时刻文字；命令后写文本不进入旧快照。
3. `COPY2`/`MERGE` 的 `ID2/ID3`（TRANSITION2）在命令后被 `CG[FILE]`/`CGEND` 替换/删除：仍用命令时刻源。
4. `SIZE2→COPY2→CGINFO[SX/SY]→ONMOUSE→SAVE/TRIM/RESIZE` 全链路尺寸/像素；`SIZE2` 后写源。
5. 组源 `COPY2` 后立刻改子层属性/删子层：副本保持命令时刻组状态；隐藏组/隐藏层 `+0x90` 仍可被读取。
6. `ONMOUSE/COLOR` 在 `RECTPAINT`/`MERGE`/`TEXT`/`COPY2` 之后查询；派生快照（裁剪/全幅复制）查询；同 tick `MOUSE[X/Y]` 查询。
7. `COPY2 :/W0/` 更新阶段前后/首帧（W0 初始全零 alpha=0）；同帧两次截屏（隐藏 UI 前后）像素不同；切换 UI 后 `SAVE[ID]` 仍取旧游戏画面。
8. `LOAD[ID]` 覆盖已有 `CGACT[TEXT]`/图像加工/快照层：旧文字/旧滤镜/旧日志全部清除；读档后同 tick COPY/查询正常。
9. `SWAP/SWAP2` 后按新旧 ID 查询 `CGINFO`/像素/属性；`CGEND` 后另一层已复制像素保持；`CG[FILE]` 失败/非法参数保留旧表面（按取证确认后固化）。
10. `SIZE/SIZE2/3...` 各变体精确缩放公式/边界；`TRIM` 非零 `SET`/全透明 0×0/bbox 回写；`RECTPAINT` 有/无 `ID2` 目标分支。
11. 0.495/0.474/0.555 跨版本重定位的 `FUN_0042f809`/`0x43772c`/`0x44db7c` 等行为（按 build 指纹门控）；v555 `TEXT[FILE]`、E-mote kind2、YMV/Movie 外部表面命令时刻可见性。
12. 旧模型性能/报告路径消失后：`surface_passes/created/reused/retired/live/VRAM`、`readback_bytes`、`capture_ms`、文本 `text_ms/text_cpu_fallback` 的等价比对与新指标一致性。

---

## 13. 具体性能优化计划（Phase 6 / Post-Refactor；重构期间不做）

> **主人 2026-12-20 决定：性能优化不能作为第一步，重构期间不做优化。** 本章全部条目录留作 **大范围重构完成后的 Phase 6** 执行清单；Phase 2–4（表面/文本/字体/VM 重构与旧代码删除、soft 瘦身）期间若提前按本章优化旧代码，会随重构被删，属于无效工作。重构阶段只做语义/结构正确性及必要的最小观测埋点（测试用计数/确定性校验），完整性能优化/官方基线 campaign 后置。下面表格中标到“Phase 1/2”等字样是旧版工作估算参考，实际执行统一定为 **Phase 6 内按 R0→R1→R2→R3→R4 子阶段**。

### 13.1 原则、口径与必须补的测量

- **【事实】桌面稳态已 60Hz（60.0fps 量级），剩余机会是突发/尾部/启动/首用/音频/输入/发热/显存**，不是“平均 FPS 翻倍”；60Hz/脚本 `FPS[SET]` 封顶时稳态最多打平官方。
- **【事实】没有官方同场性能基线**（尤其官方每帧命令数、官方 tick/GPU 时间、官方启动/存档耗时）；issue #14 维护者明确官方在某些场景同样卡顿，但未量化。以下所有“超过官方”均为**待实验验证的目标**，不是当前事实。
- **【重构优先】** 所有优化必须等 Phase 2–4 的大范围重构完成、语义/像素/存档/事件门禁全绿后再做；重构期若需观测，只保留正确性/确定性验证所需的最小埋点，不作为优化验收/调优。
- **【Phase 6 开始前必须新增测量】**：GPU timestamp query（DX12/Vulkan/Metal；GLES 回退 CPU encode 计时）、进程 RSS/PSS、VRAM/GPU 分配峰值、feature-gated 计数分配器、启动分阶段打点（process start→window→boot→renderer/device→shader+pipeline prewarm→text_gpu probe→font warm→first present→title interactive）、输入硬件时间戳→present/光子、vblank 相位/FrameTimeline、10 分钟温度/功耗/降频。三口径分开：**VM-only（`render:false`）** / **wgpu-no-present** / **e2e-present**；旧 `--frame-stats`/`--profile-*`/`--vm-profile` 只作相对归因，带采样开销的数字不用于验收。
- 语义/像素/存档字节/`SCRIPTPOS`/事件/diag 硬门禁优先于一切性能；任何优化必须默认开关/可回退，例外/失败显式诊断。`--pump-cap` 永不作为默认性能手段；不并行化 VM 脚本顺序/状态写入；不改 `.yssd` 字节兼容性/脚本可见同步语义。

### 13.2 VM 具体优化（详见子报告；目标：超越官方命令吞吐）

**成本拆解【推断】**：`IFEND` 处理器本体仅 pop + `base_a`（`control.rs:332-343`）却实测 18ns，`LOOPEND` 21ns，反推**调度/取指/分派/计数等固定成本约 10–15ns/cmd**；`LET` 69ns / `IF` 92ns 的主体在 lvalue/表达式/变量读写的装箱与间接调用。仅 pump 批处理只能省 5–9ns/cmd，**必须叠数据布局 + Plan IR**。

| ID | 优化项 | 证据/位置 | 预计收益【推断/待测】 | 风险/约束 |
|---|---|---|---|---|
| **P0-1** | `TaskExecutor` 批量 `step_batch` 内层泵循环：同任务连续 Continue 不逐命令经过 vtable/effects drain/`exec_slot` take-write；只在 Yield/TextYield/Finish/Exit/Effect/Slow/Error 返回 | `task.rs:625-810`、`vm.rs:3415-3495` | 固定成本 6–11ns/cmd（批处理命令）；全流 5–9ns/cmd；v555 tick 8–15% | 中：必须保持命令边界/事件/`TASKINFO`/`SCRIPTPOS`；`record_events=true` 强制旧路径 |
| **P0-2** | fast 子集白名单批处理（`LET/IF/ELSE/IFEND/LOOP/LOOPEND/INT/FLT/STR/GO/GOSUB/RETURN/Noop`），任何 Slow 前先恢复 `ExecState`/`task.pc`/`cur_*`/diag 再调旧 handler | 同 P0-1 | 同上；批断裂次数≈Slow 数而非总命令 | 中：v555 双帧、`RETURNCODE`/`TASK`/`WAIT` 边界 |
| **P0-3** | 一次取/放 `ExecState`（局部 `&mut ExecState` batch），退出/转 Slow 前写回 `exec_slot` 并同步 `task.pc/script_id` | `vm.rs:3429-3443`、`task.rs:661-663` | 1–3ns/cmd | 中：`exec_of(current)`/`TASKINFO` 可见性 |
| **P0-4** | 生产/参考路径分流：`record_events=false→fast_path`；trace/prof/debug/`record_events=true→参考解释器`；`prof_calls` 仅 profiler 开时递增；`command_hits` 可配置/批累计 | `vm.rs:278,3285-3295,3578-3580`、`engine.rs:428`、`desktop.rs:222` | 1–3ns/cmd；消除不可预测分支 | 低：诊断模式必须逐字节一致 |
| **P0-5** | `drain_effects` 空队列快速路径（先判空，不 `mem::take` 空 Vec）；`drain_other_read_diags` 用计数/标志门控 | `vm.rs:3493-3495,3598`、`other/mod.rs:119-132` | 旧路径 1–3ns/cmd；batch 中 0 | 低：非空 effect/diag 顺序不变，batch 边界统一 drain |
| **P0-6** | v555 命令名拦截折叠为启动期 `HandlerKind`/FastOp 变体（`V555Gosub/V555Return/V555TextFile/V555TextInfoInert`），删 `other_intercept_command` 每命令字符串 match | `vm.rs:603`、`other/handlers/mod.rs:16-37` | v555 +1–3ns/cmd（430k tick ≈0.4–1.3ms） | 低：仍用 `SemanticProfile::is_v555` 门控 |
| **P0-7** | `PRODUCT`/`PARAM_SLOT_TRACE` 等 verbose 诊断门控：`Vm::verbose_enabled` 决定是否 `format!`/`report`；`CGEND` 幂等 verbose、`TEXT/PRODUCT` 行日志默认不构造 | `other/handlers/product.rs:102-116,274-336`、`variables.rs:418-427`、`vm.rs:2514-2525` | v555 启动期 PRODUCT/文本节省数 ms–数十 ms（待测）；不改变稳态 ns/cmd | 低–中：verbose/trace/golden 开启时逐字一致 |
| **P1-1** | 类型化 `VarSlot`：`VarData::{Int(Vec<i64>),Float(Vec<f64>),Str(Vec<...>)}` + FastOp 的 ty/rank/dims guard；失配整条 deopt 回旧 `write/coerce_to` | `value.rs:10-19,492-498,1041-1063`、`DIV-RT-077` | LET/INT 主体 20–40ns；数组内存约 1/3 | 高：`value.rs` 文档“写时改类型标签” vs 实际 `coerce_to` 冲突；**必须先官方 trace 钉死**，未定前只做带 guard 保守版 |
| **P1-2** | 直接 `read_int/write_int/read_float/...` accessor，避免 `Value` 构造/clone；`read_scalar_int` 泛型内联化 | `value.rs:800-809,1041-1103`、`vm.rs:3372-3396` | 每次变量读写 3–8ns；LET/IF 合计 5–15ns | 中：越界/负下标/未声明/类型错误诊断逐字一致 |
| **P1-3** | `eval_lvalue_plan` 去 `SmallVec<[Value;4]>→[i64;4]` 中间层；仅可证明 int 下标走快路径 | `expr.rs:626-660` | 2–5ns/LET（数组更多） | 低–中：错误优先级（下标的表达式错误/类型错误） |
| **P1-4** | `eval_simple_int -> Option<i64>` 直通（Const/Var/VarOpConst/ConstOpVar/VarOpVar），不构造 `Value`；`Evaluator`/`VarAccess` 特化内联 | `expr.rs:136-168,587-661` | IF/条件 2–6ns；全流 1–4ns | 低：f64/字符串/类型错误回退；注意整数口味向零截断 |
| **P1-5** | `ExprProgram` 小型寄存器/栈 IR（LoadInt/LoadArrayInt/Add/Sub/Mul/BitCmp/Cmp/ToBool/GuardType）；不支持操作码/字符串/浮点/动态窗口整条 `Fallback` 旧 `Evaluator` | `expr.rs:663-839`、`vm.rs:2970-3001` | LET/IF 主体再降 10–25ns；IF 目标 28–38ns | 中–高：整条命令 deopt、无部分写入；f64/错误/越界全量差分 |
| **P1-6** | `GOSUB/RETURN` 紧凑统一 `CallFrame`：只存实际 args/ret（内联 SmallVec/稀疏槽），未传读 0/空串/0.0，合并共享 + v555 `other::gosub_frames` 为单一按 `SemanticProfile` 解释的布局 | `vm.rs:346-369`、`other/gosub.rs:13-25,38,118-210` | v555 GOSUB 258→80–130ns；RETURN 100–320→30–80ns；27k 对/tick 省 4–9ms；每次清零 2–3KB→几十–几百 B；单帧内存写量估省 50–100MB（待测） | 高：`_PFLG/_RFLG`、未传默认值、嵌套/递归、`RefIntParamMode::SlotId`、v555 `SCRIPTPOS/存档` 是否包含帧待证 |
| **P1-7** | 静态 `GOSUB/GO` 目标编译期解析 + 已加载脚本 dense 标志；动态标签 1-entry inline cache；`label_from_window`/`jump_to`/`ensure_script` 快速路径 | `control.rs:718-819`、`vm.rs:3275-3283` | 10–25ns/跳转；27k 对/tick 免 label/BTreeMap 扫描 ≈0.5–1.5ms | 中：跨脚本未加载、V2 code offset、空标签语义（GOSUB fatal / GO no-op） |
| **P1-8** | GOSUB 参数翻译站点预标记 `has_call_translation`；无译文站点跳过 `translate_call_arg`/`FxHashMap`；有译文站点缓存 | `control.rs:30-35`、`other/gosub.rs:73-78`、`translation.rs:265-283` | 每参数 5–15ns；无译文游戏整条跳过 | 低：`set_translation` 必须清站点缓存（当前只清 `cmd_cache`，`vm.rs:1846-1850`） |
| **P1-9** | `SysVarTable/SysOp` 启动绑定：按名字数组 `sys_ops[id]`；`_LC` 直接读 `st.loops.last()`；`_PINT/_RINT` 直接读统一帧；v555 `other_sysvar_get` 前置按名覆盖；`gosub_frames` 查找移到真正用帧的分支（Z1-02） | `sysvar.rs:28-41`、`other/sysvar.rs:15-80` | `_LC/_PINT/_RINT` 每次 10–30→2–5ns；v555 tick 0.2–1.5ms | 中：跨版本 ABI/自定义 build 按指纹建表；未实现 sysvar 仍慢/诊断 |
| **P1-10** | 按钮类系统变量写侧按 id→`ButtonOp` 映射，去掉 `trim_start_matches`/`to_string`/按名线性查表 | `variables.rs:58-76`、`input.rs:814-817` | 每次写 100–300→10–30ns；若 10k/tick 则 1–3ms（待测） | 中：全部按钮族/错误文案不变 |
| **P1-11** | 翻译站点缓存：`WORD` 无译文快路径/`Rc<[u8]>` 共享 payload；`literals_for`/`TEXT[FILE]` scenario key 缓存；语言切换/表变按 generation 失效并清 IR | `translation.rs:190-283`、`text.rs:324-356`、`other/handlers/text.rs:176-257` | 对话/文本 1–5µs/行；大 TEXT 启动数 ms–数十 ms | 中：必须包含翻译表/补丁/codec 指纹；切换即时生效 |
| **P1-12** | v555 `VARINFO/TEXT/PRODUCT/CGINFO/CGEND` 站点参数计划（ParamRole/InfoPlan；零分配 scratch；事件关闭时 Graphics/Window 直接 `apply_domain`，跳过只为事件的 LET 读取；`SJISCODE` 直接读 SET 槽/不重扫窗口；`PRODUCT` 消耗式 token/字符串数组批量写） | `variables.rs:459-768`、`other/handlers/{text,product}.rs`、`media_info.rs:563-723`、`handlers/mod.rs:468-536,690-750` | `CGINFO` 5.9µs→2–3µs、`CGEND` 3.07→1.5–2µs（菜单帧 1360/1401 次合计 4–8ms）；PRODUCT/TEXT 启动 5–20ms；`VARINFO` 50–300→20–60ns | 中–高：逐参数名/槽/错误/诊断副作用；`record_events` on/off 事件逐字一致 |
| **P1-13** | 可选持久化 IR 缓存：schema/compiler/script fingerprint + yscm/ysv/yslb/SemanticProfile/codec/data_loose（若烘译文含翻译表 hash）；不含存档容器版本；host `CacheIo`，原子写/校验/LRU/损坏回退 | `vm.rs:2614-2627`、`1846-1850` | 只省编译/启动耗时，不省稳态执行；冷/热启动 `ensure_script` compile_ms 下降 | 中：每维指纹篡改必 miss；wasm 禁用；分发内容隐私/许可 |
| **P2** | 可选 AOT/JIT：AOT 仅固定内容/移植端口（Switch/主机/每游戏可选），保留 Plan IR/解释器 fallback、存档 PC 侧表、翻译/补丁重编译；运行时 JIT 不作默认 | issue #14 评论：AOT 相对优化解释器约 5–11% | Plan→AOT 约 1.4–3.7ns/cmd @28–34ns；只对固定端口 | 高：W^X/iOS/Android/Switch 限制、PC 映射/调试/代码缓存；无实测收益不做 |

**超级指令候选**（保留原命令边界/`ir_to_pc`/`SCRIPTPOS`；`record_events/prof/debug` 时关闭）：
- `IF(false)→跳过相邻 IFEND`（净栈零变化；命中每次省 IFEND 18ns + push/pop 约 20–25ns；命中率待 profile）；`LOOPEND` 直接计数/分支（21→8–12ns）；标量常量/变量 `LET` 超级指令（69→20–30ns）；`IF` 简单整数比较融合（92→28–38ns）；
- 无译文 `GOSUB/RETURN` 快路径 + 静态目标；`CGINFO`/`CGEND` 站点计划；`PRODUCT[COM=22]` 词法批量写。所有收益与命中率要先用 `--profile-commands`/编译期站点统计测得，禁止凭 `IF/IFEND` 计数硬推。

**VM baseline→target（同机待标定；均为【推断/待测】）**

| 指标 | 当前（issue #14 评论/审计） | Pump batch | 数据布局/站点计划 | Plan IR v1 | 备注 |
|---|---:|---:|---:|---:|---|
| ERIS 1.3M boot burst | 88.9ms / 68ns | 76–82ms / 58–63ns | 65–78ms / 50–60ns | **36–52ms / 28–40ns** | 目标 28–35ns 需实测；Pump 单做不够 |
| ERIS 123k transition | 16.8ms / 137ns | 14–16ms | 11–15ms | **6–10ms** | 含较多 Slow/宿主 |
| v555 430k tick | 50–93ms（audit 86.9ms） | 42–82ms | 32–65ms | **15–25ms** | 冲刺≤15ms 依赖 gfx/Slow 同步下降 |
| LET / IF / LOOPEND / IFEND | 69 / 92 / 21 / 18ns | ~60–64 / 82–87 / 18–20 / 15–17 | ~40–50 / 55–70 / 14–18 / 12–15 | **20–30 / 28–38 / 8–12 / 5–8ns** | 标量整数；字符串/动态回退另计 |
| v555 GOSUB / RETURN | 258 / 100–320ns | ~200–240 / 80–250 | **80–130 / 30–80ns** | **60–100 / 30–60ns** | 紧凑帧后 |
| A55 掌机/A55 tick | 28.0ms（含 render 4.61/other 2.11，命令数未知） | 24–27ms（估） | 18–24ms（估） | **12–18ms（VM 目标）** | 需真机复测；不能直接换算整帧 |

### 13.3 GPU / 渲染具体优化

| ID | 优化项 | 现状/证据 | 预计收益【推断/待测】 | 风险/验收 |
|---|---|---|---|---|
| **R-A1** | 单当前表面 + 版本化 COW + `SurfaceCommand` 命令时执行；删帧末回放/前缀/烘焙 | `state.rs:1600-2388`、`plan.rs:306-1255`、`surfaces.rs:1-31`；官方 `0x42f809` 命令时写 | 删投影/前缀扫描/日志 clone；菜单/存档帧省 0.5–1.5ms（估）；普通帧 0.1–0.5ms；VRAM 峰值/重复分配下降；减少整层 clone | 高/高：六问已取证但要逐动作回归；隐藏层大量命令需 pass 合并/dead-write 安全省略；目标 `surface_passes/created` 不升 |
| **R-A2** | 屏幕目标双缓冲/版本轮换，删每帧 `capture_screen_surface` | `wgpu/src/lib.rs:1034-1037,1631-1704`；720p 3.7MB / 1080p 8.3MB 每帧 GPU copy | 省 3.7–8.3MB/帧 GPU copy + 读写带宽；桌面 0.05–0.3ms/帧、移动 0.5–2ms/帧（估） | 中/中：`COPY2 :/W0/` 取旧根层版本/同帧两次截屏正确；`SAVE`/present 回归 |
| **R-A3** | `SAVE[ID]`/缩略图命令时刻版本直读 GPU（裁剪/缩放后读回），版本缓存；删 `GfxCapture` soft 回放 | `capture.rs:27-67,174-356,389-495`；旧回放 0.3–1.5s/次 | 消除 0.3–1.5s 长尾；常规 1–8ms/次，重复同版本 0 | 高/中高：同 tick `COPY2→SAVE`、历史屏幕、`.sd` 字节/像素一致 |
| **R-A4** | 删 `screen_snapshots` 整帧重放/`screen_contract_key` 全量哈希；W0 根组纳入版本/呈现缓存 | `state.rs:2548-2750`、`plan.rs:3192-3349` | 省每次 CGTSS 重建 passes/层表/哈希，菜单/存档 0.5–4ms（估） | 中/中：同帧两次截屏、CGS 栈/淡出、存档 UI 前后像素 |
| **R-A5** | 表面池/retire 与版本引用：无读者才回池，按尺寸池扩展/收缩，回收等 fence | `surfaces.rs:192-207,595-731`、`plan.rs:875-890` | 降低分配/VRAM 峰值与驱动 churn；稳态过渡 created≈0 | 中/中：池复用不能清/残留；`SIZE` 采样视图需物化时 COW |
| **R-A6** | 单一 `AssetStore` 共享（主渲染/抓帧/StoreSampler）；StoreSampler 加帧边界预算 | `engine.rs:4247-4275,4536-4554`、`capture.rs:27-67` | 同资产重复解码 2–4→1 次；每张 38MiB 大图省 76–114MiB 缓存/重复峰值 | 低–中/低：共享缓存生命周期/活跃保护；ONMOUSE/SAVE 像素一致 |
| **R-B1** | pass/LoadOp/StoreOp：全屏写用 `LoadOp::Clear`/不读旧 tile；整面覆盖合并；清除空 clear pass | `passes.rs:1337-1362`、`lib.rs:1340-1533` | 菜单重帧数百 pass 省 0.2–2ms CPU+GPU（估）；移动 TBDR 带宽/功耗下降 | 中/中：仅对证明全屏覆盖目标，不可误清部分写；像素/报告回归 |
| **R-B2** | 过渡/合成 uniform/bind group 复用（ring/dynamic offset），不每 op 新建 buffer/bind | `passes.rs:456-488`、`pipelines.rs:1021-1060` | 过渡链 CPU 降 0.05–0.3ms，移动端绑定抖动下降（估） | 低–中/低：uniform 生命周期到 submit 后、字段键完整 |
| **R-B3** | 组离屏 RT 内容缓存/版本失效（组子树未变不重绘/不清屏）；保留组 alpha/子父规则 | `plan.rs:757-806`、`passes.rs:518-1088` | 大 UI/菜单/隐藏组减少重绘 0.5–3ms 重帧（估） | 中–高/中：组 alpha/源 COPY/过渡；按版本精确失效 |
| **R-B4** | bind/状态/资源缓存索引优化：轻量 map、帧末剪枝 BTreeSet→向量/索引 | `lib.rs:1048-1064`、`pipelines.rs:1805-1821` | 小–中 0.05–0.3ms；长会话抖动下降 | 低/低：保持跳过 set_pipeline/bind 等价 |
| **R-B5** | 条件 instancing/顶点合批（仅非重叠、保 `(z,seq)`/混合序；先测 GPU timestamp 再投入） | `passes.rs:1366-1475`、`lib.rs:1539-1614` | 若 draw/状态切换成瓶颈可省 0.2–1ms 移动端；桌面收益小 | 高不确定性/高：重叠 blend 顺序/驱动 instancing 语义；先测量 |
| **R-B6** | `PipelinePlan` + 全变体枚举 + `PipelineCache` 持久化（`cache: Some`）；Android Vulkan cache、Switch 构建期 DKSH；plan hash 缓存键 | `pipelines.rs:162-275,812,871,931,...`、`text_gpu.rs:739-746`；issue #13 | 消除/前移首用 shader 编译尖峰；Android 二次启动省大部分管线编译；Switch 无运行期 uam（估/待测） | 中–高/中：schema/驱动/目标指纹；损坏回退；等渲染/文本 shader 集稳定后冻结 plan |
| **R-B7** | 移动 shader 兼容：`transition.wgsl` 拆分 texture 参数辅助函数（issue PR #17）、GLES text_storage 探针/能力矩阵；不默认改变像素 | `shaders/transition.wgsl:63-68`、`device.rs:104-121,188-200`、`text_gpu.rs:416-460` | 避免 Mali Vulkan 编译器崩溃；减少 GLES CPU 文本回退 25–30ms 尖峰（若命中） | 低/低（语义不变）；真机驱动矩阵必须回归 |
| **R-C1** | 文本命令时刻写表面（`SurfaceCommandKind::Text`）；删层末 `apply_text`/`clear_layer_texts`/去重；`SET`/`'P'` 逐条执行 | `plan.rs:724-755,3917-4384`、`state.rs:6292-6330,7643-7687` | 去掉文本尾处理/整层重烤；文本变化帧省 1–3ms 级（估）；命令序天然正确 | 高/高：必须先完成 R-A1 与文本语义回归；外字链/隐藏缓冲 |
| **R-C2** | GPU 文本并行化保序：tile 分桶/每 tile workgroup（或按字形/非重叠区域并行），保留 draw 序/整数 over；不再单 workgroup 串行 barrier | `text_glyph.wgsl:34-39`、`text_gpu.rs:802-985` | 当前 365 字形/949 draws≈0.9ms；目标 0.3–0.6ms，长文本数倍（估）；关键在 2000 placements 帧 | 中–高/高：重叠字形顺序/tile 边界/GLES 兼容；逐像素整数公式 parity |
| **R-C3** | R8 coverage 图集 + 强身份键（`source_id,face_index,char,raster params`）+ 着色/渐变/阴影分层；图集键不做裸像素 FNV | `text_gpu.rs:54-77,124-132,95-122,334-347`；现有 RGBA8 1024²/32MB | 图集显存/上传约 1/4（32→8MB 级）；去逐 build 全像素哈希；文本帧降 0.5–2ms（估） | 中–高/中：颜色/渐变/描边/阴影/旋转/AA 必须逐像素；source generation 失效 |
| **R-C4** | 图像字形/外字页 GPU 化：页纹理 + cell UV + 整数 `MEIDO` tint + over/replace，不再整层 CPU 合成上传 | `plan.rs:4035-4050`、`core/src/text.rs:1538-1657`；v555/0.500 字页 | 消除 25–30ms 级 CPU 合成/读回；v555 正文逐字变化文本帧目标 <1–3ms（估） | 高/高：cell 坐标/tint 截断/半透明/缺资产；`<v555-kuro>` 未识别链先取证 |
| **R-C5** | 自动文本布局 GPU/增量：`TextLayoutFrame` `Arc` 化、按前缀增量、`FONT` 样式/字体源/codec/epoch 进入缓存键；布局票 → GPU glyph draw | `state.rs:2482-2515`、`text.rs:1962-2332`；自动文本 CPU 首帧约 10ms | 自动文本首帧/换行/逐字从整层 CPU 合成转 GPU 增量；文本变化帧省 1–3ms（估） | 中–高/中：`_TEXT_FLAG`/行高/起点/可见字数前缀/`PageClear`；golden |
| **R-C6** | 文本表面增量写：同基面同前缀仅追加新字形，不整层 `copy_base`；CPU fallback 限脏区、非整层读回 | `text_gpu.rs:946-970`、`plan.rs:4284-4336`；800×600 100 字当前约 190MB GPU 拷贝（O(N²)） | 逐字对话大文本帧省数 ms；CPU fallback 路径收窄；`text_cpu_readbacks=0` 目标 | 中/中：只允许严格前缀追加；样式/基面/换页/`'P'` 全量重烘 |
| **R-D1** | 过渡固定管线整数 shader 特化/参数 uniform 复用；端点/同源短路保留；不引入浮点近似 | `lerp.wgsl`、`transition.wgsl`、`merge.wgsl`、`composite.wgsl`；`plan.rs:1835-2012` | 全屏过渡已 GPU；继续降状态切换/uniform 创建/带宽 0.1–1ms 级（估）；保持逐位整数 | 低–中/低：逐位公式；`SET=255`/同源短路不能改语义 |
| **R-D2** | 大滤镜/扩散/模糊 compute/专用 pass（先测 GPU 成本后做）；不做半分辨率/近似 | `plan.rs:2380-2521`、`transform.wgsl`、`layer.rs:1198` | 长帧滤镜（如 BLUR/DIFFUSION）降 30–70%（估，需 GPU timestamp）；无滤镜 0 | 中/高：整数/查表算法 parity、移动 compute 兼容 |
| **R-D3** | 阴影/描边保持烘进字形位图（避免额外 RT）；`BLUR6` alpha mask 可分离/缓存；不新增每帧阴影 pass | `text_gpu.rs:25-33`、`layer.rs:1198` | 防文本阴影成本膨胀；省 0.2–1ms（估） | 低/低：BLUR6 mask 语义 |
| **R-D4** | 同目标/同依赖连续命令合并、独立目标批处理；**禁止**重叠层按纹理排序 | `plan.rs:2696-2735`、`lib.rs:1449-1489` | 减少 pass/状态切换 0.1–1ms 重帧（估） | 中/高：需 hazard/依赖图，保命令序 |
| **R-E1** | 异步读回/缩略图专用：present 不逐帧 readback；SAVE 按目标尺寸 GPU 裁剪/缩放后异步 map，`(key,version,size)` 缓存；headless 精确同步路径保留 | `readback.rs:229-410`、`capture.rs:240-355`、`wgpu/lib.rs:1085-1181` | 消除每帧同步读回；SAVE p95 目标 8/16/40ms（桌面/中端/弱 ARM） | 中/中：命令时刻语义不得变帧末；缓冲回收等 fence |
| **R-E2** | 资产预取/上传流水：持久 decode 池、场景/章节边界/已知大图声明前瞻、staging ring、预算分层；命令时刻未命中同步兜底 | `core/src/texture.rs:377-401,1554-1657`、`tuning.rs:112-125`、`DIV-GFX-067` | 4×17.85MB 并行解码 57.5→21–24ms（已测）；首现大图 19–36ms decode 可隐藏/摊薄；首现 work 目标 20/33/66ms | 中–高/中：预取不得发布半成品/改变缺失时序；移动端线程/内存预算 |
| **R-E3** | 分层显存/内存预算（桌面/中端/弱 ARM）：主 store/采样/抓帧共享；TextUploads 上限；Surface/目标按 profile；fence 后回收；RSS/PSS/VRAM 观测 | `tuning.rs:112-125`、`surfaces.rs:193-207`、`textures.rs:552-560`、`text_gpu.rs:412-414` | 防止长会话 OOM/热降频/越玩越慢；目标 RSS/VRAM 见 §9.1 | 中–高/中：预算过紧重解码抖动；不能回收活跃版本 |
| **R-E4** | 移动呈现/带宽：保持 `Rgba8Unorm`/关闭 sRGB 语义；Android 零拷贝 presenter 常驻；present mode/Choreographer 与线程优先级/ADPF（见 13.4 F 项）；不做半分辨率降质 | `pipelines.rs:32-35`、`host-android/src/present.rs:1-10,245-277`、`host-android/src/lib.rs:2003-2020` | 降每帧读回/拷贝/功耗/热降频；A55 掌机 render 4.61ms 目标进一步降（待测） | 中/中：不能改像素/刷新语义；多厂商驱动矩阵 |
| **R-E5** | GPU timestamp/资源计数/分配计数/启动打点/三口径基准 | 当前 `RenderPhases` 仅 CPU encode 计时；无 GPU 时间/RSS/分配 | 0ms 直接收益，但为所有收益证明与回归门禁的前置 | 低–中/低：设备支持检测；不能侵入默认热路径 |

### 13.4 启动 / 资产 / 字体 / 音频 / 影片 / 帧节奏 / 存档 / 内存优化

| ID | 优化项 | 现状/证据 | 预计收益【推断/待测】 | 风险/验收 |
|---|---|---|---|---|
| **S1** | 启动关键路径/顺序：先创建窗口（显示最小画面/黑底）再后台完成 boot/GPU/font 初始化，就绪后交接 `Presenter` | `Engine::new` 全完成后才 `resumed()` 建窗（`desktop.rs:287,320`、`host-desktop/lib.rs:2706-2790`）；旧窗口前 boot 98.9ms+renderer 570.3ms（含 text_warm 143.9ms） | 首像素感知提前约 **0.5–1.0s**（推断）；交互总耗时需与首脚本重叠才降 | 高/高：winit 生命周期/GPU 上下文跨线程/失败弹窗；不能改变脚本时序；像素最终一致 |
| **S2** | 启动期延迟/后台化：`warm_text`（fontdb 枚举）后台化与 wgpu init 重叠；`FONTINFO` 全量目录延迟到首次查询；egui 调试字体仅面板可见时加载 | `engine.rs:1460-1501`、`host-desktop/lib.rs:931-944,1042-1044`；tick 后仍建全目录 | 从关键路径移出 **约 140–200ms**（字体枚举+egui 字体读取），目录若启动脚本未查再省 5–50ms | 中/中：`FONTINFO`/字体选择器/补丁字体（初始化前强制注入）时序不能变；测试开关 |
| **S3** | 单次 exe 扫描/缓存：图标、MATH3D 1.28、`SJISCODE`/save profile 指纹合并一次读取，按 `(path,mtime,size)` 缓存 | `identity.rs:207-237`、`math3d_scale.rs:19-50`、`engine.rs:4779-4830` | 冷启动 10–80ms（推断，大 exe 更明显）；暖缓存近 0 | 低–中/低：exe 被替换失效；版本判定逐项一致 |
| **S4** | 共享 `YpfIndex`/`YpfSource` 与单一 `AssetStore`：`Project` 缓存索引/只读句柄（`pread`/mmap 可选）；`StoreSampler`/`GfxCapture` 延迟到首次 ONMOUSE/SAVE 才建或直接共享主 store；压缩条目前缀只 inflate 所需头部 | 启动多次 `open_source`/mount（`engine.rs:4320,4539-4566`）、`ypf.rs:770,1162-1190,1816-1935`；`StoreSampler` 无预算 | boot 省 10–40ms 索引解析+内存；缺资产/CGINFO 重复压缩前缀探测（历史 275µs/次）下降；避免 3–4 份缓存 | 中/中：`DataSource` 非 Send/生命周期/Overlay 失效；Strict/Loose hash 语义不变 |
| **S5** | 补丁/翻译启动扫描缓存：auto 编码探测/隧道/脚本扫描一次复用；`translate.json` 编译结果可选磁盘缓存（键含 json hash/profile/表指纹） | `patch.rs:1343-1356,559-610,780-830`、`translation.rs:203,637-700` | 补丁/大翻译工程启动省几十–数百 ms（待测）；原版路径接近 0 | 中/中：补丁/翻译切换失效，不能读旧译文 |
| **S6** | 文本/字体首用预热：启动后空闲/后台分批预热默认字体常见字形（ASCII/数字/假名/菜单实际字），首批 1–2ms/帧，上限 LRU；`GlyphCache` 4096/8MP | 首菜单 170 字形首烘 10.445ms（`PROGRESS.md:13726-13734`）；`warm_text` 不预烘 | 首开菜单 `text_ms` 10.4→2–5ms；二次已命中 | 低–中/中：不阻塞首帧/内存；全字体预热无界禁止 |
| **S7** | 字体后端/缓存结构：`yu-font` core + 独立 `yu-font-freetype`/可选 `yu-font-swash`；R8 coverage 图集 + 强键 + `GlyphImage` 哈希缓存；R8 atlas 替代 RGBA | 见 §3.2/§3.4；`GlyphCache` RGBA 8MP、`text_gpu` RGBA8 atlas 32MB、`GlyphAtlasKey` 像素 FNV | 图集显存/上传 1/4；首字形 miss 栅格速度 FreeType 约 1.3–2×（仅首用/未缓存）；缓存命中/键开销下降 | 中–高/中：GDI/Wine parity、图像字形外置、wasm 后端显式选择、许可/NOTICE |
| **S8** | 字体首用/布局缓存优化：`TextLayoutFrame` `Arc`、布局缓存键扩展、`TextComposer` `BTreeMap<LayerId>` 改 intern u32/hash、layout hit `get_mut` 不 remove/reinsert、`images` 惰性解析 | `core/text.rs:148-260,1962-2375`、`state.rs:2488-2514` | 自动文本/布局每帧省 0.1–0.5ms/多文本层；长文本 reveal 增量；减少重复分配 | 低–中/低：缓存键漏样式/字体代次/codec 会错像素；逐帧 golden |
| **A1** | 预取池产品化：持久 decode worker 池（桌面 3–4、Android 2–3、弱 ARM 1–2），场景/章节边界/已知大图声明前瞻，主线程批量读包+小预算；`prefetch` 不靠默认全脚本 60 帧扫描 | `texture.rs:377-401,1554-1660`、`engine.rs:2289-2300`、`tuning.rs:111-126`；当前 1 worker、读取主线程、`prefetch=false` | 4×17.85MB 57.5→21–24ms（已测）；大立绘/场景切换 decode 等待隐藏，首现 work 目标 20/33/66ms | 中/中：声明过晚无效；线程/热/内存预算；命令时未命中同步兜底；像素/时序不变 |
| **A2** | 资产预算双口径：`compressed_queue_bytes`+`decoded_cache_bytes`+并行在途上限；避免 4×38MiB 同时解码峰值；`StoreSampler`/抓帧统一预算 | `texture.rs:345-370,596-654`、`tuning.rs:118` | 弱 ARM/中端防 OOM/LRU 抖动；峰值内存下降（估 100MB+ 级大图批次） | 低–中/中：预算过紧重解码；10 分钟长跑调参 |
| **A3** | 大图首现路径：解码直接写最终 RGBA（减少 `into_rgba8` 拷贝）、上传 staging/批量；不静默缩尺寸/提前显示 | issue #14 大图约 38MiB；历史 decode 19–36ms、upload 36–57MB/帧 | 首现 work 从 30–55ms→10–25ms（估）；CPU 解码 copy 减少 | 中–高/中：像素/命令时刻不可变；大图并行内存 |
| **A4** | Android PNG 解码器按真机选定并修正默认接线（当前 `png_backend=Image` 默认，libpng 仅可选且 Android 壳未写该字段）；arm64 真机 `image` vs `libpng` A/B；x86 确认 image 快 | `tuning.rs:126`、`host-android/lib.rs:777-780`、`MainActivity.java:919-970`、`texture.rs:1880-2014` | 若 NEON 生效，PNG 首解 10–40%（待测）；避免误设 libpng 让 x86 慢 4× | 中/中：不同解码器像素必须逐字节一致；不要统一改桌/x86 |
| **A5** | VFS/YPF 读优化：前缀解压头部、共享只读文件句柄/`pread`、Mount 负查询缓存（overlay 失效）、压缩字节流式读 | `ypf.rs:770,1042-1190,1816-1935`、`mount.rs:62-73` | `CGINFO`/缺资产批探测/大图首次读包下降；启动少重复索引 | 中/中：负缓存失效、hash 校验/Strict 语义保持 |
| **A6** | 持久内容寻址缓存只用于安全层：Android Vulkan `PipelineCache`、翻译/IR 缓存（§13.2/13.3）；**不对大资产做磁盘缓存**除非强内容寻址+预算 | 见 R-B6/P1-13/S7 | 二次启动省管线/编译时间；不直接省执行 | 中–高/中：每维 fingerprint；损坏回退；缓存权限/清理 |
| **F1** | 桌面 Vsync 相位：用 `DwmGetCompositionTimingInfo`/DXGI frame stats/ETW/PresentMon 取 vblank，把 tick 起点前移 `render_budget+margin`，present 在 vblank 前完成 | `host-desktop/lib.rs:637-640,2677-2701`；现固定 `WaitUntil`+AutoVsync+latency=2，输入只量到 present | 输入→光子 p95 少 5–16ms（可能少 1 帧，估）；降低偶发错过 vblank | 中–高/中：多显示器/刷新率/Windows 合成器差异；相位错会增加等待；需相机/PresentMon |
| **F2** | Present mode 实验：Windows `Mailbox`/`Immediate`/`AutoNoVsync`、`desired_maximum_frame_latency=1`；Android Immediate vs FIFO/Choreographer；不默认强开撕裂 | `host-desktop/lib.rs:637-640`、`host-android/present.rs:245-277` | 队列深度降 1 帧；移动端 CPU/相位对齐（估）；功耗/撕裂权衡 | 中/中：撕裂可见、驱动支持不一；用户可选项而非静默切换 |
| **F3** | Android 渲染线程调度/输入时间戳：`setThreadPriority(THREAD_PRIORITY_DISPLAY)`、API 31+ ADPF/PowerManager 热状态、渲染线程优先；`AChoreographer` 可评估（不改坏 JNI 泵）；把触摸硬件时间戳传 native；首帧尺寸预置不丢首帧输入 | `MainActivity.java:1039-1084,1225-1242,1386-1420`、`host-android/present.rs:249-277` | 减少 sleep 唤醒误差/错过 vsync/首帧丢输入；真机输入延迟可测（估 1 帧级） | 高/中：Android 版本/厂商 ROM/线程模型；不能改用异步脚本顺序；Perfetto 回归 |
| **F4** | 未变帧跳过（完整 plan/state hash）：可见层/版本/UV/rect/alpha/blend/clear/viewport/文本布局+样式代次/外部帧版本/等待图标/光标/过渡/遮罩/COPY 快照等全部入哈希，命中仅跳过重复 GPU 呈现（仍推进逻辑/输入/音频/存档） | 当前无实现；A55 第三方数据等待帧 84.05% 不变但 15.95% 仅 16×16 wait icon 变化，稀疏像素指纹漏掉 186/186 图标更新 | 等待帧命中≥80%；桌面省 0.3–1.5ms/帧，移动/弱 ARM 省 1–5ms/帧+GPU/发热 | 高/高：哈希漏字段会导致 wait icon/文本/光标不刷新；外部/保存/COPY 读请求必须按版本；测试逐帧全像素 |
| **F5** | 帧时钟精度：固定步长 `1000/fps` 整数除法在 120fps 为 8ms（偏差），改 µs/有理数时钟；默认仍 60，120 仅显式选项并测 VM 命令翻倍 | `engine.rs:459-464`、`MainActivity.java` | 修正高刷漂移；防高刷下 VM 突发/热恶化；不是直接加速 | 低–中/低：改时钟要保时间语义/存档；高刷策略由主人定 |
| **V1** | 存档缩略图/抓帧：`GfxCapture` 去 `SoftRenderer`，`SAVE[ID]` 读命令时刻目标层版本/根 W0 旧版本，GPU 裁剪/缩放后一次读回，`(key,version,size)` 缓存；`LOAD[ID]` 直接注纹理/缓存避免 PNG 往返 | `capture.rs:27-67,174-356,360-503,519-526`；旧回放 0.3–1.5s/次；100 槽页面逐张 PNG encode+decode | 0.3–1.5s 长尾消失；常规 1–8ms/读回；100 槽缩略图缓存省 10–30ms（估） | 高/高：依赖 R-A1/官方像素时序；必须保留 `capture_snapshot` 全部断言与 `.sd` 字节 |
| **V2** | 存档槽刷新增量：`SAVE[FILE]` flush 后只更新刚写 `.sd` 的槽解析结果，不每次全量扫描/解析所有 `.sd`；进入存档页刷新/按 `(mtime,size)` 缓存；外部改动强制刷新 | `yu-save/src/state.rs:323-410,700-775`；当前每次 SAVE 后 `refresh_slots()` 枚举+全读 | 多槽（100 槽）每次 SAVE 省 10–100ms I/O/解析（估，依赖槽大小/缓存热） | 中/中：外部改档/删除/热插拔需失效；槽表/顺序/版本选举逐字节一致 |
| **V3** | `SAVE[FILE]` 命令时刻快照不变的前提下，后台预计算**与容器无关**的压缩块/缩略图编码并缓存；`SAVE[FILE]` 仍同步写盘/返回；禁止异步 flush 改变可见时序；不要默认 fsync | `state.rs:700-775,1200-1260`、`fs.rs:121-123` | 大变量存档/500 槽内存包省数 ms–数十 ms（估）；常规小存档 1–5ms | 中/中：压缩层/描述符 A/布局必须相同；缓存键含 codec/布局/字节 hash；并发/内存预算 |
| **V4** | 长会话资源/内存预算分层 + 泄漏回归：桌面资产 256–384MB/预取128；中端 128–192/64；弱 ARM 64–96/32–48；文本 GPU/图集/池相应减半；输入时间线/抓帧/日志/TextUploads 有界；`StoreSampler` 纳入帧预算；10 分钟 RSS/VRAM 漂移监控 | `tuning.rs:111-126`、`text.rs:145,318`、`text_gpu.rs:127-128,413`、`surfaces.rs:193-207`、`textures.rs:556-560`、`yu-rt/input.rs:329-341` | 防 OOM/越玩越慢；目标 RSS/VRAM 见 §9.1；降热降频/GC 抖动 | 低–中/中：预算过紧重解码；必须三档真机长跑校准 |
| **V5** | 10 分钟热/功耗/降频与包体：真机测电池温度/热状态/mAh/min/降频后 p50/p99；过热限非语义工作（预取并发/worker 数/未变帧跳过），不改逻辑帧；发布按 ABI 拆包、移除 soft/reconcile/调试面、strip+16KiB 对齐检查；保持 `arm64 APK≤32MiB、so≤26MiB` 预算 | 当前无热/功耗实测；历史 APK≈28.8MiB/so 26–30M；Unreal? 无 | 热降频后 p50 劣化目标≤15%/20%；稳帧保持率提升；单 ABI 包体省另一 ABI 20–30MB | 中/中：裁剪影响功能（FFmpeg 8 格式/许可）；热策略不能降语义帧率；真机矩阵 |

### 13.5 跨层：内存、分配、SIMD、并发、构建、平台

- **【事实/高收益低风险】可立即做的跨层项**：
  - v555 `GosubFrame` 6×16 `Option<Value>`（约 2–3KB 清零/次）→ §13.2 P1-6 紧凑统一帧（单帧 2.4 万对 GOSUB/RETURN 估计省 50–100MB/帧内存写量，tick 1–4ms，待实测）。
  - `eval_arg_windows` 每条域命令 `Vec<ArgValue>` → `SmallVec<[ArgValue;8]>` / Vm 复用 scratch；`record_events=false` 时 `emit_domain_borrowed` 不构造事件（`yu-rt/src/vm/handlers/mod.rs:468-535`、`vm.rs:2386-2406`）；菜单数千–数万命令/帧，省 0.2–1.5ms。
  - `drop_ops_for` 无条件 `vec![true; image_log.len()]` → `no_image_ops` 提前返回/复用 scratch（`gfx/state.rs:7945-7984`）；100–1400 次 CGEND/帧，省 0.1–0.5ms/数千分配。
  - `CGEND` 幂等 verbose 诊断每条约 0.6µs（1401 次/帧最多 ~0.84ms）+ `gfx.text.image_draws` 每层每帧 `format!` + 引擎每帧克隆 3 String → 按 verbose 开关/`text_draws_rev` 门控；隐藏诊断面板时 `DiagnosticsHost::observe` 不 snapshot/不 clone FrameDiag/skipped map（省 0.2–0.8ms/帧）。
  - `CGACT` 每命令 `Vec<Option<LayerId>>`/Value clone → `[Option<LayerId>;4]`/借用 + `WINDOW/FONT/MENU` 迁共享参数名表（每命令少 2–5 次分配）。
  - `LayerId` intern/u32 + `TextDraw`/`TextDraws` `Arc` 共享 + `BTreeMap` `get_mut` 原地更新；`TextDraw` 每字形 entry clone/整包深拷贝按修订变化（长文本省 O(N²) 复制）。
  - `Value::Str(Vec<u8>)`→`Rc<[u8]>`/池/COW（与类型化 `VarSlot` 独立评估）、`var_shape` 借用/只读类型；`cmd_cache` payload 共享脚本 pool 切片、`param_names` 共享（当前 `fill_cmd` 每站克隆 `Vec<String>`，与文档不符）。
  - `TextureStore` 淘汰 `budget_victim` 全表 `min_by`/`enforce_budget` 循环 → `(used)` LRU 堆/BTreeMap；预取/清理按代次 O(log n)；`refresh_slots` 见 V2；`YpfSource` 重复打开见 S4。
  - `StoreSampler` 无帧预算/重复 `TextureStore`；`GfxCapture` 多处 `rgba.clone()`（`capture.rs:225,351,406,417,428,517,583`）改 `Arc<Texture>`/版本句柄；`InputTimeline.frames` 有界窗口。
- **SIMD/CPU 优化结论**：
  - 【判断】不要继续在 soft CPU 后端做 SIMD/滤镜优化：v2 产品路径走 wgpu shader，CPU 合成/滤镜/过渡将不再执行；只有 iOS 短期仍 soft 或未来 wasm soft 时才有意义，应先接 Metal/wgpu。
  - 图像解码是真实 CPU 路径：PNG（Android libpng NEON 需真机 A/B，x86 `image` 更快）、JPEG（zune-jpeg 已 opt-level=3）/YDG-WebP（评估 libwebp SIMD 仅当样本占比/基准证明）；不要动 `yu-format` 写盘 zlib 版本（`libz-sys=1.1.22` 保 `.sd` 字节一致）。
- **并发原则与项**：
  - 可并行仅纯计算：VFS 读取/解码/压缩、影片解码 worker、音频解码、日志写盘、后台 precompute；**禁止**并行修改 VM/GfxState/事件顺序/输入顺序；结果按原索引/命令序合并，保 A3/A4。
  - 音频：当前 tick 在 `SOUND` 命令持 `Mutex<SoundState>` 同步解 1.5s 窗口，cpal/Android mixer 回调抢同一锁；历史 `sound_decode_ms` 最大 7.85ms。改短锁+独立 decoder worker/SPSC ring，tick 只提交播放头/命令，首播只解 20–50ms 再补到 ~0.5s（对齐官方 0.5s 环），`SoundHost` `.lock().unwrap()` 统一 poison 降级（`yu-sound/src/host.rs:54,99,112,125,171,180`、`state.rs:918-926,1159-1173`、`stream.rs:49-55`）。Android `latency_ms()` 只算应用环、未计 oboe/AAudio 10–40ms；桌面 `AudioOut::latency_ms` 默认 0（`engine.rs:42-53`、`host-desktop/sound_device.rs:84-97`）需标定。
  - 影片：保留已通过的 libav worker/队列/帧缓冲复用/`present_seq==returned_seq` 同帧去重/音频主时钟（首 PCM 1835→102ms、A/V −7ms、迟到丢帧 0、tick 2–3ms 已实测）；剩余优化是首 PCM 再降（边写临时文件边解/流式 AVIO，目标 ≤80ms）、大影片整段字节与临时文件去双份、真机设备缓冲延迟标定；不改已通过的同步模型。
- **构建/工具链**：
  - 保持 release fat LTO/CGU=1/mimalloc；可选 PGO（`llvm-tools-preview`，代表性场景 profile，估 5–15%）与 `target-cpu=x86-64-v3` 变体（估 3–10%，必须保留 baseline 构建/运行期检查）；`strip="symbols"` 缩体积；**不要默认 `panic=abort`**（多处 `catch_unwind`/panic_guard 依赖）。BOLT 仅 Linux/Android ELF 实验。
  - wgpu/egui/soft/emote/FFmpeg feature 按目标裁剪（Windows DX12+Vulkan；Android GLES+Vulkan；iOS Metal；wasm 未来 WebGPU）；`egui default_fonts` 按需；桌面拆 full/headless slim；Android 单 ABI 分包/`libc++_shared` strip/16KiB 对齐验证；APK 体积已是 26–30MB so，预算紧。
  - 安卓线程：渲染线程 `THREAD_PRIORITY_DISPLAY`、音频 `THREAD_PRIORITY_AUDIO`、ADPF/热状态纳入（F3/V5）；不要在移动端默认 4 decode worker。

### 13.6 “比官方更流畅”：定义、基准协议与可行性

**定义（不可用平均 FPS 代替）**
- 主指标：`interval` p50/p95/p99/max、`>16.7/20/33/50/100ms` 帧数/占比、每分钟 hitch 数、输入→present、输入→**光子** p95、逻辑帧差（目标≤1）、冷/暖启动到可交互、场景/菜单/存档/大图/文本/影片专项耗时、RSS/PSS/VRAM、功耗/热降频后 p50、APK/so/exe 体积。平均 FPS 仅辅助（60Hz/脚本 `FPS[SET]` 封顶时稳态只能打平）。
- 三口径分开：VM-only（`render:false`）测 tick/命令/ns；wgpu-no-present 测 plan/encode/GPU；e2e-present 测真实帧间隔/输入/音频/呈现。`--fixed-step` 用于确定性/码率；实时模式用于帧节奏/输入延迟；release 构建；交替 A/B 至少 3 轮取中位，丢弃预热 30s；记录 commit/feature/GPU/驱动/分辨率/刷新率/输入时间线/样本 SHA/存档根/缓存冷热；`--profile fast`/debug/带 profiler 数字不得混比。

**官方 vs v2 同场对比设计**
- 语料：0.495 SDK ERIS（`<project-eris>`，1.3M/123k 基线、菜单→設定→返回、存档页、对话/快进、影片）、0.474 HD 商业构建（重复 `CG[FILE]`/CPU blend 差异/1.28——注意与 SDK 内核不同）、两个 0.555 商业构建（25–43 万 tick、文本页/转场）、0.481 `<v481-natsu>` 作为 A55 参考（第三方移植数据不冒充官方）。
- 设备：同一 Windows 高端桌面（官方原生可运行）为主；Android 无官方原生（仅 v2 绝对预算/旧版对比，不与 Wine 回退几 FPS 比）；A55 掌机只与第三方移植自身基线比，不称“官方 A55 28.7fps”。
- 场景矩阵：冷/热启动到标题可交互、标题 idle 600/1800 帧、对话等待/逐字/快进、菜菜单打开/关闭/5 页签 ×5、存档页进入/存/读/返 ×10、100 槽存档页、大立绘 `>10M` 像素首现、文本重排/图像字形页、全屏过渡/差分/滤镜、影片 720p/1080p60（有音轨）、E-mote 模型装载/动画、10 分钟长会话/热稳定。
- 测量：Windows PresentMon/ETW + 高帧相机或 USB 输入标记；Android 高速相机/Perfetto FrameTimeline/ADPF；音频回环录音+画面；v2 内部 GPU timestamp/阶段/分配/RSS/VRAM 只作归因；官方用现有 `tools/official_trace` 扩展每帧命令数/帧时间；对比用外部同口径。
- 门槛：语义/像素/事件/`.sd` 字节/SCRIPTPOS/翻译失效 100% 先通过；随后要求同场官方基线：p95 不劣、长帧/burst hitch 次数低于官方、输入→光子 p95 低 ≥1 帧（或 ≥8ms）、冷启动比官方快 ≥15%、存档/首次大图/菜单首开尖峰低于官方、10min 热后 p50 劣化不高于官方；未取得官方基线前只能承诺“相对 v2 自身基线改善 + 不劣于官方待测”。

**可行性分级（基于当前证据/代码，不是承诺）**

| 方向 | 超越官方可能性 | 依据/前置 |
|---|---|---|
| 全屏过渡/合并/滤镜走 GPU integer shader | **高（最有把握）** | 官方大量 CPU 像素/混合函数 + 32 位 D3D9；v2 已有 GPU `transition/merge/composite` 逐位一致历史；仍需 `MERGE2` ao/整数除法/Mali 兼容验证 |
| 并行资产解码 + 预取/内容缓存 + 共享 store | **高** | 官方 `CG[FILE]` 命令内同步解码；v2 4×17.85MB 57.5→21–24ms 已测；重复 FILE 场景可复用不可变解码字节（仍须每次发布新层版本/重置） |
| GPU 文本（R8 atlas/图像字形/tile 并行/增量） | **中–高** | 官方 GDI 逐字/CPU 合成；当前 v2 有单 workgroup/O(N²) 重画/图像字形 CPU 回退待修；修好后文本密集可明显更快 |
| 零拷贝呈现/删屏幕每帧 copy/异步读回/存档缩略图 | **中–高** | 已有 Android `ANativeWindow`/桌面 `screen_texture` 零拷贝与异步 readback；仍每帧 3.7–8.3MB copy + 旧软回放 0.3–1.5s；v2 可消除 |
| VM pump batch + Plan IR + 类型化槽/紧凑调用帧 | **中–高（待官方 ns/cmd 对照）** | 当前 68ns/cmd/430k tick 50–93ms 有 ~2× 优化空间；官方也是 32-bit 解释器 + 每命令参数序言 `memset 100B`，但官方未测；必须 Plan IR + 数据布局，单 pump 不够 |
| 启动/管线/字体预热/窗口先出 | **中** | 官方原生 2.11MiB exe/无 wgpu 初始化，启动可能已快；v2 可省 140–200ms 字体/渲染初始化并用首画面隐藏；需官方同机实测 |
| 影片（Android/桌面） | **Android 相对 v1 已大幅好；对官方 Windows 未测** | 真机首 PCM 102ms/A-V −7ms/迟到 0 是 v2 自身成绩；官方 Windows 解码路径未取证，不承诺 |
| 内存/VRAM/长会话 | **中** | 单表面/共享 store/分层预算/版本回收可显著降；需同口径官方实测；单 ABI 包体不可能小于官方 2.11MiB exe（系统库不计），只能做自身预算 |
| 功耗/热 | **未知** | 双方均无数据；GPU 合成可能更省 CPU 但 GPU/带宽/显存更高；需 Perfetto/功率计/热成像 |
| 稳态平均 FPS 超过官方 | **不可承诺** | 60Hz/脚本 `FPS[SET]` 封顶时最多打平；仅高刷/无上限场景另测 |

**可承诺 / 目标性 / 不可承诺**
- **可承诺（工程纪律）**：语义/像素/事件/存档字节/`SCRIPTPOS` 硬门禁全过；同机同场景官方基线测得后，v2 稳态 p50/p95 与长帧计数不劣于官方；输出指标给 p50/p95/p99/max 与长帧比例，不以平均 FPS 掩盖；任何优化可开关/回滚；无官方基线时不宣称“超过官方”。
- **目标性（需实验）**：短路/菜单/存档/转场/大图/文本变化/启动/输入延迟达到 §9.1 目标；Plan IR 68→28–35ns；v555 430k tick ≤15ms；A55 掌机 tick 28→≤16ms/冲刺≤10ms（需官方同场命令数/真机）；Android 中端 60fps 稳态（用户已有非突发 60 观测，作为产品基线）。
- **不可承诺**：稳态平均 FPS 全面高于官方；全场景零突发/零 hitch（官方同命令流也会 hitch）；所有版本/商业构建/所有平台全面领先；冷启动必定快于官方原生 32-bit；Windows 影片必定快于官方；功耗必然低于官方；APK 小于官方 exe；不破坏 1:1 语义/存档/像素换性能。

**实验停止/回退规则**：单轮差异落在同机 A/B 噪声（历史同二进制曾 41.9 vs 35–38fps）内视为无收益并停止；连续两次优化主指标改善 <5% 停止；任何像素/事件/存档/`SCRIPTPOS`/翻译切换回归立即回退（参考 `Z1-01` 撤回、`DIV-GFX-097` 默认关闭）；热降频后收益消失/功耗劣化/内存单调增长不得作为产品优化；优先消费 Phase 0 测量基线再做 Phase 1/2/3。

### 13.7 性能优化阶段（Phase 6；重构完成后才启动）

> 仅在 Phase 2–5 完成、产品架构/旧路径清理/平台稳定且语义门禁全绿后执行；所有优化独立开关、可回滚、逐项过像素/事件/存档/`SCRIPTPOS`/翻译切换门禁。Phase 6 内按以下子阶段推进：

1. **R0 测量与官方基线（Phase 6 起点，不是重构起点）**：GPU timestamp / RSS-PSS / VRAM / 计数分配器 / 启动分阶段打点 / 输入硬件时间戳 / vblank 相位 / 三口径 bench / 官方同场基线 campaign（0.495 ERIS + 0.474 HD + 两个 0.555 builds）；清理旧 dead metrics/`bench` 默认 soft/旧门槛；建立固定参考机与原始 artifact 归档规则。没有 R0 基线不做 R1+ 优化。
2. **R1 低风险结构与内存**：§13.2 P0-1..P0-9 pump 批处理/参数/verbose 门控；紧凑统一 `CallFrame`/类型化变量/站点计划；§13.5 的分配/诊断/缓存/音频锁/刷新槽表等低风险项；逐项 A/B 与回滚。
3. **R2 GPU/文本/表面性能**：§13.3 的 R-A2 屏幕双缓冲、R-A3 缩略图直读、R-A4 删快照重放、R-B pass/LoadOp/uniform/组缓存、R-C GPU 文本 R8/并行/增量/图像字形、R-D 过渡滤镜、R-E 读回/预取/预算等；本阶段基于 Phase 2 新表面架构，不再优化旧回放代码。
4. **R3 VM 深度优化**：§13.2 Plan IR 超级指令/profile 特化/目录缓存/可选 AOT spike；此时 surface/文本重构稳定，IR 对接新架构；目标 68→28–40ns/cmd、v555 430k tick 15–25ms，逐场景实测。
5. **R4 启动/平台/热/发布**：§13.4 窗口先出/字体与启动流水、预取池、Android 线程/ADPF/呈现模式、10 分钟热/功耗/内存、单 ABI 包体/feature 裁剪/PGO 等；最后按 §13.6 与官方同场面对面验收并给出承诺/不承诺清单。

**停止/回退**：单轮差异落在同机 A/B 噪声内视为无收益并停止；连续两次优化主指标改善 <5% 停止；任何像素/事件/存档/`SCRIPTPOS`/翻译切换回归立即回退（参考 `Z1-01` 撤回、`DIV-GFX-097` 默认关闭）；热降频后收益消失/功耗劣化/内存单调增长不得作为产品优化；重构期间（Phase 2–4）禁止做 R1–R4 任何优化。

---

## 14. 待补取证与文档/分支动作

### 14.1 官方静态取证仍待补项（0.495 baseline；跨版本需重定位）

1. 根层 `W0` 更新前的首帧 `COPY2 :/W0/`：`0x42bfc4` 清零为全零 alpha=0；`0x408a1c` 更新阶段与首个脚本 tick/首个 present 的相对顺序需官方微场景确认（`COPY2` 输出透明还是首帧内容）。
2. `FUN_00408b1d` 脏矩形刷新语义：`param_2=0/1`、`+0x28..+0x4a` 脏区、隐藏/alpha 条件、同帧多次 `COPY2 :/W0/` 是否每次取到各自时刻内容。
3. `SIZE/SIZE2/SIZE3/4/5` 各变体精确槽映射（`0x42d293..`）与重采样公式（最近邻/线性/双线性/亚像素/边界），逐变体官方微场景对拍；`RESIZE`/`TRIM` 边界（全透明 SET=15、越界 bbox、0×0）。
4. `COPY/COPY2` 默认区域/坐标初始化（无 X/Y/X2/Y2 时）、端点、越界/裁剪、源空/缺源官方结果；`RECTPAINT` 有 `ID2` 目标时的新面/替换分支。
5. `CG[FILE]` 失败/缺失资产时旧层 `+0x90` 保留行为与 `CGINFO[EXIST/SX/SY]`、错误标志（`0x80186c`）对脚本/后续 COPY/SAVE 的影响。
6. `SWAP/SWAP2` 的层表/哈希刷新（`0x42f764/0x42f7bc`）与 `CGINFO`/像素按 ID 查询；“身份互换”确认。
7. `SAVE[ID]` 无 ID/仅 DNO/`SAVE[FILE]` 分支、`0x44d73d`/`0x44db7c` 是否同路径；`LOAD[ID]` 对旧层/重复 ID/尺寸恢复边界。
8. `TEXSSCOPY/GETSS` 精确 D3D 目标（`DAT_00801dac`/`DAT_00801db8`/`DAT_00801db4`/`DAT_008012ec`）、`DXBUF`（`DAT_00801508`）用法；`0x409cd8` D3D 模式上游开关（`DAT_008012e4` 等）何时启用及对 kind0/1/2 的呈现影响。
9. `0x40c748` alpha=0 归一化为 `0x00808080` 的设计目的（双线性黑边？采样标记？）及对 `FILE=""` 直接绘制/缩放/过滤的可见效果。
10. 0.479/0.474/0.555 商业 build 重定位上述函数/全局偏移（不把 0.495 地址无条件外推）；`kind=2` E-mote `+0x61c` 生命周期、`FUN_00414ba4` 过渡/mask 真实取样点（旧 `DIV-GFX-065/088` 的 `+0x21c` base 说法需用 0.495 二进制重新核对，当前静态与 `+0x21c=tile texture 数组` 冲突）。

### 14.2 Phase 0 文档/分支动作（主人已授权新分支）

- 已执行：`master 28eb8a3` 切出新分支 **`v2-rewrite`**（当前分支 `v2-rewrite`；未提交任何改动；`docs/v2-rewrite-report-2026-12-20.md` 为未跟踪新报告文件；`.vscode/` 未跟踪）。
- Phase 0 文档更正：`DIV-GFX-*`（066/068/072/075/076/082/085/097/098/105 标历史/重开；046/051/063/084/088 按 §2.0 更正；重复 090 重编号；补建 058）；`gfx-verification-ledger B3` 撤销；`fidelity-ledger-j EVID-J-08`/`render-parity.md`/`text-surface-seq.md` 重写；`architecture.md`/`backends.md`/`cross-platform.md`/`README`/CLI help/`sound-ledger`/`emote` 文档/`roadmap-batches`/`todo-*` 对账；清理真实路径泄漏（`DIV-RT-085:5`、`perf-audit-2026-11-25.md:343` 等）。
- 仍待主人拍板：wasm 字体方案 W1–W4（§3.2）；FreeType 构建/许可 vendored vs 系统；`font-fallback` 命名；是否保留旧 `--reconcile` dev feature；`Engine` 是否直接删 `Backend::Soft` 还是保留临时 dev 开关；PGO/target-cpu/120fps 产品策略；存档页异步预计算范围；AOT 固定内容端口是否做。
- 已按主人 2026-12-20 决策更新报告：**`soft` 模块保留为非产品参考、删除 CPU 模式与大部分产品代码**；**性能优化不得先于大范围重构，§13 全部后置 Phase 6**；`v2-rewrite` 分支已创建，未提交/未改代码。
- 本轮只产出报告/取证，未改代码、未提交、未执行 git 写操作（除主人明确要求的 `git switch -c v2-rewrite`）。

---

## 15. 修订 2 证据补充索引

- 官方 0.495 反编译/反汇编：`<side-repo>/workbench/analysis/decomp/{0042f809,0043772c,0043b33c,0043b8ec,0043bad0,0043bca0,0043c8d4,0043c539,0043c971,004056b8,00406184,00407cf0,0042f57d,0043d4bc,00408b1d,004621d0,0042bfc4,0040c5f8,0040c7c9,0040c748,0044db7c,004477c0,0044c45c,0044d73d,00409cd8,00413dc8,00414ba4,00417384,00408a1c,004178c4,0040af1c,0040a804,0040e02c,0040a38c}_FUN_*.c`（根为 `<side-repo>`）
- 官方表面别名/动作补充：`0x42a514`(CG)、`0x42c4a4`(CGACT)、`0x43d334`(CGEND)、`0x4056b8`(TEXT)、`0x43185c`(RECTPAINT)、`0x43772c`(SIZE*)、`0x43c971`(RESIZE)、`0x43c539`(TRIM)、`0x44c45c`/`0x44db7c`(SAVE)、`0x44708c`/`0x4477c0`(LOAD)、`0x42f57d`(SWAP)、`0x43cd6c`(GETSS)、`0x408b1d`(kind0 CPU 合成)、`0x4178c4`(StretchDIBits)、`0x413dc8`(kind1/2 D3D)。
- 帧回放普查：`crates/yu-gfx/src/{state.rs,frame.rs,op.rs,text.rs,transition.rs,host.rs}`、`crates/yu-render/wgpu/src/{surfaces.rs,plan.rs,passes.rs,text_gpu.rs,textures.rs,readback.rs,lib.rs,pipelines.rs}`、`crates/yu-render/core/src/{text.rs,texture.rs,report.rs,tuning.rs}`、`crates/yu-render/soft/src/*`、`crates/yu-engine/src/{engine.rs,capture.rs}`、`crates/yu-cli/src/{run,case,server,dev,desktop,bench}.rs`、`crates/yu-platform/{host-desktop,host-android,host-ios,host-wasm}/src/*`。
- 性能子报告证据：issue #14 正文与 18 条评论（2026-12-12/13/15/17/19/20）；`docs/perf-report.md`、`docs/perf-audit-2026-11-25.md`、`docs/perf-spike-report-2026-10-27.md`、`docs/movie-av-sync-report-2026-11-30.md`、`docs/architecture/optimization-2026-11-20.md`、`docs/tasks/task-perf-*.md`、`PROGRESS.md` PERF-* 成果；`yu-rt/src/{vm.rs,task.rs,expr.rs,value.rs,control.rs,other/gosub.rs,other/sysvar.rs}`；`yu-sound/src/{host.rs,state.rs,stream.rs}`；`yu-save/src/state.rs`；`yu-vfs/src/ypf.rs`；`Cargo.toml`/`.github/workflows/*`/`tools/android/build.sh`；issue #5/#7/#12/#13/#17。
