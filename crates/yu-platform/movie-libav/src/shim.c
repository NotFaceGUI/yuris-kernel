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
 * 时间轴:直接使用容器/解码器 PTS(与 ffplay 一致),不按流起点归一;
 * 音视频之间原有的相对偏移必须保留。没有 PTS 时按 ffplay `next_pts`
 * 续上一帧端点,仍无法确定时返回 NAN(不伪造 0/30fps)。
 */

#include <errno.h>
#include <math.h>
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

typedef struct YeMovie {
    AVFormatContext *fmt;
    int video_stream;
    int audio_stream;

    AVCodecContext *vctx;
    AVCodecContext *actx;
    /* 动态分辨率变大时,当前输出缓冲装不下的那一帧。ffplay 的帧队列
     * 不会因为显示缓冲尺寸而丢已解码帧;这里暂存到下次调用,由调用方
     * 按新尺寸重试,避免永久丢帧。 */
    AVFrame *video_pending;

    AVRational vtb;
    AVRational atb;

    /* ffplay decoder `next_pts`:NOPTS 帧用上一帧端点续时间轴(秒)。 */
    double video_next_sec;
    int have_video_next_sec;

    /* ffplay decoder `next_pts`:NOPTS 帧用上一帧端点续时间轴(秒)。 */
    double audio_next_sec;
    int have_audio_next_sec;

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


    int demux_eof;
    int video_eof;
    int audio_eof;

    int width;
    int height;
    double fps;
    double duration;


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
    // 与 0.5.7 保持一致:解码线程对 VC-1/H.264 有收益,但游戏渲染/音频
    // 也要 CPU,封顶 4(旧版实际参数,先不要凭感觉调大)。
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
    /* 未知就保持 0(等于 ffplay 的 frame_rate=0);不伪造 30fps。 */
    m->fps = (fr.num > 0 && fr.den > 0) ? av_q2d(fr) : 0.0;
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
        // 逐轨打开(ffplay `stream_component_open` 同口径,不做任意包数
        // 的“预解码”门槛),第一条能打开解码器的轨才算数。每一轨的结论
        // 记进 `audio_tracks`,避免 issue #5 那种“有音轨但没声音”查不到
        // 是哪一轨、什么编码、失败在哪一步。
        size_t used = 0;
        m->audio_tracks[0] = '\0';
        for (int c = 0; c < candidate_count && !m->audio_ready; c++) {
            int idx = candidates[c];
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
    av_freep(&m->abuf);
    av_frame_free(&m->video_pending);
    sws_freeContext(m->sws);
    swr_free(&m->swr);
    avcodec_free_context(&m->vctx);
    avcodec_free_context(&m->actx);
    if (m->fmt) {
        avformat_close_input(&m->fmt);
    }
    av_free(m);
}

/* ---- 分线程 API(ffplay read_thread/audio_thread/video_thread) ----
 *
 * demux 线程只调 `ye_movie_read_packet`,video/audio 线程各自
 * `ye_movie_send_*` + `ye_movie_video`/`ye_movie_audio` 收帧。
 * 三条线程访问的是 YeMovie 的不同字段(格式上下文 vs 两个解码上下文),
 * 包队列在 Rust 侧,按流分开。
 */
int ye_movie_read_packet(YeMovie *m, AVPacket **out)
{
    if (!m || !out) {
        return -2;
    }
    *out = NULL;
    if (m->demux_eof) {
        return -1;
    }
    AVPacket *pkt = av_packet_alloc();
    if (!pkt) {
        return -2;
    }
    int ret = av_read_frame(m->fmt, pkt);
    if (ret == AVERROR_EOF) {
        m->demux_eof = 1;
        av_packet_free(&pkt);
        return -1;
    }
    if (ret < 0) {
        av_packet_free(&pkt);
        return -2;
    }
    *out = pkt;
    return 1;
}

int ye_movie_packet_stream(const AVPacket *pkt)
{
    return pkt ? pkt->stream_index : -1;
}

int ye_movie_packet_size(const AVPacket *pkt)
{
    return pkt ? pkt->size : 0;
}

void ye_movie_packet_free(AVPacket *pkt)
{
    if (pkt) {
        av_packet_free(&pkt);
    }
}

int ye_movie_send_video(YeMovie *m, AVPacket *pkt)
{
    if (!m || !m->vctx) {
        return AVERROR(EINVAL);
    }
    return avcodec_send_packet(m->vctx, pkt);
}

int ye_movie_send_audio(YeMovie *m, AVPacket *pkt)
{
    if (!m || !m->actx) {
        return AVERROR(EINVAL);
    }
    return avcodec_send_packet(m->actx, pkt);
}

int ye_movie_video_stream(const YeMovie *m)
{
    return m ? m->video_stream : -1;
}

int ye_movie_audio_stream(const YeMovie *m)
{
    return m ? m->audio_stream : -1;
}

int ye_movie_video_threads(const YeMovie *m)
{
    return (m && m->vctx) ? m->vctx->thread_count : 0;
}

/* ABI 常量经 FFmpeg 宏暴露,避免 Rust 侧硬编码 `-11`(不同平台 EAGAIN 可能不同)。 */
int ye_movie_error_eagain(void)
{
    return AVERROR(EAGAIN);
}

/* 包时长(秒;容器时间基)。0 = 容器没给 duration,按 ffplay 的
 * `stream_has_enough_packets` 只在包数上判断。 */
double ye_movie_packet_duration_sec(const YeMovie *m, const AVPacket *pkt)
{
    if (!m || !m->fmt || !pkt || pkt->stream_index < 0 ||
        pkt->stream_index >= (int)m->fmt->nb_streams) {
        return 0.0;
    }
    if (pkt->duration <= 0) {
        return 0.0;
    }
    return (double)pkt->duration *
           av_q2d(m->fmt->streams[pkt->stream_index]->time_base);
}

/* ffplay `max_frame_duration`:`AVFMT_TS_DISCONT` 容器 10s,其余 3600s。 */
double ye_movie_max_frame_duration(const YeMovie *m)
{
    if (!m || !m->fmt || !m->fmt->iformat) {
        return 3600.0;
    }
    return (m->fmt->iformat->flags & AVFMT_TS_DISCONT) ? 10.0 : 3600.0;
}

int ye_movie_video(YeMovie *m, unsigned char *rgba, int rgba_cap,
                   double *out_pts, int *out_w, int *out_h)
{
    if (!m || m->video_stream < 0 || !m->vctx) {
        return -1;
    }
    if (m->video_eof) {
        return -1;
    }
    AVFrame *frame = m->video_pending;
    if (frame) {
        m->video_pending = NULL;
    } else {
        frame = av_frame_alloc();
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
    if (!rgba) {
        av_frame_free(&frame);
        return -3;
    }
    if (need > rgba_cap) {
        /* 已解码帧不能丢:暂存,调用方按 out_w/out_h 扩容后再来取。 */
        m->video_pending = frame;
        return -3;
    }

    double pts;
    int64_t ts = frame->best_effort_timestamp;
    if (ts == AV_NOPTS_VALUE) {
        ts = frame->pts;
    }
    double frame_dur = m->fps > 0.0 ? 1.0 / m->fps : 0.0;
    if (ts != AV_NOPTS_VALUE) {
        pts = (double)ts * av_q2d(m->vtb);
        if (frame_dur > 0.0) {
            m->video_next_sec = pts + frame_dur;
            m->have_video_next_sec = 1;
        }
    } else if (m->have_video_next_sec) {
        /* NOPTS:用上一帧端点续上,不伪造 30fps。 */
        pts = m->video_next_sec;
        if (frame_dur > 0.0) {
            m->video_next_sec = pts + frame_dur;
        }
    } else {
        /* 无 PTS 且容器没给 frame rate:没有可证明的时间轴。 */
        pts = NAN;
    }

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
        double frame_sec =
            (double)frame->nb_samples /
            (double)(frame->sample_rate > 0 ? frame->sample_rate : 1);
        double pts;
        if (ts != AV_NOPTS_VALUE) {
            pts = (double)ts * av_q2d(m->atb);
            m->audio_next_sec = pts + frame_sec;
            m->have_audio_next_sec = 1;
        } else if (m->have_audio_next_sec) {
            /* NOPTS:用上一帧的端点续上,不要每帧退回 0。 */
            pts = m->audio_next_sec;
            m->audio_next_sec = pts + frame_sec;
        } else {
            /* 没有 PTS 也没有上一帧端点:时间轴未知(ffplay 给 NAN)。 */
            pts = NAN;
        }
        /* 直接返回容器/解码器时间轴(ffplay 不做逐流归一)。 */
        *out_pts = pts;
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
 * 逐轨选轨摘要:`#0/wmav2=ok #1/mp2=open-fail`。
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
