/*
 * yu-movie-libav · FFmpeg C 侧薄封装
 *
 * 目的:让 Rust 侧完全不接触 FFmpeg 的结构体布局(AVFrame/AVPacket 会随
 * 大版本变),只通过不透明的 YeMovie* 和定长错误串交互。所有解复用/解码/
 * 像素与采样格式转换都在这里完成:
 *
 *   - 容器/码流:libavformat(libavcodec 的 send/receive 新 API);
 *   - 视频:解码帧 → swscale → RGBA8(行优先,alpha=255);
 *   - 音频:解码帧 → swresample → 交错 s16 立体声。
 *
 * 时间轴:视频 PTS 以「首个视频帧」归零(与内置 pl_mpeg / Android
 * MediaCodec 后端同一口径)。音频不参与内核时钟。
 */

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/avutil.h>
#include <libavutil/channel_layout.h>
#include <libavutil/cpu.h>
#include <libavutil/error.h>
#include <libavutil/imgutils.h>
#include <libavutil/mem.h>
#include <libavutil/opt.h>
#include <libavutil/time.h>
#include <libswresample/swresample.h>
#include <libswscale/swscale.h>

#define YE_ERR_LEN 256
/* 读前队列包数上限:样本里音频包与当前解复用位置的最大间隔约 100 包
 * (ASF 把一段视频包排在音频包之前),384 足够覆盖;超出说明真的追不上。 */
#define YE_PKTQ_MAX 384
/* 读前队列字节上限(压缩包;关键帧可达数百 KB)。 */
#define YE_QUEUED_BYTES (32 * 1024 * 1024)

typedef struct YeMovie {
    AVFormatContext *fmt;
    int video_stream;
    int audio_stream;

    AVCodecContext *vctx;
    AVCodecContext *actx;

    AVRational vtb;
    AVRational atb;

    double video_base;
    int have_video_base;
    int64_t video_frames;

    /*
     * 音频时间轴起点(秒)。音/视频各自归一到自己的 `AVStream.start_time`,
     * 保留两轨在容器里的相对偏移(ASF 常见音频首帧晚于视频几十毫秒;
     * 若按"首帧 PTS"归一,这段偏移会被抹掉,音画整体错开)。
     */
    double audio_base;
    int have_audio_base;

    struct SwsContext *sws;
    int sws_w;
    int sws_h;
    int sws_fmt;

    struct SwrContext *swr;
    int out_rate;
    int out_channels;
    /* 诊断/选轨:选中轨的解码器名、容器是否有音轨、音频是否真的可用。 */
    const char *audio_codec;
    int audio_present;
    int audio_ready;
    char audio_err[YE_ERR_LEN];
    /* 逐轨选轨摘要(给 Rust 侧打日志用;只写一次,open 时定稿)。 */
    char audio_tracks[YE_ERR_LEN * 2];
    /* 影片临时文件路径:音频轨预解码验证要另开一个 AVFormatContext。 */
    char *path;

    /*
     * 解复用读前队列(ffplay 的 packet_queue 简化版)。
     *
     * 旧实现只有一个 `pending` 槽:某个流的解码器 EAGAIN 时,后面的包
     * 全部读不出来。实测样本的音频包排在 111 个视频包之后,而视频解码器
     * 被 3 帧 RGBA 队列背压卡住 —— 音频要等视频队列先消化,开播 1.8s
     * 才有第一块 PCM。这里改成**按解复用顺序的单队列**:每个包都读进来,
     * 能送的解码器立刻送(跨流可以乱序,同一流内保持顺序),送不进的留在
     * 队列里。音频不再被视频背压堵住。
     */
    AVPacket *q[YE_PKTQ_MAX];
    int q_len;
    int64_t queued_bytes;

    int demux_eof;
    int vflush_sent;
    int aflush_sent;
    int video_eof;
    int audio_eof;

    int width;
    int height;
    double fps;
    double duration;

    int64_t send_errors;

    /*
     * 音频输出缓冲:**由 shim 持有,按 swr 实际需要的尺寸分配**。
     *
     * 这是 FFmpeg 的标准用法(`swr_get_out_samples()` → `av_samples_alloc()`
     * → `swr_convert()`),mpv/VLC/ffplay 都是这个流程。旧实现反过来:
     * 由调用方传一个**写死的容量**,shim 拿 `max_i16 > cap_i16` 判超限并
     * `av_frame_free` 丢弃已经解码出来的帧 —— 那帧已从解码器取走,丢了就
     * 永久消失。issue #5 的「96 秒零音频」就是这么来的(见 ye_movie_audio
     * 里的算式说明)。
     *
     * 只增不减:`av_realloc` 到「本次需要」与「已有容量」的较大者,稳态
     * 零分配。指针在下次调用前保持有效,调用方必须**立即拷贝**。
     */
    short *abuf;
    int abuf_cap_i16;
} YeMovie;

