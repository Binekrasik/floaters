#define _GNU_SOURCE
#include "pipewire_shim.h"

#include <drm_fourcc.h>
#include <errno.h>
#include <fcntl.h>
#include <gbm.h>
#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>
#include <spa/utils/result.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/types.h>
#include <unistd.h>
#include <xf86drm.h>

#define MAX_TRACKED_BUFFERS 16
#define MAX_DMABUF_FORMATS 8
#define MAX_MODIFIERS_PER_FMT 32
#define MAX_CURSOR_DIM 128
#define MAX_CURSOR_BYTES (MAX_CURSOR_DIM * MAX_CURSOR_DIM * 4)

struct fw_saved_format {
    uint32_t drm_fourcc;
    uint32_t spa_format;
    uint64_t modifiers[MAX_MODIFIERS_PER_FMT];
    uint32_t modifier_count;
};

struct fw_buf_slot {
    uint64_t id;
    struct pw_buffer *pw_buf;
    int fd;
    struct gbm_bo *bo;
    uint32_t stride;
    uint32_t size;
    bool in_use;
};

struct fw_pw_stream {
    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct spa_hook core_listener;
    struct pw_stream *stream;
    struct spa_hook stream_listener;

    struct fw_pw_callbacks callbacks;
    void *userdata;

    uint32_t width;
    uint32_t height;
    uint32_t fps_num;
    uint32_t fps_den;
    bool enable_cursor_meta;
    bool node_reported;
    bool streaming;
    uint64_t seq;

    int drm_fd;
    struct gbm_device *gbm;
    uint64_t drm_device;
    struct fw_saved_format dmabuf_formats[MAX_DMABUF_FORMATS];
    uint32_t dmabuf_format_count;

    /* Negotiated stream format */
    struct spa_video_info_raw video_info;
    uint32_t negotiated_fourcc;
    uint64_t negotiated_modifier;
    bool negotiated_dmabuf;

    uint64_t next_buf_id;
    struct fw_buf_slot slots[MAX_TRACKED_BUFFERS];
};

static uint32_t drm_fourcc_to_spa(uint32_t fourcc) {
    switch (fourcc) {
    case DRM_FORMAT_XRGB8888:
        return SPA_VIDEO_FORMAT_BGRx;
    case DRM_FORMAT_ARGB8888:
        return SPA_VIDEO_FORMAT_BGRA;
    case DRM_FORMAT_XBGR8888:
        return SPA_VIDEO_FORMAT_RGBx;
    case DRM_FORMAT_ABGR8888:
        return SPA_VIDEO_FORMAT_RGBA;
    default:
        return SPA_VIDEO_FORMAT_UNKNOWN;
    }
}

static uint32_t spa_to_drm_fourcc(uint32_t spa_format) {
    switch (spa_format) {
    case SPA_VIDEO_FORMAT_BGRx:
        return DRM_FORMAT_XRGB8888;
    case SPA_VIDEO_FORMAT_BGRA:
        return DRM_FORMAT_ARGB8888;
    case SPA_VIDEO_FORMAT_RGBx:
        return DRM_FORMAT_XBGR8888;
    case SPA_VIDEO_FORMAT_RGBA:
        return DRM_FORMAT_ABGR8888;
    default:
        return 0;
    }
}

static void close_gbm(struct fw_pw_stream *s) {
    if (s->gbm) {
        gbm_device_destroy(s->gbm);
        s->gbm = NULL;
    }
    if (s->drm_fd >= 0) {
        close(s->drm_fd);
        s->drm_fd = -1;
    }
}

static void open_gbm_for_device(struct fw_pw_stream *s, uint64_t drm_dev) {
    if (drm_dev == 0) {
        close_gbm(s);
        s->drm_device = 0;
        return;
    }
    if (s->gbm && s->drm_device == drm_dev) {
        return;
    }
    close_gbm(s);
    s->drm_device = drm_dev;
    drmDevicePtr device = NULL;
    if (drmGetDeviceFromDevId((dev_t)drm_dev, 0, &device) != 0 || !device) {
        return;
    }
    const char *path = NULL;
    if ((device->available_nodes & (1 << DRM_NODE_RENDER)) && device->nodes[DRM_NODE_RENDER]) {
        path = device->nodes[DRM_NODE_RENDER];
    } else if ((device->available_nodes & (1 << DRM_NODE_PRIMARY)) && device->nodes[DRM_NODE_PRIMARY]) {
        path = device->nodes[DRM_NODE_PRIMARY];
    }
    if (path) {
        int fd = open(path, O_RDWR | O_CLOEXEC);
        if (fd >= 0) {
            struct gbm_device *gbm = gbm_create_device(fd);
            if (gbm) {
                s->drm_fd = fd;
                s->gbm = gbm;
            } else {
                close(fd);
            }
        }
    }
    drmFreeDevice(&device);
}

