# v2 表面模型直接化、删除实现层负担与呈现路径对齐任务书

> 状态：**Phase 1 核心删除与 Phase 3 桌面直出已落地、Phase 4 证据回归通过（2026-12-22）；Phase 2 剩余 P1 收敛与 Phase 5 见清单**
> 授权范围：仅修改本任务书；未获主人明确指令前不动源码、不提交、不推送。
> 纪律：被跟踪文件只写占位符（`<game-a>`、`<repo>`、`<project-eris>` 等），不写真实游戏名与本机路径；
> 不改 `AGENTS.md`、不改游戏数据/样本；不新增 unsafe、不新增 `std::env` 调试开关；
> 不删除/弱化官方证据测试；保存容器字节、像素输出、事件顺序、`SCRIPTPOS`、翻译切换、诊断顺序优先于性能。

---

## 0. 一句话目标

先**删掉为兼容旧实现而残留的抽象层与执行负担**，把生产路径改造成与官方同构的模型：

> **命令时刻直接改写层表面（CPU `+0x90`）→ 层表面直接常驻 GPU 纹理 → 桌面渲染直接写入 swapchain backbuffer 并 present。**

等**路径对齐、执行顺序对齐、像素/存档/事件/诊断全部通过 golden** 之后，再进入 VM / 图像效果 / 资源解码的性能攻坚。  
不允许在旧路径上继续打补丁，也不允许用“保留兼容双路径”替代删除。

---

## 1. 当前与官方的核心路径差异

| 环节 | 官方 0.495/0.555（对齐目标） | 当前 v2 实现（待删除/对齐） |
|---|---|---|
| 命令模型 | 命令处理体直接读写层对象 `+0x90` CPU 表面 | 仍构造 `SurfaceCommand` / `SurfaceCommandKind` DTO；生产路径虽已直连但仍经 `emit_surface` 包装与旧队列/兼容分支 |
| 执行入口 | Gfx 层直接执行表面动作 | `GfxState` → `SurfaceServices` trait object → `SurfaceSession`/`SurfaceStore`；仍有逐命令 `take()/put`、`record_apply` dyn 回调 |
| 层与表面 | 层对象直接持有/指向当前 CPU 表面 | `GfxState.nodes` 与 `SurfaceStore.layers: SurfaceKey -> ...` 双结构；`latest: LayerId -> SurfaceKey` 双表；每命令查表、克隆 key/epoch/meta |
| 兼容执行路径 | 只有一条 | `SurfaceDriver` + `surface_commands` 队列 + `SurfaceSink`/`MockSurfaceSink` 兼容路径仍存在 |
| 资源/文本 | 原生资源加载与文字绘制直接写入表面 | 已有 `TextureStore`/`TextComposer`，但分散在 `yu-render-core` 与 `yu-gfx` 之间，需要 trait 端口桥接 |
| GPU 表面 | 层表面 GPU 纹理常驻，命令更新后同步/增量更新 | 已有增量上传 + 持久 `Contents`，方向正确；但 CPU 表面仍存在二次查表/元数据复制 |
| 桌面呈现 | **直接渲染到 D3D 当前 backbuffer / swapchain 并 present** | 引擎先渲染到自己的离屏 `screen texture`；desktop host 再取该纹理做一次全屏 blit pass 到 swapchain，再 present |
| headless / case | 官方无此路径 | 统一走离屏 screen target，并且 `render_frame_sync` 每帧 `read_now` 回读整帧 CPU |
| 测试观察 | 以表面像素/状态为真值 | 大量单测通过 `surface_commands()` 观察 DTO 序列，掩盖了真实表面状态 |

**关键结论：**

1. 当前“4fps 桌面卡顿”不能再用“锁屏节流”解释。官方正常说明系统正常；我们自己的桌面路径是
   `engine screen texture → host blit pass → wgpu present`，多一次中间 RT 与二次提交，且受 wgpu/Vulkan
   swapchain 与窗口前台状态影响，必须按真实差异定位并改为直出。
2. `surface apply` 慢、VM 慢、资产解码尖峰是**路径对齐之后**的性能问题；但删除抽象层本身必须先做，
   否则后续优化仍会被 DTO/查表/动态转发/兼容分支拖累。
3. 不再保留“兼容路径作为退路”。测试迁移到真实表面状态断言；需要参考实现的地方只保留
   `--plan-ir=off` 参考解释器、CPU 参考合成/soft oracle 等**明确取证用途**的路径。

---

## 1.5 全仓模块级冗余盘点（不只是表面/呈现层）

用户指出“很多模块也有冗余”。以下按模块列出已观察到的冗余/实现层负担，
作为本次删除重构的**完整范围**；其中 P0/P1 与路径对齐一起做，P2 属于路径对齐后的性能攻坚，
但删除清单与验收必须覆盖，不能只盯着表面层。

优先级：
- **P0**：不删就无法对齐官方路径/执行模型，必须先删；
- **P1**：路径对齐同一阶段应一起收敛的重复类型/缓存/登记表/包装层，需对拍；
- **P2**：路径对齐并回归通过后的性能攻坚项（VM/效果/资源/渲染）。

