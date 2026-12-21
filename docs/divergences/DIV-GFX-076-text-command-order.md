# DIV-GFX-076 · `CGACT[TEXT]` 与图像加工的命令序(外字链根因)

- 状态: **reopen(v2 表面模型实现);历史状态: open(通用原地命令序);外字链已由方案 E 修复(2026-11-04);
  跨层读取的源层文字已修复(2026-12-12,§8)**
- v2 更正(2026-12-20):官方 `CGACT[TEXT]` 直接写目标层 `+0x90`(见报告 §2.0/§12);
  文本进入统一命令序,删除层末 `apply_text`/`TextDraw` 去重/`TextDraw.image` 降级。
- 影响面: `crates/yu-gfx/src/state.rs`、`crates/yu-render/{core,soft,wgpu}`、
  ERIS 外字链(`es_font.yst` s11)、`BT.CGCLEAR` 标签清屏、
  ERIS 精灵字幕(`es.SP.LOADCGT` → `es.CGACT_SIZE`,§8)
- 关联: `DIV-GFX-072` §9、`DIV-GFX-055`、`DIV-GFX-058`
- 证据基线: 官方 0.495 `yu-ris.exe` sha256 `4f5eefa3…`(Ghidra 12.1.4)、
  手册 `cg/cgact.html`、`<project-eris>` s11/s135

## 1. 官方语义(命令时刻写表面)

- `CGACT` 的动作分派 `FUN_0042f809`(`0x42f809`)一进来就取
  `iVar2 = [in_EDX + 0x34]`(目标层对象)、`iVar9 = [iVar2 + 0x90]`
  (目标层**像素表面**),在原表面上执行动作,成功后
  `[iVar2 + 0x90] = local_38` 换新表面、`[+0x78/+0x7c]` 更新尺寸。
  证据: 伪代码 `undefined4 FUN_0042f809(void)` 的
  `iVar2/iVar9/local_38` 段;动作码 `0x01..0x1d` 的分派。
- `CGACT[TEXT]` 走同一层表面: `FUN_004056b8`(`0x4056b8`)按字符取
  8-bit mask 后合成到层表面(`0x404a1b..0x404ac7` 读 AA/DRAWMODE;
  手册 `cg/cgact.html`「元のイメージには戻せません」)。
- 因此官方状态里**没有“文字绘制项列表”**:文字像素在命令返回时已经在
  `[+0x90]`;后续 `MERGE2/SIZE2/MEIDO/RECTPAINT*` 读写的都是**含文字
  的表面**。脚本命令序 = 像素序。

ERIS 外字链(s11 `es_font.yst`,s135 文本):
`CGACT[TEXT]` 画前缀 → `CG[FILE=g01_48]` → `CGACT[SIZE2]` →
`CGACT[MEIDO]` → 多次 `CGACT[MERGE2]` 把外字图叠进文本层 → 继续
`CGACT[TEXT]` 画后缀。官方每一步都改同一层表面。

## 2. 内核现状(近似模型)

- `CGACT[TEXT]` 只记录 `TextDraw { target, x, y, bytes, style, set }` 到
  `text_draws`;后端在**层绘制时**把整层文字合成到基图副本(`apply_layer_text`)。
- `cgact_image` 对任何可执行图像加工都 `clear_layer_texts(target)`——
  用“清文字”避免延迟文字出现在图像加工之后。
- 这是**保守近似**:它保证不会把旧文字错误叠在新图像上,但会丢掉
  “先文字、后图像加工”的官方像素。
- 2026-11-04 实机:外字页第一行从 `」` 开始,`」` 之前的 `CGACT[TEXT]`
  前缀被后续 `MERGE2` 的 `clear_layer_texts` 清掉;外字图也可能因同样
  原因/源链状态不可见。

## 3. 为什么不能按动作类型开例外

“`MERGE2` 不清、其他清”是补丁,语义不闭合。若不清理,以下已取证用法
会坏:

| 用法 | 官方 | 不清理的后果 |
|---|---|---|
| `RECTPAINT3 SET=0`(`BT.CGCLEAR`,`es_Button.yst:4547`) | 把标签面填透明/黑,旧文字被覆盖 | 旧标签文字残留(鬼影) |
| `COPY`/`COPY2` 整面覆写目标层 | 目标层像素整面替换 | 旧文字残留 |
| `SIZE/RESIZE/TRIM/ROTATION` 作用于文本层 | 文字随表面一起缩放/旋转 | 文字停在旧坐标,错位 |
| `MEIDO/BLUR*/MONO/...` 作用于文本层 | 文字像素一起被过滤/着色 | 文字不参与滤镜,颜色/模糊不一致 |
| `MERGE/MERGE2` 上层覆盖文字 | 上层像素盖住下层文字(含重叠区) | 文字被后端画在上层图像之上,重叠区顺序反了 |
| `CG[FILE]` 重建 / `CGEND` 删除层 | 表面重建/释放 | 文字挂到新层或已删层 |

结论: **动作类型例外不成立**。正确语义只有一条:文字必须在命令时刻
成为层表面的一部分,后续图像加工按脚本顺序作用于它。

## 4. 修复选项(需主人拍板)

### A(推荐)· 命令时刻烘焙文字

- `TextDraw` 增加 `seq`(命令序)。
- `GfxState` 在图像/复制加工落到“有未烘焙文字”的层之前,向宿主发
  **bake 请求**:把该层 `text_draws` 用 `TextComposer` 栅格化进层基图/
  override 表面;成功后清空 `text_draws`,再执行图像加工。
- 宿主端口由 `yu-engine` 注入(渲染器持有 `TextComposer`);gfx 不引入
  字体依赖。
- 与官方一一对应:文字成为表面像素,后续动作读同一表面。
- 代价: gfx↔renderer 新端口(公共契约)、`TextDraw.seq`、烘焙缓存失效
  规则;需要主人批准契约。

### B · 后端按 `seq` 重放

- `TextDraw` 增加 `seq`;后端按层把 text/image/copy 操作按 `seq` 排序,
  逐项写入层表面。
- soft 可做;wgpu 图像加工是 GPU pass,文字是 CPU override,混序需要
  render-target 往返/CPU 镜像,复杂度高。
- 不动 gfx 状态,但 backend plan 要大改。

### C · 保持现状(保守清文字)

- 不外字显示;前缀丢失;DIV-GFX-072 §9 保持 open。
- 只在“外字必须显示”不是验收项时可接受;当前主人已指出必须修。

## 5. 验收(实现 A/B 后)

- 合成微场景: `CGACT[TEXT]` 在 (10,10) 画 `A` → `CGACT[MERGE2]` 在
  (20,10) 叠图 → `CGACT[TEXT]` 在 (40,10) 画 `B`;三者都必须可见,
  且 `RECTPAINT3 SET=0` 覆盖 (0,0)-(31,31) 时 `A` 被清掉。
  **该微场景仍属 A/B 的验收;方案 E 只覆盖外字字形链,见 §7。**
- 真实语料: ERIS s135 外字页,截图对照:
  行首必须是 `あ、ちなみにこの「` + 外字 `＃`/`＠` + `」などの…`;
  不是从 `」` 开始。**方案 E 已满足**(2026-11-04,soft `shot-f860-soft.png`、
  wgpu `shot-f1000-wgpu.png`,外字 `?`/`~` 可见)。
- 现有 `text_pipeline` / soft / wgpu 文本测试不回归。**已通过。**

## 6. 当前动作

