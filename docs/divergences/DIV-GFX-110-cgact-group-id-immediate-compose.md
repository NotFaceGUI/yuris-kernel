# DIV-GFX-110 · 更新阶段与脚本时序:`CGACT` 组/根 `ID` 在动作前立即重算 `+0x90`

- 状态:**fixed**(2026-12-23;回归 `yu-gfx/tests/group.rs::main_group_screen_snapshot_uses_command_time_layer_state`、`yu-engine/tests/capture_snapshot.rs::cgact_root_copy_refreshes_root_from_current_layers`)
- 优先级:高(koto / v479 存档缩略图与 CGS 截图在同 tick 隐藏消息窗后仍残留隐藏层)
- 关联:`DIV-GFX-105` / `DIV-GFX-108`(G1 更新阶段)/ `DIV-GFX-107`(已 superseded)
- 取代:工作区曾用 `SurfaceSession::compose_screen_current` 在 `surface_copy` 里对任意 `COPY/COPY2 :/W0/` 按当前帧重投影;那是过宽的近似,已删除。真正的官方机制是 `CGACT` 自己的组目标前置重算。

## 问题现象

v479 `<v479-x>` 与 koto `<game-b>` 的存档/截屏流程在同 tick:
`CG[E=0]` 隐藏消息窗等层 → `CGACT[COPY2=1 ID=":/W0/" ID2=SLTEMP/CGS1]`。
按 G1「`COPY2 :/W0/` 读上一更新阶段根 `+0x90`」实现时,截屏/缩略图仍含隐藏前的消息窗。此前把 `COPY2` 改成命令时刻屏幕合成虽掩盖症状,但不符合官方模型,也影响普通复制语义。

## 官方时序(0.495 与 0.479 双版本证据)

### 1. 帧循环顺序

- 0.495 `FUN_004040f8`:
  - `0x40416a call 0x404398` = 脚本任务泵(执行本 tick 全部命令);
  - `0x40419c call 0x42c400` = 把各层 pending E/A(`+0x8a/+0x8b`、`+0x8c/+0x8e`)刷成当前值 `+0x89/+0x80`;
  - `0x4042dd call 0x408a1c` = 帧更新阶段(`+0x4a` 脏标志才调 `0x408b1d` 递归 CPU 合成根/组 `+0x90`);
  - `0x40432f call 0x4177b0` = 呈现。
- v479 `<v479-x>`:帧函数内同样在脚本泵后调用 `0x4285ec`(0.495 `0x42c400` 同形,偏移 `+0x82→+0x81`、`+0x86→+0x78`),之后才进入更新/呈现;`0x404398` 处可见该调用。
- 结论:官方**帧末更新阶段**确实在脚本后,`COPY2` 本身不调用 `0x408a1c`/`0x408b1d`;但脚本命令体内还有 `CGACT` 的前置组重算(见下)。

### 2. `CGACT` 的组/根 `ID` 前置重算(关键)

- 0.495 `CGACT` 处理体 `0x42c4a4`:
  - 参数解析后 `0x42c580..0x42c599` 调 `0x4141e4` 规范化 `ID` 路径;该函数仅在规范化路径**以 `/` 结尾**(图层组/主组 `W0`)时返回 `1`,普通图像层返回 `0`;
  - `0x42c5cf test ebx, ebx; je 0x42c622`:仅当 `ID` 是组/根且层对象存在时进入:
    - `0x42c5d3..0x42c601`:把目标层整面标脏(`+0x49/+0x48=1`,脏矩形覆盖整层 `+0x78/+0x7c`);
    - `0x42c60c call 0x42c400`:立即应用全部层 pending E/A;
    - `0x42c618 mov edx,1; 0x42c61d call 0x42c3ed`:包装 `0x408b1d(layer, 1)` **立即按当前层树递归 CPU 合成该组/根 `+0x90`**;
  - 此块在动作分派(COPY/COPY2/图像/TEXT…)之前执行,所以 `CGACT[COPY2=1 ID=":/W0/" ID2=SLTEMP]` 执行 COPY2 的瞬间,W0 `+0x90` 已包含同 tick 之前的 `CG[E=0]` 等隐藏结果。
  - 普通层 `ID` 返回 0,直接跳过 `0x42c3ed`,只做其动作;`ID2/ID3/ID4` 不触发该重算(只做 `0x408724` 标祖先脏)。
- v479 `<v479-x>` 同形:
  - `CGACT` 处理体 `0x428908`;`0x42897c call 0x40d264` 规范化 `ID` 后 `ebx` 为 0/1 组标志;
  - `0x4289be test ebx,ebx; je 0x428a11`;进入后 `0x4289c2..0x4289f0` 整面标脏(宽高 `+0x70/+0x74`),`0x4289fb call 0x4285ec` 应用 pending E/A,`0x428a07 mov edx,1; 0x428a0c call 0x433ac1` → `0x4228c1` 立即合成该组/根。
