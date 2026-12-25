# DIV-GFX-111 · 表面/图像尺寸上限、失败路径与崩溃边界

> 日期：2026-12-25（v2-rewrite T3）
> 取证对象：0.495 SDK `yu-ris.exe`（`4f5eefa3…`）静态反编译/反汇编 + 0.479 YCG 解码器；
> 代码落点：`crates/yu-gfx/src/{texture,surface_store,texture_store,compose,scale,imageop}.rs`、
> `crates/yu-gfx/src/png_libpng.rs` + `csrc/png_shim.c`、`crates/yu-rt/src/value.rs`。

## 1. 官方 0.495 尺寸上限（Confirmed）

官方对表面/图像尺寸的硬上限是 **`0x2000`（8192）**：

| 位置 | 指令 / 行为 | 结论 |
|---|---|---|
| `FUN_0042bfc4` (`0x42bfc4`) 表面分配 | `0x42c14a CMP EBX,0x2000; JG 0x42c223` → `FUN_0040c5b0` + `FUN_00465d08(0x186aa,1)`，返回 NULL | 宽 > 8192 拒绝；分配大小 `w*4 + 4 + w*4*h`；514 处调用者 `0x4621d0` 用于层/表面构造 |
| `FUN_0040c680` (`0x40c680`) 通用表面缓冲分配/复用 | `0x40c689 CMP ESI,0x2000; JG 0x40c71b` → 报错 `0x186aa`，返回 0 | 宽 > 8192 拒绝；分配失败返回 0（不 abort） |
| `FUN_0042f809` (`0x42f809`) CGACT 图像动作缓冲 | `0x42f8e4` / `0x43044a CMP ...,0x2000; JG` → `0x42f916` 返回 -1 | 超限不写目标表面 |
| `FUN_0043772c` (`0x43772c`) `SIZE/SIZE2..` | `0x437b02 CMP EDI,0x2000; JG 0x437b8e` → 报错 `0x186aa`，`EAX=0` → `0x437c0b` 返回 -1 | **超限返回 -1，且在写 `+0x90/+0x78/+0x7c` 之前返回** ⇒ 旧表面/旧尺寸保留 |
| `FUN_0043c971` (`0x43c971`) `RESIZE` | `0x43c9f1 CMP EDI,0x2000; JG 0x43cb91` → 报错，返回 -1（`0x43cb0f`） | 失败不改矩形/旧表面（替换仅 `0x43cad4..0x43cae9`） |
| `FUN_0043c539` (`0x43c539`) `TRIM` | `0x43c710 CMP ECX,0x2000; JG 0x43c831` → 返回 -1（`0x43c8bb`） | 失败不改旧表面 |
| YCG 解码 `FUN_0040dd44` | `0x40ddb5/0x40ddbd` 宽高分别 `CMP ...,0x2000; JG` → `0x65c7c(0x186fb)`，返回 -1 | 宽高双检 |
| PNG/BMP 等解码 `FUN_0040fb54` / `FUN_0040e2fc` / `FUN_0040ff14` / `FUN_0040f434` | 均对宽高双检 `0x2000`；超限返回失败 | 宽高双检 |
| 0.479 YCG `FUN_004254e4`、0.500 YDG `FUN_00449a08`、QOI `FUN_0044c670` | 宽高 `> 0x2000` 拒绝 | 与 0.495 同口径 |

补充结论：

- 官方分配大小使用 32 位乘法，但 `w,h <= 8192` 时最大 RGBA 缓冲为
  `8192*8192*4 = 256 MiB`，不会因尺寸乘法回绕（另加少量行头/结构开销）。
- 官方若干分配器只显式比较宽度（`FUN_0042bfc4`/`FUN_0040c680`/`RESIZE`/`TRIM`），
  所有图像解码器对宽高都双检。v2 严格按各路径官方口径执行：解码器宽高双检，
  通用分配/RESIZE/TRIM 只检查官方已取证的宽度；不做无取证的额外上限，
  超限时走官方同型失败路径（报告错误、保留旧表面）。
- 官方分配失败时 `malloc/realloc == NULL` 返回失败/0（`0x1965e` 错误），不会吞掉失败继续写。

## 2. v2 实现（安全边界与官方对齐）

### 2.1 统一尺寸/分配入口

`crates/yu-gfx/src/texture.rs`：

- `MAX_SURFACE_DIM = 0x2000`（公开常量）。
- `checked_rgba_len(width, height)`：按官方通用分配器口径拒绝 0 与宽度
  >0x2000，任何 `width*height*4` 乘法溢出也返回 `Diag`（稳定码
  `gfx.surface.too_large`）；不额外限制高度。
- `alloc_texture(width, height, rgba)`：先 `checked_rgba_len`，再 `try_reserve_exact`
  （OOM 返回 `gfx.surface.alloc_failed` 诊断，不 `vec![0; usize::MAX]` abort），
  最后 `resize(len, 0)` 并按需填充。

### 2.2 SurfaceStore