void ye_movie_close(YeMovie *m);

static void ye_set_err(char *err, int err_len, const char *what, int code)
{
    if (!err || err_len <= 0) {
        return;
    }
    char detail[AV_ERROR_MAX_STRING_SIZE] = {0};
    if (code != 0) {
        av_strerror(code, detail, sizeof(detail));
        snprintf(err, (size_t)err_len, "%s: %s", what, detail);
    } else {
        snprintf(err, (size_t)err_len, "%s", what);
    }
    err[err_len - 1] = '\0';
}

const char *ye_movie_version(void)
{
    return av_version_info();
}

static int ye_open_codec(AVFormatContext *fmt, int stream_index, AVCodecContext **out)
{
    AVStream *stream = fmt->streams[stream_index];
    const AVCodec *codec = avcodec_find_decoder(stream->codecpar->codec_id);
    if (!codec) {
        return AVERROR_DECODER_NOT_FOUND;
    }
    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) {
        return AVERROR(ENOMEM);
    }
    int ret = avcodec_parameters_to_context(ctx, stream->codecpar);
    if (ret < 0) {
        avcodec_free_context(&ctx);
        return ret;
    }
    ctx->pkt_timebase = stream->time_base;
    // 解码线程对 VC-1/H.264 都有收益,但游戏渲染/音频也要 CPU:封顶 4。
    int threads = av_cpu_count();
    if (threads < 1) {
        threads = 1;
    }
    if (threads > 4) {
        threads = 4;
    }
    ctx->thread_count = threads;
    ret = avcodec_open2(ctx, codec, NULL);
    if (ret < 0) {
        avcodec_free_context(&ctx);
        return ret;
    }
    *out = ctx;
    return 0;
}

/*
 * 打开一条音频轨并建立 → 立体声 s16 的重采样器。
 * 成功时把 ctx/swr/量纲写进 m;失败时不动 m,把原因(含解码器名)写进 err。
 */
static int ye_open_audio_stream(YeMovie *m, int index, char *err, int err_len)
{
    AVStream *stream = m->fmt->streams[index];
    AVCodecContext *ctx = NULL;
    struct SwrContext *swr = NULL;
    AVChannelLayout in_layout = { 0 };
    char detail[YE_ERR_LEN] = { 0 };
    int ret;

    ret = ye_open_codec(m->fmt, index, &ctx);
    if (ret < 0) {
        ye_set_err(detail, sizeof(detail), "打开音频解码器失败", ret);
        goto fail;
    }
    if (ctx->sample_rate <= 0) {
        ye_set_err(detail, sizeof(detail), "音频轨缺少采样率", 0);
        ret = AVERROR_INVALIDDATA;
        goto fail;
    }
    if (av_channel_layout_check(&ctx->ch_layout)) {
        ret = av_channel_layout_copy(&in_layout, &ctx->ch_layout);
        if (ret < 0) {
            ye_set_err(detail, sizeof(detail), "复制音频声道布局失败", ret);
            goto fail;
        }
    } else {
        int channels = ctx->ch_layout.nb_channels > 0 ? ctx->ch_layout.nb_channels : 2;
        av_channel_layout_default(&in_layout, channels);
    }
    AVChannelLayout out_layout = AV_CHANNEL_LAYOUT_STEREO;
    ret = swr_alloc_set_opts2(&swr, &out_layout, AV_SAMPLE_FMT_S16, ctx->sample_rate,
                              &in_layout, ctx->sample_fmt, ctx->sample_rate, 0, NULL);
    if (ret >= 0 && swr) {
        ret = swr_init(swr);
    }
    if (ret < 0 || !swr) {
        if (ret >= 0) {
            ret = AVERROR(EINVAL);
        }
        ye_set_err(detail, sizeof(detail), "初始化音频重采样失败", ret);
        goto fail;
    }
    av_channel_layout_uninit(&in_layout);

    m->audio_stream = index;
    m->actx = ctx;
    m->swr = swr;
    m->atb = stream->time_base;
    if (stream->start_time != AV_NOPTS_VALUE) {
        m->audio_base = (double)stream->start_time * av_q2d(m->atb);
        m->have_audio_base = 1;
    }
    m->out_rate = ctx->sample_rate;
    m->out_channels = 2;
    m->audio_codec = avcodec_get_name(stream->codecpar->codec_id);
    m->audio_ready = 1;
    m->audio_err[0] = '\0';
    return 0;

fail:
    av_channel_layout_uninit(&in_layout);
    swr_free(&swr);
    avcodec_free_context(&ctx);
    if (err && err_len > 0) {
        snprintf(err, (size_t)err_len, "%s: %s",
                 avcodec_get_name(stream->codecpar->codec_id), detail);
        err[err_len - 1] = '\0';
    }
    return ret < 0 ? ret : AVERROR(EINVAL);
}

