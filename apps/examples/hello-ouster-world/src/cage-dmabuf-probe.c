#include <dlfcn.h>
#include <drm_fourcc.h>
#include <gst/app/gstappsink.h>
#include <gst/app/gstappsrc.h>
#include <limits.h>
#include <nvbufsurface.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <wayland-client.h>

#include "ext-image-capture-source-v1.h"
#include "ext-image-copy-capture-v1.h"
#include "linux-dmabuf-v1.h"

struct probe {
  struct wl_output *output;
  struct zwp_linux_dmabuf_v1 *dmabuf;
  struct ext_output_image_capture_source_manager_v1 *source_manager;
  struct ext_image_copy_capture_manager_v1 *capture_manager;
  uint32_t width, height, transform;
  bool xrgb_linear, abgr_linear, done, failed;
  struct wl_buffer *buffer;
};

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
  struct probe *p = data;
  if (!strcmp(interface, wl_output_interface.name) && !p->output)
    p->output = wl_registry_bind(registry, name, &wl_output_interface, 1);
  if (!strcmp(interface, zwp_linux_dmabuf_v1_interface.name) && version >= 4)
    p->dmabuf =
        wl_registry_bind(registry, name, &zwp_linux_dmabuf_v1_interface, 4);
  if (!strcmp(interface, ext_output_image_capture_source_manager_v1_interface.name))
    p->source_manager = wl_registry_bind(
        registry, name, &ext_output_image_capture_source_manager_v1_interface, 1);
  if (!strcmp(interface, ext_image_copy_capture_manager_v1_interface.name))
    p->capture_manager = wl_registry_bind(
        registry, name, &ext_image_copy_capture_manager_v1_interface, 1);
}

static void global_remove(void *data, struct wl_registry *registry,
                          uint32_t name) {}

static const struct wl_registry_listener registry_events = {
    .global = global, .global_remove = global_remove,
};

static void size(void *data, struct ext_image_copy_capture_session_v1 *session,
                 uint32_t width, uint32_t height) {
  struct probe *p = data;
  p->width = width;
  p->height = height;
}

static void shm_format(void *data,
                       struct ext_image_copy_capture_session_v1 *session,
                       uint32_t format) {}

static void dmabuf_device(void *data,
                          struct ext_image_copy_capture_session_v1 *session,
                          struct wl_array *device) {}

static void dmabuf_format(void *data,
                          struct ext_image_copy_capture_session_v1 *session,
                          uint32_t format, struct wl_array *modifiers) {
  struct probe *p = data;
  const uint64_t *modifier;
  wl_array_for_each(modifier, modifiers) {
    if (*modifier == DRM_FORMAT_MOD_LINEAR) {
      p->xrgb_linear |= format == DRM_FORMAT_XRGB8888;
      p->abgr_linear |= format == DRM_FORMAT_ABGR8888;
    }
  }
}

static void done(void *data, struct ext_image_copy_capture_session_v1 *session) {
  ((struct probe *)data)->done = true;
}

static void stopped(void *data,
                    struct ext_image_copy_capture_session_v1 *session) {
  ((struct probe *)data)->failed = true;
}

static const struct ext_image_copy_capture_session_v1_listener session_events =
    {.buffer_size = size,
     .shm_format = shm_format,
     .dmabuf_device = dmabuf_device,
     .dmabuf_format = dmabuf_format,
     .done = done,
     .stopped = stopped};

static void created(void *data, struct zwp_linux_buffer_params_v1 *params,
                    struct wl_buffer *buffer) {
  ((struct probe *)data)->buffer = buffer;
}

static void rejected(void *data, struct zwp_linux_buffer_params_v1 *params) {
  ((struct probe *)data)->failed = true;
}

static const struct zwp_linux_buffer_params_v1_listener import_events = {
    .created = created, .failed = rejected,
};

static void transform(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                      uint32_t value) {
  ((struct probe *)data)->transform = value;
}

static void damage(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                   int32_t x, int32_t y, int32_t width, int32_t height) {}

static void presentation_time(void *data,
                              struct ext_image_copy_capture_frame_v1 *frame,
                              uint32_t sec_hi, uint32_t sec_lo, uint32_t ns) {}

static void ready(void *data, struct ext_image_copy_capture_frame_v1 *frame) {
  ((struct probe *)data)->done = true;
}

