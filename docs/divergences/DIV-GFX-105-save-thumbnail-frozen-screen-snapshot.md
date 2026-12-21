# DIV-GFX-105 · 存档缩略图取历史屏幕复制时用了当前存档界面而非命令时刻冻结快照

> **状态(2026-12-20 v2 更正):reopen/历史实现。** 官方 `SAVE[ID]` 读目标层 `+0x90`
> (读取端 `0x44db7c`);`COPY2 :/W0/` 读根层 W0 CPU 画布(更新阶段结果);
> v2 改为命令时刻表面版本/冻结快照读回,删除旧 `screen_snapshots` 重放与 `last_screen`。

- 历史状态:**fixed(2026-12-17;回归 `yu-engine/tests/capture_snapshot.rs::historical_screen_copy_thumbnail_uses_frozen_screen_snapshot`)**
- 优先级:高(5xx/存档缩略图显示存档 UI 本身,而非游戏 CG)
- 发现日期 / 方式:2026-12-17 / 主人实测 `<game-a>`(0.554)内核写出的存档 DNO=3 为 DATA SAVE 界面;官方同槽缩略图为游戏 CG

## 1. 现象与脚本链

- `es_Scenario` 的 `ES.SCENARIO.SS`(0.554 s19 pc721–727):
  `CG SLTEMP/SLTEMP_ FILE=""` → `COPY2 :/W0/ → SLTEMP_` → `RECTPAINT2` →
  `COPY2 SLTEMP_ → SLTEMP`(0/0..1280/720) → `CGEND SLTEMP_`。
- 存档页打开后(`s18 es_SaveLoad` pc272–286):`CG SLTEMP2` →
  `COPY2 SLTEMP → SLTEMP2` → `es.CG.RESIZE` → `SAVE DNO=3 ID="SLTEMP2"`。
- `SLTEMP` 的最后一次屏幕复制发生在存档页打开前的帧;到 `SAVE[ID]` 时
  当前/上一呈现帧已经是 DATA SAVE 页面。

## 2. 根因

`GfxCapture::capture` 解析链:
1. `snapshot_pixels(SLTEMP2)` → 未物化;
2. `chain_snapshot`:沿 `SLTEMP2←SLTEMP←SLTEMP_` 的 `source_texture` 回退,
   到 `SLTEMP←SLTEMP_` 的源快照未命中后调用 `screen_frame_for`;
3. `screen_frame_for` 走到 `CopySource::Screen(_)`(`:/W0/`)时**直接**
   `source.read_screen()` / `last_screen`,没有查看 `GfxState.screen_snapshots`
   中按该复制 id 冻结的命令时刻 `ScreenSnapshot`;此时呈现面是存档 UI,
   缩略图因此存成 DATA SAVE 界面。

## 3. 修法

- `GfxState` 新增 `screen_snapshot(CopyId)` / `frame_number()` 只读访问器;
- `GfxCapture::frozen_screen_pixels`:历史(`snapshot.frame != 当前帧`)屏幕
  复制优先取冻结快照:先 `snapshot_pixels(id)`(wgpu 注册表/抓帧镜像),
  未命中则用 `SoftRenderer::compose_frozen_screen` 以冻结 `ScreenSnapshot`
  按主渲染同口径合成;
- `GfxCapture::screen_frame_for` 在 `CopySource::Screen` 分支先调用它,
  再回退既有后端屏幕面/上一呈现面(同帧 `COPY2→SAVE` 路径保持不变);
- `SoftRenderer::compose_frozen_screen`:调用私有 `compose_screen_snapshot`,
  并保存/恢复 `diffusion_seed`(冻结快照查询不得推进后续回放 LCG 状态)。

## 4. 回归

```text
cargo test -p yu-engine --test capture_snapshot
  6 passed(含新增 historical_screen_copy_thumbnail_uses_frozen_screen_snapshot)
cargo test -p yu-gfx
  全量通过(含 parity_fixes 53 / info_query 32 等)
cargo test -p yu-backend-soft
  全量通过
```
