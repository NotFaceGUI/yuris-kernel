# 任务书 · 官方快进语义 / `_DXMODE` / 资产解码 / 表面原语对齐与快进长帧优化（2026-12-23）

> 状态：**进行中（2026-12-23 快速落地批次：F1 / F2 热路径 / F3-03 / 既有 F5 项有增量；F4 本轮按要求跳过）**。主人审阅后按批次推进。
> 依据：2026-12-23 对官方 0.495（sha256 `4f5eefa3…`）与 v494 `<game-b>` 的只读证据分析；
> 证据锚点均来自官方脚本、官方 exe 反汇编/反编译及只读运行时内存探针。
> 范围：不改官方语义、不猜官方行为；所有优化必须可开关/可回滚，像素、事件顺序、
> 诊断文本、存档字节、`SCRIPTPOS` 与确定性优先于性能。
>
> 纪律：被跟踪文件只写占位符（`<repo>`、`<project-eris>`、`<game-b>`、`<sdk-0495>` 等），
> 不写真实游戏名与本机路径；未经主人明确指令不执行 git 写操作；不新增 unsafe；
> 不乱加 `std::env` 调试开关；缺样本/GPU 必须显式 `SKIP` 并计数，禁止空跑通过。

---

## 0. 一句话目标

在**保持官方可观测语义**的前提下，把快进/角色切换长帧的四类主因逐一收口：

1. 接官方 `FPS[SET]` 节拍与 `FPS[SKIP]` 的**下一 tick 呈现跳过**；
2. 降低快进 burst 的 VM 命令执行成本（不跳过任何脚本命令）；
3. 收口 PNG/资产解码的同步长帧（缓存命中、预取、归一化融合/解码加速）；
4. 补官方 `_DXMODE=1` 纹理层直绘 + `DXBUF` 路径并按样本正确解析 `_DXMODE`，
   使 `<project-eris>` 不再被迫走与官方不同的 `_DXMODE=0` CPU 精灵表面链；
5. 在以上完成后，再做有观察屏障保证的表面操作融合/冗余清除优化。

---

## 1. 已证实事实与证据基线（开工前必须复核）

> 以下“已证实”为 2026-12-23 分析结论；落地前按当前工作树重新 grep 定位，禁止按旧行号直接改。

### 1.1 `FPS[SET=60 SKIP=1]` / `SKIP` 语义（0.495；v494 地址平移）

- 【已证实】0.495 `FPS` handler `0x4457a8`：SET 参数（presence `0x684160`）→ `0x4457f8` 写入
  `[0x5b47f0]`；SKIP 参数（presence `0x684161`）→ 写入 `[0x5b47f4]`。
  初始数据 `0x5b47f0=60`、`0x5b47f4=1`；脚本 `es_First.yst:105`、`es_Scenario.yst:1049`
  写 `FPS[SET=60 SKIP=1]`。
- 【已证实】节拍函数 `0x41aa70`：目标周期 `0x3e80000 / fps`（16.16ms，60fps≈16.6667ms）；
  提前则 `Sleep`；滞后时 `excess = elapsed - target`，若 `excess >= 0xfa`(250ms) 先清零，
  否则 `skip = (excess >= 3*target) && FPS[SKIP]`。即 60fps 下需总帧长约 ≥66.7ms 才触发，
  且滞后超过 249ms 的 tick 不置 skip。
- 【已证实】tick 函数 `0x4040f8` 始终执行 tick 计数、任务泵 `0x404398`、状态传播 `0x42c400`；
  上一 tick 的 skip 标志 `[0x5d1760]` 只跳过下一 tick 的两个窗口/更新块
  （`0x408a1c`→`0x409cd8` D3D BeginScene/EndScene/Present，以及 `0x4177b0`/`0x41addc`/`0x41ade8`）。
  **不跳过 VM 逻辑 tick、不降低脚本命令执行、不改变文本/精灵脚本快进。**
- 【已证实】v494 同构：`FPS` handler `0x4455e8`、SET helper `0x445638`、节拍 `0x41ab40`，
  数据 `0x5b46d0=60`、`0x5b46d4=1`。
- 【现状】内核 `op_fps` 只存 `fps/skip` 并发 `VmEvent::Fps`
  （`crates/yu-rt/src/vm/handlers/control.rs` 约 650-686 行；`crates/yu-rt/src/vm.rs`
  `skip()`/`set_fps()`）；桌面宿主固定按 `opts.fps=60` 调度
  （`crates/yu-platform/host-desktop/src/lib.rs` 约 2432 行），未消费 `FPS[SKIP]` 呈现跳过。
  **任务 F1 即补此语义。**

### 1.2 脚本层快进（`<project-eris>` 0.495 源脚本）

- 【已证实】`@es.TX.SKIP`/`@es.TX.CSKIP` 置 `@es.TX.IKKATSU=1`
  （`es_Text.yst:744-746`），`IKKATSU=1` 只让 `es_Text.yst:771` 的字符等待条件恒真，
  `es.TX.Main.105` 在同一帧逐字输出整页直到点击标记/页尾；每字仍执行
  `es.TX.OUTPUT.ONE`（`es_Text.yst:955-1127`）的日志/字体/绘制命令；排版命令
  （`es_Text.yst:676-724`）仍执行。无整段跳过脚本的提前跳转路径。
- 【已证实】`mSKIPTIME` 由 `GSD(120,04)` 按 `>=192 ×4 / >=128 ×2 / >=64 ×1.5`
  计算（`es_Text.yst:1275-1279`），只在 `:1290/:1344` 控制点击等待放行；`GSD(120,05)`
  由 `es_GSD.yst:1320-1335` 映射为 `2/3/5/8/12/16/32`，在 `es_Sprite.yst:1290` 及
  waits `:6982/:7042/:7147` 乘到 `mTADD`；点击/特例时 `mTADD=999999999`
  （`:1295/:1299/:6983-6984/:7043-7044/:7152`），`es_ERIS.yst:1044` 对淡入淡出
  直接 `@mNOW=256`；`es_ERIS.yst:1005-1011` 的乘法在注释内，非生效路径。
