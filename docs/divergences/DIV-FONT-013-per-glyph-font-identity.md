# DIV-FONT-013 · 字体后端显式注入与自动文本逐字字体身份

- 状态：**fixed（Phase 5，正确性/结构）**
- 影响面：`crates/yu-render/core/src/{text.rs,surface_session.rs}`、
  `crates/yu-render/wgpu/src/lib.rs`、`crates/yu-render/soft/src/render.rs`、
  `crates/yu-engine/src/engine.rs`、`crates/yu-rt/src/{text.rs,vm/handlers/text.rs}`、
  `crates/yu-gfx/src/{text.rs,state.rs}`
- 相关：`DIV-FONT-012-host-font-selector.md`、`docs/font-contract.md`

## 1. 问题

1. **核心隐式默认后端**：虽然 `yu-font` 已拆出 `yu-font-swash` 显式后端，
   但 `yu-render-core` 仍直接依赖 `yu-font-swash` 并在
   `TextComposer` 内调用 `default_rasterizer_factory()`。这与报告 §3.4 /
   Phase 2c “核心不依赖具体后端、宿主/装配层显式注入、禁止隐式默认
   fallback”不一致；只在测试里替换工厂也不能证明产品装配真的选择后端。
2. **页内换字体重投影旧字**：自动文本的 `TextGlyphDraw`/`TextGlyph` 只逐字
   快照颜色/字号/AA/BOLD/GRADATION/DRAWMODE，不保存 `FONT[NAME/NO]` 字体
   身份；`TextLayoutFrame.style` 只有最近一次 FONT 快照。布局头
   `layout_header` 把整个 `layout.style` 哈希进去，导致页内 `FONT[NAME]`
   切换使已提交字形全部按最新字体重烤（旧像素被错误改写），不符合官方
   “`FONT` 写字体对象、已绘制字形像素留在层表面”的模型。
3. **VM 侧字体身份缺失**：VM `TextState` 的 `+0x20..+0x34` 子集不含
   `NAME/NO`，`apply_text_font` 忽略 `NAME/NO`，因此自动文本绘制时刻没有
   可快照的字体身份。

## 2. 证据/语义

- 官方 `FONT` 处理器写字体对象（NAME/NO 等）+ 文本样式槽；自动文本
  `FUN_00404914` 逐字直接把字形画进 `TEXT[ID]` 层的 CPU 表面；后续 `FONT`
  命令只影响之后绘制的字形，已画像素留在表面（报告 §2.0、DIV-GFX-075）。
- v2 表面模型下，自动文本由 `SurfaceCommandKind::TextGlyph` 在命令时刻
  写表面；每个字形命令必须携带“提交时”的完整样式身份，不能读页末当前
  状态。
- 字体后端是编译期装配选择（`yu-font` 核心导出 `GlyphRasterizer` trait；
  `yu-font-swash` 独立 crate），禁止运行时后端 fallback。

## 3. 实现

### 3.1 显式后端注入

- `yu-render-core` 移除 `yu-font-swash` 正式依赖（仅保留为 dev-dependency
  供测试/示例使用）；`TextComposer::new/with_tuning/with_source/
  with_source_and_tuning` 均要求调用方传入
  `RasterizerFactory`；删除 `default_rasterizer_factory` 与 `Default` impl。
- `SurfaceSession::new` 同样接收 `RasterizerFactory`；`yu-engine` 在装配层
  定义 `swash_rasterizer_factory()` 并注入 `WgpuRenderer` 与
  `SurfaceSession`。
- `WgpuRenderer` 所有构造入口要求显式工厂；`yu-render/wgpu` 与
  `yu-render/core` 的测试/示例显式构造 swash 工厂；`yu-render/soft` 作为
  tests-only 参考显式依赖并注入 swash。
- 结果：`cargo tree -p yu-cli -e normal` 仍只有单一显式后端
  `yu-font-swash`；核心/后端无法隐式创建任何光栅后端，后端失败显式
  诊断、不切换。

### 3.2 逐字字体身份

- `yu-rt::text::TextGlyphDraw` 增加 `font_name: Option<Vec<u8>>`、
  `font_no: Option<i64>`；`TextState` 增加对应身份字段，`TextSnapshot`
  同步透出。
- VM `apply_text_font`：`NAME`（空串清 NAME+NO，非空置 NAME）、
  `NO`（置序号；NAME 优先）与 gfx `apply_font` 同口径维护 VM 文本状态
  字体身份；`draw_span` 在提交字形时快照当前身份。
- `yu-gfx::TextGlyph` 转发这两个字段（`text_glyph_from_draw`）；自动文本
  SurfaceCommand 与 `CompositorFrame.text_layout` 均携带逐字身份。
- `yu-render-core`：
  - `layout_header` 不再哈希整个 `layout.style`，只保留页级几何/旋转
    （`origin`、`line_height`、`style.rotation`）；
  - `layout_prefix` 纳入 `glyph.font_name/font_no`；
  - `paint_layout_range` 的 `style_cache` 键纳入字体身份，并在解析
    `FaceKey` 前用字形快照覆盖 `style.name/font_no`；
  - 因此页内换字体：已提交字形前缀不变（增量只画新字形），旧字形保留
    提交时字体；新字形按新字体解析。

## 4. 回归

新增/更新测试：

- `yu-rt` `glyph_steps_snapshot_font_identity_per_character`：同页先
  Alpha 后 Beta 两次提交，step 分别保留各自字体名与 NO。
- `yu-gfx` `font_switch_is_snapshotted_per_committed_glyph`：FONT[NAME]
  切换后 layout.glyphs[0] 仍为 Alpha、glyphs[1] 为 Beta，layout.style
  为当前 Beta。
- `yu-render-core` `layout_header_ignores_font_identity_but_prefix_tracks_it`：
  字体身份变化不触发页级重烤头变化，但字形前缀指纹变化。

## 5. 残余（不掩盖）

- VM 字体身份仍是扁平状态，未镜像 gfx 8 个 `TextStyle` 槽的逐槽
  NAME/NO（`FONT[BNO]` 切换槽且不发 NAME/NO 时两边可能不一致）；属于既有
  “双 FONT 状态”残余的一部分。
- `ROTATION`/`STROKE` 仍是页级当前样式而非逐字快照；若页内改旋转，仍需
  后续取证/建模。
- `yu-font-freetype` 仍受“不新增 unsafe”红线阻塞；当前显式后端为
  `yu-font-swash`。

## 2026-12-21 收口 · FreeType 后端与旧兼容清理

- `yu-font-freetype` 已落地并成为产品唯一显式后端：`FreeTypeRasterizer`
  使用捆绑 FreeType 2（`third_party/freetype-sys` bundled），实现
  `FT_Set_Pixel_Sizes`、`FT_Matrix` shear、`NO_HINTING|NO_BITMAP`、
  `FT_Outline_Embolden(ppem*64/24)`、逐 pitch 8-bit coverage 提取、
  `linearHoriAdvance` 1/256px 与合成粗体 +1px；失败/缺字显式诊断，无运行时
  fallback。`unsafe` 仅隔离在 `yu-font-freetype` 的 FFI 边界。
- `yu-font-swash`/`third_party/swash` 已删除；`yu-font` 测试与 golden 切到
  FreeType 独立期望；`TextComposer` 旧合成缓存/`ComposedLayer`/
  `TextDrawCacheKey` 已删除，产品文本只走命令时刻表面写入。
- VM 逐槽字体身份与 `ROTATION/STROKE` 页级样式残余仍保留为后续取证项。
