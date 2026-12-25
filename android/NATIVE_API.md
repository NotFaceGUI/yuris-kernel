# `libyu_host_android.so` · 宿主 API

> **so 是本体,APK 只是壳。** 任何模拟器/启动器的 Android 壳都能直接 dlopen
> 这个 so,按下面的 JSON 配置驱动它。新增能力只加 JSON 键,**JNI 签名不变**。

## 加载

```java
static { System.loadLibrary("yu_host_android"); }
```

so 的 ABI:`arm64-v8a`(真机)、`x86_64`(模拟器)。so 的 `backend` 缺省是
**`wgpu`**(已删除 `soft` 产品后端,传 `soft` 显式报错);随包 Java
壳固定传 `wgpu` 并走零拷贝上屏,单次启动 GPU 不可用时显式失败、不降级。

## 入口一览

| 方法 | 作用 |
|---|---|
| `nativeInitJson(String json)` | **推荐**。按 JSON 配置启动会话 |
| `nativeInit(...)` | 旧接口(数据根/存档根/入口/字体),直接调 `init_session_with_fonts` |
| `nativeInitAndroidContext()` | 注入 JavaVM / Application Context(oboe 需要) |
| `nativeTick()` | 推进一帧;`0` 继续 / `1` 游戏结束 / `4` 宿主销毁请求 / `-1` 未初始化 / `-2` 失败 |
| `nativeFrameSize()` | `[w, h]`;未出帧为 `[0, 0]` |
| `nativeCopyFrame(int[] out)` | 写 ARGB_8888 像素;返回像素数,负值失败 |
| `nativeAttachSurface(Surface)` | 绑定原生窗口,wgpu 零拷贝上屏 |
| `nativeResizeSurface(int w, int h)` | 视口变化后登记重建(渲染线程下一帧执行) |
| `nativeSetInput(String button, boolean pressed)` | 注入按钮(`MOUSE_L` / `KEY_ENTER` …) |
| `nativeSetCursor(int x, int y)` | 注入光标(游戏视口像素坐标) |
| `nativeStatus()` | 诊断摘要(状态、帧号、fps 之外的对账数字、最近错误) |
| `nativeListFonts()` | 本机字体族名单(`\n` 分隔) |
| `nativeProbeGameRoot(String path)` | 目录选择器用:探测该路径是否为数据入口(`Project::discover` 同一判据);返回 JSON,见下 |
| `nativeVersion()` | 构建目标标记 |
| `nativeMovieCodecs()` | 设备外置视频解码能力(引擎侧 NDK 实测;JSON `{"protocol":1,"codecs":[…]}`) |
| `nativeSuspend()` / `nativeResume()` | 生命周期挂起 / 恢复 |
| `nativeLifecycle()` | 退出细分:1 主脚本走完 / 2 脚本 `END` / 3 `END`+RESTART / 0 运行中 |
| `nativeTakeShutdownRequest()` | 取走并清除关窗请求 |
| `nativeShutdown()` | 释放会话(跨线程调用只登记请求);`0` 成功 |
| `nativePendingDialogs()` | 当前待答 DIALOG 的 JSON;**空串 = 没有** |
| `nativeAnswerDialog(long id, int button, String text)` | 回答一条 DIALOG;`OK` / `ERR: ...` |

**线程**:除 `nativeShutdown` / `nativeResizeSurface` / `nativeSuspend` /
`nativeResume` / `nativePendingDialogs` / `nativeAnswerDialog`(只读写
快照或登记请求,可从任意线程调用)、`nativeProbeGameRoot`(不碰会话,
可在 `nativeInit` 之前从 UI 线程调用)以及 `nativeMovieCodecs`(不碰会话,
只创建/立即释放一个探测用 decoder)外,所有方法必须在**同一线程**调用
(内核单线程,会话状态在 thread-local)。推荐用一个专用渲染线程,主线程
只发输入标志。

`nativePendingDialogs` 的快照在每次**成功** `nativeTick()` 后刷新,所以
要看新对话框必须在 tick 返回之后取;`nativeAnswerDialog` 的回答由渲染
线程在下一帧 tick 前应用。

### `nativeProbeGameRoot` 的返回

```jsonc
// 是数据入口(packs/updates 是基础包与增量层数量)
{"ok":true, "root":"/storage/emulated/0/krkr/game", "kind":"packed", "packs":2, "updates":0}
// 不是(reason 可直接显示给用户)
{"ok":false, "reason":"找不到数据入口:… 下没有 YPF 包,也没有散盘数据目录(ysbin/cg/config/save/pac 等)"}
```