- 【高置信推断】快进页输出帧命令数约为整页逐字命令总和；官方普通点击转场历史 L1
  trace 为 101,580 命中 / tick 299–308（≈1.0×10^4/帧，见 `tools/official_trace/README.md`
  §4.7）；官方 fast-forward 精确每帧命令数/单条命令耗时**尚未取证**，需 F0 采集。

### 1.3 `_DXMODE` 三路事实

- 【已证实】0.495 系统变量 `_DXMODE`（id 113）由 `0x427350` case `0x71` 返回全局
  `0x8012e4`（`0x427778 movsx ebp, byte [0x8012e4]`）；v494 对应 `0x8025c4`
  （`0x42770c`）。ABI 初值 0（`docs/formats/v555-sysvar-abi-measured.tsv:125`，
  0495/0494 同表）。
- 【已证实】0.495 初始化：`0x461dc0 call 0x4661ec` 依序 `LoadLibraryA("emotedriver.dll")`、
  `LoadLibraryA("YSEmote.dll")`，成功后置 `0x801750=1`（`0x4668b1`）；`0x461dc5` 判
  `0x801750`，现代 Windows 版本门控（`0x461b8f` build≥0x41）成立时
  `0x461dda mov byte [0x8012e4],1`；D3D 初始化失败 `0x461f3d`/`0x40a467` 清零。
  v494 同构于 `0x461b58-0x461b72`（读 `0x802a28` 写 `0x8025c4`）。
- 【已证实】运行时只读探针（原始数据只读，临时副本）：`<project-eris>` 0.495 启动后
  `0x8012e4=01`、`0x801750=01`（带两份 DLL、现代 Windows、D3D 初始化成功）；
  `<game-b>` v494 无 `YSEmote.dll`/`emotedriver.dll`，初态读到 `0x8025c4=00`、
  `0x802a28=00`（完整 title 持续 trace 仍建议 F0 补采）。
- 【已证实】`_DXMODE` 影响脚本分支与引擎路径：
  - `_DXMODE=1`：`es_Sprite.yst:4093-4096` 不再创建独立显示层/清屏；
    `:7976-7998` 不再 `CGACT[TRANSITION=1]` + `GOSUB es.CGACT_SIZE`，改为
    `CG[ID=$LB1 TEX=@_DXMODE … FRX/FRY/FRZ/FCX/FCY/FSD/FMD/FID/F]` 纹理层直绘；
    `es.CGACT_SIZE` 内 `SIZE2=1`（`es_Sprite.yst:8666,8689`）等 CPU 缩放链被跳过；
    `:8063-8104` 的 `CGACT[ROTATION]`、`:8170-8176` 的中心偏移等被跳过；
    `es_Scenario.yst:1176-1181` 截屏改走 `CG[ID=DXBUF DXDRAW=1]` + `COPY2 DXBUF`。
  - 但 `_DXMODE=1` 并非全引擎绕过：连番/图案动画帧裁剪
    （`es_Sprite.yst:4036-4044,5219-5227` 的 `SIZE/COPY2/RECTPAINT3/MERGE2`）、
    YMV `TEXCOPY`（`:8884,8956`）、截屏 `DXBUF` 复制等仍执行。
  - 【已证实】引擎 `CG` handler 在 `DXBUF=1`（presence `0x68416d`）时
    `0x42b0b2/0x42b0c0` 写全局 `[0x801508]`；D3D 呈现尾段 `0x40a053..0x40a0b1`
    在尺寸匹配时调用 `0x417384` 把后缓冲拷入 DXBUF 层。内核尚未建模。
  - 【现状】内核 `dx_mode` 是宿主注入默认 0（`crates/yu-engine/src/engine.rs` 约
    393/526 行；`crates/yu-rt/src/sysvar.rs` 返回 `vm.dx_mode`），渲染器不按
    `dx_mode` 分支（`crates/yu-render/wgpu/src/passes.rs` 约 308 行、
    `crates/yu-render/soft/src/render.rs` 约 460 行注释均按 `_DXMODE` 无关处理）。
    **`<project-eris>` 官方 1、内核默认 0，分支不一致，任务 F4 处理。**

### 1.4 `CG[FILE]` / PNG 解码（0.495）

- 【已证实】命令时刻同步：`CG` handler `0x42a514` → FILE 参数检查 `0x42a7a9`
  （presence `0x684181`）→ `0x42a7dd call 0x42c2a8` → `0x42c2bf call 0x40c7c9`
  → 格式分派；PNG 分支 `0x40c950 call 0x40fb54`；成功统一
  `0x40c880 call 0x40c748` 透明灰归一化 + `0x40c885 call 0x40c7b0`。
- 【已证实】PNG 使用静态 **libpng 1.2.28**（`0x40fbb2 call 0x4b2024`，字符串
  `"1.2.28"` at `0x808264`）+ **zlib 1.2.3**（`0x4b21ad` 引用 `"1.2.3"`），
  纯 C 单线程；`0x4b230c` 逐行直接写入层 `+0x90`（无中间整图）；解码后
  `0x40c748` 全图扫描把 `alpha==0` 像素写为 BGRA `80 80 80 00`（`0x00808080`）。
- 【已证实】无解码资产缓存/预载；重复 `CG[FILE]` 重新读流解码；旧表面指针经
  `0x40c680`→`0x469098` realloc 式复用/分配，随后全行覆盖。失败保留旧表面。
- 【未知/待验证】官方 1638×2987 RGBA PNG 精确解码耗时尚无打点计时；高置信估计
  10^1–10^2ms（32 位单线程 libpng 1.2.28+zlib 1.2.3 + 全图归一化 pass），需 F0 实测。
