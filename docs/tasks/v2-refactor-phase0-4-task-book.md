# v2 重构启动任务书 · Phase 0–4（精简强调版）

> 目标：在分支 **`v2-rewrite`** 上完成 v2 重构 **Phase 0–4**。
> 说明：面向容易遗忘的执行模型编写——**只看本文件即可开干**；详细取证/普查在 `docs/v2-rewrite-report-2026-12-20.md` §2/§3/§12，疑难点再按需查，不要背长篇。
> 主人会安排二次审查模型复核；执行模型只需守牢下面 8 条红线和阶段门槛。

---

## 0. 先背这 8 条（任何时候忘了就回来看）

1. **分支**：只在 `v2-rewrite` 上改；**禁止任何 git 写操作**（commit/push/rebase/reset/checkout/子模块指针）；只读 git 命令可以。
2. **顺序**：严格 Phase 0→1→2→3→4；上一阶段退出条件未全绿不进下一阶段；**Phase 0–4 不做性能优化**（优化属 Phase 6）。
3. **不猜**：官方语义以 §1 取证卡片 + 已有 `docs/divergences/` 为准；没证据先补证；仍无法确认就保留现状或写过渡诊断并 **STOP 报告 blocker**，禁止自造语义。
4. **不删证据**：官方证据测试（`blend_table`、`transition_alpha`、`yssd_roundtrip`、`yu-rt`/`yu-trace` golden、`display_list_golden`、`eris_first_screen`、`capture_snapshot` 等）只能保留或等价迁移；不许删断言/降期望/用 `--update` 掩盖差异。
5. **不许空跑**：缺样本/缺 GPU 必须显式 `SKIP` 并计数；`YURIS_REQUIRE_SAMPLES=1`/GPU gate 下缺资源要硬失败；每次报告原始结果，不许只写“通过”。
6. **红线约束**：A1–A5；运行核零硬编码（无版本/opcode/槽号/资源名/字体路径等常量）；不新增 `unsafe`；不改 `AGENTS.md`/不改游戏数据/不入库样本；跟踪文件只用占位符，禁止真实游戏名/本机路径。
7. **小步闭环**：读文件→改最小一处→`cargo check`→测试→自检→记 `PROGRESS.md`（`成果 V2-Pn-x`：命令 + 原始结果 + 文件/证据锚点）。同一错误自修最多 3 次；失败就停手写 blocker，不许盲改。
8. **交付**：结束必须逐 Phase 给 PASS/FAIL/SKIP、改动文件、验证原始结果、取证结论、未解决 blocker；**不得把未验证写成通过**。

**每步固定循环**：`读本任务书相关段 + 目标文件 → 用 2–3 句复述不变量/证据 → 最小 Edit → cargo check -p <crate> → 跑该 crate 测试 → 6 项自检 → 写 PROGRESS.md`。

**6 项自检（每步/每阶段回答）**
1. 本次改动的官方证据锚点是什么？
2. 是否违反 §0 任一红线？
3. 我是否假设了未取证行为？（有→改保守/补证/STOP）
4. 跑了哪些验证命令？原始结果？
5. 旧解释器/参考路径/feature 开关能回退吗？
6. `PROGRESS.md` 记了吗？有没有删证据/提前性能优化？

**常用验证（Phase 退出至少跑一次）**
```bash
export CL='-utf-8' CFLAGS='-utf-8' CXXFLAGS='-utf-8'
git branch --show-current          # 必须是 v2-rewrite
cargo check --workspace --all-targets --locked
cargo build --workspace --all-targets --locked
cargo test -p yu-log -p yu-format -p yu-vfs -p yu-rt -p yu-gfx -p yu-save -p yu-sound --lib
cargo test -p yu-font -p yu-render-core --lib
cargo test -p yu-render-wgpu --all-targets      # 有 GPU；缺 GPU 显式 SKIP 计数
YURIS_REQUIRE_SAMPLES=1 cargo test -p yu-format -p yu-vfs -p yu-gfx -p yu-trace -p yu-engine
cargo run --release -p yu-cli -- case <project-eris> --all   # 样本可用时
```

---

## 1. 官方表面取证卡片（0.495 SDK exe SHA-256 `4f5eefa3…`，Ghidra 静态；细节见报告 §2.0/§12）