- `filled_texture` 统一走 `alloc_texture`；删除 `saturating_mul` 后直接 `vec!` 的路径。
- `base_texture` 返回 `Result`；`apply_base/create/reset_base/load/clear/copy` 返回
  `Result<SurfaceAck, Diag>`：失败时不替换目标表面，旧版本/旧像素保留（与官方
  `SIZE/RESIZE/TRIM` 失败返回 -1 同路径）。
- `provide_asset`/`provide_asset_weak` 拒绝超限或长度不匹配纹理。
- 缓冲池 `take_pooled/take_scratch/take_scratch_for_overwrite` 改 `try_reserve` +
  `Result`；`replace_image_pixels_with_pool` 的构建闭包可返回错误，失败不发布新版本。
- `SIZE*` 目标尺寸走 `scale_target_dims`：非有限/<=0 视为无效（保持旧面），
  >8192 返回 `gfx.surface.too_large`；不再 `clamp(1, 0x2000)`。
- `RESIZE` 按官方只检查宽度 <=8192；失败保持旧表面。
- `TRIM`/`scale_region`/`blend_transition` 的输出分配改 `try_reserve`（失败诊断/保持旧面），不额外设高度上限。

### 2.3 上层（GfxState / Compose / SurfaceSession）

- `cgact_image`：`SIZE*` 按官方 CGACT 图像动作缓冲（`FUN_0042f809` 宽高双检）
  在创建源/目标/写 `LayerKind` 前拒绝超限；`RESIZE` 回写矩形时按官方只校验宽度。
  `CG SX/SY` 属性写入不设额外上限（实际分配时由通用分配器与 `try_reserve` 处理）。
- `compose.rs`：离屏组、屏幕根、`compose_group` 空面分配改 `alloc_texture` 并传播
  `Diag`；`resolve_layer_texture` 的填充面分配失败返回 `None` 而非 abort。
- `surface_session.rs`：根/组兜底/外部表面注册均按 `checked_rgba_len` 校验。

### 2.4 图像解码入口

- `decode_asset` 顶部用 `yu_format::image_header::dimensions` 预检：宽高为 0 或
  >8192 直接 `Err`，不进入解码器大分配。
- YCG/YDG/QOI/BMP32：`try_reserve_exact` 分配，保留既有格式/像素语义；BMP32
  显式拒绝 >8192。
- `image` crate：改用 `ImageReader` + `Limits { max_image_width: 8192,
  max_image_height: 8192, max_alloc: 默认 512MiB }`，同时保留全部格式解码路径。
- `png_libpng`（Android）：
  - Rust 预检 PNG 签名/IHDR 尺寸，拒绝 >8192/0；`try_reserve_exact` 分配目标 RGBA。
  - 全部 libpng 调用移入 `csrc/png_shim.c`，在 **C 栈帧**建立
    `setjmp(png_jmpbuf(...))`；`png_error`/longjmp 不跨越 Rust 栈帧，损坏/截断
    PNG 返回 `Err`，由 `decode_asset` 回落 `image` 解码。
  - shim 设置 `png_set_user_limits(8192, 8192)`，保留原 transform 组合
    （`EXPAND|STRIP_16|GRAY_TO_RGB|PACKING` + 无 alpha 时补 0xff），输出逐字节与
    `image` crate 对齐。
  - 新增 Android 条件测试：超大尺寸、截断 PNG（验证不 abort）、合法 PNG 往返。

### 2.5 变量数组与内存预算

- `yu-rt::value::element_count` 改为 `Result`：只做 checked 乘积，维度乘积溢出
  返回 Fatal `rt.var.shape`；**不设任意元素数上限**。数组元素分配与 `DIMSIZE`
  扩容改 `try_reserve_exact`，实际分配失败返回诊断；声明/重置只在成功后写槽。
- 不引入非官方内存预算/池上限：Android 资产缓存沿用 `RenderTuning` 默认 512MiB，
  `SurfaceStore` scratch 池沿用既有 8 块上限（单块 32MiB）。

## 3. 验证与限制

- `cargo check --workspace --all-targets --offline`：通过。
- `cargo test -p yu-gfx --lib --offline`：**137 passed**（含新增
  `oversized_surface_create_fails_without_allocating_and_preserves_old`、
  `size_resize_actions_reject_over_limit_and_preserve_surface`、
  `decode_asset_rejects_oversized_and_truncated_images`、`resize_rejects_non_positive_and_too_large`）。
- `cargo test -p yu-gfx --tests --offline`：全部通过（各测试二进制无 FAILED）。
- `cargo test -p yu-rt value::tests --offline`：**13 passed**（含
  `malformed_array_dimensions_are_rejected_without_large_allocation`）。
- `cargo test -p yu-format ycg --offline`：通过。
- C shim 用 MSVC `cl /c /W4` 针对 libpng-sys vendor 头文件单独编译通过（仅
  `png_error` 标注 noreturn 后的不可达分支警告，属预期）。
- **未在本机验证**：Android 真机/交叉编译的 libpng NEON 路径与 `png_libpng`
  测试（Windows 上该模块 `cfg(target_os = "android")` 不参与编译）。
