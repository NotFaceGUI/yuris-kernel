# v2 前序残留清理 · 批次 0/A 审计与基线（未提交草案）

> **当前状态（2026-12-25 更新）**：本文件 §0 的旧回放 golden 门禁 RED 记录已于 2026-12-25 T1 退役并重建：`<project-eris> case --all` 9/9 PASS、`eris_first_screen` 4 passed、`v2_surfaces` 13 passed；§0 的 RED 结论仅作为历史审计快照，不代表当前状态。另 T3 已收口尺寸/内存上限与 `png_libpng` 错误边界（见 `DIV-GFX-111`）；T4 语义残余取证按范围校正作废（v2 主要范围为表面模型与字体重构）。

> 日期：2026-12-23；分支 `v2-rewrite`；HEAD `cf119ae`。
> 范围：仅做批次 0 正确性门禁核对、批次 A 清单复核/全仓遗漏审计、四类桌面 release 基线采集。
> **本轮未修改任何产品源码、golden、游戏数据/样本，未执行 git 写操作**；被跟踪/拟入库文档只使用占位符
> （`<game-b>`、`<project-eris>`、`<v555-1>`、`<repo>` 等）。
> 原始日志/CSV/JSON/脚本在未跟踪目录 `target/tmp/pre-perf/`（临时 case/脚本不入库）。

---

## 0. 批次 0 正确性门禁记录（历史快照；旧回放门禁已于 2026-12-25 T1 退役重建）

1. `cargo build --release -p yu-cli --locked --offline` → **exit 0**（2.71s 增量为当前 HEAD，`target/tmp/pre-perf/build-release.log`）。
2. `cargo check --workspace --all-targets --locked --offline` → **exit 0**（`target/tmp/pre-perf/cargo-check.log`，含既有 warning：`yu-engine` 8 条、`yu-host-desktop` 1 条 `Direct(FrameReport)` 字段未读、`yu-font`/`freetype-sys` 既有 warning）。
3. `<project-eris>` `case --all`（release）→ **0 passed; 9 failed; 9 total**（原始输出 `target/tmp/pre-perf/case-eris-all.log`）：
   - 9 个用例全部 `display_json_sha256` 不等（9/9）；
   - 9 个用例全部 `ops_total` 不等（如 `first-screen` 5→3、`record-events-off` 5→3、`save-load-loop` 25→22、`save-title-flow` 112→13、`symptom-enter-story` 124→23、`symptom-ingame-config` 135→36、`symptom-ingame-save` 151→52、`title-config-back` 112→13、`until-visible` 5→4）；
   - `symptom-ingame-config`/`symptom-ingame-save` 的 `png_sha256` 不等（2/9）；
   - `save-load-loop`/`save-title-flow` 的 `save_state_sha256` 不等（2/9）。
4. `cargo test -p yu-gfx --tests --locked --offline --no-fail-fast` → **2 failed**，均为 `tests/eris_first_screen.rs`（`eris_first_screen_display_list`、`eris_first_screen_with_synchronous_info_queries`，`total ops` left=4 right=5）；其余 yu-gfx 套件通过（`target/tmp/pre-perf/test-yu-gfx.log`）。
5. `cargo test -p yu-engine --tests --locked --offline --no-fail-fast` → lib 107 passed、其余集成通过；仅 `tests/export.rs` 2 项因首次执行时 `TEMP` 指向不可写临时目录导致建目录被拒（环境路径权限，非代码）失败；改用 `<side-repo>/workbench/tmp`（AGENTS 指定可写 tmp）复跑 `cargo test -p yu-engine --test export` → **3 passed; 0 failed**（`target/tmp/pre-perf/test-yu-engine-export.log`）。

**归因（已记录；主人已豁免不更新 golden，不擅自改 expected）**：
- `cf119ae` 改了三类可观察语义：`CG[FILE]` 透明灰归一化（DIV-GFX-109）、`CGACT` 组/根 `ID` 命令内前置重算（DIV-GFX-110）、`TASK` 仅在 `RESTART` 存在时续帧/`RESTART=0` 也续帧（DIV/RT 语义）。
- 该提交只更新了单元测试和 PROGRESS，**没有更新 `cases/*.json` 的 expected 哈希，也没有更新 `yu-gfx/tests/eris_first_screen.rs` 的 ops 期望**；PROGRESS 的验证段也只列了单元测试，没有真实样本 case 通过记录。
- 因此当前失败更像是 `cf119ae` 语义修复后的 **golden 漂移**，而非本轮改动导致；但“更新 golden”本身属于正确性判断，必须先经主人确认/备份并按官方证据复核（不得直接 `--update` 掩盖潜在回归）。
- **2026-12-23 主人裁决/豁免**：主人明确指示“测试不用管，继续按任务书一口气清理完”。因此批次 B/C 在**不修改 `cases/*.json`、不更新 `eris_first_screen` 期望、不修改 golden/游戏样本**的前提下继续实施；上述门禁保持 **RED** 并原样挂账，任务书退出条件 2“正确性零回归（全部 golden 通过）”**尚未满足**，不得在后续汇报中宣称门禁已恢复或全绿。

---

## 1. §1.1 与 v2 任务书 §8 逐项状态表

> 说明：本节表格是 **批次 A 在 HEAD `cf119ae` 上的审计快照**（用于证明审计发现）；批次 B/C 落地后的最新状态以 §5 为准，本文不把旧的“未开始/部分”当作当前结论。

状态口径：`已完成` = 代码/grep/基线可直接核实；`部分` = 已做一部分且仍有明确残留；`未开始` = 尚未落地；`失效` = 文档勾选/声明与当前代码或门禁不符。

### 1.1 任务书 §1.1 已知待收尾清单