| 模块 | 冗余 / 实现层负担 | 处置 | 优先级 |
|---|---|---|---|
| `yu-gfx` 表面/状态 | `SurfaceCommand`/队列/`SurfaceSink`/`SurfaceDriver`/`SurfaceServices` 多套并行路径 | 删除，只留直接表面操作 | P0 |
| `yu-gfx` 表面/状态 | `SurfaceStore` 双表 `layers: SurfaceKey` + `latest: LayerId`、`surface_epochs`/`surface_versions`、命令 key 克隆 | 层直接定位；epoch 收进条目或删除；版本从 store 读 | P0/P1 |
| `yu-gfx` 表面/状态 | `GfxState` 另存 5 张 `snapshot_*` 元数据表（sizes/origins/files/sources/regions）与 `SurfaceStore`/快照元数据重复 | 已合并为单一 `SnapshotMeta` 表（`GfxState::snapshot_meta`）；像素仍由 `SurfaceStore` 快照表持有 | P1 ✅ |
| `yu-gfx` 表面/状态 | `GfxState.frame_cache` + `sorted_cache` 两套投影缓存；层树/`Layer` 与 store 元数据各存一份 | 保留必要投影缓存，删除重复排序/元数据副本 | P1 |
| `yu-gfx` 文本/状态 | `yu-gfx::text::{TextDraw,TextGlyph,TextStyle}` 与 `yu-rt::text::{TextFrame,TextGlyphDraw}` 字段重复、逐字转换/克隆 | 收敛为单一文本模型或仅在边界转换一次 | P1 |
| `yu-gfx` 表面 | `SurfaceReadback` trait、`MockSurfaceSink`、旧 `RenderService` 适配层 | 删除 trait/旧 mock；读回直接走 `SurfaceStore` 方法 | P0 |
| `yu-render-core` | `Surface` / `Texture` / `PixelSurface` / `CapturedImage` 四套同构 RGBA 容器（`width/height/rgba`），互相 clone/copy | `PixelSurface`/`Surface` 已统一为 `yu_gfx::Texture` 别名（`new`/`pixel`/`set_pixel` 单实现）；`CapturedImage` 仍为跨层 DTO 待收敛 | P1 部分 |
| `yu-render-core` | `TextureStore` 与 wgpu `TextureCache`/渲染器 `TextureStore` 各自缓存资产；`SurfaceSession` 与渲染器各建一份 `TextComposer`/系统字体枚举（启动日志可见两次 ~100ms 枚举） | 资产缓存/文本合成器/字体源共享单实例；预取与解码同源 | P1 |
| `yu-render-core` | `TextComposer` 内部 `faces/ascent_cache/decode_cache/catalog_cache` 与 `yu-font::GlyphCache`/`FontRenderer` 多层缓存，统计口径分裂 | 审计合并重复缓存，保留必要缓存并统一统计 | P1/P2 |
| `yu-render-core` | `png.rs`/`png_libpng.rs` 与 `yu-format::ycg/ydg`、`yu-rt::image::pixel_size` 各自解析图片头/解码容器 | 统一图片头探测与解码入口；`pixel_size` 复用格式层 | P1 |
| `yu-render/wgpu` | `RenderService` 保留旧 `SurfaceStore` + `Present` DTO 路径，生产未用 | 删除 `RenderService`/`SurfaceCommand` 依赖；present 直接走 store/swapchain | P0 |
| `yu-render/wgpu` | 三份 `ReadbackCache`（`readback`/`scale_readback`/`snapshot_readback`）各自缓冲/映射 | 合并为一份可复用读回缓存池，按需借用 | P1 |
| `yu-render/wgpu` | `LayerSurfaces` 统计 + `Contents` + `surface_uploads` + `TargetSet` 快照 + `snapshot_registry` BTreeMap + `SurfaceStore.snapshots` 多套层/快照登记 | 收敛为一份权威登记（层表面表 + 快照表），其余只读视图/统计 | P1 |
| `yu-render/wgpu` | `backbuffer` CPU `Surface` + `backbuffer_gpu` + `screen_surface: Rc<RefCell<Option<TexRef>>>` 三套屏幕状态；旧 upload/streaming 两条呈现路径 | 桌面直出后删除中间 screen texture/CPU backbuffer 常态路径；只保留 headless 离屏读回 | P0/P1 |
| `yu-render/wgpu` | `present.rs`/`passes.rs` 每帧新建多个 HashMap/HashSet/BTreeSet 临时集合 | 复用 scratch 集合/层索引；减少每帧分配 | P2 |
| `yu-engine` | `SessionServices`、`SessionSampler`、旧 `StoreSampler` 等适配包装；引擎 tick 中 drain 命令的残留 | 删除包装；`GfxState` 直接持有具体 `SurfaceSession` | P0 |
| `yu-engine` | 预取/预载三处：renderer `prefetch_assets`、`SurfaceSession::prefetch_assets`、engine `take_preloads`/`shared_preloads` 各有一套缓存与时机 | 统一为一条资产缓存/预取管线，共享结果 | P1 |
| `yu-engine` | `capture.rs` 的 `GfxCapture` 与 `SurfaceStore`/`SurfaceSession` 读回、快照源重复做像素转换/缓存 | 直接调用统一表面读回接口，删除重复拷贝 | P1 |
| `yu-engine` | `FrameOpSummary` 的 `image_chain`/`copy_chain`/`image_commands` 依赖已删除的命令 DTO；多处 `last_surface`/`last_render`/`last_render_out`/`screen_identity` 重复记录屏幕状态 | 命令链诊断删除或改读 store 统计；屏幕状态在直出后收敛 | P0/P1 |
| `yu-engine` | `patch.rs` 内 CP932/SJIS 映射表与 `yu-format::text`/`yu-vfs::encoding` 重复；`translation.rs` 与 `yu-rt::translation`/`yu-format` 文本转换重叠；`export.rs` 大段脚本/文本导出逻辑与运行时路径重复 | 先取证再收敛到统一 codec/文本转换；导出复用运行时解析器 | P1/P2 |
| `yu-rt` VM | 双执行实现：`vm/handlers/*.rs` 参考 handler 与 `plan_exec.rs` 的 `FastOp` 实现同一命令语义，存在两套代码与漂移风险 | 共享语义 helpers/统一 lowering；参考解释器只保留作 `--plan-ir=off` oracle | P0/P1 |
| `yu-rt` VM | 81 万 slow op 每次回参考解释器重新 `fill_cmd`/解析 `CmdWindow`/参数/窗口；`Cmd`/`CmdWindow` 每次执行重建 | 脚本加载/启动时预解码成扁平 `ScriptProgram`；扩大预编译覆盖，消除 slow 切换 | P1/P2 |
| `yu-rt` VM | `command_hits`、`prof_hits`、`prof_ns`、`plan_fast_steps/slow_steps/ref_steps`、`batch_stepped` 多套计数，热路径无条件累加；`take_command_hit_deltas` 每帧全表扫描 | 诊断计数按需开启/合并；热路径默认不维护计数 | P1 |
| `yu-rt` VM | `ExecState` 与 `TaskNode` 都存 `script_id/pc`；`Vm.exec` map + `exec_slot` 双持有；`GosubFrame` 与 `V555Frame` 两套 args/ret `FrameValues`；`VarStore` cells 与 `ExecState.task_ints/floats/strs` 多套值存储 | 收敛执行状态/帧参数结构，池化帧；减少重复查找与拷贝 | P1/P2 |
| `yu-rt` VM | `sysvar.rs` 每次读按 `name.as_str()` 字符串匹配；`sysvar_abi.rs` 另存声明表 | 已做：启动期 `SysvarKind` 枚举表 + `other/sysvar` 同表分派；`other` 命令拦截也改为 opcode 预编译表 | P1/P2 ✅ |
| `yu-rt` VM | `Value` 大枚举（含 `Vec<u8>`）、`Result<Value, Diag>`/`Result<StepOutcome, VmError>` 成功路径搬运大类型/错误；`coerce` 重复分配 | 错误冷路径拆分、紧凑值/借用/原地转换；热路径避免大类型搬运 | P2 |
| `yu-rt` 文本/图像/表 | `cp932_text.rs` 与 `yu-format::text`/`yu-font::cp932` 重复字符边界/解码；`image.rs::pixel_size` 与格式/纹理头解析重复；`tables.rs` 与 `yu-format::yscm/yscf/ystb`/`yu-gfx::table::ParamTable` 重复命令元数据 | CP932 边界/YCG-YDG/YscmTable 第二份 format 副本已删；`yu-vfs::Codec` 已并入 `yu_format::Codec`；`ParamTable` 共享实例仍待做 | P1 部分 |
| `yu-rt` 表达式 | 参考 `expr.rs` 求值与 Plan `ExprOp`/`ExprProgram` 两套表达式执行语义，重复实现算术/比较/转换 | 共享求值原语，或统一为编译后表达式程序，参考路径仅解释未编译形态 | P1/P2 |
| `yu-format` / `yu-vfs` | `yu-vfs::encoding::detect` 与 `yu-format::codec` 自动编码检测两套 CP932/GBK/Big5/UTF-8 判定逻辑；`image_ext` 与 `yu-vfs::key` 扩展探测重叠 | 保留单一检测/探测入口，另一处调用它 | P1 |
| `yu-font` | `GlyphCache` 与 `TextComposer` 的 faces/ascent/decode/catalog 缓存分层重复；渲染器/会话各一份 `FontSource`（系统字体枚举两次） | 共享 `FontSource`/`TextComposer`/字形缓存实例，统一缓存统计 | P1 |
| `yu-save` | `image_block.rs` 自带 BGRA/RGBA 转换与图片块读写，和 `CapturedImage`/`Texture`/`PixelSurface` 重复像素容器；`state.rs` 150KB 单文件内多套版本/字段布局 | 统一像素容器/转换；拆分并复用 profile/字段表，避免与 identity/版本判定重复 | P1 |
| `yu-sound` | `state.rs`/`stream.rs`/`mixer.rs`/`decode.rs`/`movie.rs` 各自解码/混音/电影音频同步路径；`movie-*` 平台后端重复封装 | 抽取公共音频流/混音/电影同步核心；平台只保留设备/解码器差异 | P1/P2 |
| `yu-platform/host-desktop` | 旧 `upload`/`streaming`/直出三条呈现路径；`Presenter` 全屏 blit；`diagnostics.rs`/`stepper.rs`/`lib.rs` 重复采集统计/摘要；输入/按键映射与 `yu-rt::input` 重叠 | 直出后删除旧呈现与 blit；统计/摘要复用 engine 结构；输入映射收敛 | P0/P1 |
| `yu-cli` | `bench.rs` 与 `case.rs` 各自复制 engine boot、逐帧循环、计时/统计/日志收集；大量 examples 依赖旧 `surface_commands`/队列 | 抽公共 harness；删除/迁移过时 probe examples | P1/P2 |
| 测试/夹具 | `yu-gfx`/`yu-engine`/examples 各自重复合成 `ParamTable`/命令表；大量断言依赖 `surface_commands()` DTO 序列 | 公共 fixture；迁移到真实 `SurfaceStore`/层状态断言 | P0/P1 |