static void save_dmabuf_formats(
    struct fw_pw_stream *s,
    uint64_t drm_device,
    const struct fw_pw_dmabuf_format *formats,
    uint32_t count
) {
    open_gbm_for_device(s, drm_device);
    s->dmabuf_format_count = 0;
    if (!s->gbm || !formats) {
        return;
    }
    for (uint32_t i = 0; i < count && s->dmabuf_format_count < MAX_DMABUF_FORMATS; i++) {
        uint32_t spa_fmt = drm_fourcc_to_spa(formats[i].drm_fourcc);
        if (spa_fmt == SPA_VIDEO_FORMAT_UNKNOWN || formats[i].modifier_count == 0) {
            continue;
        }
        struct fw_saved_format *dst = &s->dmabuf_formats[s->dmabuf_format_count++];
        dst->drm_fourcc = formats[i].drm_fourcc;
        dst->spa_format = spa_fmt;
        dst->modifier_count = 0;
        for (uint32_t m = 0; m < formats[i].modifier_count && dst->modifier_count < MAX_MODIFIERS_PER_FMT; m++) {
            uint64_t mod = formats[i].modifiers[m];
            if (mod == DRM_FORMAT_MOD_INVALID) {
                continue;
            }
            dst->modifiers[dst->modifier_count++] = mod;
        }
        if (dst->modifier_count == 0) {
            s->dmabuf_format_count--;
        }
    }
}

static const struct spa_pod *build_format_pod(
    struct spa_pod_builder *b,
    uint32_t width,
    uint32_t height,
    uint32_t fps_num,
    uint32_t fps_den,
    uint32_t spa_format,
    const uint64_t *modifiers,
    uint32_t modifier_count,
    bool fixated
) {
    struct spa_pod_frame obj;
    spa_pod_builder_push_object(b, &obj, SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat);
    spa_pod_builder_add(
        b,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        0
    );
    if (spa_format != SPA_VIDEO_FORMAT_UNKNOWN) {
        spa_pod_builder_add(b, SPA_FORMAT_VIDEO_format, SPA_POD_Id(spa_format), 0);
    } else {
        spa_pod_builder_add(
            b,
            SPA_FORMAT_VIDEO_format,
            SPA_POD_CHOICE_ENUM_Id(
                5,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRx,
                SPA_VIDEO_FORMAT_BGRA,
                SPA_VIDEO_FORMAT_RGBx,
                SPA_VIDEO_FORMAT_RGBA
            ),
            0
        );
    }
    if (modifiers && modifier_count > 0) {
        if (fixated) {
            spa_pod_builder_prop(b, SPA_FORMAT_VIDEO_modifier, SPA_POD_PROP_FLAG_MANDATORY);
            spa_pod_builder_long(b, (int64_t)modifiers[0]);
        } else {
            struct spa_pod_frame choice;
            spa_pod_builder_prop(
                b,
                SPA_FORMAT_VIDEO_modifier,
                SPA_POD_PROP_FLAG_MANDATORY | SPA_POD_PROP_FLAG_DONT_FIXATE
            );
            spa_pod_builder_push_choice(b, &choice, SPA_CHOICE_Enum, 0);
            spa_pod_builder_long(b, (int64_t)modifiers[0]);
            for (uint32_t i = 0; i < modifier_count; i++) {
                spa_pod_builder_long(b, (int64_t)modifiers[i]);
            }
            spa_pod_builder_pop(b, &choice);
        }
    }
    struct spa_rectangle size = SPA_RECTANGLE(width, height);
    struct spa_fraction def_fps = SPA_FRACTION(0, 1);
    struct spa_fraction min_fps = SPA_FRACTION(0, 1);
    uint32_t eff_num = fps_num > 0 ? fps_num : 60;
    uint32_t eff_den = fps_den > 0 ? fps_den : 1;
    struct spa_fraction max_fps = SPA_FRACTION(eff_num, eff_den);
    /* Default maxFramerate to min(monitor_hz, 60fps) so consumers that accept the default do not
     * hammer the compositor at 165-240Hz unless they explicitly negotiate a higher cap. */
    struct spa_fraction pref_max_fps =
        ((uint64_t)eff_num > (uint64_t)eff_den * 60u) ? SPA_FRACTION(60, 1) : max_fps;
    spa_pod_builder_add(
        b,
        SPA_FORMAT_VIDEO_size, SPA_POD_Rectangle(&size),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_Fraction(&def_fps),
        SPA_FORMAT_VIDEO_maxFramerate, SPA_POD_CHOICE_RANGE_Fraction(&pref_max_fps, &min_fps, &max_fps),
        0
    );
    return (const struct spa_pod *)spa_pod_builder_pop(b, &obj);
}