| # | §1.1 条目 | 状态 | 核实证据（当前 HEAD） |
|---|---|---|---|
| 1 | `TextureStore` 统一：渲染器与会话仍是两套缓存，用 `Arc<Texture>` 桥接 | **未开始（有桥接，双实例仍在）** | `crates/yu-engine/src/engine.rs:1475` 创建 store 交给渲染器；`crates/yu-gfx/src/surface_session.rs:455` 另建 `TextureStore::new_with_tuning`；`texture_store.rs:951/958` `cached_shared`/`insert_shared`；`surface_store.rs:420` `provide_asset_arc`；`engine.rs:2636-2695, 2853-2887` 反向共享；`engine.rs:2519-2525` 渲染器与会话各提交一次 `prefetch_assets`；`surface_store.rs:213` 还有第三张 `assets` 表且无清理/回收 |
| 2 | `TextComposer`/`FontSource`：会话与渲染器两套实例，系统字体枚举重复入口 | **未开始（双实例证实）** | `wgpu/src/lib.rs:538` 渲染器 `TextComposer::with_tuning`；`surface_session.rs:456` 会话另一份；`text_compose.rs:717-737` 各自 `FontSource::load_system_fonts()`；`engine.rs:1539-1541, 1601-1605, 1642-1657` 分别 warm/枚举/配置两份；桌面基线每次启动日志均出现 **2 次** `[font] system fonts: 248 faces enumerated`（如 koto-normal 87ms + 75ms） |
| 3 | 像素容器：`CapturedImage` 跨层 DTO 与 `Texture`/`PixelSurface` 仍待评估/收敛；`Surface`/`PixelSurface` 已是 `yu_gfx::Texture` 别名 | **部分** | `crates/yu-gfx/src/surface.rs:146` `PixelSurface = Texture` 别名；`crates/yu-render/core/src/surface.rs:7` `Surface = Texture` 别名（实为 re-export 链）；`crates/yu-rt/src/event.rs:929-936` `CapturedImage` 仍独立；`crates/yu-engine/src/capture.rs:58-74, 88-92` 与 `yu-save/src/image_block.rs:143-176` 仍做 DTO/像素转换与克隆 |
| 4 | wgpu：`RenderService`/`screen_surface`/`WgpuSnapshotSource` 已删，但三份 `ReadbackCache` 与 `TargetSet` 快照登记/`LayerSurfaces` 多套登记统计待合并 | **部分** | `RenderService`/`WgpuSnapshotSource`/`screen_surface`（引擎字段）/`bind_screen`/`present.wgsl` 全仓 grep 无桌面残留；`wgpu/src/lib.rs:306-311` 仍三份 `ReadbackCache`；`lib.rs:325-327, 407-414` `snapshot_registry` 仅写不读（死镜像），`lib.rs:676` 仅 clear；`surfaces.rs:189-191` `LayerSurfaces` 已退化为纯 stats，但 `Contents`/`TargetSet`/`surface_uploads`/`snapshot_meta`/`SurfaceStore.snapshots` 仍多套登记；`TargetSet::snapshots` `textures.rs:505-573` |
| 5 | 编码/元数据：CP932 边界/隧道/YCG-YDG/`Codec`/`YscmTable` 二份已归位，但自动编码检测入口、`ParamTable` 共享实例等仍待审计 | **部分，且有文档/代码不一致** | `yu-rt/src/cp932_text.rs` 薄委托 `yu_format::Codec`；`yu-rt/src/image.rs:17-24` YCG/YDG 委托 format，但 PNG/BMP/GIF/JPEG/WebP 头解析仍在本地 51-126 行；`yu-vfs/src/codec.rs` 已 re-export format `Codec`；**但 `yu-rt/src/tables.rs:128-135` 仍有 `YscmTable.format: CommandTable` 字段并在 `:853/:941` 使用**（与 PROGRESS `V2-VM-REDUNDANCY-2` “删除 format 字段”不符）；`yu-gfx/src/table.rs:49-51` `ParamTable::from_tables` 整份 `clone()` `YscmTable` 并另建 `names` 投影；`yu-gfx/src/state.rs:578-591` 又复制 `cg_names/cgact_names/cgend_names/menu_names` |
| 6 | `yu-save` 图片块/像素转换、`yu-sound` 公共音频核心、host/CLI 重复 harness 未收敛 | **未开始/部分** | `yu-save`: 布局唯一表在 `profile.rs`（已完成），但 `image_block.rs:143-176` `swap_rb` 新分配+整图拷贝、`:293` 读侧再换、`capture.rs:88-100` clone+PNG 编码；`yu-sound`: `decode.rs:79` 与 `meta.rs:392` 重复 `wav_chunk`，整段 `decode.rs:107-120` 与流式 `stream.rs:177/534` 两套 OGG/Opus 解码，`mixer.rs:155` 与 `movie.rs:181` 两套重采样/混音循环；host 平台 `host-android` 与 `host-mobile` 的 `sound.rs`/`logging.rs`/`movie.rs`/`present*.wgsl` 字节完全相同；CLI `bench.rs:636`/`case.rs:463`/`desktop.rs:291`/`run.rs:161` 四处自建 `EngineOptions` 与 tick 循环/统计/分位数 |
| 7 | VM：参考 handler/Plan IR 大部分已合并，剩余 Slow 站点、参考表达式与 `ExprProgram` 两套求值器、`ExecState`/`TaskNode` 双 pc、`GosubFrame`/`V555Frame`、`VarStore`/任务寄存器等双存储待审计/收敛 | **部分** | Plan FastOp 已覆盖 Lot；`plan_exec.rs:1055-1494` `compile_cmd_plan` 仍有 `_ => slow("handler")`（`:1493`）；ERIS case 运行期 Slow `[planir-cov]`：SAVE/LOAD/LET.lvalue/GOSUB label/FONT/SOUND/SOUNDINFO/FILEINFO/GO dynamic/MATH/TASKINFO/FILEACT 等；参考 `vm.rs:3353` `eval_window` 与 Plan `ExprProgram` `plan/mod.rs:105-147` / `plan_exec.rs` 并存两套求值；`ExecState` `vm.rs:567-608` vs `TaskNode` `task.rs:178-204` 双 `script_id/pc`（`vm.rs:3897-3899` 每次同步），`exec` map + `exec_slot` 双持有（`vm.rs:780-788`）；`GosubFrame` 内嵌 `Option<Box<V555Frame>>`（`vm.rs:449-473`）；`VariableStore`（`value.rs:737`）与任务寄存器 `task_ints/floats/strs`（`vm.rs:587-589`）需按官方语义确认是否收敛 |
| 8 | P2 深层项未做：层节点直接持有/索引表面、渲染临时集合复用、旧统计/只读投影并入权威表等 | **未开始（只评估，不默认实施）** | `GfxState.nodes` 与 `SurfaceStore.layers` 双结构（`state.rs:268, surface_store.rs:208/342`）；`present.rs:124-259` 每帧新建 `live_ids`/`referenced_ids`/`layer_index`/`live_upload_ids`/`vertices`/`planned_passes`/`transition_*`/`bases`/`live_offscreen`；`state.rs:383-398` 4 套投影缓存（`frame_cache`/`sorted_cache`/`windows_cache`/`diags_cache`） |
| 9 | 移动端直出（Android/iOS internal screen texture）未切桌面直出 target，单列 deferred | **未开始（deferred）** | `host-mobile/src/lib.rs:2054` 仍 `engine.screen_texture()` + `present_blit`；`host-android/src/present.rs`/`present.wgsl` 仍 blit；`engine.rs:4414` `screen_texture()` 保留；无 Android/iOS 设备本轮 SKIP |
| 10 | `cf119ae` 的 `CGACT` 组/根前置重算属官方语义正确性成本，后续审计/基线需识别其开销，不得为性能改回错误语义 | **已实现（性能成本已识别，优化候选 H-14）** | `state.rs:3932-3960` `compose_cgact_group_if_needed`；`surface_session.rs:564-635` `compose_group_current`（子组先 `materialize_pending`，仍全量 `compose_frame`）；基线 ERIS `bench --perf-probe`：`materialize calls=5 / 50.72ms` / 300f；ERIS case `symptom-enter-story`：`materialize=8 / 101.41ms`；不得回退该语义 |

### 1.2 v2 任务书 §8 勾选清单逐项复核

| # | §8 条目 | 勾选状态（文档） | 当前实际状态 | 证据/说明 |
|---|---|---|---|---|
| 1 | Phase 0：清理半改工作区，记录基线 | `[x]` | **完成（历史）**，本轮已重采当前 HEAD 基线 | `git status` 仅本任务书未跟踪；基线在 `target/tmp/pre-perf/` |
| 2 | 删除 `SurfaceCommand`/`SurfaceCommandKind`/`SurfaceSink`/`MockSurfaceSink` | `[x]` | **已完成** | 全仓 grep 无生产残留（仅 `yu-gfx/tests/info_query.rs:2100` 测试局部结构同名 `StoreSampler`，非旧路径） |
| 3 | 删除 `emit_surface`/命令队列/`surface_versions` 冗余 | `[x]` | **已完成** | 全仓 grep 无命中 |
| 4 | 删除 `SurfaceDriver`/`GfxHost` drain/`set_surface_driver` | `[x]` | **已完成** | 全仓 grep 无命中 |
| 5 | 将 `TextComposer`/`TextureStore`/`RenderTuning`/`SurfaceSession`/`png_libpng` 归位 `yu-gfx` | `[x]` | **已完成** | `yu-render/core/src/*` 为薄 re-export shim；实现位于 `yu-gfx` |
| 6 | 删除 `SurfaceServices` trait 与 `SessionServices`；`GfxState` 持有具体 `SurfaceSession` | `[x]` | **已完成** | 全仓 grep 无命中；`state.rs:417-418` 持有 `Rc<RefCell<SurfaceSession>>` |
| 7 | `record_apply` 迁入共享 `SurfaceStore`；`perf_snapshot` 改读 store | `[x]` | **已完成** | `surface_store.rs:281-298`；`surface_session.rs:467-490` |
| 8 | `SurfaceStore` 改为具体 inherent 方法，删除 `SurfaceSink::apply` | `[x]` | **已完成** | 全仓 grep 无 `SurfaceSink` |
| 9 | `SurfaceStore` 去 `SurfaceKey` 双表/命令 key 克隆（epoch 收进条目） | `[x]` | **已完成** | grep 无 `SurfaceKey`/`latest` 双表/`surface_epochs`/`surface_versions`；`surface_store.rs:208` 单表 `layers: FxHashMap<LayerId, LayerSurface>` |
| 10 | 删除 `SurfaceSession::apply`/兼容 prepare/rewrite 路径 | `[x]` | **已完成** | grep 无 `SurfaceSession::apply`/`rewrite_movie_base` 等；会话直接命令方法 |
| 11 | 统一渲染器/会话 `TextureStore`（仍两套缓存桥接） | `[ ]` | **未开始（确认残留）** | 见 §1.1 #1；B1/H-07 |
| 12 | 迁移全部测试与示例到真实表面状态断言 | `[x]` | **基本完成** | 测试经共享 store/session；未发现旧表面命令 DTO 断言；旧 probe examples 已迁移/清理（建议 B4 再 grep 复核） |
| 13 | `WgpuRenderer` 增加直出 swapchain target 接口 | `[x]` | **已完成** | `wgpu/src/lib.rs` `DirectRenderTarget`/`render_frame_to_target`；`engine.rs` `tick_to_target` 等 |
| 14 | `host-desktop` 删除游戏帧全屏 blit，先 acquire 再让引擎直出 | `[x]` | **已完成** | grep 无 `present.wgsl`/`bind_screen`；`host-desktop/src/lib.rs` acquire→直出→egui→submit |
| 15 | 桌面 spike 验证：无 blit、readback=0、帧率恢复 | `[x]` | **已完成（本轮复测）** | 四场景桌面 release `readback_bytes` 合计均 **0**；稳态 p50≈16.6ms/p95≈17.1ms（见 §3）；host 无游戏 blit |
| 16 | 全量测试 + `<game-a>`/跨游戏/`<project-eris>` 9/9/哈希逐字节一致 | `[x]` | **失效（当前 HEAD 门禁 RED）** | 本轮 `<project-eris> case --all` **9/9 FAIL**、`yu-gfx eris_first_screen` 2 FAIL；见 §0，需主人裁决 golden/语义后再恢复 |
| 17 | 统一像素容器（`Surface`/`Texture`/`PixelSurface`/`CapturedImage`） | `[ ]` | **部分** | 别名完成；`CapturedImage` 仍跨层 DTO；B4/P2 评估 |
| 18 | 统一 `TextureStore`/`TextComposer`/`FontSource` 单实例与缓存 | `[ ]` | **未开始** | 见 §1.1 #1/#2；B1/B2 |
| 19 | 删除 `RenderService`、合并 wgpu 三份 `ReadbackCache` 与多套快照/层登记 | `[ ]` | **部分** | `RenderService`/`WgpuSnapshotSource`/`screen_surface` 已删；三份 `ReadbackCache` + `snapshot_registry` 死镜像 + 多套快照登记仍在；B3 |
| 20 | 收敛 `GfxState` `snapshot_*`/`surface_versions`/`surface_epochs` 重复元数据 | `[x]` | **已完成** | `state.rs:411` 单一 `snapshot_meta: BTreeMap<CopyId, SnapshotMeta>`；`surface_versions`/`surface_epochs` 无命中；但快照生命周期仍分散在 `state`/`SurfaceStore`/`TargetSet` 三处（B3 观察项） |
| 21 | VM：合并参考 handler/Plan IR 语义实现，消除重复 `fill_cmd` 与 slow 切换 | `[ ]` | **部分** | FastOp 大量覆盖；剩余 Slow 列表见 §2 V-* 与基线 `[planir-cov]`；C |
| 22 | VM：合并/按需化 `command_hits`/`prof_*`/plan 计数与双值存储/帧结构 | `[ ]` | **部分** | 计数按需化、sysvar/other 启动期预编译已完成；双值存储/帧结构待审计收敛；C |
| 23 | 统一 CP932 边界、图片头探测、命令/参数元数据、编码检测入口 | `[ ]` | **部分，含文档失实点** | CP932/隧道/YCG-YDG/vfs Codec 已收敛；`YscmTable.format` 仍在（PROGRESS 声称已删）；编码检测两套；`ParamTable` clone；PNG/BMP/GIF/JPEG/WebP 头仍双处；B4 |
| 24 | 收敛 `yu-save` 图片块/像素转换、`yu-sound` 公共音频核心、host/CLI 重复 harness | `[ ]` | **未开始/部分** | 见 §1.1 #6；B4 |
| 25 | 更新 `PROGRESS.md`（成果记录与原始命令/结果） | `[x]` | **历史已更新；本轮将追加批次 0/A 记录** | 新增本审计文档与 PROGRESS 记录；不覆盖历史 |
| 26 | Phase 5：VM/图像动作/资产解码/渲染性能攻坚 | `[ ]` | **未开始（本任务不做重型优化）** | 本轮只采集基线与候选排序；见 §3/§4 |