- 已撤销“MERGE2 例外”补丁,`cgact_image` 恢复保守清文字。
- 2026-11-04 曾按方案 A 接线(gfx 烘焙队列 + Engine 逐 tick 执行 +
  soft/wgpu `bake_text_layer`),**已整体回退**:实机主文本层的绘制项位于
  `99999+4/5` 隐藏哨兵坐标且层基图常为 `None`;烘焙把待合成文字移出
  `text_draws` 后没有产出可见像素,导致整块文本框空白。回退后 desktop
  wgpu 文本恢复(截图「それではまず、背景を拡大してみます。」)。
- 临时 `YURIS_TRACE_TEXT_OPS=1` 诊断钩子已删除(不属于行为改动)。
- 等主人选 A/B/C;选 A 需先拍板 gfx↔renderer bake 端口契约,并解决
  “隐藏哨兵坐标/空基图层”这一类真实文本层的处理,不能复用本次失败实现。

## 7. 方案 E(2026-11-04 落地,主人批准)

方案 E 不重构层表面的命令序,只把**外字字形链**从“图像加工”降级为
“文本图像字形绘制项”:文字与字形都由文本合成器在层末画一次,既避免
B+ 的多遍合成闪烁/锯齿,也保住 MERGE2 之前的前缀字。

### 7.1 官方链(逐命令)

`es_Font.yst:573..616`(0.495 散盘,`es_font.yst` s11)每个外字字符:

```text
CG[ID=TX.GAIJI.BUF E=0 FILE=g01_XX{22,36,48}]   // 单资产源层
CG[ID=TX.GAIJI1 E=0 FILE=""]                    // 空目标层
CGACT[ID=TX.GAIJI.BUF ID2=TX.GAIJI1 SIZE2=1 SX/SY=@FONT.SIZE]
CGACT[ID=TX.GAIJI1 MEIDO=1 SET=@FONT.COLOR]
... 同形状的 GAIJI2(阴影)6 次 MERGE2、GAIJI3(描边)6 次 MERGE2 ...
CGACT[MERGE2=1 ID=TX.GAIJI1 ID2=$ID X=@FONT.X Y=@FONT.Y]  // 主字形
CGEND[TX.GAIJI.BUF/GAIJI1/GAIJI2/GAIJI3]
```

- 源层/目标层都显式 `E=0`(不可见),`CGEND` 立即回收;字形位置就是
  `@FONT.X/Y`(文本层绝对坐标)。
- 官方 `MERGE2` 与 `SIZE2/MEIDO` 都在 `FUN_0042f809` 的同一层表面上执行
  (§1),因此这是一条“临时层加工 + 合并进文本层”的数据流。

### 7.2 内核实现

- `yu_gfx::TextDraw.image: Option<TextImage>`(`asset/width/height/tint`);
  `dedup_key`/`hash_text_draw`/display JSON 都含该字段(旧格式逐字节不变)。
- `GfxState::lower_glyph_chain` 在可执行性门禁**之前**按数据流识别:
  1. `SIZE2/SIZE*`:源层是单个 `TextureRef::Asset`、目标层是空层
     (`SolidBlack1x1|None`)、`0<SX,SY<=256` → 记候选(缩放仍照常记录);
  2. 候选层 `MEIDO` → `SET & 0xFFFFFF` 记 tint;
  3. `MERGE2` 源=候选、目标层存在 → 向目标文本列表追加
     `TextDraw::image`,并 `return true` 跳过 MERGE2 图像加工(不触发
     `clear_layer_texts`,前缀字保留)。
  其它图像加工落到候选层 → 候选作废,回退普通图像加工,不猜像素。
- 后端:`text_images_for_draws` 用 `TextureStore.resolve(asset)` 解析像素;
  `TextComposer::paint_image` 按 `SIZE2` 尺寸最近邻采样、`MEIDO` 每通道
  `×(byte/128)`、source-over 写入文本层表面,超出表面裁剪(隐藏哨兵
  `99999+X/Y` 不扩大表面)。
- wgpu 的 GPU 字形快路径只收字形,遇 `image` 项强制走 CPU 合成
  (`has_image_glyph`),避免把“无图”结果写进缓存。
