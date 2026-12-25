# DIV-GFX-108 · v2 表面模型取证结论与 G1–G6 门禁状态(2026-12-20)

- 状态: **v2 表面模型结构已落地；旧回放 golden 已退役并按 v2 期望重新锁定（2026-12-25 T1：`<project-eris> case --all` 9/9 PASS、`eris_first_screen` 4 passed、`v2_surfaces` 13 passed）；尺寸/内存边界见 `DIV-GFX-111`（T3）。文末 2026-12-23 门禁 RED 记录为历史快照，不代表当前状态。T4 语义残余取证已按范围校正作废，不属本轮 v2 表面/字体重构范围。**
- 证据基线:官方 0.495 SDK `yu-ris.exe` SHA-256 `4f5eefa3…`(报告 §2.0/§12/§14)
- 关联:`DIV-GFX-051/058/063/066/068/072/075/076/082/084/085/088/097/098/105/107`

## 已确认(0.495 静态)

- 每层独立 CPU BGRA8 像素表面 `layer+0x34→D`,像素在 `D+0x90`,宽高 `D+0x78/+0x7c`;
  `D+0x21c..+0x61c` 为 256 个派生 D3D tile 纹理,`D+0x61c` 为 E-mote 实时对象(不是组 RT)。
- 根层 `W0` 是普通 Layer(屏幕尺寸 CPU 表面);`0x408a1c→0x408b1d` 每帧把 kind=0 子层
  CPU 合成到父/组/根 `+0x90`;GDI `0x4178c4` 呈现;D3D `0x413dc8` 跳过 kind=0。
- 无全局唯一脚本画布/帧命令日志/回放/前缀/COW/版本栈。
- `COPY/COPY2`(`0x42f809→0x43c8d4`)分配独立新目标缓冲、行拷贝源 `+0x90` 区域,
  释放旧目标并替换;`COPY` 另复制属性,`COPY2` 不复制;源空直接返回不损目标。
- `MERGE/MERGE2`(`0x43b33c`/`0x43b8ec`)、`TRANSITION/2`(`0x43bad0`/`0x43bca0`)、
  `RECTPAINT*`(`0x43185c`)原地写目标 `+0x90`。
- `SIZE/SIZE2/3..`(`0x43772c`)是 CPU 重采样并更新宽高;`RESIZE`/`TRIM` 为 CPU 拷贝/裁切。
- `CGACT[TEXT]`(`0x42e22f→0x4056b8→0x406184/0x407cf0`)命令内直接写目标 `+0x90`;
  `SET` 0→1 次、1..10→9 次、≥11→3 次;`'P'` 清整层;无延迟文本列表/层末合成。
- `SWAP/SWAP2`(`0x42f57d`)只换名称/哈希/属性,不换 `+0x90`。
- `CGEND`(`0x43d334→0x43d4bc`)释放本层表面;不撤销已 COPY 到别层的像素。
- `SAVE[ID]` 读取端 `0x44c45c→0x44d73d→0x44db7c`(写 `0x640` 头 + `w*h*4` 像素);
  `LOAD[ID]` 反序列化端 `0x44708c→0x44758f→0x4477c0`(`0x4477c0` 不是 SAVE 读取端)。
- `CG[FILE=""]` 建 1×1 先写四零字节,随后 `0x40c748` 将 alpha=0 归一化为 `0x00808080` 透明灰。

## 取证门禁 G1–G6(2026-12-20 补证;旁线 decomp)

- **G1(已补证:上一更新阶段结果;2026-12-23 增补 `CGACT` 组前置重算见 `DIV-GFX-110`)**:
  `0x408a1c` 是帧更新阶段入口:先刷新脏矩形
  (`+0x28..+0x4a`),再调用 `0x408b1d` 递归 CPU 合成 kind=0 子层到父/组/根 `+0x90`;
  脚本期 `COPY2 :/W0/` 直接读根 `+0x90`,不触发 `0x408a1c`。因此读到的自然为
  **上次更新阶段结果**(首帧 `+0x90` 由 `0x42bfc4` 清零);同帧两次 `COPY2 :/W0/`
  在没有其它改根表面命令时一致。证据文件:`00408a1c_FUN_00408a1c.c`、
  `00408b1d_FUN_00408b1d.c`;`0x42c611` 分支当前 decomp 树缺失,按调用序结论保留。