**结构**
- 每层一张 CPU BGRA8 表面：`L+0x34→D`，`D+0x90` 像素、`D+0x78/+0x7c` 宽高；`D+0x21c..+0x61c` 是 256 个派生 D3D tile 纹理，`D+0x61c` 是 E-mote 实时对象（**不是组 RT**）。
- 根层 `W0` 是普通 Layer（屏幕尺寸 CPU 表面）；每帧更新 `0x408a1c→0x408b1d` 把 kind=0 子层 **CPU 合成** 到父/组/根 `+0x90`；GDI `0x4178c4` 呈现；D3D `0x413dc8` 跳过 kind=0，只画 kind1 纹理/kind2 E-mote。
- 没有全局唯一脚本画布；没有帧命令日志/回放/prefix/COW/版本栈。

**命令时刻动作**

| 命令 | 官方行为（0.495） |
|---|---|
| `CG[FILE]` | 命令内同步解码/替换 `+0x90`；失败 -1 前不改旧面；`FILE=""` 建 1×1 先写四零字节，再 `0x40c748` 把 alpha=0 改 `0x00808080`（透明灰） |
| `COPY/COPY2` | `0x42f809→0x43c8d4`：分配新目标缓冲（`X2-X+1 × Y2-Y+1`）行拷贝，释放旧目标/替换 `+0x90`/改宽高；COPY 另复制属性，COPY2 不复制；源空直接返回不损目标 |
| `MERGE/MERGE2`、`TRANSITION/2`、`RECTPAINT*` | 读源/目标/遮罩各层 `+0x90`，**原地**写目标 `+0x90`（不分配） |
| `SIZE/SIZE2/3..`、`RESIZE`、`TRIM` | **真实重采样/拷贝，不是 UV 别名/StretchRect**；`0x43772c`/`0x43c971`/`0x43c539` 更新宽高/表面 |
| `CGACT[TEXT]` | `0x4056b8→0x406184/0x407cf0` 直接写 `+0x90`；`SET` 0→1 次、1..10→9 次、≥11→3 次；**无延迟文本列表/层末合成** |
| `SWAP/SWAP2` | `0x42f57d` 只换名称/哈希/属性，**不交换 `+0x90`** |
| `CGEND` | 释放本层 `+0x90`/tile 纹理/字符串，不撤销已 COPY 到别层的像素 |
| `SAVE[ID]` / `LOAD[ID]` | SAVE：`0x44c45c→0x44d73d→0x44db7c` 序列化 `0x640` 描述符+`w*h*4` 个 `+0x90` 像素；**不是 `0x4477c0`**（那是 LOAD 反序列化器 `0x44708c→0x44758f→0x4477c0`）；不是后缓冲/`last_screen` |
| `COPY2 :/W0/` | 读根层 W0 的 CPU 画布 `+0x90`；**不是 D3D 后缓冲/上一帧 `last_screen`**；`0x408b1d` 合成时机见下方 G1 |
| `ONMOUSE/COLOR` | 读当前层/表面像素（`CGINFO` 查询）；不是原始资产近似 |
| 自动文本 | `WORD/_` 写 pending；`0x404914` 逐字写 `TEXT[ID]` 层表面；`'P'` 清零整层；`TEXT[CLEAR]` 只清 pending |

**当前内核旧回放要删**（Phase 2/4）：`copy_log/image_log`、`CopyOp/ImageOp` 冻结字段、`ImageTargetBase`、`baked_*`/`pending_*`/`image_prefixes`、`screen_snapshots`/`screen_contract_key`/`last_screen*`、`LayerTexts/TextDrawKey` 去重/`clear_layer_texts`、`GlyphChain/lower_glyph_chain`/`TextDraw.image`、`TransitionDraw.to_base/mask_transform`、wgpu `applied/retry_prefix/raw/Contents`/`plan.rs` 旧回放/`apply_text`/`screen_snapshot_content`、`GfxCapture` 的 `SoftRenderer` 回放、`Backend::Soft` 默认、`--reconcile` 等。**`yu-render/soft` 模块保留为非产品/tests-only 参考，不进产品依赖树，删其大部分 CPU 模式代码。**

**必须保留元数据**：Layer 全部属性/`display_rect`/`fill`、`snapshot_{sizes,origins,files,sources,regions}`、Window/Movie/E-mote、`TextStyle`/8 槽/`FONT`、`TextLayoutFrame/TextDraw/TextImage`、`GraphicsHost/LayerCapture/PsbProbe`。