- 图像资产缺失时**不写**合成缓存/文本 baked 签名,下一帧重试。

### 7.3 证据锚点

- REA:`FUN_0042f809`(`0x42f809`)层表面 `[+0x34]+0x90`、`MERGE2` 分派;
  `CGACT[TEXT]` = `FUN_004056b8`(`0x4056b8`,调用点 `0x42e22f`)。
- 手册:`cg/cg.html`、`cg/cgact.html`(SIZE2/MEIDO/MERGE2 语义);
  外字链本身无单页手册,由脚本自证 + 引擎行为锚定。
- 真实语料:`<project-eris>` s11/s135;测试
  `crates/yu-gfx/tests/text_pipeline.rs::gaiji_chain_lowers_to_text_image_glyph`、
  `yu-render-core::text::image_glyph_tests::{image_glyph_paints_and_tints,
  missing_image_is_not_cached_and_retries}`。

### 7.4 与官方仍存的差异

- 图像字形在**层末**与文字一起合成,不在 MERGE2 命令时刻写表面。若
  后续命令对同一文本层再做 `RECTPAINT*/COPY/SIZE/滤镜`,仍走既有的
  “保守清文字”(§2),不会把字形当作表面像素参与那些加工 —— 这部分
  通用命令序差异保持 open。
- 若第三方脚本在候选层上叠加候选链之外的图像加工,候选会作废并回退
  普通 MERGE2 路径(宁可丢字形也不猜被改写后的像素)。

### 7.5 勘误：保留文字不等于按命令序合成

当前工作树对纯颜色滤镜和局部合并保留延迟文字，避免非覆盖区域被整层清掉。
这是显示保留近似：滤镜只改图像面，尚不改延迟文字；合并重叠区域也可能把
旧文字画在后来的上层图像之上。既有保留用例只验证绘制项和位置，不能作为
官方 `0x42f809` / `0x4056b8` 像素顺序的证据。本项保持 open；整图字形
的 `COPY2 → MEIDO → MERGE` 回放修复不依赖这一近似，见 DIV-GFX-098。

## 8. 跨层读取的源层文字(2026-12-12 落地)

### 8.1 症状与根因

- `<v476-prince>`(0.476)点「开始游戏」后的开场字幕:ERIS 精灵宏
  `es.SP.LOADCGT` 建隐藏缓冲层(`SPLBUF<n>`,`E=0`),`\FONT.DRAW` 用
  `CGACT[TEXT]` 把字画进缓冲层,`es.CGACT_SIZE` 每帧
  `CGACT[ID=$src ID2=$dst SIZE=1 …]` 把缓冲层拷到可见精灵层
  `SPL601/701`。官方画面中间有两行字幕,内核中间空白。
- 根因是 §2 近似模型的另一个缺口:`CGACT[TEXT]` 只登记绘制项,后端只在
  **层上屏时**合成;隐藏缓冲层从不上屏,其文字从不进入层表面,跨层 `SIZE`
  读到的是空白面。两行字幕(TX/TX2)都没上屏。
- 勘误: 此前把该现象记为「TX2 时序 / 帧数」问题并反复截帧,属误判。

### 8.2 修复(跨层读取,命令时刻冻结)

- 语义: 官方 `FUN_0042f809` 在 `[层+0x34]+0x90` 的层表面上执行动作,
  `CGACT[TEXT]`(`FUN_004056b8`)在命令时刻把字形写进同一表面(§1)。
  因此任何**读取源层像素**的 `CGACT`,读到的源面 = 基图 + 该层截至此刻的
  全部文字像素。