- 【现状】内核 `TextureStore` 已按资产 key 缓存（默认 512MiB，`tuning.rs` 约 62 行），
  `decode_asset_cached` 仅 miss 时解码并一次归一化（`texture_store.rs` 约 1766-1770 行），
  x86 默认 `image` 后端（仓内注释 `texture_store.rs:1751` 记录 1100×825 RGBA：
  libpng 7627µs vs image 1897µs）；预取默认关闭（`tuning.rs:107`）。首次 miss
  仍同步 8–21ms，且归一化为额外全图 pass。任务 F3 处理。

### 1.5 表面原语（0.495；v494 同构平移）

- 【已证实】每层独立 CPU BGRA8 表面：`layer+0x34` → `D`，像素 `D+0x90`，
  宽高 `D+0x78/+0x7c`，`+0x86` 透明/不透明标记，`+0xa4` 图层种类；无全局 COW/
  引用共享/版本栈；`SWAP`（`0x42f57d`）只换名称/属性不动 `+0x90`。
- 【已证实】`RECTPAINT/RECTPAINT2/RECTPAINT3`：`0x43185c`，原地写 `+0x90`；
  mode1 写 `0xFF000000|SET&0xFFFFFF`，mode2 写 alpha 字节，mode3 写 32-bit；
  闭区间；全不透明/全区域时 `+0x86=0`。
- 【已证实】`COPY/COPY2`：`0x42f809` 内 `0x431096/0x431203 call 0x43c8d4`，
  分配新目标缓冲、逐行拷贝、释放旧 `+0x90` 替换；`COPY` 复制属性，`COPY2` 不复制。
- 【已证实】`MERGE/MERGE2`：`0x43b33c`/`0x43b8ec`，原地写目标 `+0x90`，
  `+0x86=1`；调用函数指针 `0x5d1618/1c/20/24`（`0x403588` 绑定到
  `0x4028f8/0x402828/0x402758/0x402654`），标量逐像素 + alpha 查表。
- 【已证实】`TRANSITION/TRANSITION2`：`0x43bad0`/`0x43bca0`，原地写目标；
  `DAT_5d15e0` 绑定 `0x402d7c`/`0x402fe0`（MMX `punpcklbw/pmulhw/psubw/paddw/packuswb`）；
  TRANSITION2 阈值极端退化为拷贝，否则 `0x43c110`/`0x43c008` 混合。
- 【已证实】`SIZE/SIZE2/3..`：`0x43772c`，CPU 重采样，新尺寸 `param/100`；
  同层同尺寸复用旧缓冲，`+0x99==1` 且目标更小可复用目标缓冲，否则分配新缓冲并替换；
  五路重采样函数；更新 `+0x78/+0x7c`。`TRIM`：`0x43c539` 扫描 alpha!=0 bbox，
  SET 位 8/4/2/1=上/下/左/右，同尺寸复用缓冲。
- 【已证实】`FUN_00403588` 启动时按 CPU 特性选 3 档函数指针；拷贝 `0x401a10`
  （MMX `movq` 8B/次）、过渡 `0x402d7c/0x402fe0` 为 MMX 64-bit，无 SSE2/AVX/NEON/GPU。
- 【高置信推断】1638×2987 表面 = 4,892,706 px = 19,570,824B；全幅 COPY 约
  39MB 流量（约 3–8ms）、MERGE/TRANSITION 约 58–80MB 流量 + 计算（约 5–20ms）；
  RECTPAINT 约 1–4ms 写带宽级。官方原语本身不比内核并行实现必然更快；官方长帧
  优势主要来自 `_DXMODE=1` 少做 CPU 操作与 `FPS[SKIP]` 呈现跳过。

### 1.6 VM 命令量

- 【已证实】快进仍执行全部脚本命令（见 §1.2）；内核快进 burst 背景实测 10–18 万条/
  帧、纯 VM 6–15ms（约 40–90ns/条；该背景数据本轮未重跑）。官方 fast-forward
  命令数/分派耗时需 F0 trace。
- 【现状/待复核】`docs/v2-rewrite-report-2026-12-20.md` 记录 Plan IR/FastOp 仍有
  复杂表达式/系统变量写等 Slow 回退残余；当前 HEAD 需重新 profile 后再扩覆盖。

---

## 2. 目标与非目标

### 2.1 目标

1. 官方 `FPS[SET]/[SKIP]` 节拍与呈现跳过在实机桌面路径对齐；VM/事件/诊断不变。
2. 快进 burst 的 VM 成本可量化下降，且脚本命令序列/事件/诊断逐字节不变。
3. PNG/资产首次 miss 与归一化长帧下降；缓存命中/预取不改变命令时刻错误与诊断顺序。
4. 按官方证据实现 `_DXMODE=1` 纹理层直绘 + `DXBUF` + E-mote 屏幕 RT 对齐，
   并按样本/初始化条件正确解析 `_DXMODE`（`<project-eris>=1`、`<game-b>=0` 为验收样本）。
5. 证据、测试、基准、分歧台账与 `PROGRESS` 全量闭环；任何未取证处标 `Unimplemented`/
   `Unknown` 与最小实验，不猜。

### 2.2 非目标

- 不改变官方脚本语义、不增加“快进时跳过整段脚本/跳过 `CG[FILE]` 解码”的捷径；
- 不把 SOC/架构重写、非相关渲染器/字体/音频优化混入本轮；
- 不因性能弱化官方证据测试；不更新既有 golden 来掩盖漂移（需主人裁决）；
- 不在未取证前全局把 `_DXMODE` 默认改成 1；
- 不把 `FPS[SET]` 改成读写墙钟的确定性违背（固定步长/`case` 模式保持确定性）。

---

## 3. 批次总表