static uint32_t build_enum_format_params(
    struct fw_pw_stream *s,
    uint8_t *buf,
    size_t buf_size,
    const struct spa_pod **params,
    uint32_t max_params,
    bool has_fixated,
    uint32_t fixated_spa,
    uint64_t fixated_mod
) {
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, (uint32_t)buf_size);
    uint32_t n = 0;
    if (has_fixated && n < max_params) {
        params[n++] = build_format_pod(
            &b, s->width, s->height, s->fps_num, s->fps_den, fixated_spa, &fixated_mod, 1, true
        );
    } else if (s->gbm) {
        for (uint32_t i = 0; i < s->dmabuf_format_count && n + 1 < max_params; i++) {
            const struct fw_saved_format *f = &s->dmabuf_formats[i];
            params[n++] = build_format_pod(
                &b,
                s->width,
                s->height,
                s->fps_num,
                s->fps_den,
                f->spa_format,
                f->modifiers,
                f->modifier_count,
                false
            );
        }
    }
    if (n < max_params) {
        params[n++] = build_format_pod(
            &b,
            s->width,
            s->height,
            s->fps_num,
            s->fps_den,
            SPA_VIDEO_FORMAT_UNKNOWN,
            NULL,
            0,
            false
        );
    }
    return n;
}

static bool test_gbm_allocation(
    struct fw_pw_stream *s,
    uint32_t fourcc,
    const uint64_t *mods,
    uint32_t count,
    uint64_t *chosen_mod
) {
    if (!s->gbm || count == 0) {
        return false;
    }
    struct gbm_bo *bo = gbm_bo_create_with_modifiers2(
        s->gbm,
        s->width,
        s->height,
        fourcc,
        mods,
        count,
        GBM_BO_USE_RENDERING
    );
    if (!bo) {
        bo = gbm_bo_create_with_modifiers(s->gbm, s->width, s->height, fourcc, mods, count);
    }
    if (!bo) {
        return false;
    }
    if (gbm_bo_get_plane_count(bo) != 1) {
        gbm_bo_destroy(bo);
        return false;
    }
    *chosen_mod = gbm_bo_get_modifier(bo);
    gbm_bo_destroy(bo);
    return true;
}

static void on_stream_state_changed(
    void *data,
    enum pw_stream_state old,
    enum pw_stream_state state,
    const char *error
) {
    (void)old;
    (void)error;
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    if (!s->node_reported && (state == PW_STREAM_STATE_PAUSED || state == PW_STREAM_STATE_STREAMING)) {
        uint32_t node_id = pw_stream_get_node_id(s->stream);
        if (node_id != PW_ID_ANY) {
            uint64_t serial = 0;
            const struct pw_properties *props = pw_stream_get_properties(s->stream);
            if (props) {
                const char *val = pw_properties_get(props, PW_KEY_OBJECT_SERIAL);
                if (val) {
                    serial = strtoull(val, NULL, 10);
                }
            }
            s->node_reported = true;
            if (s->callbacks.on_node_ready) {
                s->callbacks.on_node_ready(s->userdata, node_id, serial);
            }
        }
    }
    bool now_streaming = (state == PW_STREAM_STATE_STREAMING);
    if (now_streaming != s->streaming) {
        s->streaming = now_streaming;
        if (s->callbacks.on_streaming) {
            s->callbacks.on_streaming(s->userdata, now_streaming);
        }
    }
    if (state == PW_STREAM_STATE_ERROR) {
        if (s->callbacks.on_error) {
            s->callbacks.on_error(s->userdata);
        }
    }
}