- **G2(部分补证:重采样/尺寸公式)**:`FUN_0043772c` 参数 `in_stack_1c/in_stack_20`
  为 ×100 的浮点整数,新尺寸 `w = param/100`、`h = param/100`;动作码
  `in_stack_28`:10('
')、21(0x15)、31(0x1f)、41(')')、51('3') 分别进入 5 个
  重采样/写入函数;`v6=1` 仅“同层且宽高相等”复用旧缓冲,`v6=2` 仅目标比源小且
  `+0x99==1` 复用目标缓冲,二者仍调用重采样写入;完成后写 `+0x78/+0x7c` 并释放/替换
  `+0x90`。各滤波核内部公式仍待逐变体微场景,但“非 UV 别名/真实重采样”确认。
  证据:`0043772c_FUN_0043772c.c`。
- **G3(已补证:区域端点与默认)**:`0x43c8d4` 行循环 `x from in_stack_10 to
  in_stack_18`(`<=`,即 `X2-X+1` 列)、每行拷 `(x2-x+1)*4` 字节,目标行步长
  `in_stack_24*4`(新目标宽),源行步长 `in_stack_1c*4`(源宽);`0x42f809` 中目标
  宽高 = `(X2-X)+1`、`(Y2-Y)+1`。首帧/缺省参数由 dispatcher 填默认(源码树缺失
  部分,报告 §2.3 记默认整幅);端点闭区间、越界由行循环天然裁剪。证据:
  `0043c8d4_FUN_0043c8d4.c`、`0042f809_FUN_0042f809.c`。
- **G4(已补证:失败保留旧面 + 透明灰归一)**:`FUN_0040c7c9` 装载失败路径直接
  `return -1`(多处分派错误),只在成功 `LAB_0040c87e` 调 `FUN_0040c748` 与
  `FUN_0040c7b0`;`FUN_0040c748` 遍历 `+0x90` 表面,凡 alpha 字节(`+3`)==0 写入常量
  4 字节 `PTR_s_ieFE_exe_0080807c_4_005b4854`(BGRA `80 80 80 00` = `0x00808080`
  透明灰)。失败时不触碰旧 `+0x90`。证据:`0040c7c9_FUN_0040c7c9.c`、
  `0040c748_FUN_0040c748.c`。
- **G5(已补证:SWAP 不换表面)**:`FUN_0042f57d` 交换 `+0x14/+0x18/+0x1c`(名称/哈希)
  及 mode1/2 下 `+0x68..+0x74`(X/Y);mode2 另换 `+0x89/+0x80/+0x82/+0x84/+0x87`
  (E/A/T/TA/MODE);**不动 `+0x90`**。SAVE/LOAD 无 ID/重复 ID 边界仍需微场景(未改)。
  证据:`0042f57d_FUN_0042f57d.c`。
- **G6(部分补证,见 `DIV-RT-090`)**:0.495 反编译 `FUN_00463d10/00463c30/00463a84`
  证实赋值按 RHS 动态类型改标签并重分配三路存储(写时不按声明类型转换);
  v555 三组 GOSUB 参数帧已并入共享 `ExecState.frames` 栈(不再独立 map),
  `SCRIPTPOS` 线格式只含控制帧不含参数(读档后参数默认);跨版本 0.479/0.474/
  v555 地址重定位仍 open(未把 0.495 地址外推)。

## Phase 2/3 落地范围与残余

