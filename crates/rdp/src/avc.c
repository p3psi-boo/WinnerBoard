#include <libavcodec/avcodec.h>
#include <libavutil/cpu.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libavutil/video_hint.h>
#include <libswscale/swscale.h>
#include <drm_fourcc.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>

typedef struct {
    AVCodecContext *codec;
    AVFrame *pixels;
    AVFrame *surface;
    AVPacket *packet;
    struct SwsContext *scale;
    VADisplay display;
    VAConfigID config;
    VAContextID vpp;
    VARectangle desktop;
    int64_t pts;
} Encoder;

void wb_avc_close(Encoder *enc) {
    if (!enc)
        return;
    if (enc->vpp != VA_INVALID_ID)
        vaDestroyContext(enc->display, enc->vpp);
    if (enc->config != VA_INVALID_ID)
        vaDestroyConfig(enc->display, enc->config);
    avcodec_free_context(&enc->codec);
    av_frame_free(&enc->pixels);
    av_frame_free(&enc->surface);
    av_packet_free(&enc->packet);
    sws_freeContext(enc->scale);
    av_free(enc);
}

static void set_rate(AVCodecContext *ctx, int kbps) {
    ctx->bit_rate = kbps * 1000;
    ctx->rc_max_rate = ctx->bit_rate;
    ctx->rc_buffer_size = ctx->bit_rate / 4;
}

static int init_vaapi(AVCodecContext *ctx, const char *device) {
    int err = av_hwdevice_ctx_create(&ctx->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, device, NULL, 0);
    if (err < 0)
        return err;
    ctx->hw_frames_ctx = av_hwframe_ctx_alloc(ctx->hw_device_ctx);
    if (!ctx->hw_frames_ctx)
        return AVERROR(ENOMEM);
    AVHWFramesContext *frames = (AVHWFramesContext *)ctx->hw_frames_ctx->data;
    frames->format = AV_PIX_FMT_VAAPI;
    frames->sw_format = AV_PIX_FMT_NV12;
    frames->width = ctx->width;
    frames->height = ctx->height;
    frames->initial_pool_size = 4;
    return av_hwframe_ctx_init(ctx->hw_frames_ctx);
}

Encoder *wb_avc_open(const char *name, const char *device, int width, int height, int kbps, int fps) {
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec)
        return NULL;
    Encoder *enc = av_mallocz(sizeof(*enc));
    if (!enc)
        return NULL;
    enc->config = enc->vpp = VA_INVALID_ID;
    enc->desktop = (VARectangle){0, 0, width, height};
    AVCodecContext *ctx = enc->codec = avcodec_alloc_context3(codec);
    enc->packet = av_packet_alloc();
    if (!ctx || !enc->packet)
        goto fail;

    ctx->width = FFALIGN(width, 16);
    ctx->height = FFALIGN(height, 16);
    ctx->time_base = (AVRational){1, fps};
    ctx->framerate = (AVRational){fps, 1};
    ctx->gop_size = 2 * fps;
    ctx->max_b_frames = 0;
    ctx->flags |= AV_CODEC_FLAG_LOW_DELAY;
    set_rate(ctx, kbps);
    if (!strcmp(name, "h264_vaapi")) {
        ctx->pix_fmt = AV_PIX_FMT_VAAPI;
        enc->surface = av_frame_alloc();
        if (!enc->surface || init_vaapi(ctx, device) < 0 ||
            av_opt_set_int(ctx->priv_data, "async_depth", 1, 0) < 0)
            goto fail;
        AVHWDeviceContext *hw = (AVHWDeviceContext *)ctx->hw_device_ctx->data;
        enc->display = ((AVVAAPIDeviceContext *)hw->hwctx)->display;
    } else if (!strcmp(name, "h264_nvenc")) {
        ctx->pix_fmt = AV_PIX_FMT_NV12;
        if (av_opt_set(ctx->priv_data, "gpu", device, 0) < 0 ||
            av_opt_set(ctx->priv_data, "preset", "p1", 0) < 0 ||
            av_opt_set(ctx->priv_data, "tune", "ull", 0) < 0 ||
            av_opt_set_int(ctx->priv_data, "rc-lookahead", 0, 0) < 0 ||
            av_opt_set_int(ctx->priv_data, "zerolatency", 1, 0) < 0 ||
            av_opt_set_int(ctx->priv_data, "delay", 0, 0) < 0)
            goto fail;
    } else {
        ctx->pix_fmt = AV_PIX_FMT_YUV420P;
        ctx->thread_count = FFMIN(av_cpu_count(), 4);
        if (av_opt_set(ctx->priv_data, "preset", "ultrafast", 0) < 0 ||
            av_opt_set(ctx->priv_data, "tune", "zerolatency", 0) < 0 ||
            av_opt_set_int(ctx->priv_data, "mb_info", 1, 0) < 0)
            goto fail;
    }
    if (avcodec_open2(ctx, codec, NULL) < 0)
        goto fail;
    return enc;