---

## 2. §1.2 遗漏审计清单（文件/证据/判定/风险/建议批次）

判定：`已确认残留`/`需修改`/`明确保留（证据）`/`延后（理由）`。编号用于后续 B/C/D 批次引用。

### A. 双缓存/双实例/单一真源

| ID | 模块/文件与证据 | 判定 | 风险 | 建议批次 |
|---|---|---|---|---|
| A-01 | **TextureStore 双实例 + 桥接 + 双预取**：`engine.rs:1475`（渲染器 store）与 `surface_session.rs:455`（会话 store）；`engine.rs:2647/2689/2690/2864/2881/2882` 用 `insert_shared`/`cached_shared`/`provide_asset_arc` 互换；`:2519-2525` 渲染器与会话各自 `prefetch_assets` 同一 `keys`；`texture_store.rs:951/958` 桥接方法；`surface_store.rs:420` | **需修改（已确认残留）** | 同 key 二次解码/双份预取池/双份内存；缓存回收与诊断不同步；快进/密集场景解码与内存预算翻倍 | **B1 / H-07** |
| A-02 | **SurfaceStore 第三张资产表无回收**：`surface_store.rs:213` `assets: FxHashMap<Vec<u8>, Arc<Texture>>`；`:409/436` 仅插入；全文件无 `assets.clear/retain/remove`；`surface_session.rs:156/197/235-252` `FrozenScene`/`SceneFreezer` 又有资产缓存；`assets` 只在新建 store 时清空 | **需修改（正确性/内存风险）** | 长会话资产永不释放（即使 TextureStore LRU 淘汰），内存持续增长；双真值（两 store 能否解析同一 key 可能不同） | **B1** |
| A-03 | **TextComposer/FontSource 双实例**：`wgpu/lib.rs:538` + `surface_session.rs:456`；`text_compose.rs:689/726` 各自枚举系统字体；`engine.rs:1539-1541`/`1642-1657` 两套配置/warm；桌面日志每次 2 次 `system fonts: 248 faces enumerated`（`target/tmp/pre-perf/desktop/*.jsonl`）；`font_enum=0.0ms` 却 `text_warm=80-87ms`，第二次枚举（75-79ms）未计入 startup 分段 | **需修改（已确认残留）** | 启动多 ~75-85ms；字体选择/补丁字体/隧道/渲染缓存可能不一致；字形缓存/统计只来自会话一份，渲染器一份闲置但占内存 | **B2 / H-09** |
| A-04 | **渲染器 TextComposer 仅做字体元数据/配置**：`engine.rs:1137-1155` 的 `text_composer()` 用于 `set_default_font`/`host_default_cp932`/`engine_default_names`/隧道/变换/force_font；`surface_session.rs:1014/1049` `paint_text`/`paint_text_glyph` 才是实际绘制；`wgpu/lib.rs:590/630/636/642/647` | **需修改（B2 收敛依据）** | 两份实例必须手工保持配置同步（`engine.rs:1642-1680` 复制配置），漏一处即像素/字体列表不一致 | **B2** |
| A-05 | **层元数据双结构**：`GfxState.nodes: FxHashMap<LayerId, Node>`（`state.rs:268`）与 `SurfaceStore.layers` + `SurfaceMeta`（`surface_store.rs:208,342`）；`GfxState.frame()` 输出 `Arc<Layer>`（`state.rs:1757-1763`） | **延后（P2 深层评估）** | 双份状态同步/每命令查表 clone；但删除涉及面广，先做 B/C 低风险项 | **D / H-11** |
| A-06 | **快照登记多份 + 死镜像**：`GfxState.snapshot_meta`（`state.rs:411`，元数据）、`SurfaceStore.snapshots`（`surface_store.rs:209`，CPU 像素版本）、`TargetSet.snapshots`（`textures.rs:505-573`，GPU 纹理）、`snapshot_registry`（`wgpu/lib.rs:325-327, 407-414, 676`）仅写入/清空、全仓无读取；三处 prune（`state.rs:1384`、`surface_session.rs:997`、`wgpu/textures.rs:624`） | **需修改（先删死镜像，再收敛登记）** | 多写一份 BTreeMap/`Rc`；镜像可能与 `TargetSet` 漂移；生命周期/内存回收口径分三处 | **B3** |
| A-07 | **三份 ReadbackCache**：`wgpu/lib.rs:306-311` `readback`/`scale_readback`/`snapshot_readback`；`:529-531` 初始化；`:962-997` 快照/屏幕读回；`:1355` 缩放读回；注释称同帧两次读会互踩缓冲，需改池化/多槽而非简单删字段 | **需修改（合并为可复用池，保留同帧独立槽语义）** | 三份映射缓冲/状态常驻；重复逻辑维护；不能直接共用单缓冲导致同帧互踩 | **B3** |
| A-08 | **LayerSurfaces 已退化为 stats**：`surfaces.rs:189-229` `LayerSurfaces` 只包 `stats`；实际登记在 `surface_uploads`/`Contents`（`wgpu/lib.rs:341-343`）、`TargetSet`（`textures.rs:496`） | **明确保留（现状已简化）→ B3 可去命名/统计镜像** | 名字仍像登记表，易误读；`Contents`/`surface_uploads`/`TargetSet` 可进一步统一 | **B3** |
| A-09 | **SurfaceStore 写-only history 与生产不用的 readback_cache**：`surface_store.rs:225` `history: Vec<(LayerId, SurfaceVersionId, &'static str)>`，`:498/637/718/780` push（上限 65536+clone），全仓无调用 `history()`；`readback_cache` `:211,794-825,836-843` 只有测试 `put_pixels`（`:2450`），生产 `read_layer_pixels` 总是 clone 整图 | **需修改（低风险删除/归档=测试夹具）** | 每次表面变更 push/clone（命令密集时固定开销）；readback_cache 误导；`read_layer_pixels` SAVE 整图 clone 为 H-18 | **B4（history/readback_cache）**；H-18 另行测 |
| A-10 | **size_cache/transition_cache**：`surface_store.rs:185-218, 1347-1382, 1471-1529` 语义化结果复用（输入版本/参数不变才命中） | **明确保留（证据：纯函数重复调用缓存，像素不变；H-11 可测开销）** | 误命中风险由版本号守卫；保留 | **保留；H-11 实测** |

### B. 兼容包装/死代码/旧路径残留