- 已落地:`yu-gfx::surface` 纯语义 DTO + `MockSurfaceSink` + `Clear`(自动文本 `'P'`
  zero-fill 命令)+ 透明灰常量 `TRANSPARENT_GRAY_RGBA`;`GfxState` 命令时刻发
  `SurfaceCommand`(Create/ResetBase/Clear/Load/Destroy/Copy/Image/Text/Swap,
  `CG[FILE=""]`/SolidBlack 基面 fill 改透明灰);wgpu `surface_store::SurfaceStore`
  升级为**真实 CPU 像素参考**(COW 版本/retire/读回/资产表;COPY 闭区间+源空保护+
  COPY/COPY2 属性差异;SIZE 族真实重采样;RECTPAINT/REVERSE/H/V/RESIZE/TRIM/MEIDO/
  MERGE/TRANSITION/TRANSITION2 等复用迁入 `yu-render-core` 的确定性像素算法;
  `'P'` Clear 清整面;失败 `CG[FILE]` 保留旧面;SWAP 不动像素);`render_service::RenderService`
  门面;`yu-rt::plan` 真实惰性编译 FastOp(LetScalar/LetArray/If/Else/IfEnd/Loop/
  LoopEnd/DeclareScalar/Gosub/Return/Go/Noop)+ `Slow` 回退旧句柄,接入 `Vm::step_one`
  (`plan_ir=true && !record_events && !profile && !debug && other==None`),差分测试通过;
  v555 调用帧并入共享 `GosubFrame.v555`;`yu-font` 核心/`yu-font-swash` 显式后端 +
  `TextComposer` 光栅器工厂注入 + 缓存 generation 键。
- 残余(阻塞 Phase 2/3/4 完全退出):
  1. 产品渲染路径仍由 `GfxState::frame()` 生成旧 `CompositorFrame.passes`
    (`copy_log/image_log/screen_snapshots` + baked 前缀),`WgpuRenderer` 仍消费
     `plan.rs` 旧 planner;`SurfaceStore/RenderService` 是并行 v2 表面存储,尚未替换
     Engine 产品执行路径。`frame()` 仍写 `last_screen_key` 与构建 passes,未做到纯投影。
  2. `TextDraw.image` 外字降级链/层末文本合成仍存在(文本去重已删,`CGACT[TEXT]`
     `SET` 0/1..10/≥11 与 `'P'` 已对齐,`'P'` 现发 Clear 命令并由 SurfaceStore 清面)。
  3. `yu-font-freetype` 未建:离线 crate 仅有 `freetype 0.8`/`freetype-sys 0.23` 原始
     FFI(bindgen 裸声明,调用需在仓库内新增 `unsafe`),与红线「不新增 unsafe」冲突;
     当前显式后端为 `yu-font-swash`(无运行时 fallback),CI tree guard 强制产品树仅
     `yu-font-swash`。待主人决定允许受限 unsafe 边界或提供安全封装。
  4. Plan IR 仅覆盖简单表达式/普通用户变量/控制流;复杂表达式、系统变量写、
     v555 `other` 拦截、动态标签/翻译站点仍走 `Slow`(旧解释器 oracle);FastOp 未覆盖
     全部命令,`record_events=true` 强制参考路径已实现;尚无 v555/0.495 全量差分 fixture。
  5. 旧 `plan.rs` 优化结构(`MergePatches`/`Contents/apply_text` 等)未删;`Op::Mask`
     与 `CopyTiming` 已删除,死表 `TargetSet` 仍用于目标池(未确认完全死)。
  6. 文档/验收:eris_first_screen 两个用例在 HEAD 同样失败(74 vs 83 passes,
     环境/语料基线,非本轮改动);`yu-save` 缺样本测试需设置样本 env;host-mobile
     probe 测试受 Windows `temp_dir()`(GetTempPath2 忽略 TEMP)影响失败。

## 2026-12-20 续 · v2 收口状态

- 残余 1/5 已收口:`GfxState::frame()` 纯呈现投影(删除 `copy_log/image_log/
  baked_*/pending_*/screen_snapshots/image_prefixes/GlyphChain` 等旧回放字段与
  方法);`WgpuRenderer::render_inner` 改走 `present::plan_surfaces`(按
  `(layer,version)` 上传 `SurfaceStore` 表面,Planner 只做层/组/过渡呈现),
  `plan.rs`/`text_gpu.rs`/旧 wgpu 重放测试删除;`SurfaceSession` 迁入
  `yu-render-core`,命令时刻执行 COPY/IMAGE/TEXT/SWAP/Load、组/根合成、读回与
  外部画面(CPU E-mote 帧)按层/epoch 注册。
- 残余 2:`TextDrawKey` 去重已从 `GfxState` 移除(`LayerTexts` 保留诊断/布局
  记录);像素由命令时刻表面承担,`frame().text_draws` 仅元数据;`TextDraw.image`
  /层末文本合成不再在像素链路使用。