static void on_stream_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    if (!param || id != SPA_PARAM_Format) {
        return;
    }
    if (spa_format_video_raw_parse(param, &s->video_info) < 0) {
        return;
    }
    uint32_t fourcc = spa_to_drm_fourcc(s->video_info.format);
    if (fourcc == 0 || s->video_info.size.width == 0 || s->video_info.size.height == 0) {
        return;
    }

    const struct spa_pod_prop *mod_prop =
        spa_pod_find_prop(param, NULL, SPA_FORMAT_VIDEO_modifier);
    bool use_dmabuf = false;
    uint64_t chosen_mod = DRM_FORMAT_MOD_INVALID;

    if (mod_prop && s->gbm) {
        if (mod_prop->flags & SPA_POD_PROP_FLAG_DONT_FIXATE) {
            uint32_t n_vals = 0;
            uint32_t choice_type = 0;
            const struct spa_pod *vals = spa_pod_get_values(&mod_prop->value, &n_vals, &choice_type);
            if (vals && vals->type == SPA_TYPE_Long && n_vals > 0) {
                const int64_t *raw_mods = (const int64_t *)SPA_POD_BODY(vals);
                uint64_t candidates[MAX_MODIFIERS_PER_FMT];
                uint32_t cand_count = 0;
                uint32_t start = (choice_type == SPA_CHOICE_Enum && n_vals > 1) ? 1 : 0;
                for (uint32_t i = start; i < n_vals && cand_count < MAX_MODIFIERS_PER_FMT; i++) {
                    uint64_t mod = (uint64_t)raw_mods[i];
                    if (mod != DRM_FORMAT_MOD_INVALID) {
                        candidates[cand_count++] = mod;
                    }
                }
                if (test_gbm_allocation(s, fourcc, candidates, cand_count, &chosen_mod)) {
                    uint8_t pod_buf[4096];
                    const struct spa_pod *params[MAX_DMABUF_FORMATS + 2];
                    uint32_t n_params = build_enum_format_params(
                        s,
                        pod_buf,
                        sizeof(pod_buf),
                        params,
                        MAX_DMABUF_FORMATS + 2,
                        true,
                        s->video_info.format,
                        chosen_mod
                    );
                    pw_stream_update_params(s->stream, params, n_params);
                    return;
                }
            }
            /* DMA-BUF fixation failed; fall back to SHM-only format announcement */
            uint8_t pod_buf[1024];
            struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
            const struct spa_pod *params[1];
            params[0] = build_format_pod(
                &b, s->width, s->height, s->fps_num, s->fps_den, SPA_VIDEO_FORMAT_UNKNOWN, NULL, 0, false
            );
            pw_stream_update_params(s->stream, params, 1);
            return;
        }
        use_dmabuf = true;
        chosen_mod = s->video_info.modifier;
    }

    s->negotiated_fourcc = fourcc;
    s->negotiated_dmabuf = use_dmabuf;
    s->negotiated_modifier = chosen_mod;

    uint32_t neg_fps_num = 60;
    uint32_t neg_fps_den = 1;
    if (s->video_info.framerate.num > 0 && s->video_info.framerate.denom > 0) {
        neg_fps_num = s->video_info.framerate.num;
        neg_fps_den = s->video_info.framerate.denom;
    } else if (s->video_info.max_framerate.num > 0 && s->video_info.max_framerate.denom > 0) {
        neg_fps_num = s->video_info.max_framerate.num;
        neg_fps_den = s->video_info.max_framerate.denom;
    } else if (s->fps_num > 0 && s->fps_den > 0) {
        neg_fps_num = s->fps_num;
        neg_fps_den = s->fps_den;
    }
    if (s->callbacks.on_format_changed) {
        s->callbacks.on_format_changed(
            s->userdata,
            use_dmabuf,
            s->video_info.size.width,
            s->video_info.size.height,
            neg_fps_num,
            neg_fps_den
        );
    }

    uint32_t stride = s->video_info.size.width * 4;
    uint32_t size = stride * s->video_info.size.height;
    int32_t data_types = use_dmabuf ? (1 << SPA_DATA_DmaBuf) : (1 << SPA_DATA_MemFd);

    uint8_t pod_buf[2048];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[5];
    uint32_t n = 0;

    params[n++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_size, SPA_POD_Int((int32_t)size),
        SPA_PARAM_BUFFERS_stride, SPA_POD_Int((int32_t)stride),
        SPA_PARAM_BUFFERS_align, SPA_POD_Int(16),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int(data_types)
    );
    params[n++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Header),
        SPA_PARAM_META_size, SPA_POD_Int((int32_t)sizeof(struct spa_meta_header))
    );
    params[n++] = (const struct spa_pod *)spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
        SPA_PARAM_META_type, SPA_POD_Id(SPA_META_VideoDamage),
        SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(
            (int32_t)(sizeof(struct spa_meta_region) * 4),
            (int32_t)(sizeof(struct spa_meta_region) * 1),
            (int32_t)(sizeof(struct spa_meta_region) * 16)
        )
    );
    if (s->enable_cursor_meta) {
        int32_t cursor_meta_size =
            (int32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + MAX_CURSOR_BYTES);
        params[n++] = (const struct spa_pod *)spa_pod_builder_add_object(
            &b,
            SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
            SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
            SPA_PARAM_META_size, SPA_POD_Int(cursor_meta_size)
        );
    }
    pw_stream_update_params(s->stream, params, n);
}