/*
 * 音频轨预解码验证:用独立的 AVFormatContext 打开同一文件,只解这一条
 * 音频轨,最多读 600 个音频包,确认真的能产出 nb_samples > 0 的帧。
 *
 * 为什么需要它:容器里"选中的最佳音轨"可能解码器打不开、extradata 坏、
 * 或者根本没有可用样本;旧实现只检查"文件里有没有音频流",于是视频能播、
 * 音频永久静音。通用播放器(mpv/ffplay)也是逐轨试解码后才知道哪条能用。
 */
static int ye_audio_preflight(const char *path, int index, char *err, int err_len)
{
    AVFormatContext *fmt = NULL;
    AVCodecContext *ctx = NULL;
    AVPacket *pkt = NULL;
    AVFrame *frame = NULL;
    int ret;
    int result = 0;
    int packets = 0;

    if (!path) {
        ye_set_err(err, err_len, "影片路径为空(无法预检音频)", 0);
        return 0;
    }
    ret = avformat_open_input(&fmt, path, NULL, NULL);
    if (ret < 0) {
        ye_set_err(err, err_len, "预检音频:打开容器失败", ret);
        return 0;
    }
    ret = avformat_find_stream_info(fmt, NULL);
    if (ret < 0) {
        ye_set_err(err, err_len, "预检音频:读取流信息失败", ret);
        goto done;
    }
    if (index < 0 || index >= (int)fmt->nb_streams ||
        fmt->streams[index]->codecpar->codec_type != AVMEDIA_TYPE_AUDIO) {
        ye_set_err(err, err_len, "预检音频:轨号不是音频轨", 0);
        goto done;
    }
    AVStream *stream = fmt->streams[index];
    const AVCodec *codec = avcodec_find_decoder(stream->codecpar->codec_id);
    if (!codec) {
        ye_set_err(err, err_len, "预检音频:没有对应解码器", 0);
        goto done;
    }
    ctx = avcodec_alloc_context3(codec);
    if (!ctx) {
        ye_set_err(err, err_len, "预检音频:内存不足", 0);
        goto done;
    }
    ret = avcodec_parameters_to_context(ctx, stream->codecpar);
    if (ret < 0) {
        ye_set_err(err, err_len, "预检音频:复制解码参数失败", ret);
        goto done;
    }
    ctx->pkt_timebase = stream->time_base;
    ctx->thread_count = 1;
    ret = avcodec_open2(ctx, codec, NULL);
    if (ret < 0) {
        ye_set_err(err, err_len, "预检音频:打开解码器失败", ret);
        goto done;
    }
    pkt = av_packet_alloc();
    frame = av_frame_alloc();
    if (!pkt || !frame) {
        ye_set_err(err, err_len, "预检音频:内存不足(包/帧缓冲)", 0);
        goto done;
    }
    /* 双保险:音频包数与墙钟都设上限。稀疏音轨(几百个视频包才夹一个
       音频包)不能让打开影片卡在预检上。 */
    int64_t started = av_gettime_relative();
    while (!result && packets < 600 &&
           av_gettime_relative() - started < 500000) {
        ret = av_read_frame(fmt, pkt);
        if (ret < 0) {
            break; // EOF 或读错误:没有更多包
        }
        if (pkt->stream_index == index) {
            packets++;
            // EAGAIN 时丢这一包也无妨:预检只需要任意一帧能解出来。
            (void)avcodec_send_packet(ctx, pkt);
        }
        av_packet_unref(pkt);
        for (;;) {
            ret = avcodec_receive_frame(ctx, frame);
            if (ret < 0) {
                break;
            }
            if (frame->nb_samples > 0) {
                result = 1;
            }
            av_frame_unref(frame);
            if (result) {
                break;
            }
        }
    }
    if (!result) {
        ye_set_err(err, err_len,
                   packets ? "预检音频:600 个包内没有解码出样本"
                           : "预检音频:没有读到音频包",
                   0);
    }
done:
    av_frame_free(&frame);
    av_packet_free(&pkt);
    avcodec_free_context(&ctx);
    if (fmt) {
        avformat_close_input(&fmt);
    }
    return result;
}