| 批次 | 主题 | 条目 | 依赖 | 风险 | 预计收益 | 状态 |
|---|---|---|---|---|---|---|
| F0 | 官方 trace/耗时基线采集与埋点 | F0-01…F0-04 | — | 无 | 钉死未知项与验收目标 | 未开始 |
| F1 | `FPS[SET]/[SKIP]` 节拍与呈现跳过 | F1-01…F1-03 | F0（可先做） | 低 | 削减 >66ms 重帧后的 present/窗口成本；语义对齐 | 进行中（F1-01/F1-02 已落地；F1-03 调试面板已接线） |
| F2 | VM burst 优化 | F2-01…F2-03 | F0 | 中 | 直接降 6–15ms 纯 VM 成本 | 进行中（LET 数组常量下标直写 + CG 热路径降本已落地；完整归因表未做） |
| F3 | PNG/资产缓存、预取与归一化 | F3-01…F3-04 | F0 | 低-中 | 降 8–21ms decode spike 与归一化 pass | 进行中（F3-03 行内归一化融合已落地；F3-04 真实 PNG 对拍/基准；F3-01/F3-02 未完成） |
| F4 | `_DXMODE` 解析、纹理层直绘与 DXBUF | F4-01…F4-05 | F0、F3 | 高 | **最高**：`<project-eris>` 对齐官方 1 分支、去掉精灵 CPU 大表面链 | 未开始 |
| F5 | 表面原语优化 | F5-01…F5-03 | F0、F4 | 中-高 | 降同帧 5–10 条大表面叠加 | 未开始（沿用既有工作区 H-10/H-13 图像/池优化，不视为本轮完成） |

> 建议顺序：F0 → F1 → F2 → F3 → F4 → F5。F1/F2/F3 可部分并行，但 F4 必须等 F0
> 官方 trace/层树证据与 F3 解码缓存稳定后开工。

---

## 4. 逐批次明细

### 批次 F0 · 官方 trace/耗时基线采集与埋点

**目标**：把报告中标记“高置信推断/未知”的官方数据升级为可复现证据，并建立
与内核同口径的对照基线。采集工具沿用/扩展 `tools/official_trace/`，输出写仓库外或
`target/tmp/`，不入库。

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F0-01 | 扩展 `probe_dispatch.py` 或新增只读探针：记录每 tick 命令行 `(script,pc,handler/name)` + `rdtsc`，按 tick 聚合命令数、各命令计数/总耗时、VM 泵耗时 | 官方 0.495 `<project-eris>` 快进序列（手动 Skip/CTRL）产出 JSONL/CSV；至少覆盖一整页输出、点击等待切换、一次角色/场景切换；附原始命令与解析脚本 |
| F0-02 | 采集 `FPS`/skip/present 埋点：每 tick `[0x801268]`、`0x5b47f0/0x5b47f4`、`0x5d1760/0x5d1768`、`0x801954`、`0x409cd8` 命中与耗时；v494 用对应平移地址 | 能回答：官方快进帧命令数量级、SKIP 实际触发次数/条件、present 跳过前后帧耗时 |
| F0-03 | 采集 `_DXMODE`/`DXBUF`/层树：启动后读 0.495 `[0x8012e4/0x801750/0x8012e8/0x801334]`、v494 `[0x8025c4/0x802a28/0x8025c8/0x802614]`；命中 `CG[DXBUF]`/`CG[DXDRAW]` 分支、`0x40a053..0x40a0b1`/`0x417384` 拷贝耗时、层树 dump | 分别给出 `<project-eris>`（期望 1）与 `<game-b>`（期望 0）完整 title/正文证据；附官方截图/层 dump |
| F0-04 | PNG/JPEG/表面操作耗时打点：`0x40fb54` 入口/成功/返回、`0x40c748`；`0x42f809`/`0x43185c`/`0x43b33c`/`0x43b8ec`/`0x43bad0`/`0x43bca0`/`0x43772c`/`0x43c8d4`/`0x43c539` 入口起止耗时与层/区域/参数；目标含 1638×2987 RGBA PNG 与同尺寸表面操作 | 给出官方耗时表与内核实测对照；未触发项必须列出并解释 |

> 禁止在行循环内下断点；只读观测、不改游戏数据；临时副本放仓库外。缺少某样本时
> 显式 `SKIP` 并计数，不静默通过。

### 批次 F1 · `FPS[SET]/[SKIP]` 节拍与呈现跳过

**证据**：`0x4457a8`/`0x4457f8`、`0x41aa70`、`0x4040f8`、`0x409cd8`；v494
`0x4455e8`/`0x41ab40`。内核现状见 §1.1。

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F1-01 | 在引擎/宿主可读路径暴露当前脚本 `fps`/`skip`（不改变 `VmEvent::Fps` 语义与事件数） | 单测：`FPS[SET=n SKIP=b]` 后宿主读到同值；无额外诊断/事件 |
| F1-02 | 桌面实时路径实现官方节拍：16.16ms 累加器、`Sleep` 提前、滞后调钟、`excess>=3*target && <250ms && SKIP` 生成 skip 标志；下一 tick 跳过 render/present/窗口更新但保留 VM tick/状态/命令/逻辑帧计数；无头/fixed-step/`case` 默认每逻辑帧渲染 | 单测模拟 lag 0/1/2/3/4 倍与 >250ms；验证 skip 只影响下一 tick、阈值与官方一致；同逻辑帧序列下 VM trace/状态/像素与不跳过路径一致（最后一帧全量渲染） |
| F1-03 | 诊断/统计接线：`present_skipped`、`fps`、`fps_skip`、`lag_ms`、skip 后帧间隔；实机跑快进/正常场景对比 | 诊断文本与既有字段不改语义；F0 trace 对照中阈值/present 跳过行为一致；无 golden 漂移 |