static void failed(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                   uint32_t reason) {
  fprintf(stderr, "Cage capture failed with reason %u\n", reason);
  ((struct probe *)data)->failed = true;
}

static const struct ext_image_copy_capture_frame_v1_listener frame_events = {
    .transform = transform,
    .damage = damage,
    .presentation_time = presentation_time,
    .ready = ready,
    .failed = failed,
};

static bool capture(struct wl_display *display, struct probe *p,
                    struct ext_image_copy_capture_session_v1 *session,
                    NvBufSurface *surface, uint32_t fourcc) {
  NvBufSurfaceParams *params = &surface->surfaceList[0];
  if (params->planeParams.num_planes != 1 || params->bufferDesc > INT_MAX)
    return false;
  struct zwp_linux_buffer_params_v1 *import =
      zwp_linux_dmabuf_v1_create_params(p->dmabuf);
  zwp_linux_buffer_params_v1_add_listener(import, &import_events, p);
  zwp_linux_buffer_params_v1_add(import, (int)params->bufferDesc, 0,
                                  params->planeParams.offset[0],
                                  params->planeParams.pitch[0], 0,
                                  DRM_FORMAT_MOD_LINEAR);
  zwp_linux_buffer_params_v1_create(import, p->width, p->height, fourcc, 0);
  while (!p->buffer && !p->failed && wl_display_dispatch(display) >= 0) {
  }
  zwp_linux_buffer_params_v1_destroy(import);
  if (!p->buffer || p->failed)
    return false;

  struct ext_image_copy_capture_frame_v1 *frame =
      ext_image_copy_capture_session_v1_create_frame(session);
  p->done = false;
  ext_image_copy_capture_frame_v1_add_listener(frame, &frame_events, p);
  ext_image_copy_capture_frame_v1_attach_buffer(frame, p->buffer);
  ext_image_copy_capture_frame_v1_damage_buffer(frame, 0, 0, p->width, p->height);
  ext_image_copy_capture_frame_v1_capture(frame);
  while (!p->done && !p->failed && wl_display_dispatch(display) >= 0) {
  }
  ext_image_copy_capture_frame_v1_destroy(frame);
  wl_buffer_destroy(p->buffer);
  return p->done && !p->failed && p->transform == WL_OUTPUT_TRANSFORM_NORMAL;
}