YeMovie *ye_movie_open(const char *path, char *err, int err_len)
{
    if (!path) {
        ye_set_err(err, err_len, "影片路径为空", 0);
        return NULL;
    }
    YeMovie *m = av_mallocz(sizeof(*m));
    if (!m) {
        ye_set_err(err, err_len, "内存不足", 0);
        return NULL;
    }
    m->video_stream = -1;
    m->audio_stream = -1;
    m->path = av_strdup(path);

    int ret = avformat_open_input(&m->fmt, path, NULL, NULL);
    if (ret < 0) {
        ye_set_err(err, err_len, "打开影片容器失败", ret);
        ye_movie_close(m);
        return NULL;
    }
    ret = avformat_find_stream_info(m->fmt, NULL);
    if (ret < 0) {
        ye_set_err(err, err_len, "读取影片流信息失败", ret);
        ye_movie_close(m);
        return NULL;
    }

    const AVCodec *vdec = NULL;
    m->video_stream = av_find_best_stream(m->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, &vdec, 0);
    if (m->video_stream < 0) {
        ye_set_err(err, err_len, "影片没有视频轨", 0);
        ye_movie_close(m);
        return NULL;
    }
    ret = ye_open_codec(m->fmt, m->video_stream, &m->vctx);
    if (ret < 0) {
        ye_set_err(err, err_len, "打开视频解码器失败", ret);
        ye_movie_close(m);
        return NULL;
    }
    AVStream *vstream = m->fmt->streams[m->video_stream];
    m->vtb = vstream->time_base;
    /* 优先用容器声明的起点;未知时退回首帧 PTS(见 ye_movie_video)。 */
    if (vstream->start_time != AV_NOPTS_VALUE) {
        m->video_base = (double)vstream->start_time * av_q2d(m->vtb);
        m->have_video_base = 1;
    }
    m->width = vstream->codecpar->width;
    m->height = vstream->codecpar->height;
    if (m->width <= 0 || m->height <= 0) {
        m->width = m->vctx->width;
        m->height = m->vctx->height;
    }
    if (m->width <= 0 || m->height <= 0) {
        ye_set_err(err, err_len, "视频轨缺少宽高", 0);
        ye_movie_close(m);
        return NULL;
    }
    AVRational fr = av_guess_frame_rate(m->fmt, vstream, NULL);
    m->fps = (fr.num > 0 && fr.den > 0) ? av_q2d(fr) : 30.0;
    m->duration = m->fmt->duration > 0 ? (double)m->fmt->duration / (double)AV_TIME_BASE : 0.0;

    m->audio_stream = -1;
    m->audio_present = 0;
    m->audio_ready = 0;
    m->audio_err[0] = '\0';
    {
        const AVCodec *adec = NULL;
        int best = av_find_best_stream(m->fmt, AVMEDIA_TYPE_AUDIO, -1, -1, &adec, 0);
        int candidates[64];
        int candidate_count = 0;
        (void)adec;

        for (unsigned i = 0; i < m->fmt->nb_streams; i++) {
            if (m->fmt->streams[i]->codecpar->codec_type == AVMEDIA_TYPE_AUDIO) {
                m->audio_present = 1;
            }
        }
        // 候选顺序:libav 认为的“最佳轨”优先,然后是其余音频轨。
        if (best >= 0) {
            candidates[candidate_count++] = best;
        }
        for (unsigned i = 0; i < m->fmt->nb_streams && candidate_count < 64; i++) {
            if (m->fmt->streams[i]->codecpar->codec_type != AVMEDIA_TYPE_AUDIO ||
                (int)i == best) {
                continue;
            }
            candidates[candidate_count++] = (int)i;
        }
        // 逐轨预解码 + 打开,第一条真能出样本的轨才算数。
        // 同时把**每一轨**的结论记进 `audio_tracks`:issue #5 里"有音轨但
        // 没声音"之所以查不出来,就是因为只知道"某条轨失败了",不知道
        // 是第几轨、什么编码、失败在哪一步。
        size_t used = 0;
        m->audio_tracks[0] = '\0';
        for (int c = 0; c < candidate_count && !m->audio_ready; c++) {
            int idx = candidates[c];
            char pre_err[YE_ERR_LEN] = { 0 };
            char open_err[YE_ERR_LEN] = { 0 };
            // 轨号 + 编码名,无论成败都写进去。
            int wrote = snprintf(m->audio_tracks + used,
                                 sizeof(m->audio_tracks) - used,
                                 "%s#%d/%s", used ? " " : "", idx,
                                 avcodec_get_name(m->fmt->streams[idx]->codecpar->codec_id));
            if (wrote > 0) {
                used += (size_t)wrote;
                if (used >= sizeof(m->audio_tracks)) {
                    used = sizeof(m->audio_tracks) - 1;
                }
            }
            if (!ye_audio_preflight(m->path, idx, pre_err, sizeof(pre_err))) {
                if (!m->audio_err[0]) {
                    snprintf(m->audio_err, sizeof(m->audio_err), "轨%d: %s", idx, pre_err);
                }
                wrote = snprintf(m->audio_tracks + used,
                                 sizeof(m->audio_tracks) - used, "=preflight-fail");
                if (wrote > 0) {
                    used = (used + (size_t)wrote < sizeof(m->audio_tracks))
                               ? used + (size_t)wrote
                               : sizeof(m->audio_tracks) - 1;
                }
                continue;
            }
            if (ye_open_audio_stream(m, idx, open_err, sizeof(open_err)) < 0) {
                if (!m->audio_err[0]) {
                    snprintf(m->audio_err, sizeof(m->audio_err), "轨%d: %s", idx, open_err);
                }
                wrote = snprintf(m->audio_tracks + used,
                                 sizeof(m->audio_tracks) - used, "=open-fail");
                if (wrote > 0) {
                    used = (used + (size_t)wrote < sizeof(m->audio_tracks))
                               ? used + (size_t)wrote
                               : sizeof(m->audio_tracks) - 1;
                }
                continue;
            }
            wrote = snprintf(m->audio_tracks + used,
                             sizeof(m->audio_tracks) - used, "=ok");
            if (wrote > 0) {
                used = (used + (size_t)wrote < sizeof(m->audio_tracks))
                           ? used + (size_t)wrote
                           : sizeof(m->audio_tracks) - 1;
            }
        }
        m->audio_tracks[sizeof(m->audio_tracks) - 1] = '\0';
        if (m->audio_present && !m->audio_ready && !m->audio_err[0]) {
            snprintf(m->audio_err, sizeof(m->audio_err), "音频轨存在但均不可用");
        }
    }
    return m;
}