**风险/回滚**：若不改引擎渲染结构难以做到“只跳过 present”，先在宿主层不提交 present
但保留逻辑帧渲染结果；提供 `--no-fps-skip` 回退开关（临时验收用，验收后按主人裁决保留）。
**禁止**：不要按“凡慢帧就丢 present”实现；不要跳过 VM tick。

### 批次 F2 · VM burst 优化

**证据/现状**：§1.2/§1.6；内核快进 burst 背景 10–18 万命令/帧、纯 VM 6–15ms；
Plan/FastOp 覆盖需按当前 HEAD 重新审计。

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F2-01 | 采集当前 HEAD 在 `<project-eris>` 快进场景的 opcode/命令计数、`--profile-commands` 单价；列出 Slow 回退与分配热点（`GOSUB/RETURN/LET/IF/LOOP/LOOPEND/VARINFO/CGINFO` 等） | 产出归因表（命令、次数、单价、总耗时、Slow/Fast 标记）；至少 3 次可复跑 |
| F2-02 | 扩展预编译/Fast Plan 覆盖与热路径降本：优先高频简单控制/赋值/数组访问/参数窗口；避免成功路径 `Vec`/`Value`/`Diag` 构造与重复查表；参考解释器仅作 oracle 保留 | 快进 burst 命令数与 `(script,pc,name)` 序列与改动前逐条一致；事件/诊断/变量/像素 golden 全过；profile 显示目标热点下降 |
| F2-03 | 回归：`--plan-ir=off` 对照、trace 顺序对拍、性能基准（固定场景、release、记录 p50/p95/max、命令/帧与 ns/cmd） | `cargo build --workspace --all-targets` + 相关 crate 测试 + 桌面基准有前后表；未改变脚本命令数量（不靠省略命令换速度） |

### 批次 F3 · PNG/资产解码、缓存、预取与归一化

**证据/现状**：§1.4；官方路径与内核 `TextureStore`/`decode_asset_cached`/`tuning.rs`。

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F3-01 | 测量并固定 `<project-eris>` 大图（1638×2987 RGBA 量级）缓存 miss/hit、归一化、`CG[FILE]` 命令耗时；确认活跃资产不被预算误淘汰（默认 512MiB，必要时 pin 当前场景/角色工作集） | 重复换装命中缓存；无额外解码；像素/诊断不变；报告中记录内存峰值与预算 |
| F3-02 | 预取触发点：场景/角色切换信号与 `CG[FILE]` 声明链；预取 worker 复用现有 `PrefetchWorker`；**预取失败不得提前产生诊断**，命令时刻仍按原同步路径解码并产出同一诊断/错误文本；固定步长/确定性不受影响 | 单测：预取成功命中与未预取像素/诊断逐字节同；预取失败/缺失命令时刻错误码与文案完全同且顺序不变；`<project-eris>` 首用长帧下降 |
| F3-03 | 归一化融合/向量化：把 `alpha==0 → 0x00808080` 融合到解码行输出或 SIMD/分块扫描，去掉独立 19.6MB 读+写 pass；保持 alpha!=0 像素不变 | 与原 `normalize_transparent_alpha_zero` 逐字节一致（含全透明/混合 alpha/大图分块边界）；`yu-gfx` 相关测试全过 |
| F3-04 | 解码器基准（可选）：在不新增 unsafe/不破坏许可前提下评估更快 zlib/libpng 后端（仅以像素一致与收益为依据，不先承诺）；Android 维持现有可选 libpng/NEON 口径 | 基准报告：同图 x86/Android 解码 µs、像素逐字节同、缺环境显式 SKIP；无收益则不换 |

**禁止**：不得把命令时刻同步解码改为“隐藏错误/延后诊断”；不得为省解码而忽略后续
`CGINFO/ONMOUSE/COPY/SAVE` 读取同一表面的需求。

### 批次 F4 · `_DXMODE` 解析、纹理层直绘与 DXBUF

**证据/现状**：§1.3；官方 `<project-eris>` 运行时 `_DXMODE=1`、`<game-b>` 为 0；
脚本分支见 `es_First.yst:167-171`、`es_Sprite.yst:4091-4096,7922-8055,8139-8175,8845-8882,8956`、
`es_Scenario.yst:1176-1181`；引擎 `0x42b092-0x42b0c0`、`0x40a053..0x40a0b1`、`0x417384`。

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F4-01 | 依据 F0 证据补官方均一性文档（分歧档）：记录 0.495/v494 的 `_DXMODE` 解析条件、`TEX` 层语义、D3D 层绘制状态、`DXBUF/DXDRAW` 数据流与截图/缩略图链路、E-mote 屏幕 RT 行为；列出已证实/未知 | 文档含地址/脚本/trace 锚点；未取证项列最小实验，不猜 |
| F4-02 | 实现 `CG[TEX=1]` 纹理层直绘所需的层变换语义：`FX/FY/FBX/FBY/FRX/FRY/FRZ/FCX/FCY/FSD/FMD/FID/F` 在 wgpu/soft 的呈现等价；确保 `_DXMODE=1` 的 `es_Sprite` 直绘分支可完整走通且不执行 `_DXMODE=0` 的 CPU `SIZE2/TRANSITION/RECTPAINT3` 显示层链 | 专门微场景（固定脚本/ybn）下 wgpu/soft/官方截图对拍通过；逐像素/alpha/裁剪/旋转/缩放误差门禁按既有标准；`_DXMODE=0` 既有用例全绿 |
| F4-03 | 实现 `DXBUF` 层（`CG[DXBUF=1]` 写入全局/层登记、`DXDRAW=1` 后缓冲抓取、`0x40a053..0x40a0b1` 语义的 post-present 复制）与截图/缩略图链路（`es_Scenario.yst:1174-1186`）；E-mote 屏幕 RT 输出接入 | 截屏/缩略图微场景像素与官方一致；`DXBUF` 层尺寸/格式/生命周期/预算明确；无悬空全局/无逐帧多余拷贝；有单测与实机报告 |
| F4-04 | `_DXMODE` 解析规则：按官方证据实现引擎启动时判定（E-mote DLL 可加载性/OS 版本门/`yscfg`/D3D 初始化失败回退 0；各平台明确等价策略）；保留显式宿主覆盖；不得把所有样本全局默认 1 | `<project-eris>` 解析为 1 且走直绘；`<game-b>` 解析为 0；提供解析决策诊断；其他样本按 F0 证据逐项列明/未知不猜 |
| F4-05 | 回归与回滚：A/B `_DXMODE=0/1` 微场景、`CGINFO/ONMOUSE/COPY/SAVE` 同 tick 语义、存档/缩略图/翻译/诊断；临时开关可切回 0 | 全量回归通过；分歧档与 `PROGRESS` 记录；开关验收后按主人裁决处理 |