判据与启动时的 `Project::discover` **同一份代码**:根目录 `*.ypf`、
`pac/*.ypf`(商业多包)、`data/` 布局、根级散盘(`ysbin/`、`cg/` …)、
`update1..9.ypf` 增量层,`.ypf` 还必须通过 `YPF\0` 魔数校验。壳不得自己
复写这套规则 —— 手抄版必然与引擎漂移。

## 启动配置(JSON)

```jsonc
{
  // ---- 必填 ----
  "data_root": "/sdcard/Download/yugame",        // 数据入口(根 *.ypf / pac/*.ypf / 散盘)
  // ---- 存档 ----
  "save_root": "/sdcard/Download/yugame/save",   // 省略 = data_root/save
  // ---- 脚本 ----
  "entry": "SYSTEM_START",                        // 缺省 SYSTEM_START
  "debug_mode": false,                            // @_DEBUGMODE=1
  "plan_ir": true,                                // Plan IR 开关(等价 --plan-ir);缺省 true
  "script_key": "0x11223344",                     // 省略 = 自动解析
  // ---- 字体 ----
  "font": "Noto Sans CJK JP",                     // 宿主默认 family(等价 --font)
  "font_file": "/sdcard/fonts/msgothic.ttc",      // 导入的字体文件
  "font_lock": false,                             // 强制字体(等价 --font-lock);JSON 缺省 false
  "emote_key": "0x1234abcd",                      // 可选:E-mote PSB key(十进制或 0x u32)
  // ---- 声音 ----
  "os_sound": true,   // @_OS_SOUND 注入值(对拍口径恒 true)
  "audio": true,      // 是否真的输出音频;false 只静音,不影响 os_sound
  // ---- 视频 ----
  "backend": "wgpu",  // 仅 wgpu;soft 已移除并显式报错
  "gpu_adapter": "",  // 可选:适配器名称子串(等价 --wgpu-adapter)
  "fps": 60,
  "screen_color": 32, // @_SCREEN_COLOR
  "dx_mode": 0,       // @_DX_MODE
  // ---- 全屏影片 ----
  // auto:先试设备系统解码(MediaExtractor + MediaCodec),打不开当前文件
  //       回退内置 pl_mpeg;builtin:只用内置;external:只用设备解码(不静默回退)。
  "movie_backend": "auto", // auto | builtin | external
  // 数据兼容模式:auto 先严格、失败再宽松;strict 校验失配即启动失败;
  // loose 只告警并继续读取(翻译补丁常保留原版索引哈希)。
  "compat_mode": "auto", // auto | strict | loose
  // MATH3D 位置缩放（「3D 缩放系数」）：留空/省略 = 自动扫描官方 exe
  // 构建指纹（唯一 double 1.28 + 恰好 6 处引用；0.474 HD 构建 = 1.28）。
  // 显式给值可覆盖；数字或数字字符串都收。
  // "math3d_scale": 1.28,
  // 外置后端临时文件目录(extractor 只接 fd/URI);省略 = save_root/.movie-cache。
  "cache_dir": "/data/user/0/org.yuris.kernel/cache",
  // ---- 存档/媒体 ----
  "save_codec": "zlib",        // zlib | snappy;省略 = 自动判定
  "media_readonly": false,     // @_MEDIA_READONLY
  // ---- 诊断 ----
  "record_events": false,      // 记录完整事件流(占内存,对拍用)
  "log_file": "debug/yu-kernel.jsonl",  // 相对 data_root;同 CLI --log-file
  "log_level": "verbose",      // quiet|error|warn|info|verbose
  // ---- 运行开关(与桌面 CLI 同名;同一份 RenderTuning)----
  "prefetch": false,           // 资产异步预取(等价 --prefetch)
  "prefetch_mb": 128,          // 预取池预算
  "asset_cache_mb": 512,       // 资产缓存预算(0 = 不限)
  "asset_name_fallback": true, // 编码不一致时的唯一同名回退
  "bilinear_scale": false,     // SIZE 也按双线性采样(手机画质)
  "font_fallback": false,      // 逐字形缺字回退(宿主字体优先)
  "pipeline_prewarm": true,    // 启动期管线预热
  "png_backend": "image",      // image | libpng
  "vm_profile": false,         // VM opcode 逐条耗时归因
  "asset_timing": false,       // 资产装载/预取计时
  "tick_split": false,         // tick 内部分段计时
  "cg_timing": false,          // CG 差分计时
  "readback_debug": false,     // GPU 读回原因
  "render_timing": false,      // 渲染阶段 timing
  "render_trace_geometry": false,
  "p8_timing": false,
  "font_trace": false,
  "png_cmp": false
}
```