**取证门禁（未确认前不得写死实现，先补证/记录 DIV，否则 STOP blocker）**
- **G1**：`COPY2 :/W0/` 时根 W0 合成时机——`0x42c611..0x42c621` 的组路径分支是否作用于源 `:/W0/`（命令时刻刷新）还是仅每帧更新时刷新（上一帧结果）；同帧两次 `COPY2 :/W0/` 是否不同。
- **G2**：`SIZE/SIZE2/3/4/5` 各变体精确映射/滤波/舍入；`TRIM`/`RESIZE` 全透明/边界。
- **G3**：`COPY/COPY2` 无 X/Y/X2/Y2 默认区域/越界/端点。
- **G4**：`CG[FILE]` 失败是否保留旧层像素及 `CGINFO[EXIST]`/后续读取行为；`0x00808080` 在绘制/缩放/过滤中的像素效果。
- **G5**：`SWAP` 层表/哈希刷新；`SAVE/LOAD` 无 ID/仅 DNO/重复 ID 边界。
- **G6**：`LET` 跨类型语义（`coerce_to` vs 动态标签）；v555 `gosub_frames` 是否入 `SCRIPTPOS/存档`；跨版本 0.479/0.474/0.555 地址重定位（不得照搬 0.495 偏移）。

---

## 2. Phase 0 · 基线与治理（不动运行语义、不做优化）

1. 确认 `v2-rewrite`、无意外工作区改动；跑 §0 验证基线，把结果/已知红测/SKIP 数写入 `PROGRESS.md`。
2. 文档止血（只改文档/证据）：按报告 §12.5 更正 `DIV-GFX-*`（`0x4477c0`、`+0x21c`、`+0x61c`、`SIZE` 重采样、`alpha=0` 透明灰等）；标历史/重开 066/068/072/075/076/082/097/098/105；处理重复 `DIV-GFX-090`/缺失 `DIV-GFX-058`；`gfx-verification-ledger B3`、`fidelity-ledger-j EVID-J-08`/`render-parity` 按 §2.0 更正；清真实路径/真名泄漏。
3. 治理最小项：`yu-emote-host` 版本、`THIRD-PARTY-NOTICES.md`（yu-emote/Serica 实际 GPL、FFmpeg 未列）、README 许可表述、Android `--locked`/固定 rust toolchain、CI 无样本 check。
4. 建 `PROGRESS.md` “V2 重构 Phase 0–4 进度”节；新增取证结论写对应 `docs/divergences/DIV-GFX-*.md`。
**退出**：workspace check/build 通过；无样本 lib tests 全绿或与基线一致；文档止血完成；`SELF-CHECK` 全 PASS。

---

## 3. Phase 1 · 结构/端口解耦（行为零变化）

1. `yu-engine` 的 `backend-soft`/`backend-wgpu`/`movie`/`emote`/`tools-export` feature 化，默认组合行为不变；headless/slim 不链 winit/egui/cpal/非必需 movie/emote。
2. `yu-render/wgpu` 的 soft 正式依赖移 dev；`host-desktop` 去掉 dev 依赖 `yu-cli`；`yu-cli --no-default-features` 可编。
3. 补端口：`SaveFs` 注入（`EngineOptions`→`SaveState::with_fs`）、`Clock`、`AssetSource`、`PlatformSvc`；`yu-rt` `FILEINFO[SIZE]` 走端口不直接 `std::fs`；env 调试开关迁 `RenderTuning`/`VmConfig`。
4. 抽 `yu-host-mobile` 会话核心 + `Presenter` trait + present-blit；`host-ios` 不再依赖 `host-android`；Android JNI/iOS C ABI 保持。
5. 回归：golden/display JSON/save bytes 与 Phase 0 逐字节一致；`cargo tree` 守卫；`PROGRESS.md` 记录。
**退出**：全部通过且无行为差异；`SELF-CHECK` 全 PASS。

---

## 4. Phase 2 · 大范围重构 I：表面模型 + 文本/字体

> 开始前先解 G1–G5 中与本次改动相关项并写 DIV/PROGRESS；**本阶段只验正确性，不验/不做性能优化。**