**风险/回滚**：最高风险在纹理层变换像素、DXBUF 后缓冲时机/E-mote RT；必须先在
F4-01 取证并做小场景像素对拍，再启用自动解析；任何未对齐项保留 `_DXMODE=0` 或
显式宿主覆盖并记录，不得静默混用两条路径。

### 批次 F5 · 表面原语优化（仅在 F0/F4 后）

| 条目 | 动作 | 完成判据 |
|---|---|---|
| F5-01 | 按 F0 实测重排同帧 5–10 条大表面操作热点，优先做**无观察者屏障**内的同目标操作融合与幂等全幅清屏省略（屏障必须覆盖 `CGINFO/ONMOUSE/COLOR/TRIM/COPY/COPY2/MERGE/TRANSITION/SWAP/SAVE/frame 捕获/text` 等所有读者） | 命令时刻可观察结果（`CGINFO`/像素/诊断/事件）逐字节同；重帧表面 op 耗时与单帧长帧下降；新增屏障/融合单测 |
| F5-02 | 表面实现微优化：`RECTPAINT` 全幅 fill、池复用、rayon 阈值/分块、避免不必要版本拷贝；只改内部算法不改公式/舍入/透明归一化 | soft/wgpu 像素对拍全过；无 golden 漂移；性能前后表 |
| F5-03 | 若触发官方证据缺口（如 `TRIM` 全透明/SET 边界、`SIZE3/4/5` 滤波、MERGE/TRANSITION 公式），补官方微场景/分歧档后再改 | 证据先于代码；未取证保持现状并记录 |

**禁止**：不得在 `_DXMODE=0` 下直接跳过官方会执行的 `SIZE2/TRANSITION/RECTPAINT3/MERGE`；
不得跳过 `CG[FILE]` 解码/归一化后假设像素未变（后续 `ONMOUSE`/COPY 可观察）。

---

## 5. 验证与门禁（每批次必跑并记录原始结果）

1. `cargo build --workspace --all-targets`（HEAD 上通过；同一文件不跨提交拆分）。
2. 相关测试：`cargo test -p yu-rt -p yu-gfx -p yu-engine -p yu-render-core`、
   `-p yu-render-wgpu` / `-p yu-render-soft`（当前 workspace 包名以实际为准），
   以及 `yu-cli --test logging_guards`。
3. 真实样本：`yu-cli case <project-eris> --all`、`<game-b>` 既有 case；golden 失败先归因
   基线红/环境缺失/语义变化，**不得擅自 `--update` 掩盖**。
4. 新增用例（按批次）：
   - F1：FPS 16.16 累加/阈值边界/下一 tick skip/VM 不变/无头确定性；
   - F2：快进脚本 trace 逐条 `(script,pc,name)` 顺序与状态/变量/诊断同；
   - F3：缓存命中/淘汰、预取失败诊断顺序、透明归一化逐字节；
   - F4：`_DXMODE` 解析、TEX 纹理层变换、DXBUF 截图/缩略图、E-mote RT、`DXMODE=0` 回归；
   - F5：融合/省略的观察屏障与像素一致。
5. 性能口径：固定机器、release、固定脚本/场景；至少 3 轮 A/B 取中位，记录
   p50/p95/p99/max、>16.7/20/33/50ms 帧数、命令数/帧、VM/解码/表面操作分段耗时；
   缺样本/GPU 显式 SKIP 并计数。
6. 每个完成批次：本任务书条目状态改 `已完成`（日期/提交号），`PROGRESS.md` 追加
   “成果 N”（验证命令+原始结果）；行为分歧新增/更新 `docs/divergences/DIV-*`。
   未经主人明确指令不做 git 写操作。

---

## 6. 状态口径与回写

| 状态 | 含义 |
|---|---|
| `未开始` | 未动代码 |
| `进行中` | 已改，未过验证 |
| `已完成` | 过 §5 全部验证并回写本文件与 `PROGRESS.md` |
| `撤回` | 等价性/性能论证不成立，已回滚并记录原因 |

---

## 7. 交付物

- 代码：F1–F5 按批次可独立编译、测试全绿、带回退开关（临时开关验收后按主人裁决处理）。
- 证据：F0 官方 trace/耗时/层树 dump（仓库外或 `target/tmp/` 归档路径清单）、
  新分歧档（含 `_DXMODE`/DXBUF/官方解码耗时/快进命令量实测）。
- 测试：各批次新增回归；soft/wgpu 像素对拍；trace 顺序对拍；性能前后对比表。
- 文档：本任务书状态回写、`PROGRESS.md` 成果、如有必要新增 `DIV-*` 与手册/笔记更新。

---

## 8. 主要风险与回滚