void ye_movie_close(YeMovie *m)
{
    if (!m) {
        return;
    }
    for (int i = 0; i < m->q_len; i++) {
        av_packet_free(&m->q[i]);
    }
    m->q_len = 0;
    av_freep(&m->abuf);
    sws_freeContext(m->sws);
    swr_free(&m->swr);
    avcodec_free_context(&m->vctx);
    avcodec_free_context(&m->actx);
    if (m->fmt) {
        avformat_close_input(&m->fmt);
    }
    av_freep(&m->path);
    av_free(m);
}

static int ye_send(YeMovie *m, AVPacket *pkt, int stream)
{
    if (stream == m->video_stream && m->vctx) {
        return avcodec_send_packet(m->vctx, pkt);
    }
    if (stream == m->audio_stream && m->actx) {
        return avcodec_send_packet(m->actx, pkt);
    }
    return 0;
}

/*
 * 冲刷解码器(送 NULL 包)。
 *
 * 解码器可能仍处于 EAGAIN(内部缓冲满):此时 NULL 送不进去,必须等
 * 调用方把输出排空后重试,不能假装已冲刷(否则尾帧丢失)。
 */
static void ye_flush_codecs(YeMovie *m)
{
    if (!m->vctx) {
        m->vflush_sent = 1;
    }
    if (!m->actx) {
        m->aflush_sent = 1;
    }
    if (m->vctx && !m->vflush_sent) {
        if (avcodec_send_packet(m->vctx, NULL) != AVERROR(EAGAIN)) {
            m->vflush_sent = 1;
        }
    }
    if (m->actx && !m->aflush_sent) {
        if (avcodec_send_packet(m->actx, NULL) != AVERROR(EAGAIN)) {
            m->aflush_sent = 1;
        }
    }
}

