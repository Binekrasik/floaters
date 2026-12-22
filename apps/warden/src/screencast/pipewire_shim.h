#ifndef FLOATERS_WARDEN_PIPEWIRE_SHIM_H
#define FLOATERS_WARDEN_PIPEWIRE_SHIM_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

struct fw_pw_stream;

struct fw_pw_dmabuf_format {
    uint32_t drm_fourcc;
    const uint64_t *modifiers;
    uint32_t modifier_count;
};

struct fw_pw_cursor_meta {
    bool valid;
    bool visible;
    int32_t x;
    int32_t y;
    int32_t hot_x;
    int32_t hot_y;
    bool has_bitmap;
    uint32_t bitmap_width;
    uint32_t bitmap_height;
    const uint8_t *bitmap_bgra;
    uint32_t bitmap_len;
};

struct fw_pw_callbacks {
    void (*on_node_ready)(void *userdata, uint32_t node_id, uint64_t object_serial);
    void (*on_streaming)(void *userdata, bool streaming);
    void (*on_format_changed)(
        void *userdata,
        bool is_dmabuf,
        uint32_t width,
        uint32_t height,
        uint32_t fps_num,
        uint32_t fps_den
    );
    void (*on_buffer_added)(
        void *userdata,
        uint64_t buf_id,
        bool is_dmabuf,
        int fd,
        uint32_t width,
        uint32_t height,
        uint32_t stride,
        uint32_t offset,
        uint32_t drm_fourcc,
        uint64_t modifier
    );
    void (*on_buffer_removed)(void *userdata, uint64_t buf_id);
    void (*on_process)(void *userdata);
    void (*on_error)(void *userdata);
};

void fw_pw_global_init(void);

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
);

void fw_pw_stream_update_size(
    struct fw_pw_stream *s,
    uint32_t width,
    uint32_t height,
    uint64_t drm_device,
    const struct fw_pw_dmabuf_format *dmabuf_formats,
    uint32_t dmabuf_format_count
);

uint64_t fw_pw_stream_dequeue(struct fw_pw_stream *s);

int fw_pw_stream_queue(
    struct fw_pw_stream *s,
    uint64_t buf_id,
    int64_t pts_ns,
    int32_t damage_x,
    int32_t damage_y,
    uint32_t damage_w,
    uint32_t damage_h,
    const struct fw_pw_cursor_meta *cursor
);

int fw_pw_stream_return(struct fw_pw_stream *s, uint64_t buf_id);

void fw_pw_stream_destroy(struct fw_pw_stream *s);

#ifdef __cplusplus
}
#endif

#endif