static void on_stream_add_buffer(void *data, struct pw_buffer *buffer) {
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    struct spa_buffer *spa_buf = buffer->buffer;
    if (!spa_buf || spa_buf->n_datas < 1) {
        return;
    }
    struct spa_data *d = &spa_buf->datas[0];
    int slot_idx = -1;
    for (int i = 0; i < MAX_TRACKED_BUFFERS; i++) {
        if (!s->slots[i].in_use) {
            slot_idx = i;
            break;
        }
    }
    if (slot_idx < 0) {
        return;
    }

    uint32_t width = s->video_info.size.width;
    uint32_t height = s->video_info.size.height;
    uint32_t stride = width * 4;
    uint32_t offset = 0;
    uint32_t size = stride * height;
    int fd = -1;
    struct gbm_bo *bo = NULL;
    bool is_dmabuf = false;
    uint64_t modifier = DRM_FORMAT_MOD_INVALID;

    if (s->negotiated_dmabuf && s->gbm && (d->type & (1u << SPA_DATA_DmaBuf))) {
        bo = gbm_bo_create_with_modifiers2(
            s->gbm,
            width,
            height,
            s->negotiated_fourcc,
            &s->negotiated_modifier,
            1,
            GBM_BO_USE_RENDERING
        );
        if (!bo) {
            bo = gbm_bo_create_with_modifiers(
                s->gbm, width, height, s->negotiated_fourcc, &s->negotiated_modifier, 1
            );
        }
        if (bo && gbm_bo_get_plane_count(bo) != 1) {
            gbm_bo_destroy(bo);
            bo = NULL;
        }
        if (bo) {
            fd = gbm_bo_get_fd(bo);
            if (fd >= 0) {
                stride = gbm_bo_get_stride(bo);
                offset = gbm_bo_get_offset(bo, 0);
                modifier = gbm_bo_get_modifier(bo);
                size = stride * height;
                is_dmabuf = true;
                d->type = SPA_DATA_DmaBuf;
                d->flags = SPA_DATA_FLAG_READABLE;
                d->fd = fd;
                d->mapoffset = 0;
                d->maxsize = size;
                d->data = NULL;
            } else {
                gbm_bo_destroy(bo);
                bo = NULL;
            }
        }
    }

    if (!is_dmabuf) {
        fd = memfd_create("floaters-pw-frame", MFD_CLOEXEC);
        if (fd < 0) {
            return;
        }
        if (ftruncate(fd, (off_t)size) != 0) {
            close(fd);
            return;
        }
        d->type = SPA_DATA_MemFd;
        d->flags = SPA_DATA_FLAG_READWRITE;
        d->fd = fd;
        d->mapoffset = 0;
        d->maxsize = size;
        d->data = NULL;
    }

    if (d->chunk) {
        d->chunk->offset = offset;
        d->chunk->stride = (int32_t)stride;
        d->chunk->size = 0;
        d->chunk->flags = SPA_CHUNK_FLAG_NONE;
    }

    uint64_t id = ++s->next_buf_id;
    struct fw_buf_slot *slot = &s->slots[slot_idx];
    slot->id = id;
    slot->pw_buf = buffer;
    slot->fd = fd;
    slot->bo = bo;
    slot->stride = stride;
    slot->size = size;
    slot->in_use = true;
    buffer->user_data = slot;

    if (s->callbacks.on_buffer_added) {
        int dup_fd = fcntl(fd, F_DUPFD_CLOEXEC, 0);
        if (dup_fd >= 0) {
            s->callbacks.on_buffer_added(
                s->userdata,
                id,
                is_dmabuf,
                dup_fd,
                width,
                height,
                stride,
                offset,
                s->negotiated_fourcc,
                modifier
            );
        }
    }
}