**A. 表面模型**
1. `yu-gfx/src/surface.rs`：纯数据 `SurfaceKey{layer,epoch}`、`SurfaceVersionId`、`SurfaceCommand{frame,seq,kind}`、`SurfaceCommandKind::{Create,Reset,Destroy,Copy,Image,Text,Swap,Load,...}`、`SurfaceSource::{Layer,Group,Screen,Snapshot,Base}`、`SurfaceView`、`SurfaceMeta`、`SurfaceSink`/`SurfaceReadback`、`MockSurfaceSink`；无 GPU 类型。
2. `GfxState` 命令时刻发 `SurfaceCommand`；`frame()` 变纯呈现投影、不写 `pending_*`/`last_screen*`；按 §1 动作表实现语义（COPY/COPY2 独立新版本/属性差异/源空保护；MERGE/TRANSITION/RECTPAINT 等价原地结果；SIZE* 重采样；RESIZE/TRIM；TEXT `SET` 0/1/11、`'P'` 清整面；SWAP 身份互换；CGEND/CG[FILE] 规则；SAVE/LOAD 按层表面；ONMOUSE/COLOR 采样命令时刻表面；`MOUSE` 同 tick pointer）。
3. 根 W0/组按 G1 结论实现（组=普通层，CPU/GPU 组合版本，子父序/alpha/隐藏可读保留）；过渡不再从 `image_log` 推导；保留 §1 元数据并随 `SurfaceVersion` 传播（修派生快照 `MFILE/ONMOUSE` 继承与 `LOAD` 旧派生清理）。
4. `yu-render/wgpu`：`SurfaceStore`（不可变版本+COW/池/retire）、`RenderService`（`command_exec`/`present`/`readback` 拆旧 `plan.rs`）、屏幕双缓冲/版本、`SAVE[ID]` 版本读回缓存、`GfxCapture` 改 `SurfaceReadback` 去 `SoftRenderer`、`frame_has_drawable_output` 迁移；外部 E-mote/影片按 epoch 表面注册。旧 planner 可暂留 feature 对照，不作新路径语义依据。
5. 删/停用 `baked_*`、`image_prefixes`、`screen_contract_key`/`last_screen*`、旧 `apply_text` 层末、`TextDraw` 去重/`TextDraw.image` 降级等；修 `frame()` 副作用。
6. `SurfaceReadback` 覆盖 SAVE 缩略图/历史屏幕/ONMOUSE/`LOAD` 注入；不能退回 `last_screen`/软回放。

**B. 字体/文本（无运行时 fallback）**
1. `yu-font` 只留核心：发现/目录/`FaceId`/`SharedFaceData`/`ttf-parser` 度量/`GlyphRasterizer` trait/`GlyphBitmap`(R8 coverage)/`GlyphCache`/样式纯函数；不依赖 swash/freetype。
2. 新建独立 `yu-font-freetype`（FreeType 路径：`set_pixel_sizes`、`FT_Matrix` italic、`NO_HINTING|NO_BITMAP`、`FT_Outline_Embolden(ppem*64/24)`、`render_glyph` 逐 pitch 行、`linearHoriAdvance`→1/256px、bold +1px、度量迁 ttf-parser；失败显式 Diag）。**禁止运行时切后端/双后端 fallback**。
3. 可选独立 `yu-font-swash` 仅显式目标（如 wasm，Phase 5 决策）使用；`third_party/swash` 暂时保留给该 crate path 依赖，不强删、不全局 patch（确认无依赖后再删除 patch）。
4. `TextComposer` 注入 `Box<dyn GlyphRasterizer>`；`is_skippable_glyph_error` 按 `Diag.code`；`paint_image`/外字页归表面/渲染层；`TextLayoutFrame` 缓存键加 `FONT` 样式/字体源代次/codec/tunnel/epoch；外字链走普通图像命令；文本语义按 §1。
5. 字体/许可/CI：更新 NOTICE/licenses（FTL/FreeType）；CI 跑字体 crate；`cargo tree` 守卫产品仅一个后端。

**C. 必跑回归（Phase 2 退出必须全绿）**
重复 `CGACT[TEXT]`/`SET`/`TEXT→MERGE2/MEIDO/SIZE/RECTPAINT3`；`COPY2` 含自动/隐藏文本与源后改；`TRANSITION2` 源被换/删；`SIZE2→COPY2→CGINFO→ONMOUSE→SAVE/TRIM/RESIZE`；组源复制/隐藏组可读；`ONMOUSE/COLOR` 加工/文本/派生快照后查询与同 tick pointer；`COPY2 :/W0/` 首帧/更新前后/同帧两次；`LOAD[ID]` 清旧派生；`SWAP`/`CGEND`/`CG[FILE]` 失败；`TRIM`/`SIZE` 各变体；0.495/0.474/0.555 指纹行为；字体 golden（FreeType 独立 golden，不复用 swash 期望）；现有 `capture_snapshot`/`transition_alpha`/`yssd_roundtrip` 等官方断言保留。
**退出**：旧回放核心生产路径无依赖；新语义/像素/事件/存档字节/`SCRIPTPOS`/翻译失效全部通过；字体后端显式选择无 fallback；`PROGRESS.md` V2-P2-* + `SELF-CHECK` 全 PASS；**未做性能验收/优化**。

