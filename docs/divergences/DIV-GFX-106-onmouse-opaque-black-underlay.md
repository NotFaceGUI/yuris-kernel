# DIV-GFX-106 · `E=0` 全透明 `BT.MASK` 层压在不透明纯黑底图上时 `ONMOUSE` 返回 0，槽位只剩少量 overlay 像素可点

> **已由 [DIV-GFX-109](DIV-GFX-109-cg-file-transparent-gray-normalize.md) 更正(2026-12-22)**:
> 官方 `ONMOUSE`(0.495 `0x43de01` / 0.479 `0x437f24`)只采样被查询层自身 `+0x90`,
> 不穿透下层、无“纯黑 alpha 回退”。本档旧根因/修法(穿透 + alpha 回退)是错误近似;
> 真实根因是 `CG[FILE]` 成功后 `0x40c748`(0.479 `0x428468`)把 alpha=0 像素归一化为
> `0x00808080` 透明灰,使全透明占位 mask 满足 `ONMOUSE >= 1`。下文仅留历史记录。

- 状态:**superseded by DIV-GFX-109**
- 优先级:高(0.479 `<v479-x>` 存/读档槽位几乎不可点)
- 关联:`DIV-GFX-107`(透明层穿透采样)、`DIV-GFX-109`(正确根因)

## 复现

- 0.479 `<v479-x>`:存档/读档页槽位只有右下角约 110×150 区域可 hover/点击。
- `es_Button.yst` `MOUSECHECK`(s0 pc2365):`CGINFO[ID="BT.MASK…" ONMOUSE=1 LET=@col]`
  → `@over = (@col >= @BT.MAP.A(@no))`,`s99` 对槽位设 `MAP.CG="saveload/btn_plate_back_mask"`、`MAP.A=1`。
- 实测 `BT.MASK` 层:`E=0`、`CG[FILE=cgsys/saveload/btn_plate_back_mask]` 为 436×105 全透明 YCG
  (YCG 内两段 zlib 解出 BGRA 全 0);`BT.OFFES.LOAD.TIP.BG`(`back_load.png`)是可见
  1280×800 底图,槽位内部为不透明纯黑 `(0,0,0,255)`。

## 根因

- `GfxState::query_onmouse` 只在隐形层采样到 `[0,0,0,0]` 时调用 `sample_beneath`;
  `sample_beneath` 按 `(z,seq)` 降序返回首个 `px != [0,0,0,0]` 的下层可见像素。
- 槽位内部命中 `back_load` 像素 `[0,0,0,255]`(不透明纯黑),`ONMOUSE` 打包
  `R|G<<8|B<<16 = 0`;脚本 `0 >= MAP.A(1)` 为假 ⇒ `@over=false`。
- 仅在 `BT.OVER...PLATE` 可见层少量非黑彩色像素处返回非 0,把命中区缩成小条
  (临时 ONMOUSE trace 日志:731 次 mask 查询中 557 次采到 `[0,0,0,255]`,
  仅 169 次 RGB 非 0,bbox 约 x476..564/y206..342)。

## 修法

- `query_onmouse` 的 `ONMOUSE` 分支:隐形层(`!visible`)穿透后若 `rgb == 0`
  但 alpha 非 0(不透明纯黑/黑色下层),以 alpha 作为命中值(255),保持真彩
  像素原值;`ONMOUSE2/ONMOUSE3/COLOR` 路径不变。
- 回归测试:`invisible_mask_onmouse_hits_over_opaque_black_underlay`
  (隐性全透明 `BT.MASK` 压可见不透明纯黑底图,断言 `ONMOUSE` 返回 255)。

## 取证备注

- 宿主窗口 `window=1280x800 viewport=1280x800`,缩放 1:1,排除窗口/DPI 缩放。
- 在干净 `HEAD`(stash 掉当天工作区改动后重编译)同样复现;因此不是
  2026-12-17 的 5xx 存档/缩略图/`cgact_copy` 改动引起,属旧 `DIV-GFX-107`
  近似穿透逻辑对纯黑底图的遗漏。
- 回归:trace 构建 + 主 0.479 实机验证,整块槽位 hover/点击恢复。
