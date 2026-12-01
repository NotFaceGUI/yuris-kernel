# DIV-AND-004 · 影片音画同步:按 ffplay 架构对齐

状态: 已实现(解复用/解码/音频环对齐完成;呈现保留真机更顺滑的 0.5.7 语义)
日期: 2026-12-01(取代 2026-11-30 版本)
影响面: `yu-platform/movie-libav`(Android 软解后端)、`yu-engine` 影片叠加、
`yu-sound` 影片音频环、`yu-platform/host-android` 声音设备

## 1. 现象

- 官方引擎(PC,DirectShow/MCI)播放 OP/ED 时画面与声音同时起播;
  样本影片开头约 2 秒黑屏是作品自带,音乐从 0 秒起。
- 本内核 0.5.6 之前:画面按墙钟呈现,音频要经过
  「影片环 → 混音 → 设备环」才出声,画面比声音早一个缓冲量。
- 0.5.7 只对齐了半套 ffplay:单 worker、单包队列、应用环水位当时钟、
  迟到帧全丢。回归:Girls' Dorm(ASF/VC-1 720p60 + WMAv2 48k)加速;
  Sacrifice(ASF/VC-1 1080p60 + WMA Pro 44.1k)黑屏有声;
  Hajimeru(MP4/H.264 + MP3)正常。

## 2. ffplay 参考(只学算法,不抄代码)

参考源码:`<side-repo>/workbench/tmp/avsync-ref/ffplay.c`。

- `read_thread` → per-stream `PacketQueue`(videoq/audioq);
  总字节 >15MB,或每条流 `nb_packets > 25 && (duration==0 ||
  duration>1s)` 时停读;暂停也继续预取,10ms 超时轮询。
- `video_thread` / `audio_thread` 独立解码,分别阻塞在
  `frame_queue`(3 帧,含上一帧)与 `sample_queue`(9 帧)。
- `get_clock(Clock)`:`pts + (now − last_updated)`(暂停返回 pts);
  `audclk = 最后解码音频末端 − (2*hw_buf + write_buf)/bytes_per_sec`。
- `video_refresh`:
  - `vp_duration(lastvp, vp) = vp.pts − lastvp.pts`;无效时退回
    `vp.duration`(stream frame rate 的标称帧长);
  - `compute_target_delay(last_duration, diff)`:
    `sync_threshold = clamp(delay, 0.04, 0.1)`;
    `|diff| >= max_frame_duration` 或 NAN 时不调整;
  - `frame_timer += delay`;`time − frame_timer > 0.1` 时重锚;
  - 迟到丢帧:`time > frame_timer + duration` 且队列还有下一帧,
    丢当前帧;丢弃前已经 `update_video_pts`(vidclk 跟着丢的帧走)。
- `stream_toggle_pause`:恢复时把暂停时长补回 `frame_timer`,重锚
  `vidclk`/`extclk`。

## 3. 现架构(C 侧 + Rust 侧)

- shim 只保留 open / read_packet / send_video / send_audio /
  video / audio / close;包队列、线程、时钟在 Rust。
- `demux_loop`:按流路由,总 15MB / 每流 25 包 / 1s 水位;
  暂停仍预取;EOF 给每条流发一个 null packet。
- `video_loop`:send/receive,`sws_scale` → RGBA,帧队列
  `32MB/帧` 预算并 `clamp(2, 12)`(1080p 约 4 帧,720p 约 9 帧);
  动态分辨率变大时 shim 暂存已解码帧(`-3`),
  调用方扩容后重试,不再丢帧。
- `audio_loop`:send/receive,`swr_convert` → S16 立体声,
  PCM 队列 8s;只按声音域剩余空间交付。
- 时钟:
  - 引擎每 tick 读 `MovieAudio::audible_pts() = end_pts − len/rate`
    (环读头 PTS),减 `AudioOut::latency_ms()`;
  - 两次读头推进之间按墙钟外推(ffplay `get_clock`),读头推进时只修
    误差的 5%,失锁 >250ms 才硬对齐;
  - 音频未就绪(audclk NAN)时 host 主时钟是 NAN,不回退墙钟;
    只有本片无音轨才回退 external/墙钟。
