# DIV-RT-087 · E-mote 屏幕渲染目标、镜像投影与官方帧时钟

- 状态：**fixed**(裁剪/速度；`_DXMODE=0` 受支持路径)；**open**
  (`_DXMODE=1` 直接分支的 DXBUF 屏幕复制层尚未建模)
- 影响面：`yu-emote`(时钟/画布/输出镜像)、`yu-emote-host`(图层姿态)、
  `yu-engine`(每帧视图)、`yu-backend-soft`/`yu-backend-wgpu`(E-mote 全屏直铺)
- 真值：官方 0.495 `yu-ris.exe` 反汇编 + 官方 E-mote demo 实机截图
  (`800×600`)；不是 `<repo-old>` 的行为推断。

## 1. 现象

官方 E-mote demo 的立绘比内核多出完整头顶与更多侧发；内核画面从
`800×1080` 模型画布顶部对齐处裁断。另在真实桌面运行中，出现卡顿/丢帧后
动画永久慢放。

## 2. 官方事实

### 2.1 图层逻辑尺寸与直接绘制分支

- `FUN_0040e02c`(`0x40e039`/`0x40e041`)在创建 E-mote player 前把
  `layer+0x78 = layer+0x7c = 2`；`CGINFO[SX/SY]`(`0x43d872`/`0x43d888`)
  直接读这两个字段。脚本因此得到 `SX=SY=2`，`CX=CY=1`。
- 现代 Windows 下 `FUN_0045cca4` 返回 OS build 代码，`0x461b92` 以
  `>= 0x41` 为门；随包 `YSEmote.dll`/`emotedriver.dll` 加载成功后
  `0x4668b1` 置 `DAT_00801750=1`，`0x461dd5..0x461dda` 把 `_DXMODE`
  全局 `0x8012e4` 置 1。官方 ERIS 实机因此走 `es_Sprite.yst:8052`
  直绘分支，而不是 `_DXMODE=0` 的 `CGACT_SIZE` 分支。

### 2.2 屏幕 RT 与投影

`FUN_00413dc8` 对 kind==2 图层：

- 绑定 `layer+0x21c` 的屏幕尺寸 D3D9 render target；
- `SetCoord(-FEX/200, FEY/200)`、`SetScale(FBX/10000)`、
  `SetRot(-FRZ*π/18000)`、`SetColor((FMD<<8)|0xff)`(FMD 中性
  `0x808080` 时跳过)；
- `FUN_004148e4` 构造固定的 `LookAtLH + PerspectiveFovLH` 矩阵(视口
  `800×600`，`_11` 取反，`_34=1`，`_44=0`)。玩家顶点 `(u,v)` 在 D3D9
  像素坐标中落到
  `(-u + FX - FEX/200 + 0.5, +v + FY - FEY/200 - 0.5)`；
- `FUN_00414ba4` 随后把该 kind==2 图层自身 `FX/FY/FBX/FBY/FRZ` 强制
  `0/0/100%/100%/0`，屏幕 RT 1:1 全屏直铺。

在 Serica 画布(像素中心 `x+0.5`)中等价的连续投影为：

```text
X = -s*(cosθ ux - sinθ uy) + FX + 1.0
Y = +s*(sinθ ux + cosθ uy) + FY
```

其中 `FX/FY = layer.transform.x/y`、`s = FBX/10000`、
`θ = -FRZ*π/18000`；`FEX/FEY` 的 `SetCoord` 与投影减项相消(演示
`FEX=0, FEY=15000` 的实机截图与相消后的结果吻合)。

### 2.3 官方帧时钟

`FUN_0041aa70` 每帧用 `timeGetTime()` 差值写每 player 的待推进毫秒；
`FUN_00414b34` 以 `ms * 0.06` 调 `Progress`。仅当
`dt > 10000.0f`(常量 `0x58ef98`)时把 `dt` 换成 `16.6666f`
(`0x41855532`)；**没有 100 ms 上限**。

## 3. 内核修复