> 说明：表中标“审计/收敛”的项不得凭猜测合并；先确认官方证据或现有对拍测试覆盖，
> 再删除重复实现。P0/P1 的目标是**一条路径、一份缓存/一份元数据、一个真值**；
> P2 才进入 VM/效果/资产的性能攻坚。

---

## 2. 删除清单（必须执行）

### 2.1 删除命令 DTO / 队列 / Driver

- 删除 `crates/yu-gfx/src/surface.rs` 中：
  - `SurfaceCommand`
  - `SurfaceCommandKind`
  - `surface_kind_index`
  - `SurfaceSink`
  - `MockSurfaceSink`（及其单测；相关语义迁移到直接表面状态断言）
- 删除 `crates/yu-gfx/src/state.rs` 中：
  - `emit_surface` / `apply_surface_direct` / `apply_surface_direct_inner`
  - `surface_commands` 字段、`surface_sink` 字段、`surface_seq` 队列序号
  - `set_surface_sink` / `surface_commands()` / `drain_surface_commands()`
  - `copy_command_count` / `image_command_count` / `copy_count_to`
  - `surface_command_key` / `surface_kind_touches_pending` / `resolve_source_asset`
  - `note_surface_size`（TRIM 尺寸反馈直接在图像动作执行体同步回层）
