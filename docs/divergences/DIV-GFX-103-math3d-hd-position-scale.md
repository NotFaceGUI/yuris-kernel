# DIV-GFX-103 · MATH3D 位置项的 HD 构建 1.28 缩放

- 状态: **fixed(no-manual)**(引擎构建级常量;参数名/语义来自官方 0.474
  HD 引擎反编译 + 运行时层对象实测)
- 发现日期 / 方式: 2026-12-03 / 官方 0.474 HD 构建 exe 反编译 + 只读内存探针
  + 官方屏幕采集
- 相关: DIV-GFX-046(MATH3D 投影)、`BootConfig::math3d_position_scale`

## 现象

0.474 HD 复刻片头(发行商 logo 与淡黑幕)在核心里被裁成
**911×683 @(0,0)**,右侧 113px、下侧 85px 露底;官方同一段是整屏覆盖。
回退此前所有渲染侧改动后仍复现,`frames.jsonl` 的
`SPLBUF101→SPL101 size sx=911 sy=683 x=113 y=85 x2=1023 y2=767` 逐帧稳定。

## 证据

### 1. 脚本侧按 800×600 逻辑屏摆位(游戏数据自证)

`es_sprite`(s26)MAC.FOUT 的 X/Y 目标:

```text
pc2398 X.SET PFLT2 = ((@1033 / 2) / 1.28f)
pc2399 Y.SET PFLT2 = ((@1034 / 2) / 1.28f)
```

`@1033/@1034` = `WINDOWINFO` 的 1024/768(es_first s10 pc95..100),
`1.28 = 1024/800`;即脚本把 1024×768 窗口换算到 800×600 逻辑屏的中心
(400,300)。

### 2. 官方 0.474 HD 引擎在 MATH3D 里乘回 1.28(反编译)

官方 0.474 HD 构建 exe(sha256 `e77a1148…`)`FUN_00441a2c`(0x441a2c,
0x441a2c..0x442c39)对位置项乘 `0x00572570`(double 1.28):

```c
local_e0 = local_e0 * 1.28;        // F13 本层 X
local_d8 = local_d8 * 1.28;        // F14 本层 Y
... (local_d0 * 1.28 + fVar18)     // F3 相机 X + F28
... (local_c8 * 1.28 + fVar19)     // F4 相机 Y + F29
... ((local_e0 + fVar13 * 1.28) …) // 父层 X(F13+F22 各乘)
... ((local_d8 + fVar14 * 1.28) …) // 父层 Y(F14+F23 各乘)
```

常量 `0x00572570` 在整份 exe 中只有 6 处引用,全部落在这个函数内
(0x441f2e/0x441f9d/0x44229c/0x44230b/0x4425c0/0x4425d9)。
TIP != 0 分支同样:

```c
fVar18 = local_e0 - (F18 * F16) / 100.0;   // (F13*1.28) - 中心
fVar19 = local_d8 - (F19 * F17) / 100.0;
```

0.495 SDK 的 `FUN_00448900` **没有**这个缩放(800×600 语料 ⇒ 1.0),
所以 1.28 是**该 HD 构建的引擎常量**,不是通用规则。

### 3. 官方运行时层对象(只读内存探针)

`target/tmp/issue7/scan_layer.py` 在官方进程里按层树节点(`+0x14` 名字 /
`+0x34` 层对象)读取:

```text
SPL101  pos=(0,0) size=(1025,769)
SPL1101 pos=(0,0) size=(1025,769)
```

与“@WSX=1024、@mlx=0 ⇒ SIZE_X=1025”的脚本结果一致。

### 4. 官方屏幕采集

150 帧(0.08s)采集:淡黑过渡帧中心/右/下亮度一致(整屏覆盖),
不存在 911×683 的亮边。

## 裁定与实现

- `math3d_project` 增加 `pos_scale`,只乘 F3/F4/F13/F14/F22/F23
  (中心 F18/F19、缩放 F16/F17、背景 F6/F7 不乘),与官方 0x441a2c 逐项一致;
- `BootConfig::math3d_position_scale` 默认 1.0;
- CLI `--math3d-scale N`(headless/desktop 共用);
- 跨平台 JSON `math3d_scale`(Android 设置项「3D 缩放系数」,数字或数字字符串);
- **自动识别**:未显式给值时扫描工程根官方 exe 的构建指纹——唯一
  double 1.28 + 恰好 6 处 4 字节绝对引用(`yu_engine::math3d_scale`)。
  样本库 144 个 exe 普查:3 个命中(全部为本 HD 引擎,`1.28×1 refs=6
  VA=0x572570`),其余 141 个零误报;0.479 SDK 无该常量。显式参数优先。

## 复核

```bash
cargo test -p yu-rt --lib math3d
yu-cli run <v474-hd> --mode desktop --debug-ui --math3d-scale 1.28 --step-to 220 \
  --capture-dir target/tmp/issue2-fix
# frames.jsonl:SPLBUF101→SPL101 size sx=1025 sy=769 x=0 y=0 x2=1024 y2=768
```

修复前:`size sx=911 sy=683 x=113 y=85 x2=1023 y2=767`。

## 残余

- 缩放值按引擎构建给;未做自动探测(不同 0.474 构建可能无此常量,
  默认 1.0 保持旧行为)。