fail:
    wb_avc_close(enc);
    return NULL;
}

static int encode(Encoder *enc, AVFrame *frame, int kbps, const uint8_t **output) {
    AVCodecContext *ctx = enc->codec;
    if (!enc->display) {
        set_rate(ctx, kbps);
    } else if (kbps * 1000 < ctx->bit_rate) {
        // VAAPI caches rate control at open. Ask capable drivers for a
        // per-frame QP offset; the sender also paces actual bytes for all drivers.
        AVFrameSideData *sd = av_frame_new_side_data(frame, AV_FRAME_DATA_REGIONS_OF_INTEREST,
                                                    sizeof(AVRegionOfInterest));
        if (!sd)
            return AVERROR(ENOMEM);
        int delta = 0;
        for (int64_t rate = kbps * 1000; rate < ctx->bit_rate && delta < 18; rate *= 2)
            delta += FFMIN(6, 6 * (ctx->bit_rate - rate) / rate);
        *(AVRegionOfInterest *)sd->data = (AVRegionOfInterest){
            .self_size = sizeof(AVRegionOfInterest),
            .right = ctx->width,
            .bottom = ctx->height,
            .qoffset = {delta, 51},
        };
    }
    frame->pts = enc->pts++;
    int err = avcodec_send_frame(ctx, frame);
    if (err < 0)
        return err;
    err = avcodec_receive_packet(ctx, enc->packet);
    if (err < 0)
        return err;
    *output = enc->packet->data;
    return enc->packet->size;
}