- 删除 `crates/yu-gfx/src/host.rs` 中：
  - `SurfaceDriver` trait
  - `GfxHost::set_surface_driver`、`GfxHost::surface` 字段、`drain_surface_commands`
  - `apply_event` / `apply_domain` / `restore_layer` 中的命令 drain 后处理
- 删除 `crates/yu-gfx/src/surface_store.rs` 中 `impl SurfaceSink for SurfaceStore`
  与 `apply(&SurfaceCommand)`；改为**具体 inherent 方法**（见 §2.3）。

### 2.2 删除 `SurfaceServices` 按命令动态转发

目标不是保留一个更小的 trait object，而是让 `GfxState` 直接调用同 crate 的具体表面会话：

- 把目前位于 `yu-render-core` 的运行时实现归位到 `yu-gfx`（`yu-render-core` 保留兼容 re-export）：
  - `TextComposer` / 文本绘制（`text_compose`）
  - `TextureStore` / 资产解码/预取（`texture_store`）
  - `RenderTuning`（`tuning`）
  - `SurfaceSession`（`surface_session`）
  - `png_libpng`（Android 条件编译）
- 依赖方向保持单向：`yu-gfx` 拥有表面、资源、文本、会话；`yu-render-core` 只保留 CPU 参考/合成/PNG 等薄层并 re-export；
  `yu-backend-*` 依赖 `yu-render-core`/`yu-gfx`；不允许形成环。
- `GfxState` 字段改为具体句柄：
  - `surface_store: Rc<RefCell<SurfaceStore>>`
  - `surface_session: Option<Rc<RefCell<SurfaceSession>>>`
  - 删除 `surface_services: Option<Box<dyn SurfaceServices>>`
- 删除 `SurfaceServices` trait 及其全部方法；原能力改为 `SurfaceSession` 的 inherent 方法：
  - `ensure_asset_shared` / `resolve_asset_shared`
  - `resolve_movie_shared`
  - `pending_touches` / `materialize_pending`
  - `paint_text` / `paint_text_glyph`
  - `perf_enabled`
- `record_apply` 不再走宿主回调：命令耗时/命令计数直接记录到共享 `SurfaceStore`
  （`SurfaceStorePerf` 增加 `commands` / `apply_calls[10]` / `apply_us[10]`），
  `SurfaceSession::perf_snapshot()` 从共享 store 读取；`GfxState` 不再每命令 `take()/put` trait object。
- `crates/yu-engine/src/engine.rs` 删除 `SessionServices` 包装与 `set_surface_services` 调用；
  启动时创建 `SurfaceSession::with_store(shared_store, ...)` 后直接：
  `state.borrow_mut().set_surface_session(Rc::clone(&session))`。
- `GfxHost` 删除 `set_surface_services`；新增具体方法
  `GfxHost::set_surface_session(Rc<RefCell<SurfaceSession>>)`（或由 Engine 直接调 `GfxState`）。

### 2.3 `GfxState` 直接表面命令方法

删除 DTO 后，`GfxState` 的命令处理体直接调用 `SurfaceStore` 具体方法，参数尽量借用：

| 旧 DTO | 新直接方法（建议签名） |
|---|---|
| `Create` / `ResetBase` | `store.create(key, base, size, fill, frame)` / `store.reset_base(...)` |
| `Clear` | `store.clear(key, frame)` |
| `Destroy` | `store.destroy(key, frame)` |
| `Copy` | `store.copy(id, dest, source, region, kind, frame)` |
| `Image` | `store.image(frame, &target, &source, source2.as_ref(), source3.as_ref(), action, &params)` |
| `Text` / `TextGlyph` 缺失面回退 | `store.text_fallback(&target, frame)` |
| `Swap` | `store.swap(&a, &b, frame)` |
| `Load` | `store.load(key, source, size, fill, frame)` |
| `Present`（仅 render_service 兼容） | `store.note_present()` 或直接返回版本，不再构造 Present DTO |

要求：

- 命令处理体不再构造 `SurfaceCommand { ... }` / `SurfaceCommandKind::...`；
- 不再通过 `surface_command_key` 为每条命令克隆 `LayerId`/`SurfaceKey` 去更新 `surface_versions`；
  `surface_versions` 如无查询依赖则删除（若 `CGINFO`/诊断仍需要，由 store 的当前版本直接提供）；
- 图像动作的 `TRIM` 尺寸反馈在 `store.image(...)` 返回后直接更新 `nodes` 的 `LayerKind::Image { size }`，
  不再经 `note_surface_size` 回调；
- 文本命令直接调用 `SurfaceSession::paint_text` / `paint_text_glyph`（缺表面时调用 store 的
  `text_fallback`），保持命令时刻写入与 `text_paint`/`text_layout` 统计口径。

### 2.4 删除 `SurfaceStore` 双键/epoch 间接层与元数据复制

