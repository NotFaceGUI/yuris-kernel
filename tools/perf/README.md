# Phase 6 R0 基准脚本与场景矩阵

> 默认全部诊断开关关闭；脚本显式传 `--perf-probe` 只做计数/计时，不改变语义。
> 样本路径用 `<project-eris>` 占位符（`$env:YURIS_SAMPLE_ERIS_ROOT`），不写入库。

## 用法

```powershell
$env:YURIS_SAMPLE_ERIS_ROOT = "<project-eris>"
pwsh tools/perf/r0_bench.ps1 -OutDir target/tmp/p6-r0 -Frames 300 -Rounds 3
```

可选：

- `-Desktop -DesktopFrames 300`：桌面窗口 `e2e-present`（`--frame-stats` CSV）。
- `-SkipScenarios`：跳过 `case --bench-time --perf-probe` 场景矩阵。
- `-StressFrames 30000`：长跑资源 soak（约 10 分钟 @ 30fps 稳态；当前仅 ERIS 稳态循环）。
- `-Bin`、`-ProjectRoot`：显式二进制与工程根。

## 口径

| 口径 | 命令 | 说明 |
|---|---|---|
| `wgpu-no-present` | `bench --render=on` | headless 离屏渲染 + 同步屏幕读回，无窗口 present |
| `VM-only` | `bench --render=off` | 首帧渲染一次种子化呈现面，稳态跳过渲染；仍执行 `GfxState::frame`/`update_root` 语义更新阶段 |
| `e2e-present` | `run --mode desktop --frame-stats` | 真实窗口 + present（含 vsync/等待/egui draw） |
| `plan-ir` A/B | `bench --plan-ir=off/on` | 参考解释器 vs Plan IR；每轮交替顺序 |
| 场景矩阵 | `case <name> --bench-time --perf-probe` | 既有用例输入时间线；p50/p95/p99/max 与长帧计数 |

## 指标定义

- `wall_ms`：headless 单次 `Engine::tick()` 挂钟（tick+render）。
- 长帧：`wall_ms`（桌面为 `interval_ms`）分别统计 `>16.7 / >20 / >33 / >50 ms` 帧数。
- `hitch/min`：`>50ms` 帧数折合每分钟（`count / (总时长秒 / 60)`）。
- 帧内分段：`tick_split`（vm/preload/movie/text/build；build 拆 `gfx_frame`/`root_compose`/`prune`）与 `RenderPhases`（plan/encode/readback/uploads/draws/copy）。
- 表面/文本探针（`--perf-probe`）：`SurfaceSession::apply` 按命令类别耗时、`TextComposer` 绘制/字形缓存命中率、`update_root` CPU 合成（离屏组/屏幕/层/过渡/快路径/通用路径）、`SurfaceStore` 版本/COW/克隆字节。

## 多游戏真实抓取（R0 实测；临时 case 不入库）

除 `<project-eris>` 外，R0 用临时 `case` JSON（`target/tmp/p6-r0/cases/`，不写入库）
驱动其它版本样本进入游戏后抓取；坐标按各自视口记录，样本用占位符：

| 占位符 | 版本/视口 | 进入游戏输入时间线 | 结果 |
|---|---|---|---|
| `<project-eris>` | 0.495 / 800x600 | 既有 `cases/*.json`（`save-load-loop` 等） | 已进入剧情/存档/菜单场景 |
| `<sample-v289>`（`YURIS_SAMPLE_V2_289_PACK` 语料工程） | 0.289 / 1024x768 | 450: START(800,366)；550..850 每 50 帧点击(512,650) | 已进入正文对话（截图确认） |
| `<v555-1>` | 0.555 / 1280x720 | 500: START(200,424)；650..1350 每 50 帧点击(640,650) | 已进入正文对话（截图确认） |
| `<v479-x>` | 0.479 / 1280x800 | 420: 关闭警告(640,400)；450: START(1170,195)；600..900 每 50 帧点击(640,650) | 已进入正文对话（截图确认；自动补丁识别未选中文本编码，正文显示有乱码，性能口径仍有效） |
| `<v479-kuro>` | 0.479 / 1280x960 | 420: 关闭警告(640,480) → 到达设置询问对话框 | 未进入游戏（SKIP，仅探针） |

`case` 对临时 case 用 `--update` 写入 expect 只落在 `target/tmp`；不会改仓库
`cases/` 或游戏目录（`"save": true` 将存档根重定向到 `target/tmp/save-cases/`）。
`<v555-1>` 的 Plan IR 被 `other` v555 运行时禁用（`vm.rs` `other.is_none()` 门控），
因此其抓取仍是参考解释器口径。

## 场景矩阵映射

| 场景 | 用例/口径 | 状态 |
|---|---|---|
| idle-title | `case save-title-flow` | 运行 |
| idle-dialogue | `case symptom-enter-story` | 运行 |
| dialogue-advance | `case save-load-loop`、`<sample-v289>`、`<v555-1>` 进入正文 | 运行 |
| menu-config | `case symptom-ingame-config`、`case title-config-back` | 运行 |
| save-page | `case symptom-ingame-save`、`case save-load-loop` | 运行 |
| warm-boot | `bench` reboot 段 | 运行 |
| text-heavy | `case symptom-enter-story`、`case save-load-loop`、`<v555-1>` 对话 | 运行 |
| transition-scene | `case title-config-back`、`case first-screen`、`<v555-1>` 标题→正文转场 | 运行 |
| movie | 无 `<project-eris>` 影片场景样本 | SKIP（不伪造） |
| emote | 有 PSB 资产但无脚本化 E-mote 场景 | SKIP（不伪造） |
| stress-resource | `bench --frames 30000`（10 分钟稳态 soak） | 需显式 `-StressFrames 30000` |