### 与 CLI 的对应关系

| CLI 旗标 | JSON 键 |
|---|---|
| `<project-root>` | `data_root` |
| `--save-root DIR` | `save_root` |
| `--entry LABEL` | `entry` |
| `--debug-mode on` | `debug_mode` |
| `--script-key 0x…` | `script_key` |
| `--plan-ir on\|off` | `plan_ir`（缺省 `true`） |
| `--emote-key N` | `emote_key`（十进制或 `0x` 十六进制 u32） |
| `--font FAMILY` | `font`(默认字体;`font_lock=false` 时游戏内选择仍生效) |
| `--font-lock` | `font_lock`(缺省 `false`,与 CLI 一致;Android UI 默认 true 由 Intent 显式传入) |
| `--save-codec zlib\|snappy` | `save_codec` |
| `--movie-backend auto\|builtin\|external` | `movie_backend`(+ `cache_dir`) |
| `--compat-mode auto\|strict\|loose` | `compat_mode` |
| `--math3d-scale N` | `math3d_scale`（「3D 缩放系数」；0.474 HD 复刻 = 1.28） |
| `--record-events on` | `record_events` |
| `--no-sound` | `audio: false`(不是 `os_sound`) |
| `--backend wgpu` | `backend`(仅 `wgpu`;`soft` 报错) |
| `--wgpu-backend NAME` | `gpu_backend` |
| `--wgpu-adapter NAME` | `gpu_adapter`（适配器名称子串） |
| `--log-file PATH` | `log_file`(相对路径落 `data_root`) |
| `--log-level LVL` | `log_level` |
| `--prefetch` / `--prefetch=off` | `prefetch` |
| `--asset-cache-mb N` | `asset_cache_mb` |
| `--png-backend image\|libpng` | `png_backend` |
| `--vm-profile` / `--vm-profile=off` | `vm_profile` |
| `--asset-timing` / `--tick-split` / `--cg-timing` | 同名键 |

完整运行开关表见 `docs/cross-platform.md`「宿主参数:唯一取值表」。
Android 与桌面共用 `yu_render_core::RenderTuning`;`debug/run-config.json`
覆盖文件也用同一批键(不再有宿主 `setenv` 的第二套开关)。

## 最小用法

```java
String json = "{\"data_root\":\"/sdcard/Download/yugame\"}";
String init = NativeHost.nativeInitJson(json);   // "OK ..." 或 "ERR: ..."
if (init.startsWith("ERR")) { /* 显示 init */ return; }

// 渲染线程
while (running) {
    if (NativeHost.nativeTick() != 0) break;
    int[] size = NativeHost.nativeFrameSize();
    int[] pixels = new int[size[0] * size[1]];
    NativeHost.nativeCopyFrame(pixels);
    // Bitmap.createBitmap(pixels, size[0], size[1], ARGB_8888)
}
NativeHost.nativeShutdown();
```

## 对话框(DIALOG)

脚本的 `DIALOG`(改名输入、确认、通知等)由**壳**呈现;内核只把待答请求
透出成 JSON,并接收壳的回答。完整字段与规则见
`docs/cross-platform.md` 的「宿主 UI 契约:DIALOG」。

```json
{"protocol":1,"dialogs":[{
  "id":7,"task":"es_Scenario","caption":"名前",
  "text":"名前を入力してください",
  "buttons":["ok"],"default_button":1,"icon":"none",
  "input":true,"input_limit":0,
  "default_input":"彼女のクラブはあのクラブ"
}]}
```

- `buttons` 是 1 基语义角色(`ok/cancel/yes/no`),文案由壳本地化;回答
  回传的是序号(1..N)。
- `input=true` 时必须把输入文本一起交回;编码失败(字符不在 CP932)
  返回 `ERR`,壳应保持输入框打开。
- 对话框存续期间不要向游戏投输入。
- 随包参考实现:`MainActivity` + `DialogPresenter`(平台 `AlertDialog`);
  其他 Android 壳可以整体替换,只要消费同一份 JSON。

## 日志

`log_file` 非空即写 JSONL,**格式与 `yu-cli --log-file` 完全一致**,可直接用
同一套工具分析:

```bash
adb pull /sdcard/Download/yugame/debug/yu-kernel.jsonl
```

JSONL 走 `BufWriter`,内核在启动收尾、`nativeStatus()` 与 `nativeShutdown()`
时显式 flush —— 边跑边 `adb pull` 也能拿到内容。

## 渲染后端

| `backend` | 说明 |
|---|---|
| `wgpu`(唯一产品后端/缺省) | GPU 出帧 + 零拷贝上屏;GPU 不可用显式失败 |
| `wgpu`(壳默认) | GPU 出帧,零拷贝 `ANativeWindow` 上屏。设备不支持 Vulkan/GLES 时**显式失败**,不自动降级 |

不自动降级是有意的:自动降级会让"GPU 模式画错"永远对不上号(用户看到的是
CPU 结果,却以为在看 GPU)。

## 性能:帧时间构成与已知瓶颈

`nativeStatus()` 现在带逐阶段耗时(单位 µs),排查掉帧先看这里:

```
render_ms=18.51 phases[plan=6995 encode=2062 readback=8145 tail=69]us
```

| 阶段 | 典型耗时 | 性质 |
|---|---|---|
| `tick_ms` | 1.8-2.0ms | 脚本逻辑 |
| `plan` | 4-9ms | CPU 遍历图层、生成顶点 |
| `encode` | 1.8-5ms | 命令编码(每 clear 目标一个 render pass) |
| **`readback`** | **6.8-13ms** | **GPU→CPU 整帧读回(1.9MB/帧)** |

**`readback` 是最大单项**,原因是当前壳用 `nativeCopyFrame(int[])` 取像素再画
Bitmap —— 每帧都要把整帧从 GPU 拷回 CPU。桌面宿主不这么做:它把 GPU 纹理
直接上屏。

**要跑满 60fps,需要零拷贝上屏**:把 wgpu 渲染直接输出到 SurfaceView 的
原生窗口(ANativeWindow + wgpu::Surface),跳过 CPU 读回。这是后续优化项,
当前未实现。

另外注意:模拟器是**软件模拟的 x86_64**,单核跑满(实测 CPU 96%)时
`plan`/`encode` 波动很大。真机上这两项会明显下降,同样的场景帧率更高。
评估性能请在真机上看 `phases` 数据,不要以模拟器为准。

## 输入坐标约定

`nativeSetCursor(x, y)` 收的是**游戏视口像素坐标**(`nativeFrameSize` 那个
尺寸),不是屏幕像素。壳侧要先把触摸点从屏幕坐标换算:

```text
relX = touchX - presentLeft;      // presentLeft/Top = 画面在黑边内的偏移
vx   = relX * viewportW / presentWidth;
```

**只按 View 全尺寸做比例换算是错的** —— 黑边区域被算进去,越靠边缘偏移越大
(实机复现:点菜单项落到别的项)。渲染与触摸必须共用同一个绘制矩形。

另外:按下/抬起要**按序投递**。只采样"当前是否按下"会丢掉整个发生在两帧之间
的快速点击(表现为"点了没反应")。

## 数据与存档

Android 上 app 只能直接读写自己的目录或(授予「所有文件访问」后)任意共享
目录。内核按**真实文件路径**读写,因此:

- 要么让用户通过 SAF 选目录,壳把文件落到 app 可读的位置;
- 要么申请 `MANAGE_EXTERNAL_STORAGE` 后直接读 `/sdcard/Download/<game>`
  (参考壳的做法)。

存档默认写 `<data_root>/save/`;`.sd` 字节与桌面完全同构,可互换。

## 字体

Android 没有 Windows 日文字体(ＭＳ ゴシック 等),两条来源:

1. **系统字体**:内核扫 `/system/fonts`、`/product/fonts`
   (`nativeListFonts()` 列出 family);
2. **导入字体**:`font_file` 指向 ttf/otf/ttc,或把字体放进
   `<data_root>/fonts/`(自动加载)。

`font` / `font_file` 指定宿主字体；`font_lock` 为强制字体开关(等价
`--font-lock`)。`RunConfig` JSON 缺省为 `false`(与 CLI 一致);Android
配置页默认 `true` 并在 Intent 中显式传入(老 `nativeInit` JNI 接口没有该
参数，保持强制语义)。开启时所有 `FONT` 请求都解析到它，覆盖游戏存档里
选中的字体;需要游戏内切换字体时设为 `false`，此时只作为默认字体。
查不到即硬失败，不静默回落(否则用户会以为换上了其实没换)。