- 将层表面按 `LayerId` 直接定位（`layers: FxHashMap<LayerId, LayerSurface>`），
  删除 `latest: FxHashMap<LayerId, SurfaceKey>` 双表与 `SurfaceKey` 作为 map key 的每命令克隆。
- `epoch` 如仍被 `CG[FILE]` 失败保留旧表面/外部纹理注册需要，保留为 `LayerSurface` 内部字段；
  不再让所有命令携带 `SurfaceKey`。若证据表明 epoch 可完全由现有版本/失败保留逻辑替代，则删除 epoch。
- `SurfaceView` 保留为查询/诊断用只读投影（含 layer/version/meta），不再作为命令输入必需 DTO；
  `SurfaceSource::Group/Screen` 若只携带 `SurfaceView` 用于查询，简化为 `LayerId` 直接定位。
- 减少每命令 `SurfaceMeta` 克隆（含 `Vec` 字段 `file`/`source_chain`）；
  元数据只在 `CGINFO`/存档/元数据变化时维护，普通像素动作不克隆整份 meta。
- 保留 `SurfaceStore` 的公共能力：资产池、快照表、readback 缓存、scratch buffer 池、
  dirty layer 集合、perf 统计、incremental GPU 上传所需接口。
- **P2（在 P0/P1 稳定后执行）**：让 `GfxState` 层节点直接持有/索引其 CPU 表面
  （`Node` 内保存 `Option<Arc<SurfaceTex>>` 或等价结构），`SurfaceStore` 只作为跨层共享视图/
  快照/资产池，而不是每条命令必经的中间对象。渲染器/会话/捕获从同一表面视图读取。

### 2.5 删除 `SurfaceSession::apply` 兼容入口

- 删除 `SurfaceSession::apply` / `apply_inner` / `prepare_source` / `rewrite_movie_base` /
  `prepare_movie_asset`（电影帧解析与资产注入移到 `GfxState` 的直接 create/reset/load 路径）。
- 测试/引擎中所有 `gfx.drain_surface_commands() + session.apply(...)` 的调用方式删除，
  统一改为：创建 `SurfaceSession::with_store(state.surface_store_handle(), ...)` →
  `state.set_surface_session(session)` → 直接 `consume_events`/`GfxHost` 驱动。
- 保留 `SurfaceSession::update_root_shared` / `materialize_pending` / `compose_screen_now` /
  `read_layer_pixels` / `read_snapshot_pixels` / `layer_size` / `sample_layer` /
  `resolve_asset_shared` / `resolve_ref_shared` / `prune_snapshots` / `register_external_surface` 等
  真实职责方法。

### 2.6 删除重复的采样/资源缓存

- 保留上一轮已做的：删除 `StoreSampler` 第三套 `TextureStore`，`ONMOUSE` 采样统一走
  `SurfaceSession::resolve_ref_shared`。
- 进一步统一渲染器 `TextureStore` 与 `SurfaceSession::textures`：
  - 桌面/headless 只保留一份资产解码缓存；
  - 预取结果能被会话直接提升，避免双份解码与双份内存；
  - 保留 `TextureStore` 的失败条目/问题摘要与诊断时机。
- 删除所有仅用于旧命令队列/旧驱动的兼容字段与测试工具，不保留“以防万一”的第二实现。

---

## 3. 呈现路径对齐（桌面直出）

### 3.1 当前问题

- `WgpuRenderer::render_frame_streaming_with_externals` 渲染到内部 `screen texture`；
- `Engine::screen_texture()` 把该纹理交给 `host-desktop`；
- `host-desktop::Presenter::bind_screen` 采样该纹理，在 `present.wgsl` 全屏 blit pass 写入
  swapchain 当前帧，再 `queue.submit` + `queue.present`；
- 结果：每帧多一个中间 RT、一次全屏采样/绘制、额外一次 bind group 与提交；
  桌面 `draw≈240ms` 卡在 present/acquire 时，engine 内部所有阶段仍显示 <1ms。

### 3.2 目标模型（对齐官方直出）

```text
host-desktop:
  acquire swapchain frame (Bgra8Unorm 等 surface format)
  → 把当前帧 texture/view 作为 present target 交给 Engine/WgpuRenderer
  → WgpuRenderer 规划并编码 passes，screen pass 的 color attachment 直接写该 swapchain view
  → 若需要 egui/调试叠层，在同一 view 上追加 LoadOp::Load 的 overlay pass
  → queue.submit(一次) → queue.present(frame)
  → 桌面路径不做 CPU readback、不创建/复制 screen texture、不再跑 present.wgsl 全屏 blit
```

headless / case / golden / `--shot`：

```text
WgpuRenderer 渲染到内部离屏 screen target
  → 需要结果时 read_now/read 回读 CPU
  → png/display/save 哈希校验与当前完全一致
```

soft 后端：保持 CPU 参考路径，不参与桌面直出。

### 3.3 需要落地的接口改造

- `yu-backend-wgpu` 增加直出入口，例如：
  - `render_frame_to_target(frame, target_view, target_format, target_size, viewport/content_rect, externals)`
    或 `PresentTarget` 结构；
  - 内部 `encode_passes` 支持 screen pass 目标从内部 `TargetSet::screen()` 替换为外部 `TextureView`；
  - 现有 `render_frame_streaming*` / `render_frame_sync*` 保留给 headless/测试/soft oracle，
    但桌面路径不再使用 screen texture 中间产物；
  - `WgpuRenderOutput` 在直出模式下不产生 CPU `Surface`（避免误触发 readback/clone）。