- `COPY/COPY2` 本体(0.495 `0x42f809→0x43c8d4`,v479 同族)只做源 `+0x90` 区域行拷贝,没有任何 `0x408a1c`/`0x408b1d` 调用 ⇒ 更新阶段语义 + `CGACT` 组前置重算即可同时解释「G1 读上一更新阶段」和「同 tick 隐藏后截屏正确」。

## v2 修法(2026-12-23)

- `crates/yu-gfx/src/state.rs`:
  - `surface_copy` 删除 `compose_screen_current`/`copy_with_root` 命令时刻屏幕重算,恢复直接 `SurfaceStore::copy`(源根读 store 里 `:/W0` 当前 `+0x90`);
  - `apply_cgact` 在解析 `ID` 后、动作分派前,当 `ID` 原始值以 `/` 结尾且目标节点为组时调用 `compose_cgact_group_if_needed`(构建当前帧投影、释放帧缓存、由会话重算并安装组/根表面);普通层 `ID` 不触发;
  - `GfxState` 的 `compose_cgact_group_if_needed` 在重算前 `self.frame()` 取当前可见层/属性状态,之后 `invalidate_frame()` 让后续动作与帧末投影重建。
- `crates/yu-gfx/src/surface_session.rs`:
  - 删除 `root_ever_updated`/`compose_screen_current`;
  - 新增 `compose_group_current(frame, group)`:根目标按 `0x408b1d(W0,1)` 丢弃旧 deferred pending 并重算根 + 全部组;子组目标先物化上一更新阶段其余表面,再重算并安装目标组子树(兄弟组保持上一更新阶段结果);与 `materialize_pending` 共用根/组安装逻辑;
  - `update_root_shared` 仍只冻结「更新阶段场景」并延迟物化,未触及根/组时保持 G1 上一更新阶段读法。
- `crates/yu-gfx/src/surface_store.rs`:删除 `copy_with_root` 旁路,`copy` 直接读 `self.root_texture()`;保留此前 ONMOUSE 透明灰归一化(不随本轮回退)。

**2026-12-23 性能补记(不删官方必需重算)**:剖析 `<game-b>` 快进帧确认
`CGACT[COPY2 ID=":/W0/" ...]` 的 92.7ms 尖峰由两条叠加成本构成:
(1) 缺字回退对新字符逐 face 重读整份系统字体文件(见 PROGRESS 的 H-17
cmap 缓存:每新缺字 5–19ms、全表可到 176ms);(2) 根重算 `compose_frame`
中带 `Y=0.5` 亚像素偏移的原尺寸 Normal 立绘走通用 f64 逐像素闭包路径,
单次全屏约 45ms。`crates/yu-gfx/src/compose.rs` 新增 `draw_image_subpixel_normal`
快路径(Normal、无翻转、原尺寸;fx/fy 为 k/256 时整数定点、否则原 f64
插值;Normal 混合整数公式与 f64 等价位;单测
`subpixel_normal_fast_path_matches_general_reference` 对 Point/Linear/
Anisotropic、整数/二进/非二进坐标、alpha=1/64/128/255 逐字节对拍)
后,剖析跑次该帧 tick 92.7ms → 3.1ms;根/组前置重算仍按官方时序完整执行,
不跳算、不读旧根。

## 回归验证

```text
cargo test -p yu-gfx --tests --locked --offline --no-fail-fast
  → 各套件全绿:lib 115;frame_cost 4 passed(1 ignored);group 26 passed;
    info_query 34 passed(1 ignored);parity_fixes 53 passed;text_pipeline 24 等
cargo test -p yu-engine --tests --locked --offline --no-fail-fast
  → lib 107 passed;capture_snapshot 7 passed(含
    cgact_root_copy_refreshes_root_from_current_layers /
    cgact_root_copy_before_first_update_composes_current_layers /
    historical_screen_copy_thumbnail_uses_frozen_screen_snapshot);
    其余集成全绿
```

- `group.rs::main_group_screen_snapshot_uses_command_time_layer_state`:同 tick 先截屏(含红色 SRC)→ `CG[E=0]` 隐藏 SRC → 再截屏(不含红色);证明 `CGACT ID=:/W0/` 前置重算生效,不依赖已删除的通用屏幕重算。
- `capture_snapshot.rs`:验证同 tick 根复制、首帧前组前置重算、历史 SLTEMP 缩略图仍取旧游戏画面(非存档 UI)。
- 尚未实机跑 v479/koto 桌面窗口(留给主人验证);下一轮如需可补实机存/读档缩略图复验。
