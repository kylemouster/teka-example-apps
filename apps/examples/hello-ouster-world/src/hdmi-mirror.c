#define _GNU_SOURCE
#include <drm_fourcc.h>
#include <errno.h>
#include <gbm.h>
#include <limits.h>
#include <linux/netlink.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/signalfd.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>
#include <wayland-client.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

#include "ext-image-capture-source-v1.h"
#include "ext-image-copy-capture-v1.h"
#include "linux-dmabuf-v1.h"
#include "hdmi-kms.h"

struct slot {
  struct wl_buffer *capture;
  struct gbm_bo *bo;
  void *capture_map, *scanout_map;
  size_t capture_size, scanout_size;
  uint32_t dumb_handle, pitch, framebuffer;
};

struct mirror {
  struct wl_display *display;
  struct wl_output *output;
  struct wl_shm *shm;
  struct zwp_linux_dmabuf_v1 *dmabuf;
  struct ext_output_image_capture_source_manager_v1 *source;
  struct ext_image_copy_capture_manager_v1 *capture;
  struct kms *kms;
  struct ext_image_copy_capture_session_v1 *session;
  struct ext_image_copy_capture_frame_v1 *frame;
  // next is being captured or queued for scanout.
  struct slot slots[2], *front, *next;
  struct wl_array modifiers;
  dev_t device;
  uint32_t format, shm_format;
  int32_t width, height;
  int demand;
  bool ready, have_shm, shm_only, failed;
};

static void global(void *data, struct wl_registry *registry, uint32_t name,
                   const char *interface, uint32_t version) {
  struct mirror *m = data;
  if (strcmp(interface, wl_output_interface.name) == 0 && !m->output)
    m->output = wl_registry_bind(registry, name, &wl_output_interface, 1);
  else if (strcmp(interface, wl_shm_interface.name) == 0)
    m->shm = wl_registry_bind(registry, name, &wl_shm_interface, 1);
  else if (strcmp(interface, zwp_linux_dmabuf_v1_interface.name) == 0 &&
           version >= 4)
    m->dmabuf =
        wl_registry_bind(registry, name, &zwp_linux_dmabuf_v1_interface, 4);
  else if (strcmp(interface,
                  ext_output_image_capture_source_manager_v1_interface.name) ==
           0)
    m->source = wl_registry_bind(
        registry, name, &ext_output_image_capture_source_manager_v1_interface,
        1);
  else if (strcmp(interface,
                  ext_image_copy_capture_manager_v1_interface.name) == 0)
    m->capture = wl_registry_bind(
        registry, name, &ext_image_copy_capture_manager_v1_interface, 1);
}

static void global_removed(void *data, struct wl_registry *registry,
                           uint32_t name) {}

static const struct wl_registry_listener registry_events = {
    .global = global,
    .global_remove = global_removed,
};

static bool bind_globals(struct mirror *m) {
  struct wl_registry *registry = wl_display_get_registry(m->display);
  wl_registry_add_listener(registry, &registry_events, m);
  int result = wl_display_roundtrip(m->display);
  wl_registry_destroy(registry);
  return result >= 0;
}

static void check_constraints(struct mirror *m) {
  // Reopen KMS and renegotiate buffers together if the compositor changes caps.
  if (m->ready)
    m->failed = true;
}

static void buffer_size(void *data,
                        struct ext_image_copy_capture_session_v1 *session,
                        uint32_t width, uint32_t height) {
  struct mirror *m = data;
  check_constraints(m);
  m->width = width <= INT32_MAX ? (int32_t)width : 0;
  m->height = height <= INT32_MAX ? (int32_t)height : 0;
}

static void shm_format(void *data,
                       struct ext_image_copy_capture_session_v1 *session,
                       uint32_t format) {
  struct mirror *m = data;
  check_constraints(m);
  if (format == WL_SHM_FORMAT_XRGB8888 || format == WL_SHM_FORMAT_ARGB8888 ||
      format == WL_SHM_FORMAT_XBGR8888 || format == WL_SHM_FORMAT_ABGR8888) {
    m->shm_format = format;
    m->have_shm = true;
  }
}

static void dmabuf_device(void *data,
                          struct ext_image_copy_capture_session_v1 *session,
                          struct wl_array *device) {
  struct mirror *m = data;
  check_constraints(m);
  if (device->size == sizeof(m->device))
    memcpy(&m->device, device->data, sizeof(m->device));
}