/*
 * 喂包:先把读前队列里**能送的包**送进各自解码器(跨流可乱序,同一流
 * 内保持顺序),再读一个新包入队。
 *
 * 返回:1 = 有进展;0 = 两个解码器都暂不收(调用方先排空输出);
 *       -1 = 解复用结束且队列已清空、冲刷已发出;-2 = 致命错误。
 */
int ye_movie_feed(YeMovie *m)
{
    if (!m) {
        return -2;
    }
    int progress = 0;
    int blocked_v = 0;
    int blocked_a = 0;

    // 1) 送所有能送的包。同一流一旦 EAGAIN,后面的同流包也不能送(保序)。
    for (int i = 0; i < m->q_len; ) {
        AVPacket *pkt = m->q[i];
        int stream = pkt->stream_index;
        if ((stream == m->video_stream && blocked_v) ||
            (stream == m->audio_stream && blocked_a)) {
            i++;
            continue;
        }
        int ret = ye_send(m, pkt, stream);
        if (ret == AVERROR(EAGAIN)) {
            if (stream == m->video_stream) {
                blocked_v = 1;
            } else {
                blocked_a = 1;
            }
            i++;
            continue;
        }
        if (ret < 0) {
            // 单个坏包不至于让整片失败;记数后继续。
            m->send_errors++;
        }
        m->queued_bytes -= pkt->size;
        av_packet_free(&pkt);
        memmove(&m->q[i], &m->q[i + 1],
                (size_t)(m->q_len - i - 1) * sizeof(AVPacket *));
        m->q_len--;
        progress = 1;
    }

    // 2) 解复用结束:队列清空后冲刷;冲刷完成才报 -1。
    if (m->demux_eof) {
        if (m->q_len == 0) {
            ye_flush_codecs(m);
            if (m->vflush_sent && m->aflush_sent) {
                return -1;
            }
        }
        return progress ? 1 : 0;
    }

    // 3) 读新包(队列有空间才读)。
    if (m->q_len >= YE_PKTQ_MAX || m->queued_bytes > YE_QUEUED_BYTES) {
        return progress ? 1 : 0;
    }
    AVPacket *pkt = av_packet_alloc();
    if (!pkt) {
        return -2;
    }
    int ret = av_read_frame(m->fmt, pkt);
    if (ret == AVERROR_EOF) {
        m->demux_eof = 1;
        av_packet_free(&pkt);
        if (m->q_len == 0) {
            ye_flush_codecs(m);
            if (m->vflush_sent && m->aflush_sent) {
                return -1;
            }
        }
        return progress ? 1 : 0;
    }
    if (ret < 0) {
        av_packet_free(&pkt);
        return -2;
    }
    if (pkt->stream_index != m->video_stream &&
        pkt->stream_index != m->audio_stream) {
        av_packet_free(&pkt);
        return 1;
    }
    m->q[m->q_len++] = pkt;
    m->queued_bytes += pkt->size;
    return 1;
}

/*
 * 取一帧视频并转成 RGBA8。
 * 返回:1 = 产出帧(pts/宽高已写);0 = 暂无输出;-1 = 视频结束;
 *       -2 = 错误;-3 = rgba 容量不足(宽高已写,调用方扩容后重试)。
 */