---

## 5. Phase 3 · 大范围重构 II：VM 结构/Plan IR 打底

> 开始前完成 G6 取证（`LET` 跨类型、v555 `gosub_frames`/`SCRIPTPOS`）；记录旧解释器事件/golden/存档基线。**不实现调优/超级指令/AOT/JIT/磁盘缓存。**

1. 统一 `CallFrame`：合并共享 frames 与 v555 `other::State.gosub_frames`，按 `SemanticProfile` 解释布局；只存实际 args/rets；未传默认值/`_PFLG/_RFLG`/深度字段/`TASKINFO`/`apply_scriptpos` 覆盖二者；控制流公式共用 old helper。
2. `SysVarTable/SysOp` 启动绑定（`SysVarId(u16)`，按名绑定 `LoopCounter/ParamInt/.../Slow`）；v555 `other_sysvar_get` 覆盖优先；不硬编码槽号；读取语义逐项回归。
3. 新增 `yu-rt/src/plan/`：`CompiledScript{schema,source_fp,ops,ir_to_pc,pc_to_ir,targets,exprs,debug}`；`FastOp::{LetScalar,LetArray,If,Else,IfEnd,Loop,LoopEnd,DeclareScalar,Gosub,Return,Go,Noop,Slow{pc,reason}}`；`ExprProgram` 小型寄存器/栈（不支持/动态/字符串整条 fallback 旧 `Evaluator`）；所有跳转/保存用**原始组下标 pc**，`ir_to_pc/pc_to_ir` 双向；`CompiledScript` 纯 owned、无 `Rc<Cmd>`/指针/借用/`&mut dyn`；schema 常量。
4. 惰性编译（`ensure_script`/首次执行，不启动全编译）；`CompileContext`/`ScriptFingerprint` 含脚本指纹+YSCM 命令表+YSV/ABI+YSLB+`SemanticProfile`+执行 codec/`sjis_lead_remap`/`data_loose`（若烘焙译文含翻译表 hash）；失败回退旧解释器并记录；本轮不实现磁盘 IR 缓存。
5. `step_batch`/IR 解释循环（`VmConfig.plan_ir` 开关；`record_events=true`/profile/debug 强制旧参考解释器）；只在原命令边界 Yield/TextYield/Finish/Exit/Error/Slow/effect 返回；进入命令先 `st.pc=P+1`（与旧 `step_one` 一致）；`Slow` 前同步 `ExecState`/`task.pc`/`cur_*`/drain diag 再调旧 `step_command`；guard 失败恢复 `st.pc=P` 无半写；`IF/LOOP/GO/RETURN` 共用 helper。
6. 变量存储按 G6 结论选保守方案：无论 `Vec<Value>` 或类型化 `VarData`，新增 read/write helper 必须 ty/rank/dims/越界 guard，失配整条 deopt 到旧 `coerce_to`；不改跨类型/错误/诊断顺序；不实现字符串池/SIMD/内联缓存。
7. 翻译/标签/慢命令：GOSUB 参数翻译站点预标记与失效；`WORD/TEXT[FILE]/literal` 语义保持；动态标签 `Slow`/inline cache 一次求值、空标签语义（GOSUB fatal/GO no-op）保持；`other_intercept` 启动期分类；域/宿主/存档/等待/文本/影片/E-mote/`CG*/VARINFO/PRODUCT/TEXT/TASK*` 保持 Slow；`record_events=true` 逐字节一致。
8. 参考解释器永久保留作为 oracle（`VmConfig` 切换/`record_events=true`）；新旧差分：事件/诊断/变量/像素/存档/`SCRIPTPOS`/翻译切换；`cargo test -p yu-rt --all-targets`；v555/0.495 fixture；`--pump-cap` 行为不变。
**退出**：Plan IR 覆盖的 FastOp 与旧解释器语义一致；全部回归/差分/golden 通过；`plan_ir` 可关闭回退；§6 打底清单 Phase 3 项全 PASS；`PROGRESS.md` V2-P3-* + `SELF-CHECK` 全 PASS；无性能优化项。

---

## 6. 后续 JIT/AOT/VM 性能优化打底清单（Phase 3 必须满足）