- `yu_gfx::ImageOp` 新增 `texts` / `texts_signature`(命令执行时源层
  `text_draws` 的冻结快照与指纹;内部字段,不进 display JSON)。冻结条件:
  加工可执行 + 显式目标(`ID2`)+ 目标 ≠ 源 + 动作读源像素
  (`ImageAction::reads_source_pixels`;`RECTPAINT/2/3` 只写不读,除外)。
  覆盖 `cgact_image`、`cgact_transition`(`from ≠ dst`)、`CG[MID]` 遮罩
  (`mask ≠ target`)。与 `CopyOp.texts`(DIV-GFX-058)是同一命令时刻语义。
- 后端: 仅当 `image.texts` 非空时,取到源面后先用 `TextComposer` 把快照
  文字合成进源面(缓存键含文字签名与基图身份),再执行原加工;`texts`
  为空时路径与修复前完全相同。
  - soft: `image_source_surface` / `compose_source_texts`;
  - wgpu: `apply_image → source_with_texts`,派生纹理存
    `source_text_uploads`(随源层存活回收)。
- 原地加工(目标 = 源)不变:仍走 §2 的保守清文字,`texts` 为空。

### 8.3 证据锚点

- REA: `FUN_0042f809`(层表面读写)、`FUN_004056b8`(TEXT 写同一表面),
  同 §1 / §7.3。
- 手册: SDK 0.479 `ERIS/es_Sprite.yst`(`es.SP.LOADCGT` / `es.CGACT_SIZE`
  / `es.SP.DRAW`,`DRAW.FLAG` 换字重画);`cg/cgact.html`。
- 脚本自证: `<v476-prince>` 开场场景(场景 61;`SPLBUF601/701` 文字 →
  `SIZE` → `SPL601/701`,600×40)。
- 回归测试:
  - `yu-gfx` `text_pipeline::cross_layer_image_op_freezes_command_time_source_texts`
    (快照内容、命令时刻、原地 `RECTPAINT3` 不带文字);
  - `yu-backend-soft` `render::{hidden_text_buffer_glyphs_reach_display_layer_via_size,
    size_text_snapshot_is_command_time_and_per_source}`
    (精灵路径与直接画字像素一致;快照按源层、按命令时刻);
  - `yu-backend-wgpu` `wgpu::hidden_text_buffer_glyphs_reach_display_layer_via_size`
    (与 soft 像素一致;同一帧重复渲染命中缓存)。
  - 两端 `visible_text_source_size_does_not_compose_text_twice`: 源层**可见**
    且自带文字时,跨层 `SIZE` 读到的仍是「基面 + 一遍文字」——soft 的
    `layer_surface` 本就不取显示期文字覆盖;wgpu 的 `resolve_source` 对已被
    文本阶段烤过的层返回文字合成前的基面(`LayerSurfaces::raw`)。用例含
    下一帧重发 `SIZE` 的稳态路径。
  - 反向验证: 临时关闭源面文字合成后,两条 soft 像素用例如预期失败。
- 实机: `<v476-prince>` 开场两行字幕恢复(主人 2026-12-12 实机判定)。

### 8.4 与官方仍存的差异 / 边界

- 原地命令序(§4 的 A/B)未动,仍 open,等主人裁决。
- 只冻结主源(`ID`)的文字;多源加工的 `source2/source3` 不冻结。
- 快照是命令时刻: 之后的 `CGACT[TEXT]` 不影响已登记的加工结果(与官方
  像素序一致)。
- 可见层作为滤镜源的路径(soft `filter_from_source`)用的是帧末文字,
  不是命令时刻。
- 性能: wgpu 下源层文字每变化一次要 CPU 合成 + 上传一次;源为未物化
  资产时基图需读回。`<v476-prince>` 的缓冲层只有 600×40;全屏层高频
  换字再跨层拷贝的场景未实测。
- 未单测的情况: 主文本层绘制项挂在隐藏哨兵坐标(§6),若脚本从这种层
  跨层拷贝会走新路径;按合成器的越界裁剪不应产出可见像素。

### 8.5 状态

- 跨层读取部分 `fixed(no-manual)`;通用原地命令序仍 `open`。