| ID | 模块/文件与证据 | 判定 | 风险 | 建议批次 |
|---|---|---|---|---|
| B-01 | **旧表面路径符号**：全仓 grep `SurfaceCommand/SurfaceDriver/SurfaceServices/SessionServices/surface_commands/emit_surface/set_surface_driver/set_surface_services/SurfaceSink/MockSurfaceSink/SurfaceKey/latest/surface_epochs/surface_versions` 无生产命中；`RenderService/WgpuSnapshotSource/present.wgsl/bind_screen` 无桌面命中 | **明确保留（已删干净）** | 仅测试局部 `StoreSampler` 同名（`info_query.rs:2100`），非旧路径 | 无需 |
| B-02 | **`SnapshotSource` trait 死代码**：`yu-render/core/src/lib.rs:48` 仅有定义与 README 提及；全仓无 impl/调用 | **需修改（删除）** | 死 API 误导后续实现 | **B4** |
| B-03 | **死字段/未读返回值**：`engine.rs:1231-1235` `TickOutcome.direct` 未读（cargo warning）；`host-desktop/src/lib.rs:2882-2884,2912,2931` `TickOutput::Direct(FrameReport)` 字段未读（cargo warning，可改 unit variant/删除字段）；`passes.rs:62/93` `TransitionPsd`/`transition_buffers` `#[allow(dead_code)]`；`yu-format/src/movie.rs:89` `PROBE_ERROR` | **需修改（低风险删除/收窄）** | 编译 warning 噪声；死变体/字段增加维护 | **B4** |
| B-04 | **`#[allow(dead_code)]` 函数**：`vm.rs:1886-1888` `current_task`；`vm/handlers/system.rs:424-425` `param_names`；`vm/handlers/helpers.rs:342-343` `coerce_param` | **需修改（确认无测试/诊断引用后删除）** | 死 helper 与生产路径重复 | **B4** |
| B-05 | **`yu-render-core` 薄 shim**：`crates/yu-render/core/src/{compose,imagefilters,imageop,png_libpng,scale,surface_session,surface_store,text,texture,tuning}.rs` 仅 `pub use yu_gfx::*`；`surface.rs` 仅别名+blit | **明确保留（任务书 §2.2 明确允许 re-export 薄层）** | 无行为双路径；仅 API 兼容面 | 保留 |
| B-06 | **移动端仍走 screen texture + blit**：`host-mobile/src/lib.rs:2054` `screen_texture()`→`present_blit`；`host-android/src/present.rs` + `present.wgsl`；`engine.rs:4414` `screen_texture()`；`streaming_present` `engine.rs:431/1169-1184` | **延后（任务书单列 deferred）** | 桌面已直出；移动端仍多一次 blit/中间纹理；无设备无法验证 | **延后（需主人授权+设备）** |
| B-07 | **测试/示例兼容包装**：`StoreSampler` 为 `info_query.rs` 测试本地 `TextureSampler` 实现；旧 probe examples 已迁移 | **明确保留（测试夹具，非生产路径）** | 无 | 保留 |

### C. 元数据/编码/文本 DTO 重复

| ID | 模块/文件与证据 | 判定 | 风险 | 建议批次 |
|---|---|---|---|---|
| C-01 | **`YscmTable.format` 仍在 + 文档失实**：`yu-rt/src/tables.rs:128-135` 含 `pub format: yu_format::yscm::CommandTable`；`from_format`（`:143-174`）既投影 `commands` 又保留整份 `fmt`；`:853/941` 用于 `convert_v2_labels`/`ScriptFile::parse_with_table`；PROGRESS `V2-VM-REDUNDANCY-2` 写“删除未使用 format 字段”但 `git show 097c161 --stat` 未包含 `tables.rs`，代码也未删 | **需修改（要么真正去掉/共享 Arc，要么更正 PROGRESS；先审计 v2 调用需求）** | 命令表字符串双份驻留（`CommandTable` + `commands`）；文档与代码脱节误导 | **B4** |
| C-02 | **ParamTable clone + 名字投影多份**：`gfx/src/table.rs:49-51` `tables.boot.yscm.clone()`；`ParamTable` 另建 `names: Vec<Vec<Option<Rc<str>>>>`（`:23, 27-46`）；`GfxState::new`（`:578-591`）再 `to_vec()` 生成 `cg_names/cgact_names/cgend_names/menu_names`；`GfxState` `ParamTable::resolve` 仍持有完整 `YscmTable` | **需修改（共享 Arc / 减少 clone）** | 启动内存/构造时间重复；与 VM 的 `YscmTable` 可能漂移；`ParamTable::from_tables` 每实例复制 | **B4** |
| C-03 | **两套自动编码检测**：`yu-format/src/codec/auto.rs:93` `detect(samples)->Detection`（A3 评分；`yu-engine/src/export.rs:771` 使用）；`yu-vfs/src/encoding.rs:165` `detect(bytes, preferred)->Decision`（BOM+4 候选+100 分 margin）；`yu-vfs/src/lib.rs:24` 导出；全仓 grep 无 `detect_encoding`/`encoding::detect` 生产调用（仅自身测试） | **需修改（一侧薄委托，保留 Decision/候选顺序/导出与补丁结果）** | 两套判定可能漂移；yu-vfs 侧实际未接入生产；改需对拍导出/补丁 golden | **B4** |
| C-04 | **图片头探测仍分散**：`yu-rt/src/image.rs:16-126` 除 YCG/YDG 委托外，PNG/BMP/GIF/JPEG/WebP 解析在自己实现；`yu-gfx/src/texture_store.rs:1726-1837` `has_extension`/`strip_image_ext`/`known_extension_format` 与 `:1838` `decode_asset` 格式嗅探；`yu-gfx/src/layer.rs` `ImageFormat::from_code(/v500)` | **需修改（或将 header-only 探测归位 yu-format，供 VM/asset/decoder 共用）** | 新增格式/边界（如 DIV-GFX-093 0.500 码表）需改多处；误判尺寸影响 CGINFO[SX/SY]；注意 JXL/AVIF 无实现无样本 | **B4（低风险先统一 YCG/YDG/PNG/WebP 头探测）** |
| C-05 | **命令/参数元数据重复**：`ParamTable` namespace + `GfxState` 四张名字表 + `Vm::param_plans`/`Cmd::param_names`（`vm.rs:622, 861`）按 opcode/窗口静态缓存 | **明确保留（热路径零分配需要；但需共享源头）** | 目前每处从 `YscmTable` 派生，源头应统一到共享 `Arc<YscmTable>`；否则未来改表要同步多处 | **B4 共享源头** |
| C-06 | **文本 DTO 两套**：`yu-rt/src/text.rs:182-226, 856` `TextGlyphStyle/TextGlyphDraw/TextStep/TextFrame`；`yu-gfx/src/text.rs:27/74/231/292` `TextStyle/TextGlyphStyle/TextGlyph/TextDraw`；`state.rs:6864` `text_glyph_from_draw` 边界转换一次 | **延后（当前仅边界一次转换，无持续双活；收敛需改文本管线）** | 字段漂移风险；不是本轮低风险项 | **D/P2（或独立文本项）** |
| C-07 | **CP932/Codec/隧道已归位**：`yu-rt/src/cp932_text.rs` 委托 `Codec::Cp932`；`yu-engine/src/translation.rs:21,718` 使用 `yu_format::text::valid_tunnel_pair`；`yu-vfs/src/codec.rs` re-export | **明确保留（已完成；仅测试内 lead 范围循环不是生产重复）** | 无 | 保留 |

### D. VM 简化残留

| ID | 模块/文件与证据 | 判定 | 风险 | 建议批次 |
|---|---|---|---|---|
| V-01 | **剩余 Slow 站点**：`plan_exec.rs:1055-1494` `compile_cmd_plan`；`:1493` `_ => slow("handler")` 覆盖 LOAD/SAVE/FONT/SOUND/FILEINFO/FILEACT/SOUNDINFO/TASKINFO/MATH 等；其余 slow reason：`if/else/loop/end/wait/varact/varinfo/info/word/returncode/domain/let/declare/gosub/return/go` 表达式/lvalue 子情况；ERIS case `[planir-cov]`（1000f，`case-eris-symptom-enter-story.log`）：`SAVE` slow 274、`LOAD` 270、`LET` 207（`let.lvalue` 150）、`GOSUB` 50（`gosub.label` 42）、`FONT` 36、`SOUND` 34、`SOUNDINFO` 25、`GO` 24（`go.dynamic` 24）、`FILEINFO` 22、`MATH` 19、`TASKINFO` 19、`FILEACT` 14；运行步数 fast=15,641,886 / slow=53,239 / ref=0 | **需修改（小步优先，先共享 helper 再扩 FastOp）** | 每命令固定查找/解析/分配；参考路径事件/诊断顺序需保持；不可改调度/时间片 | **C / H-21** |
| V-02 | **两套表达式求值**：参考 `Vm::eval_window`（`vm.rs:3353`）+ `eval_window_int`（`:3388`）+ `eval_window_ref`（`:3425`，当前直接 `Cow::Owned(eval_window)`）；Plan `ExprProgram`/`ExprOp`（`plan/mod.rs:105-147`）与 `plan_exec.rs` 的 `eval_plan_expr`/逐 op 执行 | **需修改（共享算术/比较/转换原语，参考只保留未编译解释）** | 两套类型转换/舍入/错误语义易漂移；Slow 站点与 Plan 表达式边界需差分测试 | **C** |
| V-03 | **双执行态/pc**：`ExecState`（`vm.rs:567-608`：`script_id/pc`、`frames`、`task_ints/floats/strs`）；`TaskNode`（`task.rs:178-204`：`script_id/pc`）；`vm.rs:3897-3899` 每次命令后回写 `task.pc/task.script_id`；`exec` map + `exec_slot` 双持有（`vm.rs:780-788, 3884-3908`） | **需修改（先评估单一权威 pc；保留调度器接口兼容）** | 双 pc 同步遗漏会导致调度卡死/SCRIPTPOS 偏移；改动影响存档 `SCRIPTPOS` 线格式与任务调度 | **C（高风险拆独立 gate）** |
| V-04 | **帧结构双套**：`GosubFrame`（`vm.rs:449-540`，稀疏 args/ret）内嵌 `v555: Option<Box<V555Frame>>`（`:357-442`）；`v555_frame_pool`（`:764`）单独池化；`GosubFrame.v555` 与共享旧版字段并存 | **需修改（评估统一泛型帧/共享单元，但保持 v555/旧版语义）** | v555 三组参数/返回缓存与旧版帧索引语义不同；改动易破坏 v555 商业样本调用 | **C** |
| V-05 | **值存储**：`VariableStore`（`value.rs:737+`：dense[2] + overflow，用户变量）与 `ExecState.task_ints/floats/strs`（`vm.rs:587-589`，任务 TINT/TFLT/TSTR 寄存器）；`sysvar.rs:283-285` 直接读任务寄存器；`variables.rs:1698-1700` 重配任务写寄存器 | **需审计后决定（初步倾向“明确保留”：两者是不同官方空间；需查证是否还有第三份临时拷贝）** | 不能误把任务寄存器并入用户变量；需对拍 TASK/TINT/SCRIPTPOS | **C（先审计，不贸然合并）** |
| V-06 | **命令视图/参数缓存**：`Cmd::param_names: Rc<[String]>`（`vm.rs:619-622`）、`varact_plan`（`:623-657`）、`decode_cache`（`:870-873`）、`param_plans`（`:859-861`）、`cmd_cache`（`:867`）、`label_cache`（`:771-773`） | **明确保留（热路径必需；重命令计数/采样已有按需开关）** | 过多缓存增加内存但均有语义；C 阶段可评估合并/上限 | 保留；C 审计 |