static void dmabuf_format(void *data,
                          struct ext_image_copy_capture_session_v1 *session,
                          uint32_t format, struct wl_array *modifiers) {
  struct mirror *m = data;
  check_constraints(m);
  if (format == DRM_FORMAT_XRGB8888 ||
      (!m->format &&
       (format == DRM_FORMAT_ARGB8888 || format == DRM_FORMAT_XBGR8888 ||
        format == DRM_FORMAT_ABGR8888))) {
    m->modifiers.size = 0;
    void *copy = wl_array_add(&m->modifiers, modifiers->size);
    if (copy && modifiers->size) {
      memcpy(copy, modifiers->data, modifiers->size);
      m->format = format;
    }
  }
}

static void
constraints_done(void *data,
                 struct ext_image_copy_capture_session_v1 *session) {
  struct mirror *m = data;
  m->failed |= m->ready || m->width <= 0 || m->height <= 0;
  m->ready = true;
}

static void stopped(void *data,
                    struct ext_image_copy_capture_session_v1 *session) {
  ((struct mirror *)data)->failed = true;
}

static const struct ext_image_copy_capture_session_v1_listener session_events =
    {
        .buffer_size = buffer_size,
        .shm_format = shm_format,
        .dmabuf_device = dmabuf_device,
        .dmabuf_format = dmabuf_format,
        .done = constraints_done,
        .stopped = stopped,
};

struct import {
  struct wl_buffer *buffer;
  bool done;
};

static void imported(void *data, struct zwp_linux_buffer_params_v1 *params,
                     struct wl_buffer *buffer) {
  struct import *import = data;
  import->buffer = buffer;
  import->done = true;
}

static void import_failed(void *data,
                          struct zwp_linux_buffer_params_v1 *params) {
  ((struct import *)data)->done = true;
}

static const struct zwp_linux_buffer_params_v1_listener import_events = {
    .created = imported,
    .failed = import_failed,
};

static struct wl_buffer *import_dmabuf(struct mirror *m, struct gbm_bo *bo,
                                       uint64_t modifier) {
  // Keep capture constraint updates queued while allocating a matching buffer.
  struct wl_event_queue *queue = wl_display_create_queue(m->display);
  if (!queue)
    return NULL;
  struct zwp_linux_dmabuf_v1 *factory = wl_proxy_create_wrapper(m->dmabuf);
  if (!factory) {
    wl_event_queue_destroy(queue);
    return NULL;
  }
  wl_proxy_set_queue((struct wl_proxy *)factory, queue);
  struct zwp_linux_buffer_params_v1 *params =
      zwp_linux_dmabuf_v1_create_params(factory);
  wl_proxy_wrapper_destroy(factory);

  struct import import = {0};
  zwp_linux_buffer_params_v1_add_listener(params, &import_events, &import);
  for (int i = 0; i < gbm_bo_get_plane_count(bo); i++) {
    int fd = gbm_bo_get_fd_for_plane(bo, i);
    if (fd < 0)
      goto done;
    zwp_linux_buffer_params_v1_add(params, fd, i, gbm_bo_get_offset(bo, i),
                                   gbm_bo_get_stride_for_plane(bo, i),
                                   modifier >> 32, modifier);
    close(fd);
  }
  zwp_linux_buffer_params_v1_create(params, gbm_bo_get_width(bo),
                                    gbm_bo_get_height(bo),
                                    gbm_bo_get_format(bo), 0);
  while (!import.done && wl_display_dispatch_queue(m->display, queue) >= 0)
    ;
done:
  zwp_linux_buffer_params_v1_destroy(params);
  if (import.buffer)
    wl_proxy_set_queue((struct wl_proxy *)import.buffer, NULL);
  wl_event_queue_destroy(queue);
  return import.buffer;
}