- 视频:保留 0.5.7 的呈现语义:tick 把 PTS 已到主时钟的帧全部推进,
  只保留最新一帧;超过 100ms 仍计 `late_drops`,但不按 ffplay
  `frame_timer` 逐帧延迟。原因:Android 120Hz tick + 解码抖动下
  `frame_timer` 会频繁抽帧,真机对比 0.5.7 语义明显更顺滑。
- 暂停:解码线程不暂停(ffplay 同),队列填满后阻塞;音频环冻结不丢样本。

## 4. 明确去掉的硬编码/猜测

- 单包队列 / 单 worker(被 per-stream + 三线程取代);
- `EAGAIN -11`(改由 shim 暴露 `AVERROR(EAGAIN)`);
- 音频 600 包 / 500ms 预检;
- 无 PTS 时 `0` / `30fps` 兜底(改 ffplay `next_pts`,仍未知返回 NAN);
- 音/视频各自按 `AVStream.start_time` 归一(会消掉两轨原始偏移;
  改直接使用容器 PTS);
- 直接拿 60ms 混音台阶的 `measured` 当显示时钟(改为墙钟外推 +
  5% 误差反馈,失锁 >250ms 硬对齐);
- ffplay `frame_timer` 逐帧延迟(120Hz tick 下抽帧,保留 0.5.7 呈现)。

## 5. 有意保留的适配(不是逐行对齐)

- 音频环 10.9s、PCM 队列 8s:Android 解码抖动/暂停恢复余量,
  比 ffplay 的 9 帧样本队列大;时钟按环读头计算,不靠水位猜。
- 帧队列按 32MB 预算并 `clamp(2, 12)`:4K 约 2 帧,1080p 约 4 帧,
  720p 约 9 帧;防止高分辨率下队列内存峰值。
- 设备内部(oboe/AAudio)延迟未暴露,只减
  `AudioOut::latency_ms()`(应用层环);已知未知约 10~40ms。
- 重采样仍在 `yu-sound::MovieAudio` 用线性插值;ffplay 在解码线程用
  swr 到设备率。时间轴不受影响,音质不是当前问题。
- 呈现不用 ffplay `frame_timer`:这是真机顺滑度的取舍,不是遗漏;
  `late_drops` 只计数,不主动丢当前帧。
- 无 seek(VM `MOVIE` 命令面无 seek)、无 hwaccel、无字幕/滤镜。

## 6. 仍存在的风险

- `take_audio_limited` 默认实现仍忽略上限;libav/pl_mpeg/MediaCodec
  已实现限量,桌面 ffmpeg 后端按自身 200ms lead 交付。
- MediaCodec 后端未实现 `audio_written_pts`,日志里 `时钟=无`;5xx 的
  ASF/VC-1 由 `auto` 走 libav,不受影响;要让系统栈也有音画主时钟需补
  每条 PCM 的 end PTS。
- 音轨能打开但解不出样本时不会自动切 MediaCodec(预检已按 ffplay
  删除);表现为无声,日志会明确写“有音轨但无可用解码器”。
- 没有 PTS 的流返回 NAN,画面按标称帧长/刷新节奏走;不会伪造时间轴。
- PTS 原始值可能非 0(MPEG-PS 常见 0.5~1.2s);日志里的
  `画面/可听` 是绝对媒体时间,比较差值仍有效。

## 7. 自证与验收

`[movie] 同步`(每 2 秒,文件档 info):

```
[movie] 同步 画面=12.345s 可听=12.330s 墙钟=12.650s 差=+15ms
        时钟=12.330s 已写=12.680s 播放=true
        解码均值=8ms 峰值=21ms 迟到丢帧=0
```

- `差 = 画面 − 可听` 稳态应在 0 ± 一帧;
- `迟到丢帧` 不应持续增长;
- `已写 − 时钟` 是环内未播完量;
- `时钟=无` 只应出现在本片无音轨;有音轨却为无 = 主时钟链路断了。

格式矩阵探针:`crates/yu-platform/movie-libav/examples/probe_libav.rs`,
直接驱动 `LibavMovieHost` 并模拟 10.9s 环 + 设备消费,输出
`frames/audio_frames/written/audible/underrun/drops/last_pts`。
2026-12-01 Android 10 x86_64 模拟器结果见 `PROGRESS.md` 成果
MOVIE-FFPLAY-ALIGN。