static void on_stream_remove_buffer(void *data, struct pw_buffer *buffer) {
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    struct fw_buf_slot *slot = (struct fw_buf_slot *)buffer->user_data;
    if (!slot || !slot->in_use) {
        return;
    }
    uint64_t id = slot->id;
    if (s->callbacks.on_buffer_removed) {
        s->callbacks.on_buffer_removed(s->userdata, id);
    }
    if (slot->fd >= 0) {
        close(slot->fd);
        slot->fd = -1;
    }
    if (slot->bo) {
        gbm_bo_destroy(slot->bo);
        slot->bo = NULL;
    }
    slot->pw_buf = NULL;
    slot->in_use = false;
    buffer->user_data = NULL;
}

static void on_stream_process(void *data) {
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    if (s->callbacks.on_process) {
        s->callbacks.on_process(s->userdata);
    }
}

static void on_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)seq;
    (void)res;
    (void)message;
    struct fw_pw_stream *s = (struct fw_pw_stream *)data;
    if (id == PW_ID_CORE && s->callbacks.on_error) {
        s->callbacks.on_error(s->userdata);
    }
}

static const struct pw_core_events core_events = {
    PW_VERSION_CORE_EVENTS,
    .error = on_core_error,
};

static const struct pw_stream_events stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_stream_state_changed,
    .param_changed = on_stream_param_changed,
    .add_buffer = on_stream_add_buffer,
    .remove_buffer = on_stream_remove_buffer,
    .process = on_stream_process,
};

void fw_pw_global_init(void) {
    pw_init(NULL, NULL);
}

struct fw_pw_stream *fw_pw_stream_create(
    const char *name,
    uint32_t width,
    uint32_t height,
    uint32_t framerate_num,
    uint32_t framerate_den,
    bool enable_cursor_meta,
    uint64_t drm_device,
    const struct fw_pw_dmabuf_format *dmabuf_formats,
    uint32_t dmabuf_format_count,
    struct fw_pw_callbacks callbacks,
    void *userdata
) {
    struct fw_pw_stream *s = (struct fw_pw_stream *)calloc(1, sizeof(*s));
    if (!s) {
        return NULL;
    }
    s->drm_fd = -1;
    s->width = width > 0 ? width : 1;
    s->height = height > 0 ? height : 1;
    s->fps_num = framerate_num > 0 ? framerate_num : 60;
    s->fps_den = framerate_den > 0 ? framerate_den : 1;
    s->enable_cursor_meta = enable_cursor_meta;
    s->callbacks = callbacks;
    s->userdata = userdata;

    save_dmabuf_formats(s, drm_device, dmabuf_formats, dmabuf_format_count);

    s->loop = pw_thread_loop_new("floaters-pw", NULL);
    if (!s->loop) {
        close_gbm(s);
        free(s);
        return NULL;
    }
    s->context = pw_context_new(pw_thread_loop_get_loop(s->loop), NULL, 0);
    if (!s->context) {
        pw_thread_loop_destroy(s->loop);
        close_gbm(s);
        free(s);
        return NULL;
    }
    s->core = pw_context_connect(s->context, NULL, 0);
    if (!s->core) {
        pw_context_destroy(s->context);
        pw_thread_loop_destroy(s->loop);
        close_gbm(s);
        free(s);
        return NULL;
    }
    pw_core_add_listener(s->core, &s->core_listener, &core_events, s);

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL
    );
    s->stream = pw_stream_new(s->core, name ? name : "floaters-screencast", props);
    if (!s->stream) {
        spa_hook_remove(&s->core_listener);
        pw_core_disconnect(s->core);
        pw_context_destroy(s->context);
        pw_thread_loop_destroy(s->loop);
        close_gbm(s);
        free(s);
        return NULL;
    }
    pw_stream_add_listener(s->stream, &s->stream_listener, &stream_events, s);

    uint8_t pod_buf[4096];
    const struct spa_pod *params[MAX_DMABUF_FORMATS + 2];
    uint32_t n_params = build_enum_format_params(
        s, pod_buf, sizeof(pod_buf), params, MAX_DMABUF_FORMATS + 2, false, 0, 0
    );

    if (pw_stream_connect(
            s->stream,
            PW_DIRECTION_OUTPUT,
            PW_ID_ANY,
            (enum pw_stream_flags)(PW_STREAM_FLAG_DRIVER | PW_STREAM_FLAG_ALLOC_BUFFERS),
            params,
            n_params
        ) < 0) {
        spa_hook_remove(&s->stream_listener);
        pw_stream_destroy(s->stream);
        spa_hook_remove(&s->core_listener);
        pw_core_disconnect(s->core);
        pw_context_destroy(s->context);
        pw_thread_loop_destroy(s->loop);
        close_gbm(s);
        free(s);
        return NULL;
    }

    if (pw_thread_loop_start(s->loop) < 0) {
        spa_hook_remove(&s->stream_listener);
        pw_stream_destroy(s->stream);
        spa_hook_remove(&s->core_listener);
        pw_core_disconnect(s->core);
        pw_context_destroy(s->context);
        pw_thread_loop_destroy(s->loop);
        close_gbm(s);
        free(s);
        return NULL;
    }

    return s;
}

