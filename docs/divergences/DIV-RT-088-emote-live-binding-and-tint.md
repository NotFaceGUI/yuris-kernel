# DIV-RT-088 · E-mote 实时图层绑定被 COPY2/MEIDO 破坏导致立绘消失与着色丢失

- 状态：**fixed**（`_DXMODE=0` 路径；`CGINFO[TEX]`、FMD 着色、实时画面）
- 影响面：`yu-gfx`（COPY2 / CGACT 图像加工 / baked_images）、
  `yu-backend-wgpu`（外部画面跨帧缓存）、`yu-emote-host`（FMD 颜色复位）
- 真值：官方 0.495 `yu-ris.exe` 反汇编事实 + ERIS 演示脚本 `es_Sprite`
  (`s66`) / `s124` 反汇编 + 内核既有运行 trace。

## 1. 现象

ERIS E-mote 演示中，脚本执行明度/着色（`\MD` / `@es.EF.MEIDO`）或立绘状态切换后，
E-mote 立绘会冻结、空白或直接消失；同时 `FMD` 着色消失。宿主 trace 中
`SPLBUF601`/`SPLBUFa601` 的 `color` 恒为 `None`。

## 2. 官方事实

- 脚本 `s124` 在状态切换前调用 `es.CM.MD.SET(0x5050A0)`，加载时发
  `CGACT[ID=$LB1 MEIDO=1 SET=@md]`；每帧 `es.SP.DRAW` (`s66 pc5422/5423`)
  向两个 E-mote 缓冲发 `CG[... FMD=@L.MD(@LNO)]`。
- 官方 `FUN_00413dc8` 对 kind==2 图层：
  - 每帧用 `FMD`（`+0x208`）调用 `SetColor((FMD << 8) | 0xff)`；
  - `FMD == 0x808080` 跳过 `SetColor`。
- 脚本 `es.SP.INFO.CHANGE` 在立绘过渡完成后执行
  `CGACT[COPY2=1 ID=$LIDBUF2 ID2=$LIDBUF]`，把过渡缓冲复制回主缓冲。
  官方 `COPY2` 只写层表面像素，**不改变** kind==2 图层种类与 E-mote
  玩家绑定；下一帧仍由玩家实时出画。

## 3. 内核根因

### 3.1 `COPY2` 把活跃 E-mote 目标降级成静态快照

- 旧 `cgact_copy`（`crates/yu-gfx/src/state.rs`）对 `COPY/COPY2` 目标无条件：
  1. 清大 `dest.emote = false`；
  2. 把 `dest.texture` 改成 `TextureRef::Snapshot(copy_id)`。
- 结果 `SPLBUF601` 被降级：
  - `CGINFO[TEX]` 返回 1 而非 2 ⇒ `sp_draw` 跳过每帧
    `CG[FMD/FEX/FEY/FSD]`；
  - `emote_external_maps` 只注册 `layer.emote && TextureRef::Asset` 的层 ⇒
    宿主不再渲染该玩家、不再 `set_color`；
  - 显示层只拿到切换瞬间/未就绪的快照 ⇒ 立绘冻结或消失，着色丢失。
- 修复：`COPY/COPY2` 目标为活跃 E-mote 层（`emote && Asset`）时保持
  其图层种类与玩家绑定，不写 Snapshot、不清 `emote`。

### 3.2 `CGACT[MEIDO/SAIDO]` 被当成普通原地图像加工

- 旧实现把作用于 E-mote 层的 `CGACT[MEIDO/SAIDO/...]` 记入
  `image_log`，并在 wgpu 成功后写入 `baked_images`。
- `soft` 后端会在宿主外部画面上再叠一次颜色（与 `FMD` + `SetColor`
  双重着色）；`wgpu` 后端把滤波后的外部画面缓存进持久 `surfaces/contents`
  （基面 token 只看 `TextureRef::Asset`，不含每帧变化的外部画面像素），
  下一帧继续复用旧结果 ⇒ 空白/冻结。
- 修复：
  - `yu-gfx` 对活跃 E-mote 层的原地滤镜直接忽略（官方效果由每帧 `FMD`
    驱动，加载期 `CGACT[MEIDO]` 会被玩家重绘覆盖）；
  - `baked_images` 不再烘焙 E-mote 目标上的图像加工；
  - `yu-backend-wgpu` 每帧对存在外部画面的图层清掉常驻 `surfaces/contents`
    与已应用前缀，防止旧外部帧遮挡新帧；
  - `yu-emote-host` 每帧应用 FMD 颜色，中性 `0x808080` 复位为
    `0x808080FF`，避免保留玩家残留上一层着色。

## 4. 验证

- `cargo test -p yu-gfx --test emote_live` ✅ 4/4：
  - `copy2_into_live_emote_layer_preserves_binding`
  - `meido_on_live_emote_layer_is_not_a_baked_image_op`
  - `meido_on_regular_image_layer_is_still_recorded`
  - `fmd_reaches_live_emote_layer_after_copy2`
- `cargo test -p yu-backend-wgpu --test external_texture` ✅ 7/7
  （含新增 `external_frame_changes_reach_copied_display_layer_across_frames`）
- `cargo test -p yu-backend-wgpu --test surfaces` ✅ 44/44
- `cargo test -p yu-backend-soft --test external_texture` ✅ 9/9
- `cargo test -p yu-gfx --test psb_probe --test copy_missing --test emote_live` ✅
- `cargo test -p yu-engine --lib emote_frame_tests` ✅ 1/1
