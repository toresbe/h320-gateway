/*
 * A narrow C interface to libavcodec and libswscale for lib.rs.
 *
 * The libav structs differ between FFmpeg releases. Compiling this against
 * the installed headers copes with that without generating Rust bindings.
 */

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <libavcodec/avcodec.h>
#include <libavutil/imgutils.h>
#include <libavutil/log.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>

/* Keep in step with `Codec` in lib.rs. */
enum { CODEC_H261 = 0, CODEC_H264 = 1, CODEC_VP8 = 2 };

static enum AVCodecID codec_id(int codec)
{
    switch (codec) {
    case CODEC_H261: return AV_CODEC_ID_H261;
    case CODEC_H264: return AV_CODEC_ID_H264;
    case CODEC_VP8:  return AV_CODEC_ID_VP8;
    default:         return AV_CODEC_ID_NONE;
    }
}

void h320av_error(int err, char *buf, size_t len)
{
    av_strerror(err, buf, len);
}

void h320av_quiet(void)
{
    /* Packet loss makes decoders complain about every picture. */
    av_log_set_level(AV_LOG_FATAL);
}

/* ---- Decoder ---- */

struct h320av_dec {
    AVCodecContext *ctx;
    AVPacket *pkt;
    AVFrame *next;
    /* The last picture decoded, or a frame without buffers. */
    AVFrame *last;
    struct SwsContext *sws;
};

void h320av_dec_free(struct h320av_dec *d)
{
    if (!d)
        return;
    sws_freeContext(d->sws);
    av_frame_free(&d->last);
    av_frame_free(&d->next);
    av_packet_free(&d->pkt);
    avcodec_free_context(&d->ctx);
    free(d);
}

int h320av_dec_new(int codec, const uint8_t *extra, int extra_len,
                   struct h320av_dec **out)
{
    const AVCodec *c = avcodec_find_decoder(codec_id(codec));
    struct h320av_dec *d;
    int r = AVERROR(ENOMEM);

    if (!c)
        return AVERROR_DECODER_NOT_FOUND;
    d = calloc(1, sizeof(*d));
    if (!d)
        return r;
    d->ctx = avcodec_alloc_context3(c);
    d->pkt = av_packet_alloc();
    d->next = av_frame_alloc();
    d->last = av_frame_alloc();
    if (!d->ctx || !d->pkt || !d->next || !d->last)
        goto fail;
    /* Frame threads would hold pictures back. */
    d->ctx->thread_count = 1;
    d->ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    if (extra_len > 0) {
        d->ctx->extradata = av_mallocz((size_t)extra_len + AV_INPUT_BUFFER_PADDING_SIZE);
        if (!d->ctx->extradata)
            goto fail;
        memcpy(d->ctx->extradata, extra, (size_t)extra_len);
        d->ctx->extradata_size = extra_len;
    }
    r = avcodec_open2(d->ctx, c, NULL);
    if (r < 0)
        goto fail;
    *out = d;
    return 0;
fail:
    h320av_dec_free(d);
    return r;
}

/* Decode one coded picture. Returns the number of pictures that came out,
 * or an error; `damaged` tells whether any had errors concealed. */
int h320av_dec_decode(struct h320av_dec *d, const uint8_t *data, int len, int *damaged)
{
    int r, n = 0;

    *damaged = 0;
    r = av_new_packet(d->pkt, len); /* adds the padding decoders need */
    if (r < 0)
        return r;
    memcpy(d->pkt->data, data, (size_t)len);
    r = avcodec_send_packet(d->ctx, d->pkt);
    av_packet_unref(d->pkt);
    if (r < 0)
        return r;
    while ((r = avcodec_receive_frame(d->ctx, d->next)) >= 0) {
        if (d->next->decode_error_flags || (d->next->flags & AV_FRAME_FLAG_CORRUPT))
            *damaged = 1;
        av_frame_unref(d->last);
        av_frame_move_ref(d->last, d->next);
        n++;
    }
    return r == AVERROR(EAGAIN) || r == AVERROR_EOF ? n : r;
}

