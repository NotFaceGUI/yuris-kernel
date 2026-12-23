# DIV-GFX-109 · `CG[FILE]` 装载成功后把 alpha=0 像素归一化为透明灰 `0x00808080`

- 状态:**fixed**(2026-12-22;回归 `yu-gfx/tests/info_query.rs::cg_file_load_normalizes_transparent_pixels_to_official_gray`)
- 优先级:高(0.479 `<v479-x>` / `<v479-kuro>` 存/读档槽位整块不可点)
- 关联:`DIV-GFX-106` / `DIV-GFX-107`(旧“穿透采样/纯黑回退”近似,**已被本档案取代并更正**)、
  `DIV-GFX-108`(G4 已记录 `0x40c748` 透明灰归一化)

## 现象

0.479 存/读档面板槽位 `BTN.PLATE` 完全不可点。`es_Button.yst` 的 `MOUSECHECK`:

```text
s99 pc82-84: es.BT.CG.SET "saveload/btn_plate"
             es.BT.MAP.CG.SET "saveload/btn_plate_back_mask"
             es.BT.MAP.A.SET 1
s0  pc2365:  CGINFO[ID="BT.MASK…" ONMOUSE=1 LET=@col]
s0  pc2368:  @over = (@col >= @1257[@no])   ; 槽位阈值经 s99 设为 1
```

资产 `cgsys/saveload/btn_plate_back_mask.png`(279B YCG,436×105,method 1)两段 zlib
解出 183120 字节**全 0**;`btn_plate_mask.png` 同样全 0。旧实现按官方 0.495
`ONMOUSE` 直接读层表面原始像素得到 0,`0 >= 1` 恒假,槽位不命中。

## 官方行为(真值层级 1/2/3)

1. **0.495**:`FUN_0040c7c9` 图像装载成功路径(`0x40c87e`)调用 `FUN_0040c748`;
   后者遍历层表面 `+0x90` 的每个像素,若 alpha 字节(`pixel+3`)== 0,把 4 字节写成
   `[0x5b4854]`(值 `0x00808080`,BGRA `80 80 80 00`)。
   `CG[FILE=""]`(`0x40c5f8`)写入四零字节后也走同一归一化(DIV-GFX-060/085/108 G4)。
2. **0.479 `<v479-x>` exe**(`聖奴隷学園２.exe`, SHA-256 前缀见样本台账):
   - 图像装载入口 `0x423f6b` 调 YCG 解码 `0x4254e4`;成功返回后 `0x423fbb` 调
     `0x428468`(参数为层对象),其逐像素循环与 0.495 `0x40c748` 同形,只是层宽高
     在 v479 结构为 `+0x70/+0x74`;
   - 该循环读取 `[0x595738]` 写入 alpha==0 像素;文件 VA `0x595738` 实测值
     `8421504 = 0x00808080`;
   - 归一化作用于**所有成功装载的 `CG[FILE]` 图像**(YCG/PNG/BMP…),不只空串。
3. 归一化后全透明 mask 层表面像素为 BGRA `80 80 80 00`:`ONMOUSE` 打包
   `0x80 | 0x80<<8 | 0x80<<16 = 0x00808080 = 8421504 >= 1`,整个槽位命中;
   `<v479-kuro>` 的 544×133 全零 `btn_plate_mask` 同理由此工作。
   koto 的不透明黑白 mask(alpha=255)alpha 非 0,黑像素 RGB 保持 0 ⇒ 仍不命中。

## 内核修法

`crates/yu-gfx/src/surface_store.rs`:新增 `normalize_loaded_asset_alpha_zero`
(无 alpha==0 像素时复用原 `Arc`,否则复制并将 alpha==0 像素写为
`TRANSPARENT_GRAY_RGBA`),在 `base_texture` 与 `resolve_source_arc` 的
`SurfaceBase::Asset` 分支应用。效果:

- `CG[FILE]` 首建/换图、`LOAD` 以资产为基面时,层表面与官方 `+0x90` 一致;
- `CGINFO[ONMOUSE*/COLOR/TRIM]`、`COPY/COPY2`、像素运算看到归一化后的像素;
- alpha!=0 像素完全不变;不引入穿透采样、纯黑回退或屏幕合成近似。

**2026-12-23 H-01 收口(未提交工作区)**:旧实现在每次 `base_texture` /
`resolve_source_arc` 装载 `SurfaceBase::Asset` 时扫描整图并克隆/重写;
现改为唯一缓存入口 `TextureStore::decode_asset_cached` 解码后**原地**执行
`normalize_transparent_alpha_zero`(helper 在 `yu-gfx/src/texture.rs`),同时
`TextureStore::insert_rgba`、`SurfaceStore::provide_asset` 注入路径沿用同一
口径。`SurfaceStore` 的资产弱引用/层表面共享同一份已归一化 `Arc<Texture>`,
不再每次 `CG[FILE]` 扫描+clone(koto 单张 1332×3351 RGBA 约 17.85MB)。
`TextureStore::decode_asset` 本身仍保持原始解码像素供格式单测/对拍;
新增回归 `texture_store::tests::decoded_asset_normalizes_transparent_gray_once_and_caches`
与 `asset_weak` 适配(共享 Arc 生命周期:层存活期间缓存项不回收,`CGEND`
释放层后由预算回收)。像素口径不变:alpha==0 仍为 `[0x80,0x80,0x80,0]`,
alpha!=0 像素不变。

## 验证

```text
cargo test -p yu-gfx --test info_query
  running 35 tests
  test result: ok. 34 passed; 0 failed; 1 ignored; 0 measured
cargo test -p yu-gfx
  各集成套件全绿(含 parity_fixes 53 passed;MASK 过渡期望改用归一化灰)
cargo test -p yu-engine --tests
  lib 107 passed + 其余集成全绿
cargo test -p yu-render-core -p yu-backend-soft
  全绿
```

- 新增回归 `cg_file_load_normalizes_transparent_pixels_to_official_gray`:
  3×1 资产(全零透明 / RGB 非零但 alpha=0 / 不透明黑)经 `CG[FILE]` 后前两像素为
  `[0x80,0x80,0x80,0]`、第三为 `[0,0,0,255]`;`ONMOUSE` 分别返回 `0x00808080` /
  `0`。
- 实机探针(`target/debug/examples/input_probe.exe`,游戏原 `save` 只读):
  - 帧 860 点标题 `LOAD` → 帧 950 进入读档页;
  - 帧 1000 点槽位 1 `(403,169)` → 帧 1010 出现 `BT.OFFES.LOADCONF.*` 确认框
    (`CGS2`, `dialog_load`, `BTN.YES/NO`);
  - 帧 1040 点 `YES (527,328)` → 帧 1060 进入 `CGS999` 转场,帧 1350 回到
    `GAMEMAIN`(存档 `save00001.sd` 正常读取)。