### E. 外围/像素/音频/平台/CLI

| ID | 模块/文件与证据 | 判定 | 风险 | 建议批次 |
|---|---|---|---|---|
| E-01 | **`yu-save` 像素转换/拷贝**：`image_block.rs:143-176` `swap_rb` 先 `to_vec` 再逐像素 swap、`encode` 再 `extend_from_slice`（两次整图写入）；`:256-300` decode 再 `swap_rb`；`capture.rs:88-100` `CapturedImage`→`Surface` clone→PNG 编码→`SharedMem`；`state.rs:62,543` 图像块；唯一布局表在 `profile.rs`（已完成） | **需修改（低风险共享 in-place/helper，保持存档字节不变）** | 存档/读档缩略图整图多次分配拷贝（H-18 用户可感卡顿）；字节序/布局不能变 | **B4 / H-18** |
| E-02 | **`yu-sound` 重复核心**：`decode.rs:79` 与 `meta.rs:392` 同形 `wav_chunk`；`decode.rs:107-120` 整段解码（OGG/Opus/WAV）与 `stream.rs:177-247, 534-631` 流式解码两套；`mixer.rs:155-305` `mix_layer` 与 `movie.rs:181-255` `MovieAudio::render` 两套线性插值/混合循环；`state.rs:1330-1370` `decode_whole` | **需修改（抽公共 wav 解析/GRPC 解码启动/混音 helper；保持输出逐样本一致）** | 双份算法/统计漂移；音量/重采样边界（`/32768`、pan/loop）不一致 | **B4/P1** |
| E-03 | **host 平台重复文件**：`host-android/src/sound.rs` ≡ `host-mobile/src/sound.rs`（58,634B，hash 相同）；`logging.rs` ≡（28,401B）；`movie.rs` ≡（11,343B）；`present.wgsl` ≡ `present_blit.wgsl`（2,525B）；`host-ios/present.rs` 复用 mobile blit | **需修改（删重复、host-android re-export mobile）** | 双份维护漂移；Android 修复易漏 mobile；无设备无法实机回归 | **B4（编译/单测可验；设备回归 SKIP 计数）** |
| E-04 | **CLI/host harness 重复**：`bench.rs:636`/`case.rs:463`/`desktop.rs:291`/`run.rs:161` 各自构造 `EngineOptions`+`Engine::new`；`bench.rs` 与 `case.rs` 各自帧循环/分位数（`bench.rs:1321`）/命令统计/日志汇总；`case.rs:368` `build_timeline` 仅 case 用，desktop 用 `host-desktop/script.rs` 自建 `ScriptRunner`；`host-desktop` `lib.rs` 帧统计/`diagnostics.rs`/`stepper.rs` 各维护状态/摘要 | **需修改（抽公共 boot/帧循环/统计 helper；不改变输出格式）** | 统计口径漂移（如 frame stats vs casebench）；修一处漏一处 | **B4/P2** |
| E-05 | **输入映射**：`yu-platform/input/src/lib.rs:94` `key_button` 使用 `yu_rt::input::button_code`；`host-desktop/lib.rs:2701` 调 `key_button`；`yu-rt/src/input.rs:191-267` 唯一 ABI 表（`data/button-code-abi.tsv`） | **明确保留（已单表）** | 无 | 保留 |
| E-06 | **平台 movie 后端**：`movie-android`/`movie-libav`/`movie-ffmpeg`/`movie-plmpeg` 各自实现解码/时钟/临时文件；`host-mobile/src/movie.rs` 与 `host-android/src/movie.rs` 同一份已见 E-03 | **延后（任务书 §1.5 P1/P2 深层，平台差异大）** | 重复封装但平台 API 差异明显；无设备无法验证 | **P2/D** |

### F. 已确认性能路径候选（本任务只记录基线，不实施重型优化）

| ID | 对应 H | 代码/基线证据 | 排序建议 |
|---|---|---|---|
| P-01 | H-01 | `surface_store.rs:944-960` `normalize_loaded_asset_alpha_zero` 每次 `base_texture`/`resolve_source_arc` Asset 分支（`:866/:904`）先扫描 alpha==0、命中则整图 clone+第二遍写入，未缓存；koto 真实 PNG 单张 `1332x3351` = 17,854,128B（`koto-normal`/`koto-dense` 日志），2 张/次加载带来额外 ~35.7MB 分配+扫描 | **第一批次 Phase 5 候选（高收益/低语义风险；需先补像素对拍与微基准）** |
| P-02 | H-02/H-03/H-04/H-05 | `texture_store.rs` PNG `image::load_from_memory`→`into_rgba8`；YCG `decoded` 临时 Vec+extend；YDG QOI/WebP 每片临时 Texture+copy；基线 koto 资产 total decode 72.6ms(119 项)/133.9ms(127 项)/55.4ms(116 项)，最大单张 19–22ms（19.57MB 1638x2987）；desktop 稳态 tick p95 1.6–7.3ms | **Phase 5 按实测排序；先 H-01/B1 再单格式** |
| P-03 | H-07 | A-01/A-02 双 store/双预取/第三资产表；桌面基线 assets_logged 116–127 项/69–190MB bytes sum；RSS koto normal 508MB/738MB，fastforward 668MB/897MB，dense 504MB/735MB；`surface_store.assets` 无回收 | **B1（纳入清理，不走性能分支）** |
| P-04 | H-09 | A-03/A-04；启动日志两次字体枚举 75–87ms；`text_compose.rs:1069-1156` `paint_layout` 每次 `prepared`/`style_cache` Vec + `glyph.font_name.clone()`；koto 文本场景 text_paint 未入桌面 summary（ERIS case：paint 95.22ms/160 calls/610 glyphs/cache 66.9%） | **B2 + Phase 5 文本微优化** |
| P-05 | H-10/H-11/H-12/H-13/H-14 | ERIS `bench --perf-probe` 300f：`materialize 5 calls/50.72ms`（offscreen 24.23ms+screens 26.48ms；layer 24.36ms/transition 25.95ms），apply 22.97ms（create 20.53ms），asset resolve 16.20ms（167 calls）；ERIS case symptom：materialize 8/101.41ms，update_root 9.33ms，apply 122.73ms（image?），text 95.22ms；`GfxState::frame` 4 缓存见 A-05/§2 D；`present.rs` 每帧临时集合见 A-08；`SurfaceStore.history` push 见 A-09 | **Phase 5 候选池（先 H-14/H-12/H-11 实测）** |
| P-06 | H-16 | `present.rs:32-99` upload_layer 整图上传；桌面 baseline `uploads_sum/upload_bytes_sum`：normal 450/199.1MB、fastforward 1068/676.1MB、dense 250/119.8MB、eris-save-load 529/58.8MB | **Phase 5 实测后再定** |
| P-07 | H-15 | `present.rs:124-259` 每帧集合；三份 ReadbackCache；`snapshot_registry`；render_ms p50 0.05–0.08ms/p95 0.17–0.37ms（当前非瓶颈） | **B3 清理 + Phase 5 scratch 复用（低优先）** |
| P-08 | H-18 | ERIS `save-load` desktop tick max 70.5ms，spike 行 frames 900/1000/1100/1200 等；`capture.rs:88-100` + `image_block` 转换；`SurfaceStore.read_layer_pixels` 整图 clone（`surface_store.rs:820-824`） | **Phase 5 用户可感项** |
| P-09 | H-19/H-20 | 启动基线：ERIS desktop `boot=86.3ms renderer=708.9ms (gpu=525.1ms) font_enum=0.0ms text_warm=84.6ms total=795.2ms`；koto `boot=356–398ms renderer=723–777ms (gpu=500–551ms) text_warm=80–88ms total=1079–1144ms`；`TextureStore::read_source` 候选探测/H-19 需单独统计 | **Phase 5 启动项（B2 共享字体先做）** |
| P-10 | H-17 | 桌面 koto 正常/fastforward/dense 均无 readback，帧间 p50 16.6ms；fastforward tick p95 6.73ms/p99 13.10ms，spike rows 15；VM fast/slow/ref 基线见 V-01/case 日志；本任务不设 skip 限速/时间片 | **Phase 5 burst 专项（先测）** |