- `yu-engine`：
  - 暴露 `render_to_swapchain_view(...)` 或把 `Presenter` 的当前帧 target 传入 `Engine::tick` 的渲染阶段；
  - 桌面 `screen_identity`/`screen_texture()` 路径删除或仅保留给旧截图兼容；
  - `last_surface` 在桌面正常帧为 `None`（仅 `--shot`/debug/SAVE 需要时按需 readback）。
- `yu-platform/host-desktop`：
  - `Presenter` 删除 `bind_screen`/`present.wgsl` 游戏 blit 逻辑（egui 仍用 egui renderer 画到同一 view）；
  - `draw()` 顺序改为：先 acquire swapchain frame → 调引擎直出到该 frame view → 可选 egui overlay → submit → present；
  - 保持窗口 resize、`content_rect` 保持宽高比（黑边）、viewport 缩放、最小化/冻结态逻辑；
  - 保持 `--no-sound`、输入、调试 UI、spike log 的字段口径；删除无意义的 `draw` 中 screen texture 路径。
- 兼容格式：swapchain format 目前为 `Bgra8Unorm`/`Rgba8Unorm`（非 sRGB）；直出 pass 必须使用同一格式与
  `Clear`/alpha 语义，保证桌面截图与 headless golden 像素一致。

### 3.4 验收

- 桌面运行 spike：`readback_bytes=0`，且 host 不再有 game present blit（`draw` 子阶段只包含
  acquire / engine 直出 / egui / submit / present）。
- 解锁且窗口前台时 desktop 1000 帧 frame pacing 恢复到 60fps 区间（p50≈16.6ms，p95 不出现 240ms 卡顿）；
  若仍卡，按 `acquire`/`submit`/`present` 分段定位，不归因环境。
- headless case / ERIS case / 跨游戏 case 的 `png_sha256`、`display_json_sha256`、`save_state_sha256`
  与删除前逐字节一致。

---

## 4. 执行顺序（先对齐路径，再优化 VM）

### Phase 0：基线冻结与工作区整理

- 先清理/回退上一轮未授权的半改源码（若存在），保证从干净可编译状态开始；
- 记录删除前基线（见 §6.3），保存日志到 `target/tmp/...`；
- 不提交、不推送，除非主人明确指令。

### Phase 1：删除命令 DTO / 队列 / Driver / 服务转发（§2.1–§2.3、§2.5、§2.6）

- 先让 `yu-gfx` 库编译通过（删除类型/字段/方法 + 直接 store 方法 + 具体 `SurfaceSession` 归位）；
- 再改 `yu-engine` 装配（去掉 `SessionServices`、`set_surface_services`、tick 中 drain）；
- 再改 `yu-render/wgpu`（`render_service.rs` 不再用 `SurfaceCommand`/`SurfaceSink`）；
- 最后迁移所有测试与示例（§5），一次性删除兼容队列路径，不留双实现。

### Phase 2：层表面直接化与存储收口（§2.4）

- 去掉 `SurfaceKey`/`latest` 双表与命令 key 克隆；层节点直接索引当前表面；
- 元数据/版本/dirty 与表面像素同源；保留增量 GPU 上传与 COW 语义；
- 验证：同 tick `COPY2 → SAVE`、`CG[FILE]` 失败保留旧面、根组物化、快照 COW 全部通过。

### Phase 3：桌面呈现直出（§3）

- `WgpuRenderer` 增加直出 target；`host-desktop` 改为先 acquire 再让引擎画到 swapchain view；
- 删除 host 全屏 blit；egui overlay 仍可叠加；
- 验证桌面 spike/像素/哈希/窗口行为，headless 路径不受影响。

### Phase 4：路径对齐后的全量证据回归

- 所有 golden/case/跨游戏/ERIS/soft/wgpu 测试通过；
- 确认生产路径只有一条（直接表面 + 直出呈现），没有 `SurfaceCommand`/`SurfaceDriver`/
  `SurfaceServices`/`surface_commands`/host blit 残留。

### Phase 5：性能攻坚（路径对齐并稳定后才做）

按数据排序，逐项做 A/B 与逐位对拍：

1. **VM 热路径**：
   - 继续扩大 Plan IR 覆盖，降低 81 万级 slow 切换（`IFBLEND`/`CG`/`CGACT`/`LOAD`/`VARACT`/
     `WORD`/`RETURNCODE`/`LET.lvalue` 等）；
   - 收紧 `IF`/`LET`/`INT`/`GOSUB`/`RETURN`/`LOOPEND` 固定开销；
   - 评估 `command_hits` 计数是否仅在诊断开启时维护；
   - 保留 `--plan-ir=off` 参考解释器与逐事件对拍。
2. **CPU 图像动作**：
   - `SIZE2` 双线性（减少线程创建、持久 worker/池化、循环优化）；
   - `TRANSITION` 半透明通用路径；
   - 缓冲复用、同尺寸/空操作跳过（必须逐像素等价）。
3. **资产解码**：
   - 统一 `TextureStore` 后启用真正的预取/并行解码，消掉首帧 ~196ms 同步解码尖峰；
   - 不改变缺资产诊断时机/内容。
4. **渲染与呈现 CPU**：
   - 减少每帧 HashMap/set 构建与临时分配；
   - 绘制合并/绑定组复用；保持 `readback_bytes=0`。
5. **文本与根组物化**：
   - 字形缓存命中率（当前约 0.646）与每字形开销；
   - 根/组按需物化、避免不必要的整张 CPU 合成。

---

## 5. 测试迁移策略（删除的配套，不是削弱测试）