static bool allocate_dmabuf(struct mirror *m, struct slot *slot) {
  if (!m->dmabuf || !m->format)
    return false;
  struct gbm_device *gbm = kms_gbm(m->kms);
  if (!gbm)
    return false;

  // A linear scanout buffer is portable across the capture and KMS drivers.
  const uint32_t use = GBM_BO_USE_SCANOUT | GBM_BO_USE_RENDERING;
  for (int pass = 0; pass < 2; pass++) {
    const uint64_t *mod;
    wl_array_for_each(mod, &m->modifiers) {
      uint64_t modifier = *mod;
      if ((modifier == DRM_FORMAT_MOD_LINEAR) != (pass == 0))
        continue;
      struct gbm_bo *bo = modifier == DRM_FORMAT_MOD_INVALID
                              ? gbm_bo_create(gbm, m->width, m->height,
                                              m->format, use)
                              : gbm_bo_create_with_modifiers2(
                                    gbm, m->width, m->height, m->format,
                                    &modifier, 1, use);
      if (!bo)
        continue;
      uint32_t fb = kms_add_buffer(m->kms, bo);
      if (fb)
        slot->capture = import_dmabuf(m, bo, modifier);
      if (slot->capture) {
        slot->framebuffer = fb;
        slot->bo = bo;
        return true;
      }
      kms_remove_buffer(m->kms, fb);
      gbm_bo_destroy(bo);
    }
  }
  return false;
}

static struct wl_buffer *import_shm(struct wl_shm *shm, int fd, int32_t width,
                                    int32_t height, uint32_t format) {
  int32_t stride = width * 4;
  struct wl_shm_pool *pool = wl_shm_create_pool(shm, fd, stride * height);
  struct wl_buffer *buffer =
      wl_shm_pool_create_buffer(pool, 0, width, height, stride, format);
  wl_shm_pool_destroy(pool);
  return buffer;
}

static void destroy_slot(struct mirror *m, struct slot *slot) {
  if (slot->capture)
    wl_buffer_destroy(slot->capture);
  kms_remove_buffer(m->kms, slot->framebuffer);
  if (slot->bo)
    gbm_bo_destroy(slot->bo);
  if (slot->capture_map)
    munmap(slot->capture_map, slot->capture_size);
  if (slot->scanout_map)
    munmap(slot->scanout_map, slot->scanout_size);
  if (slot->dumb_handle) {
    drmModeDestroyDumbBuffer(kms_fd(m->kms), slot->dumb_handle);
  }
  *slot = (struct slot){0};
}

static bool allocate_shm(struct mirror *m, struct slot *slot) {
  if (!m->have_shm || !m->shm || m->width > INT32_MAX / 4 / m->height)
    return false;
  int drm = kms_fd(m->kms);
  uint64_t size, offset;
  if (drmModeCreateDumbBuffer(drm, m->width, m->height, 32, 0,
                             &slot->dumb_handle, &slot->pitch, &size) < 0)
    return false;
  uint32_t handles[4] = {slot->dumb_handle}, pitches[4] = {slot->pitch}, offsets[4] = {0};
  bool bgr = m->shm_format == WL_SHM_FORMAT_XBGR8888 ||
             m->shm_format == WL_SHM_FORMAT_ABGR8888;
  uint32_t format = bgr ? DRM_FORMAT_XBGR8888 : DRM_FORMAT_XRGB8888;
  if (drmModeAddFB2(drm, m->width, m->height, format, handles, pitches,
                    offsets, &slot->framebuffer, 0) < 0 ||
      drmModeMapDumbBuffer(drm, slot->dumb_handle, &offset) < 0)
    goto fail;
  void *map = mmap(NULL, size, PROT_WRITE, MAP_SHARED, drm, offset);
  if (map == MAP_FAILED)
    goto fail;
  slot->scanout_map = map;
  slot->scanout_size = size;

  int fd = memfd_create("hello-ouster-world-hdmi", MFD_CLOEXEC);
  if (fd < 0)
    goto fail;
  size = (size_t)m->width * 4 * m->height;
  map = ftruncate(fd, size) == 0
            ? mmap(NULL, size, PROT_READ, MAP_SHARED, fd, 0)
            : MAP_FAILED;
  if (map != MAP_FAILED) {
    slot->capture_map = map;
    slot->capture_size = size;
    slot->capture =
        import_shm(m->shm, fd, m->width, m->height, m->shm_format);
  }
  close(fd);
  if (slot->capture)
    return true;
fail:
  destroy_slot(m, slot);
  return false;
}

static void transform(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                      uint32_t value) {
  // The headless output is unrotated.
  if (value != WL_OUTPUT_TRANSFORM_NORMAL)
    ((struct mirror *)data)->failed = true;
}