- 残余 3(字体):仍为显式 blocker——离线 `freetype 0.8`/`freetype-sys 0.23`
  只有裸 FFI `unsafe` 绑定,与红线「不新增 unsafe」冲突;产品树守卫为唯一显式
  后端 `yu-font-swash`(无运行时 fallback),待主人决定是否允许受限 FFI 边界。
- 残余 4(Plan IR):新增 EngineOptions/BootConfig `plan_ir` 透传;补 IF/ELSE/LOOP
  差分测试;复杂表达式/系统变量写/动态标签仍 `Slow` 回退旧解释器(oracle),
  `record_events=true` 强制旧路径。
- 残余 6(验收):`cargo test` 各 crate lib/integration 与 wgpu 全绿;CLI
  `case project-eris --all` 9/9 通过(v2 golden 已逐字段 diff 人工审核更新:
  `--backend wgpu` 显式;ops/display_json 因去旧回放变化,png/save 状态变化
  见 PROGRESS 最终汇总)。

## 2026-12-21 续 · 表面结构收口

- **根/组更新阶段(G1)**:`SurfaceSession` 初始化清零根 `:/W0`;`update_root` 通过
  `compose::compose_frame` 在更新阶段一次提交根与全部组层表面,`COPY2 :/W0/`/组源复制
  读上一更新阶段结果而非当前帧懒合成;GPU 回归与 CPU 参考逐像素一致。
- **命令时刻直发与旧回放清理**:`GfxState` 运行时不再构造/计算 `CopyOp/ImageOp` 冻结
  字段,直接发送 `SurfaceCommand`;wgpu `passes.rs` 删除旧 `BlitCmd/PaintCmd/SurfaceWrites/
  AuxPipeline` 表面写入规划与编码分支;`TargetSet` 删除 `DeferredSnapshot`/快照零拷贝
  内容/延迟物化死表。`Op::Copy/Image` 及其 DTO 仍保留为 tests/兼容投影 DTO,产品执行
  路径不使用(残余,已记录 PROGRESS V2-P2-9)。
- **空白面双口径(修正 v2 回归)**:`SurfaceMeta.blank` 跟踪未加工 `CG[FILE=""]` 透明
  灰空白面;像素命令(`SIZE/COPY/MERGE/TEXT` 等)从 `SurfaceStore` 读到透明灰,直接
  绘制/过渡取样经 `SessionLookup`/wgpu `present` 按手册走 `SOLID_BLACK_PX`;目录形
  `CG` 空白面为零字节基面(透明),不误走黑口径。修复 `rewrite_pixels` 未同步
  `SurfaceTex.meta` 与 `TextureCache::solid_fills` 未 pin 导致 blank↔asset 切换 panic;
  新增 CPU/GPU 回归测试覆盖。9 条 `<project-eris>` golden 用例保持 9/9 PASS。
- 残余:旧兼容 DTO 测试投影、旧 `LayerSurfaces` 死字段与 `yu-font-freetype` 红线
  blocker 仍按 PROGRESS V2-P2-9 记录;未做 Phase 5/6 性能优化,未执行 git 写操作。

## 2026-12-21 终审补充

- 修正 `CG[FILE]` 失败跨 epoch 保留旧表面并重绑新键(否则后续 CGACT 写向空键);
  `SurfaceStore` 未取证 IMAGE 对缺失目标直接 no-op;`TRIM` 实际表面尺寸经
  `SurfaceDriver::applied_surface_size` 回写 GfxState 层矩形(同 tick `CGINFO` 对齐)。
- 目录形 `CG` 空白面 SX/SY 展开保持零字节透明基面;空白面双口径由回归锁定。
- `YMV[FILE]/[FRAME]` 通过 `SurfaceBase::Movie` 在命令时刻解码并替换层表面,
  `YMVEND` Destroy;同 tick `COPY2`/CPU 根合成可读影片帧(`v2_surfaces` 12 项)。
- 仍挂账的未取证点:G2 `SIZE3/4/5` 滤波/舍入与全透明 `TRIM`、G5
  `SAVE/LOAD` 无 ID/重复 ID 与 SWAP 层表刷新微场景;YMV CPU/GPU 双份解码属后续性能项。

## 2026-12-21 收口 · FreeType 与旧兼容层清理