---

## 3. 批次 A 基线（release 桌面 + headless 辅助）

### 3.1 环境与口径

- 分支/HEAD：`v2-rewrite` / `cf119ae`；Windows / NVIDIA GeForce RTX 5070 / Vulkan / release 构建。
- 构建：`$env:TEMP=<side-repo>/workbench/tmp; $env:TMP=$env:TEMP; $env:CL='-utf-8'; $env:CFLAGS='-utf-8'; $env:CXXFLAGS='-utf-8'; cargo build --release -p yu-cli --locked --offline`（`target/tmp/pre-perf/build-release.log`，exit 0）。
- 桌面命令统一参数：`--mode desktop --no-sound --plan-ir=on --frame-stats <csv> --spike-log <spike.log> --spike-ms 20 --perf-probe --tick-split --asset-timing --log-file <jsonl> --log-level info --save-root target/tmp/pre-perf/save-<场景>`。
- 桌面场景脚本（未跟踪，位 `target/tmp/pre-perf/scripts/`）：
  - 正常游玩：`koto-normal.json`（1500f；先在 `<game-b>` 进入故事并选择，之后每 60 帧点击推进对话，覆盖 3 张背景/事件图 + 2 张真实 PNG 立绘）；
  - 快进/高频推进：`koto-fastforward.json`（2000f；同前进入故事后每 10 帧高频点击推进，覆盖多张 16-22MB PNG 立绘/背景与立绘切换，模拟快进输入密度）；
  - CG/立绘密集：`koto-dense.json`（950f；进入故事选择后快速加载 `cg/stand/1kot` 与 `cg/stand/2kot` 两张 1332x3351、17,854,128B 真实 RGBA PNG 并推进）；
  - 存档读档：复用 `<project-eris>` 既有 `cases/save-load-loop.json`（1400f；桌面 `--script` 驱动，实测触发 `dialog_qsave`/`dialog_qload` 并写出 `save10001.sd`/`save30002.sd`，存档根重定向 `target/tmp/pre-perf/save-eris-save-load`）。
- **未覆盖/显式 SKIP**：movie（`<project-eris>` 无影片场景）、emote（无脚本化场景）、Android/iOS（无设备/工具链）、官方同场基线（未采集，不能宣称超越官方）、`<game-a>/<v555-1>/<v479-x>` 桌面基线（本轮四场景集中在 `<game-b>` + `<project-eris>`；跨游戏 case 待门禁恢复后补；koto 无仓库内 golden case，桌面脚本仅本地临时）。

### 3.2 采集命令（示例，占位符）

```powershell
$env:TEMP = "<side-repo>/workbench/tmp"; $env:TMP = $env:TEMP
$env:GAME_B = "<game-b>"; $env:ERIS = "<project-eris>"
# 正常游玩
pwsh -NoProfile -File target/tmp/pre-perf/run_desktop.ps1 `
  -Bin target/release/yu-cli.exe -Project $env:GAME_B `
  -Script target/tmp/pre-perf/scripts/koto-normal.json -Label koto-normal `
  -OutDir target/tmp/pre-perf/desktop -SaveRoot target/tmp/pre-perf/save-koto-normal
# 快进/高频推进
pwsh -NoProfile -File target/tmp/pre-perf/run_desktop.ps1 ... -Script .../koto-fastforward.json -Label koto-fastforward ...
# CG/立绘密集
pwsh -NoProfile -File target/tmp/pre-perf/run_desktop.ps1 ... -Script .../koto-dense.json -Label koto-dense ...
# 存档读档
pwsh -NoProfile -File target/tmp/pre-perf/run_desktop.ps1 -Bin target/release/yu-cli.exe -Project $env:ERIS `
  -Script cases/save-load-loop.json -Label eris-save-load `
  -OutDir target/tmp/pre-perf/desktop -SaveRoot target/tmp/pre-perf/save-eris-save-load
# 汇总（同一个 release 口径；输出 target/tmp/pre-perf/desktop/summary.txt）
pwsh -NoProfile -File target/tmp/pre-perf/summarize_desktop.ps1 -Dir target/tmp/pre-perf/desktop `
  -Labels "koto-normal,koto-fastforward,koto-dense,eris-save-load"
```

原始文件：`target/tmp/pre-perf/desktop/<label>.{cmd.txt,out,err,rss,csv,jsonl,spike.log}` + `summary.txt`；
各次脚本运行均 `exit=0`，桌面 `readback_bytes=0`。`run_desktop.ps1` 每 100ms 采样进程 WorkingSet/PrivateMemory；`out/err` 为空是因为宿主日志统一写入 `--log-file` JSONL（符合 Q1 约定）。

### 3.3 四类桌面基线原始结果（release，单进程顺序）

| 指标 | 正常游玩 `<game-b>` koto-normal | 快进/高频推进 `<game-b>` koto-fastforward | CG/立绘密集 `<game-b>` koto-dense | 存档/读档 `<project-eris>` eris-save-load |
|---|---:|---:|---:|---:|
| 帧数 / 稳态帧 | 1500 / 1495 | 2000 / 1995 | 950 / 945 | 1400 / 1395 |
| wall_s | 26.88 | 35.39 | 17.63 | 25.08 |
| interval_ms avg / p50 / p95 / p99 / max | 16.87 / 16.62 / 17.09 / 17.19 / 99.90 | 16.93 / 16.61 / 17.09 / 17.28 / 99.87 | 16.97 / 16.63 / 17.06 / 17.21 / 100.12 | 16.97 / 16.60 / 17.07 / 17.44 / 83.34 |
| work_ms avg / p50 / p95 / p99 / max | 1.56 / 1.15 / 2.35 / 7.62 / 93.01 | 2.15 / 1.26 / 7.34 / 13.90 / 90.87 | 1.65 / 1.14 / 2.33 / 9.18 / 94.66 | 1.51 / 1.08 / 2.05 / 8.85 / 72.15 |
| tick_ms avg / p50 / p95 / p99 / max | 1.25 / 0.86 / 1.64 / 6.82 / 92.25 | 1.82 / 0.96 / 6.73 / 13.10 / 90.08 | 1.35 / 0.86 / 1.89 / 8.64 / 93.89 | 1.17 / 0.79 / 1.55 / 8.24 / 70.52 |
| render_ms avg / p50 / p95 / max | 0.11 / 0.05 / 0.37 / 4.56 | 0.11 / 0.07 / 0.33 / 1.93 | 0.08 / 0.05 / 0.28 / 0.74 | 0.10 / 0.08 / 0.17 / 2.32 |
| draw_ms avg / p95 / max | 0.16 / 0.24 / 1.73 | 0.17 / 0.26 / 1.54 | 0.16 / 0.25 / 1.74 | 0.18 / 0.28 / 1.55 |
| long frames >16.7/>20/>33/>50 | 563 / 8 / 8 / 3 | 705 / 16 / 16 / 7 | 371 / 7 / 6 / 3 | 488 / 11 / 11 / 5 |
| uploads_sum / upload_bytes_sum | 450 / 199,100,020 | 1068 / 676,090,920 | 250 / 119,826,964 | 529 / 58,773,804 |
| readback_bytes_sum | **0** | **0** | **0** | **0** |
| RSS max / avg (WS) | 533,114,880 / 403,849,321 B (508.4 / 385.1 MiB) | 700,981,248 / 473,651,531 B (668.5 / 451.7 MiB) | 528,424,960 / 367,113,183 B (503.9 / 350.1 MiB) | 352,456,704 / 320,371,048 B (336.1 / 305.5 MiB) |
| Private max / avg | 774,131,712 / 631,207,505 B (738.3 / 601.9 MiB) | 940,560,384 / 703,808,880 B (897.0 / 671.2 MiB) | 770,924,544 / 590,559,406 B (735.2 / 563.2 MiB) | 584,933,376 / 551,049,007 B (557.8 / 525.5 MiB) |
| assets_logged / total_decode / total_bytes | 119 / 72,599µs / 80,830,212 | 127 / 133,898µs / 189,574,332 | 116 / 55,393µs / 69,940,212 | 186 / 32,248µs / 25,275,036 |
| max single asset decode | `cg/stand/1kot` 1332x3351 17,854,128B, 17,725µs | `cg/stand/1tak` 1638x2987 19,570,824B, 22,814µs | `cg/stand/1kot` 17,854,128B, 18,201µs | `cgsys/title/back` 800x600 1.92MB, 4,438µs |
| font system enumerations / startup | 2 次（87ms + 75ms）；boot 398.2ms renderer 746.2ms(gpu 517.0) text_warm 87.8ms total 1144.4ms | 2 次（86ms + 75ms）；boot 313.8 renderer 777.2(gpu 551.3) text_warm 86.9 total 1090.9ms | 2 次（80ms + 79ms）；boot 356.2 renderer 722.7(gpu 500.4) text_warm 80.2 total 1078.9ms | 2 次（84ms + 79ms）；boot 86.3 renderer 708.9(gpu 525.1) text_warm 84.6 total 795.2ms |
| spike_rows (work>=20ms) | 7 | 15 | 6 | 13 |