static void damage(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                   int32_t x, int32_t y, int32_t width, int32_t height) {}

static void timestamp(void *data, struct ext_image_copy_capture_frame_v1 *frame,
                      uint32_t hi, uint32_t lo, uint32_t ns) {}

static void frame_ready(void *data,
                        struct ext_image_copy_capture_frame_v1 *frame) {
  struct mirror *m = data;
  struct slot *slot = m->next;
  ext_image_copy_capture_frame_v1_destroy(frame);
  m->frame = NULL;
  m->next = NULL;
  if (m->failed)
    return;
  if (slot->scanout_map) {
    size_t row = (size_t)m->width * 4;
    for (int y = 0; y < m->height; y++)
      memcpy((char *)slot->scanout_map + y * (size_t)slot->pitch,
             (char *)slot->capture_map + y * row, row);
  }
  if (!kms_present(m->kms, slot->framebuffer)) {
    if (!m->shm_only && !kms_active(m->kms)) {
      fprintf(stderr, "HDMI KMS rejected DMA-BUF scanout: %m; using shared memory\n");
      m->shm_only = true;
    } else {
      fprintf(stderr, "HDMI KMS presentation failed: %m\n");
      m->failed = true;
    }
    return;
  }
  if (kms_flipping(m->kms))
    m->next = slot;
  else
    m->front = slot;
}

static void frame_failed(void *data,
                         struct ext_image_copy_capture_frame_v1 *frame,
                         uint32_t reason) {
  struct mirror *m = data;
  ext_image_copy_capture_frame_v1_destroy(frame);
  m->frame = NULL;
  m->next = NULL;
  if (!m->shm_only &&
      reason != EXT_IMAGE_COPY_CAPTURE_FRAME_V1_FAILURE_REASON_STOPPED) {
    m->shm_only = true;
    fprintf(stderr, "HDMI DMA-BUF capture failed; using shared memory\n");
  } else {
    m->failed = true;
  }
}

static const struct ext_image_copy_capture_frame_v1_listener frame_events = {
    .transform = transform,
    .damage = damage,
    .presentation_time = timestamp,
    .ready = frame_ready,
    .failed = frame_failed,
};

static bool capture_next(struct mirror *m) {
  if (!m->kms || m->next)
    return true;

  // The previous front becomes reusable when its replacement flips.
  struct slot *slot = m->front == &m->slots[0] ? &m->slots[1] : &m->slots[0];
  if (m->shm_only && slot->bo)
    destroy_slot(m, slot);
  if (!slot->capture) {
    if (m->shm_only || !allocate_dmabuf(m, slot)) {
      m->shm_only = true;
      if (!allocate_shm(m, slot)) {
        fprintf(stderr, "HDMI KMS shared-memory allocation failed: %m\n");
        return false;
      }
    }
    fprintf(stderr, "HDMI mirror buffer: %s (%dx%d)\n",
            m->shm_only ? "shared memory" : "DMA-BUF", m->width, m->height);
  }

  struct ext_image_copy_capture_frame_v1 *frame =
      ext_image_copy_capture_session_v1_create_frame(m->session);
  if (!frame)
    return false;
  ext_image_copy_capture_frame_v1_add_listener(frame, &frame_events, m);
  ext_image_copy_capture_frame_v1_attach_buffer(frame, slot->capture);
  ext_image_copy_capture_frame_v1_damage_buffer(frame, 0, 0, m->width,
                                                m->height);
  ext_image_copy_capture_frame_v1_capture(frame);
  m->frame = frame;
  m->next = slot;
  return true;
}

static int connect_demand(const char *runtime) {
  struct sockaddr_un addr = {.sun_family = AF_UNIX};
  int length =
      snprintf(addr.sun_path, sizeof(addr.sun_path), "%s/hdmi.sock", runtime);
  if (length < 0 || (size_t)length >= sizeof(addr.sun_path))
    return -1;
  int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
  if (fd >= 0 && connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0)
    return fd;
  if (fd >= 0)
    close(fd);
  return -1;
}