- **字体**：新建 `yu-font-freetype`（捆绑 `third_party/freetype-sys`）并接入
  `yu-engine` 装配层；核心保持 `GlyphRasterizer` 显式注入、无运行时 fallback；
  `unsafe` 仅隔离在该 crate 的 FFI 边界。`yu-font-swash` 与 `third_party/swash`
  已删除，字体 golden 已切换为 FreeType 独立期望。
- **旧兼容 DTO/投影**：`Op::Copy/Image`、`CopyOp/ImageOp/ImageTargetBase/CopySource`、
  `TextDraw.image`/`TextImage`、`LayerTexts`/`clear_layer_texts`、
  `CompositorFrame.text_draws`/`text_revisions`、`GfxCapture::observe`/
  `snapshot_replays` 已删除；生产路径只保留 `SurfaceCommand` → `SurfaceStore`
  与呈现 `Op::{Layer,Group,Transition}`。
- **旧文本回放缓存**：`TextComposer` 的 `compose_layer*`/`ComposedLayer`/
  `GlyphPlacement`/`collect_glyphs`/`TextDrawCacheKey`/`content_hash_rgba`/
  `text_base_key`/`texture_content_hash`/`base_cache`/`compose_cache`/
  `RenderTuning.text_base_cache` 及 soft `layer_base*` 辅助全部删除；产品文本
  像素只经命令时刻 `SurfaceSession` 的 `paint_draws`/`paint_layout` 写入层表面。
- **布局 DTO 收口**：`TextLayoutFrame.target` 改为必填 `LayerId`，移除兼容
  `origin` 字段；JSON/探针同步。

## 2026-12-25 旧 golden 退役与 v2 门禁重建（T1）

- 旧回放模型 golden 不再作为 v2 语义真值：旧 `cases/*.json` 与 `eris_first_screen`/`v2_surfaces` 期望按 v2 命令时刻表面模型重新锁定；差异均对应已取证的官方语义修复（`DIV-GFX-109`、`DIV-GFX-110`、`TASK/RESTART`、`A=0 Normal` 不发射有效 op）。
- 新 v2 门禁结果：`<project-eris> case --all` 9/9 PASS；`yu-gfx --test eris_first_screen` 4 passed；`yu-backend-wgpu --test v2_surfaces` 13 passed。
- 详细任务清单与验收记录见 `docs/tasks/v2-pr-readiness-plan.md`；本次未改产品行为，只更新测试/期望与审查文档。

## 2026-12-23 批次 0 门禁记录（历史快照；旧回放门禁已于 2026-12-25 T1 退役重建）

> 以下 RED 记录仅为 2026-12-23 当日旧回放模型历史审计快照；2026-12-25 T1 已退役旧 golden、按 v2 命令时刻表面模型重新锁定期望并重建门禁（当前 PASS 结果见上节）。

- 当前 HEAD `cf119ae` 在 `<project-eris>` release `case --all` 为 **0 passed / 9 failed**：9/9 `display_json_sha256` 与 `ops_total` 不等，2/9 `png_sha256`、2/9 `save_state_sha256` 不等；`yu-gfx` `eris_first_screen` 2 项 `total ops` 期望 5 实际 4（注：2026-12-23 审查轮 debug 复跑 `eris_first_screen` 4/4 passed，旧 2 FAIL 不再复现；`<project-eris>` case golden 仍 9/9 FAIL，不更新 golden）。
- 该提交落地本档案 G1/G4 及 `DIV-GFX-109`/`DIV-GFX-110` 与 `TASK/RESTART` 修正，但未更新 `cases/*.json` 与 `eris_first_screen` 期望，且 PROGRESS 验证段未包含真实样本 case 结果。当前失败与“官方语义修复后 golden 漂移”一致，**不得直接 `--update` 掩盖**。
- **2026-12-23 主人裁决**：主人明确指示“测试不用管，继续按任务书一口气清理完”。因此不更新 golden/cases/`eris_first_screen`，批次 B/C 与后续清理继续；上述门禁保持 **RED** 挂账，任务书退出条件 2 尚未满足，后续汇报不得写成门禁已恢复/全绿。
- 详见 `docs/tasks/v2-pre-perf-cleanup-audit.md`、`PROGRESS.md` 成果 `V2-PRE-PERF-A` / `V2-PRE-PERF-BC`；原始输出 `target/tmp/pre-perf/case-eris-all.log`、`test-yu-gfx.log`。
