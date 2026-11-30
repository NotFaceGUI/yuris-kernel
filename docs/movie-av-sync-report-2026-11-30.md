# 影片音画同步与帧率对齐报告(2026-11-30)

> 范围:Android 外置 FFmpeg 软解后端(`yu-platform/movie-libav`)、影片叠加
> (`yu-engine`)、Android 声音设备(`yu-platform/host-android`)。
> 证据锚点:ffplay/mpv 源码、真机 `debug/yu-kernel.jsonl`、ffprobe 容器事实。

## 0. 结论(真机实测)

| 指标 | 修复前 | 现在 |
|---|---|---|
| 片头首个 PCM 块 | 开播后 1835ms | **152ms** |
| 音画差(画面 − 可听) | 约 −300ms(画面早) | **−7ms** |
| 迟到丢帧 | 持续增长(60ms 台阶) | **0** |
| 影片期 tick 工作耗时 | 12~14ms | **2~3ms** |
| tick 内 `movie=` 段 | ~6~8ms(含解码) | **0.0~0.1ms** |

同步时钟:音频主时钟自由运行(ffplay `pts_drift` 模型),`差` 稳定在
±20ms 内;120fps 下 tick 不再背解码,剩余预算主要花在 GPU 渲染 pass。

## 1. 现象与根因链

用户报告(按出现顺序):