static int open_hotplug(void) {
  int fd = socket(AF_NETLINK, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC,
                  NETLINK_KOBJECT_UEVENT);
  if (fd < 0)
    return -1;
  struct sockaddr_nl address = {.nl_family = AF_NETLINK, .nl_groups = 1};
  if (bind(fd, (struct sockaddr *)&address, sizeof(address)) == 0)
    return fd;
  int error = errno;
  close(fd);
  errno = error;
  return -1;
}

static int read_hotplug(int fd) {
  bool changed = false;
  for (;;) {
    char message[8192];
    struct sockaddr_nl sender = {0};
    socklen_t length = sizeof(sender);
    ssize_t size = recvfrom(fd, message, sizeof(message), 0,
                            (struct sockaddr *)&sender, &length);
    if (size < 0) {
      if (errno == EINTR)
        continue;
      if (errno == ENOBUFS)
        return 1;
      return errno == EAGAIN ? changed : -1;
    }
    if (sender.nl_pid != 0)
      continue;

    bool drm = false, hotplug = false;
    for (const char *field = message, *end = message + size; field < end;) {
      const char *nul = memchr(field, '\0', end - field);
      if (!nul)
        break;
      drm |= strcmp(field, "SUBSYSTEM=drm") == 0;
      hotplug |= strcmp(field, "HOTPLUG=1") == 0 ||
                 strcmp(field, "ACTION=add") == 0 ||
                 strcmp(field, "ACTION=remove") == 0;
      field = nul + 1;
    }
    changed |= drm && hotplug;
  }
}

enum mirror_result { MIRROR_ERROR, MIRROR_STOP, MIRROR_REPROBE };

static enum mirror_result run(struct mirror *m, const char *runtime,
                              int hotplug, int signals) {
  enum { SOURCE, DEMAND, SIGNAL, HOTPLUG, DRM, SEAT };
  struct pollfd fds[] = {
      [SOURCE] = {.fd = wl_display_get_fd(m->display)},
      [DEMAND] = {.fd = -1, .events = POLLIN},
      [SIGNAL] = {.fd = signals, .events = POLLIN},
      [HOTPLUG] = {.fd = hotplug, .events = POLLIN},
      [DRM] = {.fd = -1, .events = POLLIN},
      [SEAT] = {.fd = -1, .events = POLLIN},
  };
  bool probe = true;
  while (!m->failed) {
    if (m->ready && !m->kms && probe) {
      bool waiting;
      m->kms = kms_open(m->device, m->width, m->height, &waiting);
      if (!m->kms) {
        if (!waiting) {
          fprintf(stderr, "HDMI KMS could not open a usable display through seatd\n");
          return MIRROR_ERROR;
        }
        fprintf(stderr, "HDMI mirror waiting for a connected display\n");
        probe = false;
      } else {
        // Ask for frames once there's an output to scan them out to.
        m->demand = connect_demand(runtime);
        if (m->demand < 0) {
          fprintf(stderr, "HDMI mirror could not connect to the viewer\n");
          return MIRROR_ERROR;
        }
        fds[DEMAND].fd = m->demand;
        fds[DRM].fd = kms_fd(m->kms);
        fds[SEAT].fd = kms_seat_fd(m->kms);
      }
    }
    if (!capture_next(m))
      break;
    int dispatched = wl_display_dispatch_pending(m->display);
    if (dispatched < 0)
      return MIRROR_ERROR;
    fds[SOURCE].events = POLLIN;
    if (wl_display_flush(m->display) < 0) {
      if (errno != EAGAIN)
        return MIRROR_ERROR;
      fds[SOURCE].events |= POLLOUT;
    }
    if (dispatched)
      continue;
    bool flipping = m->kms && kms_flipping(m->kms);
    int events = poll(fds, sizeof(fds) / sizeof(fds[0]), flipping ? 2000 : -1);
    if (events < 0 && errno == EINTR)
      continue;
    if (events <= 0)
      break;
    if (fds[SIGNAL].revents & POLLIN)
      return MIRROR_STOP;
    if (fds[DEMAND].revents ||
        (fds[SEAT].revents & (POLLERR | POLLHUP | POLLNVAL)))
      return MIRROR_ERROR;
    if ((fds[SEAT].revents & POLLIN) && !kms_dispatch_seat(m->kms))
      return MIRROR_ERROR;
    if (fds[HOTPLUG].revents & (POLLIN | POLLERR)) {
      int changed = read_hotplug(hotplug);
      if (changed < 0)
        return MIRROR_ERROR;
      if (changed && m->kms && !kms_connected(m->kms))
        return MIRROR_REPROBE;
      if (changed)
        probe = true;
      fds[HOTPLUG].revents &= ~POLLERR;
    }
    for (size_t i = 0; i < sizeof(fds) / sizeof(fds[0]); i++)
      if (fds[i].revents & (POLLERR | POLLHUP | POLLNVAL))
        goto failed;
    if (fds[DRM].revents & POLLIN) {
      if (!kms_dispatch_flip(m->kms))
        break;
      if (flipping && !kms_flipping(m->kms)) {
        m->front = m->next;
        m->next = NULL;
      }
    }
    if ((fds[SOURCE].revents & POLLIN) && wl_display_dispatch(m->display) < 0)
      return MIRROR_ERROR;
  }
failed:
  // A flip can fail before the corresponding hotplug event is delivered.
  return m->kms && !kms_connected(m->kms) ? MIRROR_REPROBE : MIRROR_ERROR;
}