| 风险 | 处置 |
|---|---|
| F1 跳过 present 被误实现为跳过 VM/逻辑帧 | 严格分离逻辑 tick 与呈现；单测 + trace 验证逻辑命令/状态不变 |
| F1 阈值与官方不一致（3 帧/250ms/下一 tick） | 按 `0x41aa70` asm 16.16 累加器实现；单测逐边界对照；F0 trace 复核 |
| F2 VM 优化改变命令顺序/诊断/数值舍入 | trace/golden 硬门禁；参考解释器 oracle 保留；失败即回滚批次 |
| F3 预取把缺失/解码错误提前或吞掉 | 预取失败不产出命令时刻诊断；命令时刻仍走同步语义；单测覆盖 |
| F4 DXMODE 直绘/DXBUF/E-mote 像素或截图不一致 | 未取证不启用；按样本显式解析+覆盖；小场景像素对拍；保留回退 0 |
| F5 融合/省略漏观察屏障 | 列出全部读者屏障矩阵；逐条单测；任何不确定即不融合 |
| 缺样本/GPU 导致假绿 | 显式 SKIP 计数；CI/验收按 `YURIS_REQUIRE_SAMPLES`/GPU gate 硬失败 |
| 工作树并行改动/行号漂移 | 落地前逐条重新 grep 定位；证据优先于旧行号；小提交按文件拆分规则 |

---

## 9. 开工前检查

- [ ] 当前工作树状态、未提交改动、基线测试红项与 `HEAD` 已存档（含主人已知豁免项）
- [ ] 已复跑/保存本任务书 §1 的官方脚本行号与二进制地址锚点（按当前样本与版本）
- [ ] F0 官方 trace 采集方案/临时副本/输出路径已确认，且不改游戏数据、不入库原始截图/trace
- [ ] 未获主人明确指令前不执行 git 写操作、不改 `AGENTS.md`/游戏数据


---

## 10. 2026-12-23 快速落地批次记录（本轮）

> 本轮只做低风险、可独立验证的增量；F4（_DXMODE/纹理层直绘/DXBUF/E-mote）整批跳过，F0 未做。

### 已完成/已落地
- **F1-01/F1-02/F1-03（部分）**：`Engine::script_fps_skip()` 只读暴露脚本 `FPS[SET]/[SKIP]`；`RenderSink::Skip` + `tick_realtime_skip_render(_at)` 只跳过 renderer render，保留 VM tick/命令/事件/状态/逻辑帧/预载/诊断；桌面 `FramePacer` 按 `0x3e80000/fps` 16.16 定点周期、提前睡眠、滞后阈值 `excess>=3*target && <250ms && SKIP`、`>=250ms` 清零不置位、skip 只消费一次且仅实时路径；**调度周期取外部强制 `--fps`（缺省 60），不被脚本 `FPS[SET]` 覆盖；脚本 `FPS[SET]` 仍按 VM 语义生效并提供 `FPS[SKIP]`**；skip tick 不 acquire/present/draw/egui/标题/光标/取证；调试面板增加 pacing 行（`fps=外部强制 (script=脚本) skip/present_skipped/lag_ms/next_skip`）。无头/fixed-step/step/halt 不跳过。
- **F2-02（部分）**：`VariableStore::write_indexed_int` 原地写 INT 数组；`LetArray` 的 `Set` + 常量下标 `[LoadVar(@_LC/普通标量), PushInt(k), Sub]` + 常量 `RHS` 直写快路径（任何不满足/越界/非 INT 回落原路径，诊断与求值顺序不变）；`CG` 解析期直接取首个 `FILE`（单次 clone），无 `MID` 时跳过 `record_mask_op` 扫描；非 E-mote 探针按 `(layer, seq, asset)` 负缓存。
- **F3-03**：大图 RGBA8 PNG 快速路径在反滤波行写回后延迟一行原地做 `alpha==0 → RGB 0x808080`（不破坏下一行 Paeth/Sub 预测），`decode_asset_cached` 直接使用，去掉独立整图归一化读+写 pass；不支持/异常/校验失败仍回落原路径，错误文本不变。
- **F3-04（部分）**：真实 PNG 样本与 `image` 解码逐字节对拍；3 张样本 `image` → 快速路径：`1332x3351` 15.6→11.7ms、`1638x2987` 19.6→16.5ms、`1638x2987` 6.75→6.51ms。
- **预取结论**：尝试过 CLI 默认开启既有 `PrefetchWorker`；固定步长 1150 帧 A/B 无稳定收益（p50 1.27→1.58ms、>=20ms 22→24 帧），且会改变默认内存/后台线程行为，故保持原默认 `off`，未把试验开关带入改动。