void h320av_dec_size(const struct h320av_dec *d, int *w, int *h)
{
    *w = d->last->buf[0] ? d->last->width : 0;
    *h = d->last->buf[0] ? d->last->height : 0;
}

/* Scale the last picture into a w x h I420 buffer with black borders where
 * the shapes differ. `dst` holds w * h * 3 / 2 octets; w and h are even. */
int h320av_dec_picture(struct h320av_dec *d, int w, int h, uint8_t *dst)
{
    const AVFrame *f = d->last;
    uint8_t *planes[4];
    int strides[4];
    int fit_w, fit_h, x, y, r;

    if (!f->buf[0])
        return AVERROR(EAGAIN);
    fit_w = w;
    fit_h = (int)((int64_t)f->height * w / f->width);
    if (fit_h > h) {
        fit_h = h;
        fit_w = (int)((int64_t)f->width * h / f->height);
    }
    fit_w = fit_w < 2 ? 2 : fit_w & ~1;
    fit_h = fit_h < 2 ? 2 : fit_h & ~1;
    x = ((w - fit_w) / 2) & ~1;
    y = ((h - fit_h) / 2) & ~1;

    d->sws = sws_getCachedContext(d->sws, f->width, f->height, f->format, fit_w, fit_h,
                                  AV_PIX_FMT_YUV420P, SWS_BICUBIC, NULL, NULL, NULL);
    if (!d->sws)
        return AVERROR(EINVAL);
    if (f->color_range == AVCOL_RANGE_JPEG) {
        const int *coeffs = sws_getCoefficients(SWS_CS_DEFAULT);
        sws_setColorspaceDetails(d->sws, coeffs, 1, coeffs, 0, 0, 1 << 16, 1 << 16);
    }
    r = av_image_fill_arrays(planes, strides, dst, AV_PIX_FMT_YUV420P, w, h, 1);
    if (r < 0)
        return r;
    if (fit_w != w || fit_h != h) {
        memset(planes[0], 16, (size_t)w * (size_t)h);
        memset(planes[1], 128, (size_t)w * (size_t)h / 2);
    }
    planes[0] += y * strides[0] + x;
    planes[1] += y / 2 * strides[1] + x / 2;
    planes[2] += y / 2 * strides[2] + x / 2;
    r = sws_scale(d->sws, (const uint8_t *const *)f->data, f->linesize, 0, f->height,
                  planes, strides);
    return r < 0 ? r : 0;
}

/* ---- Encoder ---- */

struct h320av_enc {
    AVCodecContext *ctx;
    AVPacket *pkt;
    AVFrame *frame;
};

void h320av_enc_free(struct h320av_enc *e)
{
    if (!e)
        return;
    av_frame_free(&e->frame);
    av_packet_free(&e->pkt);
    avcodec_free_context(&e->ctx);
    free(e);
}

/* `max_nal` limits H.264 NAL units (0: one slice a picture). */
int h320av_enc_new(int codec, int w, int h, int fps, int bitrate, int gop, int max_nal,
                   struct h320av_enc **out)
{
    const AVCodec *c;
    struct h320av_enc *e;
    AVDictionary *opts = NULL;
    int r = AVERROR(ENOMEM);

