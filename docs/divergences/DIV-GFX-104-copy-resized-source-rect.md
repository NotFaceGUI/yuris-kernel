# DIV-GFX-104 · 5xx 立绘淡入归位被竖切:`COPY2` 源层经 `RESIZE` 后的矩形取了旧快照尺寸

- 状态:**fixed**(2026-12-17;回归 `yu-gfx/tests/parity_fixes.rs::copy2_from_resized_snapshot_layer_records_resized_rect`)
- 优先级:高(5xx 系立绘系统通用路径;0.554 `<v555-1>` 实机复现)
- 发现日期 / 发现方式:2026-12-17,真机桌面窗口逐帧步进捕获(`--debug-ui --record` + `frames.jsonl`)

## 复现

- `<v555-1>`(`<v555-1>`,YU-RIS 0.554)读档进入对话;
  立绘淡入(对话切换表态)播放完成后,归位帧起立绘被竖直切掉右侧
  (可见宽 669 px,截断线 x=668),推进下一句/下一次过渡时又完整(1005 px),循环往复。
- 步进捕获(host 2330..3273 = engine frame 1792..2134)逐帧特征:

| engine 帧 | 过渡 op | 可见层 `SPL601` | 画面 |
|---|---|---|---|
| ef1803..1815 | `TRANSITION B→b ID2=a set=0..196` + `b→V size sx=1005 sy=720 x=81 y=33 x2=1085 y2=752` | 1005×720 | 完整(正常) |
| ef1816..1817 | 同上(set=0/16,含 `RESIZE` 加边) | 1005×720 | 内容偏移 (335.8,150)/顶端裁切 |
| ef1818 | `COPY2 a→B` + `B→V size sx=669 sy=720 x=81 y=33 x2=749 y2=752` | 669×720 | **竖切**,右 336px 消失 |
| ef1819..1831 | 无(静态) | 669×720 | 竖切保持 |

  像素核对:`f002487`(ef1803 完整帧)与 `f002330`(ef1792 竖切帧)左 669 列逐像素
  完全相同(mean diff 0.00)→ 是**同原点更窄的裁切**,不是内容/位置错。

## 官方行为

- `CGACT[RESIZE]` 执行体 `FUN_0043c971` 改写图层矩形 `+0x78/+0x7c =srcW+X+X2 / srcH+Y+Y2`
  (`DIV-GFX-077` §2.4 / op.rs `resize_base` 注释);
- `COPY/COPY2` 执行体 `FUN_0042f809` 动作后把**目标层** `+0x78/+0x7c` 写成源层
  当前矩形(全幅复制 = 源矩形;局部 = `X2-X+1/Y2-Y+1`)(`DIV-GFX-077` §2.4);
- `CGINFO[SX/SY]` 直接读 `+0x78/+0x7c`(`0x43d86d/0x43d87d`)。
- ⇒ 0.554 立绘淡入收尾:`SPLBUFa601` 750×1747 → `RESIZE` 上+150/左+335.8 →
  1086×1897 → `COPY2 → SPLBUF601` 后 `CGINFO[SX](SPLBUF601)` 必须为 **1086**。

## 内核行为(修前)

- 脚本 `es.CGACT_SIZE`(0.554 `s89 pc2089`)按 `CGINFO[SX/SY](src)` 现算裁切:
  `SIZE_X = msx+mlx-1`(mlx=-80)、`X1=81`、`X2=lsx-1`、`Y1=33`、`Y2=752`。
- 过渡帧 `src=b`(`SPLBUFb601`,画布=to 的 1086×1897)→ `CGINFO=1086` → 1005×720 ✓;
  归位帧 `src=B`(`SPLBUF601`,`COPY2 a→B` 得来)→ 内核 `cgact_copy` 对
  `TextureRef::Snapshot` 源直接取 `snapshot_display_size(旧快照)` = **750×1747**
  (a 上那次 `copy cache→a` 的记录),无视源层经 `RESIZE` 已改写的 `Image.size`
  = 1086×1897(并已清 `display_rect`)→ `CGINFO[SX]=750` →
  `es.CGACT_SIZE` 得 `X2=749、SIZE_X=669` → 立绘只画左 669px(x=668 竖切)。

## 根因

`crates/yu-gfx/src/state.rs::cgact_copy` 的源尺寸计算按纹理种类 match:
`TextureRef::Snapshot(id) => snapshot_display_size(id)`,绕过了图层自身当前矩形
(`display_rect` / `Image.size`)。与 `CGINFO` 的查询优先级
(`display_rect → Image.size → 纹理/资产`,见 `DIV-GFX-077` §2.4、`query_layer_size`)
不一致。

## 修法

`cgact_copy` 源层尺寸改为与 `query_layer_size` 同序:
`display_rect`(最近 COPY 矩形)→ `Image.size`(RESIZE/SIZE/CG[SX/SY] 改写后)
→ 纹理来源(资产元数据/旧快照/影片/1×1)。

## 回归

- 单测:`crates/yu-gfx/tests/parity_fixes.rs::copy2_from_resized_snapshot_layer_records_resized_rect`
  - 旧逻辑:`assertion left == right failed: left Int(750) right Int(1086)`(FAIL)
  - 修复后:pass
- `cargo test -p yu-gfx`:全部通过(parity_fixes 53、info_query 32 等)。
- 真机:release 重建部署到 `his/` 后桌面实机复跑。