### 验证证据（原始文件位于 target/tmp/p5/，占位符口径）
- `cargo check --workspace --all-targets --offline` / `cargo build --workspace --all-targets --offline`：exit 0（`f1f2f3-check.log` / `f1f2f3-build-workspace.log`）。
- `cargo test -p yu-rt -p yu-gfx -p yu-engine -p yu-host-desktop --tests --offline --no-fail-fast`：44 个 target PASS；唯一失败 `yu-gfx::eris_first_screen` 2 passed/2 failed（`total ops left=4 right=5`），与既有基线一致（`f1f2f3-tests.log`）。
- 新增测试：`yu-engine::fps_skip` 2 passed；`yu-host-desktop` lib 46 passed（含 pacer 6 项）；`yu-gfx::psb_probe` 2 passed；`yu-rt::plan_ir` 7 passed；`yu-gfx::png_fast` 2 passed（真空样本路径显式 SKIP/计数）。
- `cargo test -p yu-cli --tests --offline --no-fail-fast`：非 `logging_guards` 用例正常；`logging_guards` 2 failed 为既有基线（源文件既有直写终端宏/未标注 `unwrap_or`，本轮 diff 未新增）（`f1f2f3-yu-cli-tests.log`）。
- 三真实样本 headless 60 帧（release）与基线 `parity-imgpar` 逐字节一致：`<game-b>` rgba `e1490592…`/shot `F61CF9DB…`/display `BC77D8BF…`；`<v479-x>` `f5a44f86…`/`F3AE2A25…`/`FC234787…`；`<v500-relirium>` `d7489c5f…`/`F33A23D9…`/`5236BC00…`（`parity-f1f2f3-final/`）。
- `<game-b>` 既有 case `koto-start`：基线与新 release 结果同为失败 `actual=f6a7aaaa… vs expected=a4c0c0ea…`（既有基线漂移，不更新 golden）（`f1f2f3-case-koto.log`）。
- 实时桌面 A/B（`<game-b>` 1150 帧、`--fps 60 --prefetch=off`）：base `avg_fps=57.1` / 稳态 interval avg `17.29ms` p95 `17.10ms`；new `avg_fps=59.4` / `16.65ms` p95 `16.41ms`；new 观测到 `draw==0` 的 skip tick 1 次、base 0 次（`f1-live-ab-{base,new}/`）。
- 固定步长同场景 A/B（`<game-b>` 1150 帧、`--prefetch=off`，host 1115/1117/1132/1145 命令总数一致）：work p95 `12.00→10.46ms`、avg `2.84→2.80ms`、>=8ms `76→73`；p99/max 受 PNG 首解（13–17ms）与 `transition/merge/size2`（约 12ms/重帧）主导且机器负载波动，未宣称大降（`f1f2f3-ab-{base,new}/`）。

### 未开始/未闭环
- F1-03 仅面板统计；未新增诊断日志行（保持既有诊断文本/顺序不变）；F4 整批未开始；F2-01 完整归因表、F2-02 更广 Plan 覆盖、F2-03 三轮基准未做；F3-01 预算 pin、F3-02 新预取触发点未做；F5-01/F5-03 未做（F5-02 仅沿用既有工作区优化）。

- **2026-12-23 补充修正**：按主人明确口径，`--fps` 是外部强制调度周期（`HostOptions.fps`），脚本 `FPS[SET]` 不能覆盖它；仅 `FPS[SKIP]` 继续作为脚本开关来源。`--fps 120` 320 帧 release 实测全程 120fps（末 160 帧 avg `8.333ms` = `120.01fps`，各 40 帧分段 ~120fps；`draw==0` skip tick 3 次，`target/tmp/p5/fps-forced-120/frames.csv`）；`yu-host-desktop --lib` 46 passed（`target/tmp/p5/fps-forced-host-tests.log`）。

- **2026-12-23 debug UI FPS 修正**：废弃窗口跨度 `(n-1)/span`（启动短间隔会瞬态拔高）与裸 count（从 0 爬升）；改为 `FpsMeter` 实际呈现间隔：5 间隔预热取中位数 + 逐间隔 EMA(0.05)，停顿 >=250ms 重新预热，预热/停顿显示 `-- FPS`，skip tick 不计。`yu-host-desktop --lib` 50 passed（`target/tmp/p5/fps-meter-host-tests.log`）；release `--fps 60 --frames 400` 末 320 帧中位 interval `16.666ms`，无 60fps 后门回拉（`target/tmp/p5/fps-forced-60-verify/frames.csv`）。

- **2026-12-23 回退 png_fast**：按主人指示去除负收益的 `crates/yu-gfx/src/png_fast.rs`（连同 `fdeflate`/`crc32fast` 直接依赖与调用点）；PNG 恢复 `image` 通用解码 + 缓存前统一透明灰归一化。`cargo check --workspace --all-targets --offline` / `yu-gfx --lib` 128 passed / release 构建均通过（日志 `target/tmp/p5/remove-pngfast-*.log`、`build-release-remove-pngfast.log`）。F3-03 行内归一化随 png_fast 一并回退，F3 其余项状态不变。

---

## 11. 2026-12-23 续批：启动链路与 555 VM 热路径

- **YPF/路径缓存与解析简化**：`YpfSource` 拆出 `Arc<YpfIndex>`，`Project` 缓存按 `(路径, ChecksumPolicy)` 复用已解析索引（每次打开仍独立文件句柄/警告状态）；`LookupKey::new` 单遍归一化；`DirTree` 用插入返回值维护枚举顺序，去掉 O(n²) `contains`；`detect_name_key` 首条快筛 + 全表命中快返。`<v555-1>` `bench --frames 240` `boot(off)` 1200ms 级→150ms 级、`first drawable` 约 2.0s→0.85s。
- **Plan IR/VM 热路径**：`FastOp` 152→72B、`ExprOp` 40→32B、`PlanArg` 96→72B（移除未用 `VarSlotRef.name`/`Dims` 等、装箱大项）；`CommandDecl.param_names` 共享 `Rc`；`fill_cmd` 去 `ExecState` 并按 `(script_id,pc)` 复用缓冲；`step_plan_batch` 用 const 泛型剔除无采样/计数热循环分支；`LET` 标量/数组直写、变量下标数组读写、常量左值条件快路径（异常一律回落原路径）；新增 `plan_ir` 对照测试。
- **验证**：`yu-vfs` 全测试、`yu-rt` 全测试（`consistency` 需带 `YURIS_SAMPLE_ERIS_YSBIN`）、`yu-engine` 全测试与 workspace `check/build --all-targets` 通过；`<v555-1>` 240f、`<project-eris>` 120f、`<game-b>/<v479-x>/<v500-relirium>/<v555-pieces>` 60f 与基线 `shot.png/display.json/rgba/events` 全同；`<v555-1>` 无渲染 VM-only 4 轮 A/B vm 1.05→0.94ms、p50 0.71→0.58ms、p95 6.55→6.21ms；全渲染轮次受机器负载波动不宣称稳定收益。原始证据见 `PROGRESS.md` 成果 `V2-PRE-PERF-STARTUP-VM-555` 与 `target/tmp/p6/`。