void fw_pw_stream_update_size(
    struct fw_pw_stream *s,
    uint32_t width,
    uint32_t height,
    uint64_t drm_device,
    const struct fw_pw_dmabuf_format *dmabuf_formats,
    uint32_t dmabuf_format_count
) {
    if (!s || width == 0 || height == 0) {
        return;
    }
    pw_thread_loop_lock(s->loop);
    s->width = width;
    s->height = height;
    save_dmabuf_formats(s, drm_device, dmabuf_formats, dmabuf_format_count);
    uint8_t pod_buf[4096];
    const struct spa_pod *params[MAX_DMABUF_FORMATS + 2];
    uint32_t n_params = build_enum_format_params(
        s, pod_buf, sizeof(pod_buf), params, MAX_DMABUF_FORMATS + 2, false, 0, 0
    );
    pw_stream_update_params(s->stream, params, n_params);
    pw_thread_loop_unlock(s->loop);
}

uint64_t fw_pw_stream_dequeue(struct fw_pw_stream *s) {
    if (!s) {
        return 0;
    }
    pw_thread_loop_lock(s->loop);
    uint64_t id = 0;
    if (s->streaming) {
        struct pw_buffer *buf = pw_stream_dequeue_buffer(s->stream);
        if (buf && buf->user_data) {
            struct fw_buf_slot *slot = (struct fw_buf_slot *)buf->user_data;
            id = slot->id;
        } else if (buf) {
            pw_stream_return_buffer(s->stream, buf);
        }
    }
    pw_thread_loop_unlock(s->loop);
    return id;
}

static struct fw_buf_slot *find_slot(struct fw_pw_stream *s, uint64_t buf_id) {
    for (int i = 0; i < MAX_TRACKED_BUFFERS; i++) {
        if (s->slots[i].in_use && s->slots[i].id == buf_id) {
            return &s->slots[i];
        }
    }
    return NULL;
}