1. 某设备影片**整片无声**(issue #5);
2. 有声音后**片头约 1.8 秒没有音频**,随后音乐从中段突然进入;
3. 音画**不同步**,画面比声音早;
4. 同步修正后**画面卡顿**(一次跳 3~4 帧);
5. 120fps 目标下掉到 80fps(60fps 目标掉到 50fps)。

对应根因:

| # | 根因 | 证据 |
|---|---|---|
| R1 | 音频输出缓冲写死 16384 i16;WMA2@48k 单帧 14336~30720 samples,超限帧被 `av_frame_free` **永久丢弃** | 真机交付量恰等于「小帧之和」;`shim.c` 旧算式 |
| R2 | ASF 把音频包排在 111 个视频包之后;旧喂包路径只有一个 `pending` 槽,视频解码器被 3 帧 RGBA 队列背压时**后面的包全读不出来** | 日志:开播 26805 → 首个 PCM 28638(1835ms) |
| R3 | 画面按**墙钟**呈现,音频要过「影片环 + 300ms 设备环」才出声 | 无音频时钟时 `可听≈墙钟`,画面比声音早一个缓冲量 |
| R4 | Android 注入的是 `AndroidMovieHosts` 复合后端,新增的 `audio_written_pts`/`set_av_clock` **没转发**,落到 trait 默认实现 | 日志:`时钟=无`(时钟未生效) |
| R5 | 可听时钟直接取「已写 − 影片环水位」,而混音线程按 `BURST_MS=60ms` 一块抽环 ⇒ 时钟是 **60ms 阶梯**,`advance_current` 一次跳过 3~4 帧 | 日志:`迟到丢帧` 从 3 涨到 63 |
| R6 | 1080p60 VC-1 软解 4~9ms(峰值 20~40ms)+ 每帧 8.3MB RGBA 拷贝/上传**都在 tick 线程** | 120fps 预算 8.3ms;tick 均值 13.9ms |

## 2. 取证方法

### 2.1 开源参考(只学算法,未复制代码)

- **ffplay**(FFmpeg):
  - `sdl_audio_callback()`:音频时钟 = 最后写入 PTS − (设备缓冲 + 未拷完部分);
  - `get_master_clock()`:有音轨时音频为主时钟;
  - `video_refresh()` / `compute_target_delay()`:按 `diff = 视频时钟 − 主时钟`
    调整每帧停留,迟到超过帧长丢帧;
  - `video_thread`:解码在独立线程,与显示解耦。
- **mpv**:
  - `written_audio_pts()` / `playing_audio_pts()` =
    已写 PTS − `ao_get_delay`;
  - `update_avsync_before_frame()`:`time_frame = buffered_audio − delay`。

两者结论一致:**音频是主时钟;视频显示时刻 = 已写音频 PTS − 尚未播完的
缓冲;解码与显示分离。**

### 2.2 容器事实(ffprobe,样本 OP)

- 音/视频流 `start_time` 均为 0;
- 视频帧 0、0.016、0.033…(60fps);
- 音频首帧 PTS 0.085s(片头 85ms 静音),帧长 0.256~0.341s;
- 首个音频包在解复用序 **#112**(前面 111 个视频包)。

### 2.3 真机日志

- `[movie] 音频开播/音频就绪` 时间戳 → 片头音频延迟;
- `[movie] 同步 画面/可听/墙钟/差/时钟/已写/解码` → 同步与缓冲;
- `[ticksplit] vm/preload/movie/text/build` → tick 耗时分解;
- `[spike] tick/render/up=` → 纹理上传与帧耗时。

## 3. 修复内容

### R1 音频大帧丢弃(issue #5,已在此前提交)

`shim.c` 改为 FFmpeg 标准用法:`swr_get_out_samples()` 求上界 →
`av_realloc` 只增不减复用 → `swr_convert`。不再有「缓冲不够丢帧」失败态。

### R2 解复用读前队列

`shim.c` 用**按解复用顺序的单队列**(384 包 / 32MB)替代单 `pending` 槽:

- 每个包都读入队列;
- 能送的解码器立刻送(跨流可乱序,**同一流内保持顺序**);
- 送不进的留在队列,不阻塞另一条流;
- EOF 后队列清空、双解码器冲刷完成才返回 -1。

配套:影片音频环 2.7s → **10.9s**、解码交付上限 2s → **8s**,容得下启动
瞬间数秒的音频突发(否则会丢最旧的片头音乐)。

### R3 音频主时钟

引擎每 tick 计算:

```
可听位置 = 已交付音频末端 PTS − 影片环 − 设备环
```

- `已交付` 由 `take_audio` 推进(解码进度不算数,否则时钟超前一个缓冲);
- 影片环 = `MovieAudio::queued_frames()/源采样率`;
- 设备环 = `AudioOut::latency_ms()`(SPSC 环水位/设备率);
- 无音轨/无声音域 → 回退墙钟;音频 EOF 且缓冲交完 → 回退墙钟;
- 暂停冻结、时钟单调不回退。

### R4 复合后端转发

`MovieHostSelector`(引擎)与 `AndroidMovieHosts`(平台)显式转发
`audio_written_pts`/`set_av_clock`(以及后面的 `take_frame`/
`recycle_frame_buffer`)。教训:**新增 trait 方法必须检查所有组合实现**。

### R5 自由运行时钟(消除 60ms 台阶)

引擎侧 `movie_clock` 按 ffplay `pts_drift` 模型:

- 时钟按墙钟自由前进;
- 每 tick 只把「实测可听 − 预测」误差的 **5%** 修回去;
- 误差 >250ms(暂停恢复/设备重建)才直接对齐;
- 首帧前实测 <50ms 时保持在起点。

### R6 解码线程 + 帧缓冲复用

**解码线程**(ffplay `video_thread` 模型):

- worker 独占 C 会话(会话整体移交,`unsafe impl Send for Session`);
- 解码进有界共享队列(视频 ≤3 帧、音频 ≤8s);
- 解码不持共享锁;渲染 tick 只按音频时钟取帧;
- 暂停/停止用 Condvar;`close` join 并释放会话/临时文件;
- 解码耗时统计由 worker 上报,同步日志照常输出。

**帧缓冲复用**:

- 新增 `MovieHost::take_frame`(移交像素所有权,默认实现拷贝)与
  `recycle_frame_buffer`;
- `TextureStore::insert_rgba` 返回被替换的旧 `Vec`(仅当 `Rc` 唯一);
- 引擎把旧缓冲交回 worker,1080p 每帧 8.3MB 稳态不再分配/释放。

## 4. 当前架构

```
┌─ shim.c ────────────────────────────────┐
│ demux → 读前队列(384 包/32MB)          │
│        ├─ 视频包 → vctx(4 线程)         │
│        └─ 音频包 → actx → swr → s16     │
└───────────────┬─────────────────────────┘
                │ (worker 线程独占)
        ┌───────▼────────┐
        │ Decoder worker │  解码/投递(不持锁解码)
        └───────┬────────┘
   共享队列(有界)│
   frames ≤3 帧  │  audio ≤8s
        ┌───────▼────────┐
        │ 渲染 tick       │  音频主时钟取帧;take_frame 移出像素
        └───────┬────────┘
   TextureStore │ insert_rgba 返回旧缓冲
        ┌───────▼────────┐
        │ worker 复用池   │  ◄── recycle_frame_buffer
        └────────────────┘
```

## 5. 代码清单

| 文件 | 改动 |
|---|---|
| `crates/yu-platform/movie-libav/src/shim.c` | 读前队列;音视频按 `AVStream.start_time` 归一;音频大帧 `av_realloc` |
| `crates/yu-platform/movie-libav/src/lib.rs` | 解码 worker、共享队列、自由运行所需 PTS、`take_frame`/回收、同步日志 |
| `crates/yu-rt/src/event.rs` | `audio_written_pts`/`set_av_clock`/`take_frame`/`recycle_frame_buffer` |
| `crates/yu-engine/src/engine.rs` | 可听时钟(自由运行+5% 校正)、`AudioOut::latency_ms`、take_frame/回收、ticksplit 拆分 |
| `crates/yu-engine/src/movie.rs` | 选择器转发新接口 |
| `crates/yu-platform/host-android/src/movie.rs` | 复合后端转发新接口 |
| `crates/yu-platform/host-android/src/sound.rs` | `SoundHandle` 暴露设备环水位 |
| `crates/yu-render/core/src/texture.rs` | `insert_rgba` 返回旧缓冲(仅唯一引用) |
| `crates/yu-sound/src/movie.rs` | 影片音频环 2^18 → 2^20 样本(≈10.9s) |
| `docs/divergences/DIV-AND-004-movie-av-sync.md` | 分歧/架构/证据记录 |

## 6. 真机验证(v30,120fps)

```
[movie] 同步 画面=1.733s 可听=1.740s 墙钟=2.001s 差=-7ms
        时钟=1.740s 已写=5.941s 播放=true 解码均值=0ms 峰值=30ms 迟到丢帧=0
...
[ticksplit] frame=2460 total=8.6ms vm=2.7 preload=0.0 movie=0.0 text=0.0 build=0.0
[ticksplit] frame=3467 total=8.1ms vm=2.9 preload=0.0 movie=0.0 text=0.0 build=0.0
```

- 开播 30505 → 首个 PCM 30607(**102ms**);音频就绪 31022(设备率确认);
- `差` −7ms、`迟到丢帧` 0;
- tick 工作 2~3ms,`movie=` 0.0~0.1ms;
- 剩余 `total` 主要是 GPU `render`(5~15ms),已不属于影片路径。

## 6.1 提交前审查修复

- 帧缓冲回收池上限按**帧数**写(`FRAME_QUEUE_LIMIT+2` = 14 块)在 1080p 下
  会到 116MB → 改为按块数 **2**(≈17MB);
- `audio_done` 发布时 worker 本地 `audio_out` 尾部可能还没投递 → 改为
  「本地尾巴也交完」才报,避免主时钟提前回退墙钟;
- 音频投递要求 `space >= len`,本地缓冲比 cap 多一帧时永远等不到 →
  共享为空时无条件投递(软上限,音频内存很小);
- `take_frame` 移空 `current` 后同步日志会打成 `画面=--` → 新增
  `last_shown_pts`,日志用最近一次真正呈现的 PTS。

## 7. 风险与未决

1. **设备内部缓冲**(oboe/AAudio)量不到,通常 10~40ms;在 ITU ±45ms 容差内。
   若后续仍有轻微偏移,需要用 `AudioTrack.getPlaybackHeadPosition` 类接口
   标定(当前 cpal 不暴露)。
2. **120fps 上限**:影片路径已让出预算;剩余是 GPU 渲染 pass 与 VM。
   `[ticksplit]` 可直接判断瓶颈归属。
3. **影片打开的 264ms VM 尖峰**(脚本命令批处理)与解码无关,单独优化。
4. **缓冲复用**依赖 `Rc` 唯一;渲染端当帧仍持有时回退为分配,不丢帧。
5. **暂停**会清掉已解码未播音频(沿用旧行为);恢复后由主时钟对齐。
6. 读前队列上限 384 包/32MB;极端长 GOP/大关键帧会回退为「等视频队列消化」。