int ye_movie_video(YeMovie *m, unsigned char *rgba, int rgba_cap,
                   double *out_pts, int *out_w, int *out_h)
{
    if (!m || m->video_stream < 0 || !m->vctx) {
        return -1;
    }
    if (m->video_eof) {
        return -1;
    }
    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        return -2;
    }
    int ret = avcodec_receive_frame(m->vctx, frame);
    if (ret == AVERROR(EAGAIN)) {
        av_frame_free(&frame);
        return 0;
    }
    if (ret == AVERROR_EOF) {
        m->video_eof = 1;
        av_frame_free(&frame);
        return -1;
    }
    if (ret < 0) {
        av_frame_free(&frame);
        return -2;
    }

    int w = frame->width;
    int h = frame->height;
    if (w <= 0 || h <= 0) {
        av_frame_free(&frame);
        return 0;
    }
    int64_t need = (int64_t)w * (int64_t)h * 4;
    if (out_w) {
        *out_w = w;
    }
    if (out_h) {
        *out_h = h;
    }
    if (!rgba || need > rgba_cap) {
        av_frame_free(&frame);
        return -3;
    }

    double pts = 0.0;
    int64_t ts = frame->best_effort_timestamp;
    if (ts == AV_NOPTS_VALUE) {
        ts = frame->pts;
    }
    if (ts != AV_NOPTS_VALUE) {
        pts = (double)ts * av_q2d(m->vtb);
        if (!m->have_video_base) {
            m->video_base = pts;
            m->have_video_base = 1;
        }
        pts -= m->video_base;
        if (pts < 0.0) {
            pts = 0.0;
        }
    } else {
        pts = (double)m->video_frames / (m->fps > 0.0 ? m->fps : 30.0);
    }
    m->video_frames++;

    if (!m->sws || m->sws_w != w || m->sws_h != h || m->sws_fmt != (int)frame->format) {
        sws_freeContext(m->sws);
        m->sws = sws_getContext(w, h, (enum AVPixelFormat)frame->format, w, h,
                                AV_PIX_FMT_RGBA, SWS_POINT, NULL, NULL, NULL);
        m->sws_w = w;
        m->sws_h = h;
        m->sws_fmt = (int)frame->format;
        if (!m->sws) {
            av_frame_free(&frame);
            return -2;
        }
    }
    uint8_t *dst_data[4] = {rgba, NULL, NULL, NULL};
    int dst_linesize[4] = {w * 4, 0, 0, 0};
    sws_scale(m->sws, (const uint8_t *const *)frame->data, frame->linesize, 0, h,
              dst_data, dst_linesize);
    if (out_pts) {
        *out_pts = pts;
    }
    av_frame_free(&frame);
    return 1;
}

/*
 * 取一帧音频并转成交错 s16 立体声。
 * 返回:>0 = 写入的 i16 个数;0 = 暂无输出;-1 = 音频结束;-2 = 错误。
 */
/*
 * 取一帧音频并转成交错 s16 立体声。
 *
 * 返回:>0 = 写入 `*out` 的 i16 个数;0 = 暂无输出;-1 = 音频结束;-2 = 错误。
 *
 * # 缓冲由本函数负责(FFmpeg 标准用法,2026-11-30,issue #5)
 *
 * `swr_get_out_samples()` 给出精确上界,据此 `av_realloc` 到「本次需要」与
 * 「已有容量」的较大者 —— 只增不减,稳态零分配。
 *
 * 旧实现由调用方传固定 `cap_i16`,超限就 `av_frame_free` 丢弃**已经解码
 * 出来**的帧(那帧已从 `avcodec_receive_frame` 取走,丢了永久消失)。
 * 而那个容量是按「WMA 一包 ≤ 2048 帧」估的,对 48kHz WMA2 完全不够:
 * 实测单帧 14336~30720 samples,需要 28672~61440 个 i16,旧 cap 只有
 * 16384 → 绝大多数帧被丢 → 整片静音。
 *
 * 真机日志与该算式逐条吻合:两个样本(均为 WMA2 48kHz)分别交付 2048 帧
 * 与 32768 帧 —— 前者等于该文件里唯一那个 2048-sample 帧,后者恰好等于
 * 该文件里 4 个 8192-sample 帧之和。只有「小帧漏过」能解释这两个数。
 *
 * 现在没有「缓冲不够」这个失败态。
 */