int fw_pw_stream_queue(
    struct fw_pw_stream *s,
    uint64_t buf_id,
    int64_t pts_ns,
    int32_t damage_x,
    int32_t damage_y,
    uint32_t damage_w,
    uint32_t damage_h,
    const struct fw_pw_cursor_meta *cursor
) {
    if (!s || buf_id == 0) {
        return -EINVAL;
    }
    pw_thread_loop_lock(s->loop);
    struct fw_buf_slot *slot = find_slot(s, buf_id);
    if (!slot || !slot->pw_buf) {
        pw_thread_loop_unlock(s->loop);
        return -ENOENT;
    }
    struct pw_buffer *pw_buf = slot->pw_buf;
    struct spa_buffer *spa_buf = pw_buf->buffer;
    if (spa_buf->n_datas > 0 && spa_buf->datas[0].chunk) {
        spa_buf->datas[0].chunk->stride = (int32_t)slot->stride;
        spa_buf->datas[0].chunk->size = slot->size;
        spa_buf->datas[0].chunk->flags = SPA_CHUNK_FLAG_NONE;
    }

    struct spa_meta_header *hdr =
        (struct spa_meta_header *)spa_buffer_find_meta_data(spa_buf, SPA_META_Header, sizeof(*hdr));
    if (hdr) {
        hdr->pts = pts_ns;
        hdr->flags = 0;
        hdr->seq = s->seq++;
        hdr->dts_offset = 0;
    }

    struct spa_meta *dmg_meta = spa_buffer_find_meta(spa_buf, SPA_META_VideoDamage);
    if (dmg_meta && dmg_meta->size >= sizeof(struct spa_meta_region)) {
        struct spa_meta_region *r = (struct spa_meta_region *)dmg_meta->data;
        r->region.position.x = damage_x;
        r->region.position.y = damage_y;
        r->region.size.width = damage_w;
        r->region.size.height = damage_h;
        if (dmg_meta->size >= 2 * sizeof(struct spa_meta_region)) {
            r[1].region.size.width = 0;
            r[1].region.size.height = 0;
        }
    }

    if (cursor && cursor->valid) {
        struct spa_meta *cm = spa_buffer_find_meta(spa_buf, SPA_META_Cursor);
        if (cm && cm->size >= sizeof(struct spa_meta_cursor)) {
            struct spa_meta_cursor *mc = (struct spa_meta_cursor *)cm->data;
            mc->id = 1;
            mc->flags = 0;
            mc->position.x = cursor->x;
            mc->position.y = cursor->y;
            mc->hotspot.x = cursor->hot_x;
            mc->hotspot.y = cursor->hot_y;
            mc->bitmap_offset = 0;
            if (!cursor->visible) {
                /* Empty bitmap hides cursor per PipeWire SPA_META_Cursor convention */
                if (cm->size >= sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap)) {
                    mc->bitmap_offset = sizeof(struct spa_meta_cursor);
                    struct spa_meta_bitmap *bm =
                        (struct spa_meta_bitmap *)SPA_PTROFF(mc, mc->bitmap_offset, void);
                    bm->format = SPA_VIDEO_FORMAT_BGRA;
                    bm->size.width = 0;
                    bm->size.height = 0;
                    bm->stride = 0;
                    bm->offset = sizeof(struct spa_meta_bitmap);
                }
            } else if (cursor->has_bitmap && cursor->bitmap_bgra && cursor->bitmap_len > 0) {
                size_t needed =
                    sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + cursor->bitmap_len;
                if (cm->size >= needed) {
                    mc->bitmap_offset = sizeof(struct spa_meta_cursor);
                    struct spa_meta_bitmap *bm =
                        (struct spa_meta_bitmap *)SPA_PTROFF(mc, mc->bitmap_offset, void);
                    bm->format = SPA_VIDEO_FORMAT_BGRA;
                    bm->size.width = cursor->bitmap_width;
                    bm->size.height = cursor->bitmap_height;
                    bm->stride = (int32_t)(cursor->bitmap_width * 4);
                    bm->offset = sizeof(struct spa_meta_bitmap);
                    void *dst = SPA_PTROFF(bm, bm->offset, void);
                    memcpy(dst, cursor->bitmap_bgra, cursor->bitmap_len);
                }
            }
        }
    }

    int res = pw_stream_queue_buffer(s->stream, pw_buf);
    pw_thread_loop_unlock(s->loop);
    return res;
}

int fw_pw_stream_return(struct fw_pw_stream *s, uint64_t buf_id) {
    if (!s || buf_id == 0) {
        return -EINVAL;
    }
    pw_thread_loop_lock(s->loop);
    struct fw_buf_slot *slot = find_slot(s, buf_id);
    int res = -ENOENT;
    if (slot && slot->pw_buf) {
        res = pw_stream_return_buffer(s->stream, slot->pw_buf);
    }
    pw_thread_loop_unlock(s->loop);
    return res;
}

void fw_pw_stream_destroy(struct fw_pw_stream *s) {
    if (!s) {
        return;
    }
    pw_thread_loop_stop(s->loop);
    if (s->stream) {
        spa_hook_remove(&s->stream_listener);
        pw_stream_destroy(s->stream);
        s->stream = NULL;
    }
    if (s->core) {
        spa_hook_remove(&s->core_listener);
        pw_core_disconnect(s->core);
        s->core = NULL;
    }
    if (s->context) {
        pw_context_destroy(s->context);
        s->context = NULL;
    }
    pw_thread_loop_destroy(s->loop);
    close_gbm(s);
    free(s);
}