- 关键 spike 解释：koto 三场景共同启动阶段 frame 75/76/79/242/243 为 VM 启动批/标题加载（ops 83.7 万/26.8 万/80.8 万等）；dense 另在 frame 825（host）出现 45.1ms tick（对应加载 2 张 17.85MB 立绘后的首帧/上传，`target/tmp/pre-perf/desktop/koto-dense.spike.log`）；fastforward frame 1221/1291/1491/1531/1631/1671/1731/1911 等出现 22–35ms tick，立绘换场/上传（`koto-fastforward.spike.log`）；eris-save-load frame 900/1000/1100/1200 附近出现 55.7/67.8ms 等 spike（存档/读档确认与载入，`eris-save-load.spike.log`）。
- 说明：`desktop/*.csv` 的 `surface_passes` 在直出路径为 0，不能拿它统计合成 pass；合成/表面统计用 headless `bench/case --perf-probe` 数据。

### 3.4 headless 辅助基线（VM/表面/文本/合成口径）

```powershell
./target/release/yu-cli.exe bench "<project-eris>" --frames 300 --skip-wasm --skip-server `
  --plan-ir=on --render=on --perf-probe `
  --raw-out target/tmp/pre-perf/bench-eris.csv --json-out target/tmp/pre-perf/bench-eris.json
./target/release/yu-cli.exe case "<project-eris>" --case symptom-enter-story --bench --perf-probe --plan-ir=on
```

- `target/tmp/pre-perf/bench-eris.log`（exit 0）：steady 300f 427ms 703fps，avg 1.42ms / p50 0.86 / p95 1.16 / p99 6.33 / max 70.88ms；tick split `vm=1.00 preload=0.00 text=0.00 build=0.10 (gfx_frame=0.09 root_compose=0.01) ms`；render `plan=0.03 encode=0.01 readback=0.21 tail=0.06 ms`，uploads 0.1/61,605B，layer upload 0.1/61,605B，draws 6.6，readback 1,920,000B；`perf surface`: apply 2579 calls/22.97ms（create 1223/20.53ms，image 118/2.23ms）；`perf compose`: update_root calls=300/1.52ms，materialize calls=5/50.72ms（offscreen 24.23ms/5pass/3.12MB，screen 26.48ms，layer 24.36ms，transition 25.95ms，fast=5 general=7）；`perf store`: installs=10/12.72MB, new_tex=1576/70.84MB, cow_clones=3/5.76MB, asset_provide=167/22.35MB, copy=342/14.18MB, image=16/20.22MB, retire=976；assets resolve=167/16.20ms/misses=0；`plan_ir steady fast=0 slow=0 reference=0`（稳态窗口无命令；覆盖率列表仍给出 SAVE 242/LOAD 238/LET 201 等）。
- `target/tmp/pre-perf/case-eris-symptom-enter-story.log`（exit 2，因 golden 门禁失败，指标仍可读）：casebench `frames=1000 wall=1.58s tick_total=1574.0ms engine_tick=1185.3ms engine_render=380.6ms p50=1.11 p95=1.80 p99=6.21 max=107.78`；long(wall) `>16.7=8 >20=7 >33=4 >50=3`，`engine_tick p50=0.74 p95=1.29 p99=5.52 max=106.37ms engine_render avg=0.38ms`（完整数据见 raw log；`caseperf vm=1.05 gfx_frame=0.11 root_compose=0.01 prune=0.00 build=0.13 ms`；surface cmds=3137 apply=122.73ms; text_paint=95.22ms/text_calls=160/draws=160/glyphs=610/cache=408/202/hit=0.669/entries=202/341,256B; update_root=9.33ms; materialize=8/101.412ms; compose offscreen=37.44ms/screen=63.95ms/layer=37.73ms/transition=62.69ms/fast=16/general=11; store cow=15,360,000B/asset_base_clone=0/install=21,648,000B/new_tex=107,093,952B/copy=19,940,736B/image=31,937,032B; assets resolve=172/16.63ms/misses=0; `plan_ir fast=15641886 slow=53239 reference=0`；Slow 分布见 V-01；实际 `ops=23` expected 124、`display_json_sha256` expected/actual 见 §0）。
- 原始结果均可用同命令复跑；缺样本/GPU 不可用显式 SKIP（见 §3.1）。

---

## 4. 建议优先级（批次 A 时点；2026-12-23 主人已豁免门禁并指示进入 B/C，执行结果见 §5）

1. **P0（门禁记录，当前仍 RED）**：`<project-eris>` 9/9 case golden 仍保持旧值（语义修复后漂移：DIV-GFX-109/110、TASK/RESTART、evaluator/compile 变更），跨游戏 R0 expected 也因同一语义修复 4/4 FAIL；`eris_first_screen` 本轮 debug 复跑 4/4 passed（旧审计 2 FAIL 不再复现）。主人已明确豁免本轮旧测试/golden，不执行 `--update`、不改 golden/样本。后续如要恢复门禁，仍须先逐项按官方证据复核并留旧 expected 备份；退出条件 2 视为未满足。
2. **P1 批次 B（低风险单实例/清理，按依赖顺序）**：
   - B1 `TextureStore` 单实例 + 删除 `insert_shared`/`cached_shared`/`provide_asset_arc`/`shared_preloads`/双预取；同时处理 `SurfaceStore.assets` 无回收（统一到单 store/预算/失败诊断；保持 evicted keys/GPU 增量上传语义）。
   - B2 `TextComposer`/`FontSource` 单实例：删渲染器闲置 painter 或让会话共享同一字体/文本实例；字体枚举只做一次并注入 `FONTINFO`；保持 `FONT/FONTINFO/--font/--font-lock/patch_font` 语义与字形统计。
   - B3 wgpu 读回/快照登记：先删 `snapshot_registry` 死镜像，再合并三份 `ReadbackCache` 为可复用池（保留同帧多读独立槽），快照注册表只留权威表；验证 `readback_bytes=0`、`--shot`/SAVE/LOAD/缩放/外部纹理。
   - B4 元数据/编码/死代码/外围：`YscmTable.format`（先修 PROGRESS 失实或真正共享）、`ParamTable`/名字投影共享、编码检测薄委托（先对拍导出/补丁）、图片头探测归位、删死 trait/字段/函数、`yu-save` 转换、`yu-sound` helper、host 平台重复文件、CLI/host harness 收敛；每项独立小提交并保持字节不变。
3. **P2 批次 C（VM 简化残留）**：先共享 Slow 站点 helper（按频次/复杂度：LOAD/SAVE、LET 复杂 lvalue、动态 GOSUB/GO、FONT/SOUND/INFO/FILE/MATH/TASKINFO），再统一 `eval_window`/`ExprProgram` 求值原语，最后评估 `ExecState`/`TaskNode` 双 pc 与帧结构（高风险独立 gate）；始终保留 `--plan-ir=off` oracle 与差分测试，不改调度/时间片/skip 限速。
4. **P3 批次 D/Phase 5 输入**：H-01/H-02/H-03/H-07 解码与归一化；H-13/H-14/H-12/H-11 命令时刻/组根重算/投影/表面固定开销；H-15/H-16 呈现临时集合/整图上传；H-18 存档读档；H-09/B2 文本；H-19/H-20 VFS/启动。优先级按“每命令乘数/可量化收益/正确性风险”排序，不在本任务实施重型优化。

---

## 5. 批次 B/C 实施结果（2026-12-23 追加；未提交工作区）

