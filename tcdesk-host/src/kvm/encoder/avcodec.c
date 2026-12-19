#include <libavcodec/avcodec.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>
#include <string.h>

typedef struct {
    AVCodecContext *codec;
    AVFrame *frame;
    AVPacket *packet;
    struct SwsContext *scaler;
    uint8_t *rgba;
} KvmEncoder;

void kvm_encoder_free(KvmEncoder *encoder) {
    av_packet_free(&encoder->packet);
    av_frame_free(&encoder->frame);
    sws_freeContext(encoder->scaler);
    av_free(encoder->rgba);
    avcodec_free_context(&encoder->codec);
    av_free(encoder);
}

int kvm_encoder_open(KvmEncoder **out, const char *name, int width, int height, int fps) {
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec)
        return AVERROR_ENCODER_NOT_FOUND;

    KvmEncoder *encoder = av_mallocz(sizeof(*encoder));
    if (!encoder)
        return AVERROR(ENOMEM);
    AVCodecContext *ctx = encoder->codec = avcodec_alloc_context3(codec);
    AVFrame *frame = encoder->frame = av_frame_alloc();
    encoder->packet = av_packet_alloc();
    int ret = AVERROR(ENOMEM);
    if (!ctx || !frame || !encoder->packet)
        goto fail;

    // Rust reports failed probes once per interval, including on hosts without a VPU.
    ctx->log_level_offset = AV_LOG_MAX_OFFSET;
    ctx->width = frame->width = width;
    ctx->height = frame->height = height;
    ctx->time_base = (AVRational){1, 1000};
    ctx->framerate = (AVRational){fps, 1};
    ctx->gop_size = fps * 2;
    ctx->max_b_frames = 0;
    ctx->bit_rate = av_clip64((int64_t)width * height * fps / 10, 256000, 20000000);
    if (codec->id == AV_CODEC_ID_VP9) {
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->thread_count = 4;
        if ((ret = av_opt_set(ctx->priv_data, "deadline", "realtime", 0)) < 0 ||
            (ret = av_opt_set_int(ctx->priv_data, "cpu-used", 8, 0)) < 0 ||
            (ret = av_opt_set_int(ctx->priv_data, "lag-in-frames", 0, 0)) < 0)
            goto fail;
    } else {
        // RKMPP synchronously returns each encoded packet in low-delay mode.
        // Leave GLOBAL_HEADER unset so SPS/PPS accompany each IDR.
        ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
        ctx->pix_fmt = AV_PIX_FMT_NV12;
    }
    frame->format = ctx->pix_fmt;
    if ((ret = avcodec_open2(ctx, codec, NULL)) < 0 ||
        (ret = av_frame_get_buffer(frame, 32)) < 0)
        goto fail;
    // swscale may read 16 bytes past the input plane. The capture slice has no padding.
    encoder->rgba = av_mallocz((size_t)width * height * 4 + 16);
    encoder->scaler = sws_getContext(width, height, AV_PIX_FMT_RGBA,
                                    width, height, ctx->pix_fmt, SWS_BILINEAR,
                                    NULL, NULL, NULL);
    if (!encoder->rgba || !encoder->scaler) {
        ret = AVERROR(ENOMEM);
        goto fail;
    }
    *out = encoder;
    return 0;

fail:
    kvm_encoder_free(encoder);
    return ret;
}

// The packet remains owned by the encoder until its next call or destruction.
int kvm_encoder_encode(KvmEncoder *encoder, const uint8_t *rgba, size_t len, int64_t pts,
                       int refresh, const uint8_t **data, int *key) {
    AVFrame *frame = encoder->frame;
    AVPacket *packet = encoder->packet;
    if (len != (size_t)frame->width * frame->height * 4)
        return AVERROR(EINVAL);
    av_packet_unref(packet);
    int ret = av_frame_make_writable(frame);
    if (ret < 0)
        return ret;
    memcpy(encoder->rgba, rgba, len);
    const uint8_t *src[] = {encoder->rgba, NULL, NULL, NULL};
    int stride[] = {frame->width * 4, 0, 0, 0};
    ret = sws_scale(encoder->scaler, src, stride, 0, frame->height,
                    frame->data, frame->linesize);
    if (ret != frame->height)
        return ret < 0 ? ret : AVERROR_INVALIDDATA;
    frame->pts = pts;
    frame->pict_type = refresh ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    if ((ret = avcodec_send_frame(encoder->codec, frame)) < 0 ||
        (ret = avcodec_receive_packet(encoder->codec, packet)) < 0)
        return ret;
    *key = !!(packet->flags & AV_PKT_FLAG_KEY);
    *data = packet->data;
    return packet->size;
}