- `surface_commands()` 断言全部迁移到真实表面状态：
  - 用 `gfx.surface_store_handle()` 读取 `SurfaceStore` 的 `pixels_by_id` / `layer_by_id` /
    `snapshot` / `stats` / `dirty_layers` / `version`；
  - 顺序类断言改为验证最终像素/快照内容、版本变化或表面存在性；
  - “未发出 COPY/Image”类断言改为验证目标表面像素/版本未变化；
  - 文本顺序（`AB → COPY2 → C`）改为验证 COPY2 快照像素含 `AB` 且不含 `C`；
  - 重复 `CGACT[TEXT]` 不合并改为验证命令时刻表面写入结果/版本变化。
- 官方证据测试的**意图与断言强度不降低**：测试名、场景、期望像素/存档/诊断保持；
  只替换观察方式（从命令 DTO 改为表面真值）。
- 迁移 `yu-engine/tests/capture_snapshot.rs`、`yu-render/wgpu/tests/{v2_surfaces,external_texture}.rs`、
  `yu-render/soft/tests/transition_alpha.rs` 等直接会话测试：
  - 统一 `SurfaceSession::with_store` + `GfxState::set_surface_session`；
  - 删除 `drain_surface_commands()` / `session.apply(cmd)`。
- 更新或删除依赖旧队列的 examples/probe 工具；若保留诊断用途，改为读取真实 store/layer 状态。
- 缺样本/GPU 显式 SKIP 并计数；禁止空跑通过。

---

## 6. 验证与验收

### 6.1 编译与单测

```text
cargo check --workspace --all-targets --locked --offline
cargo test -p yu-gfx --locked --offline
cargo test -p yu-render-core --lib --locked --offline
cargo test -p yu-rt --lib --locked --offline
cargo test -p yu-engine --tests --locked --offline
cargo test -p yu-backend-soft --tests --locked --offline
cargo test -p yu-backend-wgpu --tests --locked --offline
cargo test -p yu-cli --lib --locked --offline
```

### 6.2 证据与真实游戏回归

- `<game-a>` 对应 case（`--bench --perf-probe`）PASS，`png_sha256` / `display_json_sha256` /
  `save_state_sha256` 与删除前一致；
- 跨游戏样本 case（占位：`<v479-x>` / `<v479-kuro>` / `<sample-v289>`）PASS；
- `<project-eris>` case `--all` 9/9 PASS；
- 桌面运行 spike：`readback_bytes=0`、只上传脏层、无 host game blit；
- 桌面前台 frame pacing 有效采样（不再受锁屏/未前台影响）。

### 6.3 删除前基线（2026-12-22，release，单进程顺序）

`<game-a>` 对应 case `--bench --perf-probe`：

- wall **4.48s** / engine_tick **3400.8ms** / engine_render **1064.6ms**
- p50 1.63ms / p95 7.52ms / p99 18.30ms / max 195.85ms
- `[caseperf] surface apply=1023.49ms`
  - slow `size` 38.6ms / `size2` 199.9ms / `transition` 164.9ms
  - assets resolve 160 / 310.57ms（misses=19）
  - text_paint 127.15ms / 543 calls，glyph cache 0.646
  - update_root 76.29ms；materialize 6 次 / 39.03ms
- 增量上传：uploads avg 0.4/帧（旧 3.92），upload_bytes avg 1.15MB/帧（旧 11.14MB），
  readback_bytes=0
- 桌面旧路径异常：`draw≈240ms` 卡在 host present/blit，engine 阶段 <2ms（待直出后复测）

### 6.4 删除阶段验收（Phase 1–4）

- 生产代码中 `grep -R "SurfaceCommand\|SurfaceDriver\|SurfaceServices\|surface_commands\|emit_surface\|set_surface_driver\|set_surface_services" crates/`
  无残留（测试迁移后同样无依赖；允许保留 `SurfaceReadback` 等真实查询接口）。
- `grep -R "present.wgsl\|bind_screen\|screen_texture" crates/` 在桌面路径无游戏帧 blit 残留
  （仅 headless/screenshot 或 soft 参考路径允许）。
- 只有一条表面执行路径：命令处理体 → 具体 store/session 方法 → 层表面；
  只有一条桌面呈现路径：swapchain frame view → 引擎直出 pass → submit/present。
- 删除后重跑 §6.3 基线：性能不得回退（噪声外），像素/存档/诊断哈希逐字节一致。

---

## 7. 风险、边界与回退

- **最大风险**：删除兼容路径时大量测试编译失败。处理原则：先改库 API，再迁移测试断言到真实表面状态，
  不允许通过保留旧队列/DTO 绕过；不允许删减证据测试。
- **共享 `SurfaceStore` 的 `RefCell` 重入**：保持单线程顺序调用；出现重入 panic 时调整调用顺序，
  不退回双 store/双队列。
- **桌面直出与 headless 的差异**：桌面直出只改变 screen pass 的 render target 与 present 路径；
  所有像素公式、`CompositorFrame` 投影、CPU 表面动作不变，headless golden 必须完全一致。
- **`--shot`/截图/SAVE**：需要 CPU 像素时按需 readback 或从表面 store 读取，不因桌面直出而丢失；
  桌面正常帧不得为了截图兼容每帧 readback。
- **不新增环境变量开关**：默认路径就是新路径；需要对照的参考实现（`--plan-ir=off`、soft oracle）
  通过显式 CLI/测试选项选择，不进入生产默认路径。
- **回退方式**：代码回退；不保留运行时双路径开关。

---

## 8. 任务拆解清单（执行时逐项勾选）