- [ ] IR 纯数据：无主机指针/`Rc<Cmd>`/`&mut dyn`/绝对地址/借用生命周期；目标是原始 `pc`/`IrTarget`/script_id。
- [ ] 命令边界 canonical state（`script_id,pc,base_a,frames,if_stack,loops,task_ints/floats/strs,text_line,next_voice`）可还原；无影子栈；`ExecState` 唯一权威。
- [ ] `ir_to_pc`/`pc_to_ir` 保留；IR 下标绝不入 `ExecState.pc`/存档/`SCRIPTPOS`；V2 code offset 与 `WIRE_GOSUB_U16/U8` 保持。
- [ ] `Slow` 边界固定可调用原 handler，guard 失败整条 deopt 无部分写入。
- [ ] 旧参考解释器/旧 handler 永久保留，可差分验证；`record_events=true` 强制参考路径。
- [ ] `ScriptFingerprint`/`CompileContext` 可失效（每维变化触发重编译/清站点）；本轮不写磁盘缓存但 schema/owned 数据可序列化友好。
- [ ] Side table（debug/source/site profile）与 `ops` 分离；未来超级指令/profile/代码生成不改指令边界/存档映射。
- [ ] 单线程确定性、无 HashMap 迭代序入语义；无提前优化代码（无 superinstruction/AOT/JIT/profile cache/SIMD/线程池调优）。

---

## 7. Phase 4 · 重构收口：删旧代码 + soft 瘦身 + 总验收

1. 删除旧回放/旧模型全部代码（§1 旧回放清单；`CopyTiming`/`Op::Mask` 死路径、旧 `RenderPhases` 永不赋值字段、`TargetSet` 死表等）；保留必要兼容 JSON 时显式决策，不静默丢。
2. **soft 按主人决定**：`yu-render/soft` 模块保留为 **tests-only/非产品参考**（官方 kind0 是 CPU 合成，纯 CPU 像素/官方证据回归有用）；删除 CPU 运行模式/产品路径：`Backend::Soft`/默认/CLI/Android/iOS/headless/cases/`--reconcile`/`GfxCapture` 软回放/`ExternalImages`；删除其大部分 CPU 模式/回放代码/examples/旧机制测试；不进产品依赖树（CI `cargo tree` 守卫）；官方证据测试迁 tests-only reference 或等价 GPU 测试保留。
3. CLI/宿主/cases：默认 wgpu 或 `render:false`；`--backend soft` 明确报错；cases 显式 backend + 重新生成人工审核 golden（不得静默 `--update`）；host-desktop 去 soft；Android/iOS 默认/文档更新（iOS 仅 soft 骨架时明确标注未实现/非产品）。
4. 字体清理：仅当无目标选择 swash 时才删 `third_party/swash`；否则保留 fork 给可选 `yu-font-swash` 并改 path 依赖；删全局 `[patch.crates-io]` 前核验 `cargo tree`；更新 Cargo.lock/NOTICE/licenses。
5. 总验收：§0 全部命令；`cargo tree` 无 soft CPU 模式/单一字体后端；grep 旧回放/`SoftRenderer`/`Backend::Soft` 只允许 tests-only/历史文档；`PROGRESS.md`/docs/DIV 收口；清真实路径泄漏。
**退出**：产品路径无旧回放/`SoftRenderer`/`Backend::Soft`；soft 模块仅 tests-only 参考保留；Plan IR 语义与参考一致；所有测试/样本/GPU/SKIP 记录完整；`PROGRESS.md` 最终汇总；`SELF-CHECK` 全 PASS；**未做 Phase 5/6 内容**。

---

## 8. 最终交付给主人的模板（简短）

```text
Phase 0: PASS/FAIL/SKIP + 关键证据
Phase 1: ...
Phase 2: ...
Phase 3: ...
Phase 4: ...
改动文件：...
验证命令与原始结果摘要：...
取证记录（G1–G6 结论 / 新 DIV 编号）：...
未解决 blocker（复现+已试≤3次方案）：...
自省：6 项自检逐项 PASS/FAIL；哪些点建议二次审查重点看
声明：未做 Phase 5/6 性能优化；未提交 git；soft 保留为 tests-only 参考
```

**不在范围**：Phase 5 `PipelinePlan`/平台移植真机验收；Phase 6 全部性能优化（JIT/AOT/超级指令/IR cache/GPU/预取/启动/帧跳过/功耗）；完整 E-mote parity/新影片格式/wasm 真引擎。
**主人会安排二次审查模型复核本任务书与你的改动；守好 §0 八条红线和各 Phase 退出门槛即可，细节查报告/取证卡片，不要凭记忆扩写。**