| 审计项 | 结论 | 落地/保留理由 |
|---|---|---|
| A-01 / H-07 | **已解决** | 唯一共享 `Rc<RefCell<TextureStore>>`；删除 `insert_shared`/`cached_shared`/`provide_asset_arc`/`shared_preloads`/双 `prefetch_assets`；`SurfaceStore.asset_refs` 弱引用投影 + 周期清理。 |
| A-02 | **已解决** | 生产 `SurfaceStore.assets` 不再强持有资产整图；像素唯一所有者 = `TextureStore`（测试 `provide_asset` 独立路径保留）。 |
| A-03/A-04 / H-09 | **实现完成、验收未完成（H-09 保持未勾）** | 唯一共享 `Rc<RefCell<TextComposer>>`；启动字体枚举 2→1 次；配置/预热/重启同源；glyph 统计来自唯一 composer；已补 `text_compose` 配置单测与 `patch_font_boot` 共享/重启用例。`paint_layout`/`paint_draws` 每字分配检查留 Phase 5 专项，故任务书 H-09 不勾。 |
| A-06 | **已解决（快照三处生命周期登记保留）** | 删除 `snapshot_registry`/`snapshot_rev` 死镜像；`GfxState.snapshot_meta`（显示元数据）、`SurfaceStore.snapshots`（CPU 像素版本）、`TargetSet.snapshots`（GPU 纹理）分属不同域，保留并在代码注明职责。 |
| A-07 / H-15 | **部分解决** | 三份 `ReadbackCache` 合并为 `ReadbackPool`（流式槽 + 2 同步槽复用）；`snapshot_registry` 死镜像删除；`present.rs` 每帧临时集合 scratch 复用留 Phase 5 实测。 |
| A-08 | **明确保留** | `LayerSurfaces` 已退化为纯 `SurfaceStats` 容器，无第二份登记表；改名会扩散 API 无行为收益。 |
| A-09 / H-11 | **部分解决** | `SurfaceStore.history`/`readback_cache`/`put_pixels` 已删并迁移单测；COW/缓冲池/全图拷贝热点留 Phase 5 实测。 |
| B-02/B-03/B-04 | **已解决** | 删除 `SnapshotSource`、`TickOutcome.direct`、`TickOutput::Direct` 字段、`TransitionPsd`/`transition_buffers`、`PROBE_ERROR`、`current_task`/`param_names`/`coerce_param`。 |
| C-01/C-02 | **已解决** | `YscmTable.format: Arc<CommandTable>`；`BootTables.yscm: Arc<YscmTable>`；`ParamTable` 共享 `Arc<YscmTable>` 不再整表 clone；`SoundHost`/`SaveHost` 同源持 `Arc`。 |
| C-03 | **已解决（vfs 侧薄委托）** | 编码检测算法迁入 `yu-format::codec::text_encoding`；`yu-vfs::encoding` re-export；`codec::auto::detect` 保持 export 采样评分语义不变。 |
| C-04 | **已解决（头尺寸 + 扩展名工具）** | `yu-format::image_header::dimensions` 统一 YCG/YDG/PNG/WebP/BMP/GIF/JPEG 头尺寸；`image_ext` 共享 `last_component`/`has_extension`/`strip_image_extension`/`ends_with_ascii_ci`；`yu-rt::image` 薄委托。 |
| E-01 / H-18 | **低风险部分完成** | `image_block::encode` 就地 R/B 交换去临时 Vec+二次拷贝；`png_bytes_rgba` 去 restore 整图 clone；存档块布局/字节不变；SAVE/LOAD 其他拷贝留 Phase 5。 |
| E-02 | **部分完成** | `wav_chunk` 去重（decode 单实现）；OGG 整段 vs 流式解码、`mixer` vs `movie` 重采样混音逐样本语义敏感，保留并标记为后续独立音频清理项。 |
| E-03 | **已解决** | 删除 `host-android` 未引用的 `sound.rs`/`logging.rs`/`movie.rs`/`present.wgsl` 死副本；lib 已 re-export mobile；平台设备回归 SKIP。 |
| E-04 | **部分完成** | CLI 分位数 helper 统一（`stats.rs`），`HostTuning::apply_to_options` 统一四处参数映射；`bench/case/desktop/run` 帧循环与 host-desktop 统计/诊断/stepper 收敛涉及大量输出格式，本轮只做低风险公共映射，其余记后续。 |
| V-01 / H-21 | **部分完成** | LET 复杂左值 / 动态 GOSUB / 动态 GO 并入 FastOp；参考与 Plan 共享表达式栈机 `eval_plan_ops_stack`；ERIS symptom `slow 53239→51518`、LET slow 207→62、GO 24→0、GOSUB 50→28；`display_json_sha256` actual 与基线一致。 |
| V-01 剩余 | **明确延后（独立 gate）** | `SAVE/LOAD/FONT/SOUND/SOUNDINFO/FILEINFO/FILEACT/MATH/TASKINFO/EMOTE` handler Slow：需为每命令做预编译窗口/共享执行体并逐项对拍事件/诊断顺序；不在本轮冒险批改。 |
| V-02 | **部分完成** | Plan 表达式/左值共用栈机；参考 `eval_window` 与 Plan 仍双入口（共享 `expr::binary`/`compound`），完整统一留 V-02 差分 gate。 |
| V-03/V-04/V-05 | **审计后明确保留/延后** | `ExecState`/`TaskNode` 双 pc 是调度/`SCRIPTPOS` 线格式高风险面；`GosubFrame`/`V555Frame` 参数缓存语义不同；`VariableStore`（用户变量）与任务 TINT/TFLT/TSTR 是不同官方空间，不合并。 |

新增验证记录与桌面前后对比见 `PROGRESS.md` 成果 `V2-PRE-PERF-BC`；原始日志/CSV/JSON 在 `target/tmp/pre-perf/post-*`。

### 5.1 2026-12-23 审查收口轮（未提交工作区）

- **正确性修复**：`crates/yu-rt/src/vm/plan_exec.rs` `resolve_dynamic_label` 空标签文案 `标签不存在(空标签)` 改为与参考 `handlers/control.rs:743/796` 一致的 `标签不存在:(空标签)`；新增 `yu-rt/tests/plan_ir.rs` 动态标签差分测试（空/缺失/非字符串、只求值一次、标签先于参数求值、错误/诊断逐字段一致）与复杂左值差分测试（嵌套数组/多下标/复合赋值/错误顺序）。
- **B1/B2/B3/C 回归测试补齐**：`yu-gfx/tests/asset_weak.rs`（预算回收/隐藏层/再 CG/CGACT 根合成/ONMOUSE/SAVE/LOAD/缺资产诊断）、`surface_store` 弱引用 prune 单测、`text_compose` 配置单测、`patch_font_boot` 共享 composer/restart/patch_font/FONTINFO/`--font-lock` 单测、`readback::ReadbackPool` 槽池单测 + `wgpu.rs` GPU 流式/同步槽隔离测试。
- **文档一致性修正**：任务书顶部状态/§0.1（逐条真实核对，第 32 条“改动前先写测试”因流程后补保持未勾）/§0.2（H-07 验收完成；H-09/H-11/H-15/H-21 保持未勾并写明部分完成/下一步）；`DIV-GFX-108` 顶部与文末由“待主人裁决”改为“主人已豁免旧测试/golden、门禁仍 RED”；`host-android/README.md` `src/sound.rs` 改述为 `yu-host-mobile::sound` re-export；`PROGRESS.md` 上一轮“yu-format 全绿（注：失败）”矛盾表述改为明确 PASS/FAIL/SKIP 计数（见 `V2-PRE-PERF-REVIEW`）。
- **本轮验证（原始日志 `target/tmp/pre-perf/review-*`）**：`cargo check --workspace --all-targets` / `cargo build --workspace --all-targets` / release `yu-cli` 均 exit 0；`yu-rt`、`yu-engine`、`yu-gfx`、`yu-format`、`yu-vfs` 全绿；`yu-save` 52 passed/3 ignored（需 `YURIS_SAMPLE_ERIS_ROOT`）；`yu-backend-wgpu` 仅 `v2_surfaces` 3 FAIL（既有 cf119ae 阶段期望漂移）；`yu-sound` 默认全绿，设 `YURIS_SAMPLE_SDK0495` 时 2 个既有 gated OGG 用例 FAIL（本轮 `yu-sound` 改动仅 `wav_chunk` 去重/`Arc<YscmTable>`，未改 OGG 路径）；`<project-eris> case --all` **0 passed/9 failed**（全部 `display_json_sha256`/`ops_total` 不等，2/9 png、2/9 save_state 不等，均按主人豁免记录）；跨游戏 R0 expected（`target/tmp/p6-r0/cases/{unionism,dorei2,kuro2,shikisho}.json`）**4/4 FAIL**（`display_json_sha256`/`ops_total` 漂移，属 `cf119ae` 语义修复后旧期望未更新）；`<game-a>` exe 缺失、`<game-b>` 无预存 expected case，显式 SKIP。
- **跨游戏比对（cf119ae 基线隔离）**：用 `git archive HEAD`（只读）复制源码到 `target/tmp/pre-perf/head-cf119ae` 并构建 release `yu-cli`（`review-build-cf119ae.log` exit 0），对 `unionism/dorei2/kuro2/shikisho` 与 `<project-eris> symptom-enter-story` 的 actual 哈希与当前 release 逐字节一致（日志 `review-cf119ae-cross-*.log` / `review-cf119ae-case-symptom.log`）⇒ 上述 FAIL 均来自 `cf119ae` 旧 expected 未更新，不是 B/C 清理新增漂移。<game-b> 无预存 expected case：以 cf119ae 对临时 `koto-start`（`target/tmp/pre-perf/koto-case-check`，经 `--update` 仅写临时目录）生成的期望（display `a4c0c0ea…`、png `840fc90d…`、ops=18）对拍当前 release **PASS**（`review-current-koto-verify.log`）；`<game-a>` exe 在 `<games>` 未找到 → SKIP。
- **桌面同参数 release 前后**（基线 `target/tmp/pre-perf/desktop/summary.txt`；本轮 `target/tmp/pre-perf/review-desktop/summary.txt`）：四场景均 exit 0/readback=0/字体枚举 2→1；WS max 四场景 508.4→499.2、668.5→656.7、503.9→488.9、336.1→333.2 MiB；Private max 738.3→730.5、897.0→890.8、735.2→724.7、557.8→556.5 MiB；但本轮 tick avg 1.25→1.66 / 1.82→2.35 / 1.35→1.68 / 1.17→1.50 ms，启动 GPU init/字体枚举也整体偏慢（背景有高负载进程），故不宣称性能净收益，H-09/H-11/H-15/H-21 不据此勾选，待干净环境复测。
- **2026-12-23 更正（H-01~03 轮核对）**：上文 `eris_first_screen 4/4 passed` 仅在未设置 `YURIS_SAMPLE_ERIS_ROOT/YSBIN` 时成立（测试打印 SKIP 后返回被 harness 记为 passed）。设置真实 `<project-eris>` 样本后该套件 **2 passed / 2 failed**：`eris_first_screen_display_list` 与 `eris_first_screen_with_synchronous_info_queries` 在 `total ops` 断言 `left: 4 right: 5`（缺少 `alpha=0 Normal` 的 `SKIPICON` op，`state.rs::emit_image_subtree` 的 `transparent_normal` 过滤口径早于期望）。已在 `cf119ae` 基线副本复跑确认同样 2 FAIL（`target/tmp/p5/profile/baseline-eris-first-screen.log`），属于既有 expected 漂移，非本轮性能改动引入；按主人豁免不改 golden/期望。