- 删除 `EMOTE_UPDATE_MS_CAP=100`：`yu-emote::player::official_update_ticks`
  按官方规则换算；`EmotePlayer::update_milliseconds` 供宿主逐帧推进。
  150 ms 帧现在推进 9 tick(旧实现只推进 6 tick)；`>10000 ms` 复位为
  1 tick。
- `EmoteHost` 增加 `dx_mode`：
  - `dx_mode=0`(当前桌面默认、内核完整支持的脚本分支)：返回
    `2×模型 screenSize` 的 1:1 源画布；宿主把 Serica 画布水平镜像，
    脚本 `CGACT_SIZE` 负责缩放/定位/裁剪。`2×` 覆盖 demo 模型实际
    bbox(模型内容在 `screenSize` 上下超出约 1.5×)。
  - `dx_mode!=0`：按官方 `FUN_004148e4` 姿态渲染到屏幕尺寸 RT，渲染器
    对屏幕尺寸外部画面执行 kind==2 的全屏 1:1 直铺。
- `EmotePlayer` 新增 `set_output_flip_x`：CPU 逐行镜像；wgpu 原生计划
  的 final pass 使用镜像 UV 管线。宿主因此对所有模式输出与官方
  `_11` 负号一致的左右方向。
- `EmoteHost::prepare` 每帧把 `FX/FY/FBX/FRZ/FMD` 映射成 Serica
  `set_coord`/`set_scale`/`set_rot`/`set_color`；`FMD=0x808080` 时
  不覆盖 player 颜色(与官方跳过 `SetColor` 一致)。
- 修复 `GfxConfig.dx_mode` 未从 `EngineOptions` 注入：帧报告的
  `dx_mode` 现在与 VM 的 `@_DXMODE` 同值。

## 4. 验证

官方 demo 截图对比(800×600；主角色区 `y 20..440, x 200..590`)：

```text
角色区 corr = 0.9722, mean|Δ| = 5.37
顶部带(y 0..100) corr = 0.9906, mean|Δ| = 1.60
不镜像对比 corr = 0.6732 (左右方向确认)
最佳整数位移 0..1 px
```

- 头顶不再从 y≈167 截断；完整头部/侧发在顶部带内。
- 残余差异集中在描边抗锯齿：`_DXMODE=0` 路径先把角色按 1:1 渲染再经
  `CGACT_SIZE` 缩放，官方直绘在最终倍率下光栅化；不是几何偏移。
- 单测：`cargo test -p yu-emote --lib`
  (`frame_delta_above_100ms_is_not_discarded`、`huge_delta_resets_to_one_tick`、
  `output_flip_mirrors_each_scanline`)通过。
- 外部画面渲染回归：`yu-backend-soft`/`yu-backend-wgpu` 的
  `external_texture` 用例全部通过；E-mote 图层只有在外部画面尺寸等于当前
  渲染目标(官方屏幕 RT)时走全屏 1:1，其他尺寸保留通用外部纹理变换契约。

## 5. 未闭合

- 官方 Windows `_DXMODE=1` 分支依赖 `DXBUF` 图层的 backbuffer 复制
  (`0x801508` 保存层指针；`0x409cd8..0x40a0b1` 把后缓冲拷入层表面)。
  内核尚未建模该层，因此桌面继续使用 `_DXMODE=0` 的等价 E-mote
  显示路径；`dx_mode=1` 的 E-mote 屏幕 RT 代码已具备，但整体
  ERIS 直绘分支的 DXBUF 屏幕复制/缩略图链路仍是 open。
- 官方直绘路径的 GPU 光栅抗锯齿与 `_DXMODE=0` 的双重采样存在
  亚像素描边差异(见 §4)。
- 官方 render target 清屏色为 `ARGB(0,0x80,0x80,0x80)`；Serica 画布
  透明清屏。straight-alpha 合成下 alpha=0 区域不可见，但玩家自身混合
  产生的半透明边缘灰值尚未逐像素对齐。