    switch (codec) {
    /* The options below are for these two libraries. */
    case CODEC_H264: c = avcodec_find_encoder_by_name("libx264"); break;
    case CODEC_VP8:  c = avcodec_find_encoder_by_name("libvpx"); break;
    default:         c = avcodec_find_encoder(codec_id(codec)); break;
    }
    if (!c)
        return AVERROR_ENCODER_NOT_FOUND;
    e = calloc(1, sizeof(*e));
    if (!e)
        return r;
    e->ctx = avcodec_alloc_context3(c);
    e->pkt = av_packet_alloc();
    e->frame = av_frame_alloc();
    if (!e->ctx || !e->pkt || !e->frame)
        goto fail;
    e->ctx->width = w;
    e->ctx->height = h;
    e->ctx->pix_fmt = AV_PIX_FMT_YUV420P;
    /* CIF and QCIF have pixels 12:11 (H.261 clause 3.1). */
    e->ctx->sample_aspect_ratio = (AVRational){12, 11};
    e->ctx->framerate = (AVRational){fps, 1};
    e->ctx->bit_rate = bitrate;
    e->ctx->rc_max_rate = bitrate;
    e->ctx->rc_buffer_size = bitrate;
    e->ctx->gop_size = gop;
    e->ctx->max_b_frames = 0;
    e->ctx->thread_count = 1;
    if (codec == CODEC_H261) {
        /* Its temporal reference counts time_base steps. */
        e->ctx->time_base = (AVRational){1, fps};
    } else {
        e->ctx->time_base = (AVRational){1, 90000};
    }
    if (codec == CODEC_H264) {
        char x264[64];
        snprintf(x264, sizeof(x264), "repeat-headers=1:slice-max-size=%d", max_nal);
        av_dict_set(&opts, "preset", "ultrafast", 0);
        av_dict_set(&opts, "tune", "zerolatency", 0);
        av_dict_set(&opts, "profile", "baseline", 0);
        av_dict_set(&opts, "forced-idr", "1", 0);
        av_dict_set(&opts, "x264-params", x264, 0);
    } else if (codec == CODEC_VP8) {
        av_dict_set(&opts, "deadline", "realtime", 0);
        av_dict_set(&opts, "cpu-used", "8", 0);
        av_dict_set(&opts, "error-resilient", "1", 0);
        av_dict_set(&opts, "lag-in-frames", "0", 0);
        av_dict_set(&opts, "auto-alt-ref", "0", 0);
    }
    r = avcodec_open2(e->ctx, c, &opts);
    av_dict_free(&opts);
    if (r < 0)
        goto fail;
    e->frame->format = AV_PIX_FMT_YUV420P;
    e->frame->width = w;
    e->frame->height = h;
    r = av_frame_get_buffer(e->frame, 0);
    if (r < 0)
        goto fail;
    *out = e;
    return 0;
fail:
    h320av_enc_free(e);
    return r;
}

/* Hand over one w x h I420 picture. `pts` counts time_base steps. */
int h320av_enc_send(struct h320av_enc *e, const uint8_t *i420, int64_t pts, int64_t duration,
                    int intra)
{
    const uint8_t *planes[4];
    int strides[4];
    int r;

    r = av_frame_make_writable(e->frame);
    if (r < 0)
        return r;
    r = av_image_fill_arrays((uint8_t **)planes, strides, i420, AV_PIX_FMT_YUV420P,
                             e->ctx->width, e->ctx->height, 1);
    if (r < 0)
        return r;
    av_image_copy(e->frame->data, e->frame->linesize, planes, strides, AV_PIX_FMT_YUV420P,
                  e->ctx->width, e->ctx->height);
    e->frame->pts = pts;
#if LIBAVUTIL_VERSION_INT >= AV_VERSION_INT(57, 30, 100)
    e->frame->duration = duration;
#else
    e->frame->pkt_duration = duration;
#endif
    e->frame->pict_type = intra ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    return avcodec_send_frame(e->ctx, e->frame);
}

/* The next coded picture, valid until the next call. Returns 1, 0 when
 * there is none yet, or an error. */
int h320av_enc_receive(struct h320av_enc *e, const uint8_t **data, int *len, int *intra)
{
    int r;

    av_packet_unref(e->pkt);
    r = avcodec_receive_packet(e->ctx, e->pkt);
    if (r == AVERROR(EAGAIN) || r == AVERROR_EOF)
        return 0;
    if (r < 0)
        return r;
    *data = e->pkt->data;
    *len = e->pkt->size;
    *intra = !!(e->pkt->flags & AV_PKT_FLAG_KEY);
    return 1;
}
