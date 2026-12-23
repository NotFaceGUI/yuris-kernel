# FPS 监控工具（内核共享内存 / 外部固定地址）

只读 FPS 采样 + 置顶浮窗 + 曲线与报告生成。**不注入、不 hook、不修改目标进程**。

## 文件

- `fps_monitor.py`：主程序（Python 3 + tkinter，Windows）
- `run_fps_monitor.bat`：Windows 启动包装（参数原样透传）
- 输出：默认写到 `<repo>/target/tmp/fps-monitor/runs/<YYYYMMDD-HHMMSS>/`
  - `report.md`：汇总、分位数、区间分布、低帧段、每 5 秒分段
  - `curve.svg`：FPS 曲线（浏览器打开）
  - `curve.csv`：逐样本曲线（200ms 采样）
  - `summary.json`：机器可读汇总
  - `markers.jsonl`：`F8` 标记

## 数据源

### 1. 内核（默认，`--source shm`）

内核桌面宿主在命令行加 `--fps-monitor` 后创建命名共享内存
`Local\yuris_kernel_fps_v1`，每宿主帧只写入一次 64 位帧计数：

| 偏移 | 类型 | 含义 |
|---:|---|---|
| +0 | u32 | magic `0x50465259`（`"YRFP"` 小端） |
| +4 | u32 | version `1` |
| +8 | u32 | 写者 PID |
| +12 | u32 | reserved |
| +16 | u64 | frame（宿主帧计数，volatile 写） |
| +24..64 | — | 保留 |

用法：

```powershell
# 终端 A：带导出开关启动内核（追加到原桌面启动命令）
cargo run --release -p yu-cli -- run <project> --mode desktop --fps-monitor

# 终端 B：启动监控（先开也可以，会等待内核）
python tools/fps_monitor/fps_monitor.py --source shm
```

不传 `--fps-monitor` 时内核不创建映射、没有任何额外开销；开启后每帧仅一次
8 字节 volatile 存储。监控侧每 200ms 只读一次映射内的 u64，不注入、不碰渲染。

### 2. 外部进程固定地址（`--source mem`）

适用于帧计数位于固定全局地址的外部引擎；工具**不内置**任何游戏名或地址，
必须显式传入：

```powershell
python tools/fps_monitor/fps_monitor.py --source mem --pid <PID> --addr 0x<TICK_ADDR>
# 或按进程名自动匹配：
python tools/fps_monitor/fps_monitor.py --source mem --exe <name.exe> --addr 0x<TICK_ADDR>
```

原理：每 200ms 用 `ReadProcessMemory` 读取 `--addr` 处 8 字节（64 位帧计数）。

## 热键与结束

- `F8`：在当前时间点打标记（例如快进开始/结束），会画在曲线上
- `F9`：显示 / 隐藏浮窗（隐藏后继续静默采样）
- `F10`：结束并生成报告
- 被监控进程退出时自动收尾生成报告；控制台 `Ctrl+C` 同样保存

## 参数

- `--source shm|mem`：数据源，默认 `shm`
- `--mapping-name NAME`：shm 映射名，默认 `Local\yuris_kernel_fps_v1`
- `--pid N`：目标 PID（shm 模式用于按 PID 过滤；mem 模式直接指定）
- `--exe NAME`：mem 模式按 exe 名匹配（可重复）
- `--addr 0x...`：mem 模式帧计数地址（必填）
- `--interval-ms 200`：采样间隔（默认 200ms）
- `--x / --y`：浮窗位置（默认 18,18）
- `--out-dir DIR`：输出目录
- `--selftest`：用合成数据生成报告自检（不连接进程）

## 指标口径

`fps_inst = Δframe / Δt`（200ms 瞬时），`fps_1s` 为 1 秒滑动平均；
`overall_fps = 总帧数增量 / 总时长`。报告同时给出 min/p1/p5/p25/p50/p75/p95/p99/max、
FPS 区间分布、低于 50/30/10 FPS 的持续段以及每 5 秒分段。

## 自检

```powershell
python tools/fps_monitor/fps_monitor.py --selftest
```