static bool encode(GstElement *pipeline, NvBufSurface *surface,
                   const struct probe *p, const char *format) {
  GstAppSrc *input = GST_APP_SRC(gst_bin_get_by_name(GST_BIN(pipeline), "input"));
  GstAppSink *output = GST_APP_SINK(gst_bin_get_by_name(GST_BIN(pipeline), "output"));
  GstCaps *caps = gst_caps_new_simple("video/x-raw", "format", G_TYPE_STRING,
                                     format, "width", G_TYPE_INT, (int)p->width,
                                     "height", G_TYPE_INT, (int)p->height,
                                     "framerate", GST_TYPE_FRACTION, 1, 1, NULL);
  gst_caps_set_features(caps, 0, gst_caps_features_new_single("memory:NVMM"));
  gst_app_src_set_caps(input, caps);
  gst_caps_unref(caps);
  bool valid = false;
  if (gst_element_set_state(pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE) {
    // NVMM carries the vendor surface descriptor, not a mapped pixel array.
    surface->numFilled = 1;
    GstBuffer *buffer = gst_buffer_new_wrapped_full(
        GST_MEMORY_FLAG_READONLY, surface, sizeof(*surface), 0, sizeof(*surface),
        NULL, NULL);
    if (gst_app_src_push_buffer(input, buffer) == GST_FLOW_OK) {
      GstSample *sample = gst_app_sink_try_pull_sample(output, 2 * GST_SECOND);
      if (sample) {
        GstBuffer *jpeg = gst_sample_get_buffer(sample);
        guint8 head[2], tail[2];
        gsize bytes = jpeg ? gst_buffer_get_size(jpeg) : 0;
        valid = bytes >= 4 && gst_buffer_extract(jpeg, 0, head, 2) == 2 &&
                gst_buffer_extract(jpeg, bytes - 2, tail, 2) == 2 &&
                head[0] == 0xff && head[1] == 0xd8 &&
                tail[0] == 0xff && tail[1] == 0xd9;
        if (valid)
          fprintf(stderr, "Cage DMA-BUF produced a %zu-byte JPEG (%s)\n",
                  (size_t)bytes, format);
        gst_sample_unref(sample);
      }
    }
  }
  gst_element_set_state(pipeline, GST_STATE_NULL);
  gst_object_unref(input);
  gst_object_unref(output);
  return valid;
}

int main(int argc, char **argv) {
  if (argc != 2) {
    fprintf(stderr, "Usage: %s /path/to/wayland-socket\n", argv[0]);
    return 1;
  }
  // One failed probe must not delay the existing capture path indefinitely.
  alarm(5);
  struct probe p = {0};
  struct wl_display *display = wl_display_connect(argv[1]);
  if (!display) {
    fprintf(stderr, "Could not connect to the Cage Wayland socket\n");
    return 1;
  }
  struct wl_registry *registry = wl_display_get_registry(display);
  wl_registry_add_listener(registry, &registry_events, &p);
  if (wl_display_roundtrip(display) < 0 || !p.output || !p.dmabuf ||
      !p.source_manager || !p.capture_manager) {
    fprintf(stderr, "Cage DMA-BUF capture protocols unavailable\n");
    return 1;
  }
  struct ext_image_capture_source_v1 *source =
      ext_output_image_capture_source_manager_v1_create_source(p.source_manager,
                                                               p.output);
  struct ext_image_copy_capture_session_v1 *session =
      ext_image_copy_capture_manager_v1_create_session(p.capture_manager, source, 0);
  ext_image_copy_capture_session_v1_add_listener(session, &session_events, &p);
  while (!p.done && !p.failed && wl_display_dispatch(display) >= 0) {
  }
  if (!p.done || p.failed || (!p.xrgb_linear && !p.abgr_linear) ||
      !p.width || !p.height || p.width > INT_MAX || p.height > INT_MAX) {
    fprintf(stderr, "Cage did not offer a supported linear DMA-BUF format\n");
    return 1;
  }

  gst_init(NULL, NULL);
  GError *error = NULL;
  GstElement *pipeline = gst_parse_launch(
      "appsrc name=input format=time ! nvvidconv compute-hw=VIC ! "
      "video/x-raw(memory:NVMM),format=NV12,colorimetry=1:4:0:0 ! "
      "nvjpegenc ! appsink name=output sync=false", &error);
  if (error || !pipeline) {
    fprintf(stderr, "Could not build the NVIDIA JPEG pipeline: %s\n",
            error ? error->message : "unknown error");
    return 1;
  }

  void *nv = dlopen("libnvbufsurface.so.1.0.0", RTLD_NOW | RTLD_LOCAL);
  int (*allocate)(NvBufSurface **, uint32_t, NvBufSurfaceCreateParams *) =
      nv ? dlsym(nv, "NvBufSurfaceCreate") : NULL;
  int (*destroy)(NvBufSurface *) = nv ? dlsym(nv, "NvBufSurfaceDestroy") : NULL;
  if (!allocate || !destroy) {
    fprintf(stderr, "NVIDIA surface allocator unavailable\n");
    return 1;
  }

  NvBufSurfaceCreateParams params = {
      .width = p.width, .height = p.height,
      .colorFormat = p.xrgb_linear ? NVBUF_COLOR_FORMAT_BGRx : NVBUF_COLOR_FORMAT_RGBA,
      .layout = NVBUF_LAYOUT_PITCH, .memType = NVBUF_MEM_SURFACE_ARRAY,
  };
  NvBufSurface *surface = NULL;
  if (allocate(&surface, 1, &params) != 0 || !surface || !surface->surfaceList) {
    fprintf(stderr, "NVIDIA surface allocation failed\n");
    return 1;
  }

  bool captured = capture(display, &p, session, surface,
                          p.xrgb_linear ? DRM_FORMAT_XRGB8888 : DRM_FORMAT_ABGR8888);
  bool usable = captured && encode(pipeline, surface, &p,
                                   p.xrgb_linear ? "BGRx" : "RGBA");
  if (!usable)
    fprintf(stderr, "%s\n", captured ? "NVIDIA JPEG pipeline rejected the surface"
                                        : "Cage could not write the NVIDIA surface");
  gst_object_unref(pipeline);
  wl_display_disconnect(display);
  destroy(surface);
  return usable ? 0 : 1;
}