int wb_avc_encode_dma(Encoder *enc, int fd, uint32_t size, uint32_t stride, int kbps,
                      const uint8_t **output) {
    VADisplay display = enc->display;
    AVCodecContext *ctx = enc->codec;
    if (!display)
        return AVERROR(ENOSYS);
    if (enc->vpp == VA_INVALID_ID &&
        (vaCreateConfig(display, VAProfileNone, VAEntrypointVideoProc, NULL, 0,
                        &enc->config) != VA_STATUS_SUCCESS ||
         vaCreateContext(display, enc->config, ctx->width, ctx->height, VA_PROGRESSIVE,
                         NULL, 0, &enc->vpp) != VA_STATUS_SUCCESS))
        return AVERROR(ENOSYS);
    av_frame_unref(enc->surface);
    int err = av_hwframe_get_buffer(ctx->hw_frames_ctx, enc->surface, 0);
    if (err < 0)
        return err;
    VASurfaceID target = (VASurfaceID)(uintptr_t)enc->surface->data[3];
    VADRMPRIMESurfaceDescriptor desc = {
        .fourcc = VA_FOURCC_BGRX,
        .width = enc->desktop.width,
        .height = enc->desktop.height,
        .num_objects = 1,
        .objects = {{.fd = fd, .size = size, .drm_format_modifier = DRM_FORMAT_MOD_LINEAR}},
        .num_layers = 1,
        .layers = {{.drm_format = DRM_FORMAT_XRGB8888, .num_planes = 1, .pitch = {stride}}},
    };
    VASurfaceAttrib attrs[] = {
        {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
        {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
         {VAGenericValueTypePointer, {.p = &desc}}},
    };
    VASurfaceID source;
    if (vaCreateSurfaces(display, VA_RT_FORMAT_RGB32, desc.width, desc.height,
                         &source, 1, attrs, 2) != VA_STATUS_SUCCESS)
        return AVERROR(ENOSYS);
    VAProcPipelineParameterBuffer pipeline = {
        .surface = source,
        .output_region = &enc->desktop,
        .output_background_color = 0xff000000,
    };
    VABufferID params;
    err = AVERROR(EIO);
    if (vaCreateBuffer(display, enc->vpp, VAProcPipelineParameterBufferType,
                       sizeof(pipeline), 1, &pipeline, &params) == VA_STATUS_SUCCESS) {
        if (vaBeginPicture(display, enc->vpp, target) == VA_STATUS_SUCCESS) {
            VAStatus status = vaRenderPicture(display, enc->vpp, &params, 1);
            if (vaEndPicture(display, enc->vpp) == VA_STATUS_SUCCESS &&
                status == VA_STATUS_SUCCESS &&
                vaSyncSurface2(display, target, 1000000000) == VA_STATUS_SUCCESS)
                err = 0;
        }
        vaDestroyBuffer(display, params);
    }
    vaDestroySurfaces(display, &source, 1);
    return err < 0 ? err : encode(enc, enc->surface, kbps, output);
}

int wb_avc_encode(Encoder *enc, const uint8_t *bgr, int stride, int kbps,
                  int x, int y, int width, int height, const uint8_t **output) {
    AVCodecContext *ctx = enc->codec;
    AVFrame *frame = enc->pixels;
    int err;
    if (!frame) {
        frame = enc->pixels = av_frame_alloc();
        if (!frame)
            return AVERROR(ENOMEM);
        frame->format = enc->surface ? AV_PIX_FMT_NV12 : ctx->pix_fmt;
        frame->width = ctx->width;
        frame->height = ctx->height;
        err = av_frame_get_buffer(frame, 0);
        if (err < 0)
            return err;
        const ptrdiff_t pitch[] = {frame->linesize[0], frame->linesize[1], frame->linesize[2], 0};
        err = av_image_fill_black(frame->data, pitch, frame->format, AVCOL_RANGE_MPEG,
                                  frame->width, frame->height);
    } else {
        av_frame_remove_side_data(frame, AV_FRAME_DATA_VIDEO_HINT);
        err = av_frame_make_writable(frame);
    }
    if (err < 0)
        return err;
    enc->scale = sws_getCachedContext(enc->scale, width, height, AV_PIX_FMT_BGRA,
                                      width, height, frame->format, SWS_BILINEAR,
                                      NULL, NULL, NULL);
    if (!enc->scale)
        return AVERROR(ENOMEM);
    const uint8_t *src[] = {bgr + y * stride + x * 4, NULL, NULL, NULL};
    const int pitches[] = {stride, 0, 0, 0};
    uint8_t *dst[] = {
        frame->data[0] + y * frame->linesize[0] + x,
        frame->data[1] + (y / 2) * frame->linesize[1] + (frame->format == AV_PIX_FMT_NV12 ? x : x / 2),
        frame->data[2] ? frame->data[2] + (y / 2) * frame->linesize[2] + x / 2 : NULL,
        NULL
    };
    if (sws_scale(enc->scale, src, pitches, 0, height, dst, frame->linesize) != height)
        return AVERROR(EIO);
    if (enc->surface) {
        av_frame_unref(enc->surface);
        err = av_hwframe_get_buffer(ctx->hw_frames_ctx, enc->surface, 0);
        if (err < 0)
            return err;
        err = av_hwframe_transfer_data(enc->surface, frame, 0);
        if (err < 0)
            return err;
        frame = enc->surface;
    } else if (frame->format == AV_PIX_FMT_YUV420P && enc->pts) {
        AVVideoHint *hint = av_video_hint_create_side_data(frame, 1);
        if (!hint)
            return AVERROR(ENOMEM);
        hint->type = AV_VIDEO_HINT_TYPE_CHANGED;
        *av_video_hint_rects(hint) = (AVVideoRect){x, y, width, height};
    }
    return encode(enc, frame, kbps, output);
}