static bool open_session(struct mirror *m, const char *socket_path) {
  m->display = wl_display_connect(socket_path);
  if (!m->display || !bind_globals(m) || !m->output || !m->source ||
      !m->capture)
    return false;

  struct ext_image_capture_source_v1 *source =
      ext_output_image_capture_source_manager_v1_create_source(m->source,
                                                               m->output);
  if (!source)
    return false;
  m->session = ext_image_copy_capture_manager_v1_create_session(m->capture,
                                                               source, 0);
  ext_image_capture_source_v1_destroy(source);
  if (!m->session)
    return false;
  ext_image_copy_capture_session_v1_add_listener(m->session, &session_events,
                                                 m);
  return true;
}

static void close_session(struct mirror *m) {
  if (m->demand >= 0)
    close(m->demand);
  if (m->frame)
    ext_image_copy_capture_frame_v1_destroy(m->frame);
  if (m->session)
    ext_image_copy_capture_session_v1_destroy(m->session);
  if (m->kms) {
    kms_disable(m->kms);
    for (size_t i = 0; i < sizeof(m->slots) / sizeof(m->slots[0]); i++)
      destroy_slot(m, &m->slots[i]);
    kms_close(m->kms);
  }
  if (m->capture)
    ext_image_copy_capture_manager_v1_destroy(m->capture);
  if (m->source)
    ext_output_image_capture_source_manager_v1_destroy(m->source);
  if (m->dmabuf)
    zwp_linux_dmabuf_v1_destroy(m->dmabuf);
  if (m->shm)
    wl_shm_destroy(m->shm);
  if (m->output)
    wl_output_destroy(m->output);
  if (m->display)
    wl_display_disconnect(m->display);
  wl_array_release(&m->modifiers);
}

int main(int argc, char **argv) {
  if (argc != 2)
    return 1;
  sigset_t mask;
  sigemptyset(&mask);
  sigaddset(&mask, SIGTERM);
  sigaddset(&mask, SIGINT);
  if (sigprocmask(SIG_BLOCK, &mask, NULL) < 0)
    return 1;
  int signals = signalfd(-1, &mask, SFD_CLOEXEC);
  if (signals < 0)
    return 1;
  // Subscribe before probing so a hotplug during startup wakes the next wait.
  int hotplug = open_hotplug();
  if (hotplug < 0) {
    fprintf(stderr, "HDMI mirror could not monitor DRM hotplug: %m\n");
    return 1;
  }
  char *socket_path = NULL;
  if (asprintf(&socket_path, "%s/wayland-0", argv[1]) < 0)
    return 1;

  enum mirror_result result;
  do {
    struct mirror m = {.demand = -1};
    wl_array_init(&m.modifiers);
    result = MIRROR_ERROR;
    if (open_session(&m, socket_path))
      result = run(&m, argv[1], hotplug, signals);
    else
      fprintf(stderr, "HDMI mirror could not connect to the Wayland capture protocols\n");
    close_session(&m);
  } while (result == MIRROR_REPROBE);

  free(socket_path);
  close(hotplug);
  close(signals);
  fprintf(stderr, "HDMI mirror stopped\n");
  return result == MIRROR_STOP ? 0 : 1;
}