- [x] Phase 0：清理半改工作区，记录基线（日志/JSON/CSV）
- [x] 删除 `SurfaceCommand` / `SurfaceCommandKind` / `SurfaceSink` / `MockSurfaceSink`
- [x] 删除 `emit_surface` / 命令队列 / `surface_versions` 冗余
- [x] 删除 `SurfaceDriver` / `GfxHost` drain / `set_surface_driver`
- [x] 将 `TextComposer` / `TextureStore` / `RenderTuning` / `SurfaceSession` / `png_libpng` 归位 `yu-gfx`
- [x] 删除 `SurfaceServices` trait 与 `SessionServices`；`GfxState` 持有具体 `SurfaceSession`
- [x] `record_apply` 迁入共享 `SurfaceStore`；`perf_snapshot` 改读 store
- [x] `SurfaceStore` 改为具体 inherent 方法，删除 `SurfaceSink::apply`
- [x] `SurfaceStore` 去 `SurfaceKey` 双表/命令 key 克隆（epoch 收进条目）
- [x] 删除 `SurfaceSession::apply` / 兼容 prepare/rewrite 路径
- [x] 统一渲染器/会话 `TextureStore`（B1 已落地：`SurfaceSession`/`WgpuRenderer` 共享唯一 `Rc<RefCell<TextureStore>>`，删除 `insert_shared`/`cached_shared`/`provide_asset_arc`/双预取；`SurfaceStore.asset_refs` 弱引用投影 + 周期清理；回归见 `yu-gfx` `asset_weak` 与 `surface_store` 单测）
- [x] 迁移全部测试与示例到真实表面状态断言
- [x] `WgpuRenderer` 增加直出 swapchain target 接口
- [x] `host-desktop` 删除游戏帧全屏 blit，先 acquire 再让引擎直出
- [x] 桌面 spike 验证：无 blit、readback=0、帧率恢复
- [ ] 全量测试 + `<game-a>` / 跨游戏 / `<project-eris>` 9/9 / 哈希逐字节一致（当前门禁 RED：`<project-eris>` case 9/9 FAIL、跨游戏 pre-cf119ae expected 4/4 FAIL；经 cf119ae 基线构建对拍确认 actual 与当前逐字节一致、非 B/C 新增漂移；`yu-gfx eris_first_screen` 本轮 4/4 passed；2026-12-23 主人豁免旧测试/golden 不更新，退出条件 2 未满足）
- [ ] 统一像素容器（`Surface`/`Texture`/`PixelSurface`/`CapturedImage`）（`PixelSurface`/`Surface` 已为 `yu_gfx::Texture` 别名；`CapturedImage` 跨层 DTO 待评估）
- [x] 统一 `TextureStore` / `TextComposer` / `FontSource` 单实例与缓存（B1/B2 已落地：共享唯一 store/composer，删除双实例/双预取/二次 warm；启动字体枚举 2→1 次；回归见 `yu-gfx/tests/asset_weak.rs`、`text_compose` 配置单测、`yu-engine/tests/patch_font_boot.rs` 共享/重启用例）
- [ ] 删除 `RenderService`、合并 wgpu 三份 `ReadbackCache` 与多套快照/层登记（部分完成：`RenderService`/`WgpuSnapshotSource`/`screen_surface` 已删；三份读回缓存合并为 `ReadbackPool`（流式槽 + 最多 2 同步槽）；`snapshot_registry` 死镜像删除；`GfxState`/`SurfaceStore`/`TargetSet` 三处快照登记分属显示元数据/CPU 像素/GPU 纹理并已在代码注明；`present.rs` 每帧临时集合留 Phase 5）
- [x] 收敛 `GfxState` `snapshot_*`/`surface_versions`/`surface_epochs` 重复元数据（`surface_versions`/epoch 已删；5 张 `snapshot_*` 表已合并为单一 `SnapshotMeta` 表）
- [ ] VM：合并参考 handler / Plan IR 语义实现，消除重复 `fill_cmd` 与 slow 切换（部分完成：LET 复杂左值/动态 GOSUB/GO 并入 FastOp，共享表达式栈机；ERIS symptom `slow 53239→51518`；`SAVE/LOAD/FONT/SOUND/INFO/FILE/MATH/TASKINFO` 等剩余 Slow 站点需逐命令证据，留独立 gate）
- [ ] VM：合并/按需化 `command_hits`/`prof_*`/plan 计数与双值存储/帧结构（部分完成：计数按需开关、sysvar/other 启动期预编译、`ParamTable` 共享 `Arc`；`ExecState`/`TaskNode` 双 pc、`GosubFrame`/`V555Frame` 与任务 TINT/TFLT/TSTR 经审计保留/延后，高风险独立 gate）
- [x] 统一 CP932 边界、图片头探测、命令/参数元数据、编码检测入口（C-01..C-04 已落地：`YscmTable.format: Arc<CommandTable>`、`BootTables.yscm`/`ParamTable` 共享 `Arc`、编码检测迁入 `yu-format::codec::text_encoding` + `yu-vfs` 薄 re-export、图片头/扩展名工具归位 `yu-format`；C-05 热路径派生名字缓存保留并明确共享源）
- [ ] 收敛 `yu-save` 图片块/像素转换、`yu-sound` 公共音频核心、host/CLI 重复 harness（部分完成：`image_block::encode` 就地交换、`png_bytes_rgba` 去 restore clone、`wav_chunk` 去重、`host-android` 4 个重复死文件删除、CLI `stats.rs`/`HostTuning::apply_to_options`；OGG 整段/流式与 mixer/movie 混音、bench/case/desktop/run 帧循环保留后续音频/harness 清理项）
- [x] 更新 `PROGRESS.md`（成果记录与原始命令/结果）
- [ ] Phase 5：VM / 图像动作 / 资产解码 / 渲染性能攻坚（路径对齐之后）