int ye_movie_audio(YeMovie *m, short **out, int *out_i16, double *out_pts)
{
    if (!m || m->audio_stream < 0 || !m->actx || !m->swr) {
        return -1;
    }
    if (m->audio_eof) {
        return -1;
    }
    AVFrame *frame = av_frame_alloc();
    if (!frame) {
        return -2;
    }
    int ret = avcodec_receive_frame(m->actx, frame);
    if (ret == AVERROR(EAGAIN)) {
        av_frame_free(&frame);
        return 0;
    }
    if (ret == AVERROR_EOF) {
        m->audio_eof = 1;
        av_frame_free(&frame);
        return -1;
    }
    if (ret < 0) {
        av_frame_free(&frame);
        return -2;
    }

    /* `swr_get_out_samples()` 是**上界**(含重采样器内部延迟),
     * 严格照它分配,就不会出现「算小了」的情况。 */
    int max_out = swr_get_out_samples(m->swr, frame->nb_samples);
    if (max_out < 0) {
        av_frame_free(&frame);
        return -2;
    }
    if (max_out == 0) {
        /* 重采样器要攒够输入才吐数据:正常态,不是错误。 */
        av_frame_free(&frame);
        return 0;
    }
    int need = max_out * m->out_channels;
    if (need > m->abuf_cap_i16) {
        short *grown = av_realloc(m->abuf, (size_t)need * sizeof(short));
        if (!grown) {
            /* OOM:这一帧只能丢(它已出队),但这是内存不足,不是容量估算错。 */
            av_frame_free(&frame);
            return -2;
        }
        m->abuf = grown;
        m->abuf_cap_i16 = need;
    }
    uint8_t *dst[1] = {(uint8_t *)m->abuf};
    int got = swr_convert(m->swr, dst, max_out,
                          (const uint8_t *const *)frame->extended_data, frame->nb_samples);
    if (got < 0) {
        av_frame_free(&frame);
        return -2;
    }
    if (out_pts) {
        int64_t ts = frame->best_effort_timestamp;
        double pts = ts == AV_NOPTS_VALUE ? 0.0 : (double)ts * av_q2d(m->atb);
        /* 起点未知的容器:退回首帧 PTS(该片音频时间轴从 0 开始)。 */
        if (!m->have_audio_base) {
            m->audio_base = pts;
            m->have_audio_base = 1;
        }
        pts -= m->audio_base;
        *out_pts = pts < 0.0 ? 0.0 : pts;
    }
    av_frame_free(&frame);
    if (got == 0) {
        return 0;
    }
    if (out) {
        *out = m->abuf;
    }
    if (out_i16) {
        *out_i16 = got * m->out_channels;
    }
    return got * m->out_channels;
}

int ye_movie_audio_present(const YeMovie *m)
{
    return m ? m->audio_present : 0;
}

int ye_movie_audio_ready(const YeMovie *m)
{
    return m ? m->audio_ready : 0;
}

/*
 * 音频诊断:可用时给 "wmapro 44100Hz 2ch fltp";有音轨但不可用时给
 * 逐轨失败原因(缺解码器/预解码无输出/重采样失败);没有音轨给 "none"。
 */
int ye_movie_audio_desc(const YeMovie *m, char *buf, int len)
{
    if (!buf || len <= 0) {
        return -1;
    }
    buf[0] = '\0';
    if (!m) {
        return -1;
    }
    if (m->audio_ready && m->actx) {
        const char *fmt = av_get_sample_fmt_name(m->actx->sample_fmt);
        snprintf(buf, (size_t)len, "%s %dHz %dch %s",
                 m->audio_codec ? m->audio_codec : "?",
                 m->out_rate,
                 m->actx->ch_layout.nb_channels,
                 fmt ? fmt : "?");
    } else if (m->audio_present) {
        snprintf(buf, (size_t)len, "unavailable: %s",
                 m->audio_err[0] ? m->audio_err : "未知原因");
    } else {
        snprintf(buf, (size_t)len, "none");
    }
    buf[len - 1] = '\0';
    return 0;
}

/*
 * 逐轨选轨摘要:`#0/wmav2=ok #1/mp2=preflight-fail`。
 * 没有音轨给空串;探到的每一轨都有一项(顺序 = 尝试顺序)。
 */
int ye_movie_audio_tracks(const YeMovie *m, char *buf, int len)
{
    if (!buf || len <= 0) {
        return -1;
    }
    buf[0] = '\0';
    if (!m) {
        return -1;
    }
    snprintf(buf, (size_t)len, "%s", m->audio_tracks);
    buf[len - 1] = '\0';
    return 0;
}

int ye_movie_info(const YeMovie *m, int *width, int *height, double *fps,
                  int *sample_rate, int *channels, double *duration)
{
    if (!m) {
        return -1;
    }
    if (width) {
        *width = m->width;
    }
    if (height) {
        *height = m->height;
    }
    if (fps) {
        *fps = m->fps;
    }
    if (sample_rate) {
        *sample_rate = m->actx ? m->out_rate : 0;
    }
    if (channels) {
        *channels = m->actx ? m->out_channels : 0;
    }
    if (duration) {
        *duration = m->duration;
    }
    return 0;
}

int ye_movie_video_eof(const YeMovie *m)
{
    return m ? m->video_eof : 1;
}

int64_t ye_movie_send_errors(const YeMovie *m)
{
    return m ? m->send_errors : 0;
}
