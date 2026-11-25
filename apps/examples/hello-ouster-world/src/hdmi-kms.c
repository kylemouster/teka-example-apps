#define _GNU_SOURCE
#include "hdmi-kms.h"

#include <drm_fourcc.h>
#include <errno.h>
#include <gbm.h>
#include <libseat.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <xf86drm.h>
#include <xf86drmMode.h>

struct kms {
  struct libseat *seat;
  struct gbm_device *gbm;
  int fd, device_id, width, height;
  uint32_t connector, crtc, plane;
  uint32_t connector_crtc, mode_id, active_id, fb_id, plane_crtc;
  uint32_t src[4], dst[4];
  drmModeModeInfo preferred, fallback;
  bool enabled, revoked, active, flipping;
};

static void enable_seat(struct libseat *seat, void *data) {
  ((struct kms *)data)->enabled = true;
}

static void disable_seat(struct libseat *seat, void *data) {
  struct kms *kms = data;
  kms->enabled = false;
  kms->revoked = true;
  libseat_disable_seat(seat);
}

static const struct libseat_seat_listener seat_events = {
    .enable_seat = enable_seat, .disable_seat = disable_seat};

static uint32_t prop(int fd, uint32_t id, uint32_t type, const char *name,
                     uint64_t *value) {
  drmModeObjectProperties *props = drmModeObjectGetProperties(fd, id, type);
  if (!props)
    return 0;
  uint32_t found = 0;
  for (uint32_t i = 0; i < props->count_props && !found; i++) {
    drmModePropertyRes *p = drmModeGetProperty(fd, props->props[i]);
    if (!p)
      continue;
    if (strcmp(p->name, name) == 0) {
      found = p->prop_id;
      if (value)
        *value = props->prop_values[i];
    }
    drmModeFreeProperty(p);
  }
  drmModeFreeObjectProperties(props);
  return found;
}

static uint32_t primary_plane(int fd, int crtc_index) {
  drmModePlaneRes *planes = drmModeGetPlaneResources(fd);
  if (!planes)
    return 0;
  uint32_t id = 0;
  for (uint32_t i = 0; i < planes->count_planes && !id; i++) {
    drmModePlane *p = drmModeGetPlane(fd, planes->planes[i]);
    if (!p)
      continue;
    uint64_t type = 0;
    if ((p->possible_crtcs & (1u << crtc_index)) &&
        prop(fd, p->plane_id, DRM_MODE_OBJECT_PLANE, "type", &type) &&
        type == DRM_PLANE_TYPE_PRIMARY)
      id = p->plane_id;
    drmModeFreePlane(p);
  }
  drmModeFreePlaneResources(planes);
  return id;
}

static bool choose_crtc(struct kms *k, const drmModeRes *res,
                        const drmModeConnector *connector) {
  uint32_t possible = 0, current = 0;
  for (int i = 0; i < connector->count_encoders; i++) {
    drmModeEncoder *enc = drmModeGetEncoder(k->fd, connector->encoders[i]);
    if (!enc)
      continue;
    possible |= enc->possible_crtcs;
    if (enc->encoder_id == connector->encoder_id)
      current = enc->crtc_id;
    drmModeFreeEncoder(enc);
  }
  // Try the connector's existing CRTC before other compatible primary planes.
  for (int pass = 0; pass < 2; pass++) {
    for (int i = 0; i < res->count_crtcs && i < 32; i++) {
      if (!(possible & (1u << i)) || (pass == 0 && res->crtcs[i] != current))
        continue;
      uint32_t plane = primary_plane(k->fd, i);
      if (plane) {
        k->crtc = res->crtcs[i];
        k->plane = plane;
        return true;
      }
    }
  }
  return false;
}

static bool choose_modes(struct kms *k, const drmModeConnector *connector) {
  const drmModeModeInfo *preferred = NULL, *exact = NULL;
  for (int i = 0; i < connector->count_modes; i++) {
    const drmModeModeInfo *mode = &connector->modes[i];
    if (mode->flags & DRM_MODE_FLAG_INTERLACE)
      continue;
    if (!preferred && (mode->type & DRM_MODE_TYPE_PREFERRED))
      preferred = mode;
    if (mode->hdisplay != k->width || mode->vdisplay != k->height)
      continue;
    if (!exact ||
        (mode->vrefresh <= 60 &&
         (exact->vrefresh > 60 || mode->vrefresh > exact->vrefresh)) ||
        (mode->vrefresh > 60 && mode->vrefresh < exact->vrefresh))
      exact = mode;
  }
  k->preferred = preferred ? *preferred : (drmModeModeInfo){0};
  k->fallback = exact && exact != preferred ? *exact : (drmModeModeInfo){0};
  return preferred || exact;
}

static bool choose_output(struct kms *k, bool *probed, bool *connected) {
  if (drmSetClientCap(k->fd, DRM_CLIENT_CAP_ATOMIC, 1) < 0)
    return false;
  drmModeRes *res = drmModeGetResources(k->fd);
  if (!res)
    return false;
  *probed = true;
  for (int pass = 0; pass < 2 && !k->connector; pass++) {
    for (int i = 0; i < res->count_connectors && !k->connector; i++) {
      drmModeConnector *conn = drmModeGetConnector(k->fd, res->connectors[i]);
      if (!conn)
        continue;
      bool hdmi = conn->connector_type == DRM_MODE_CONNECTOR_HDMIA ||
                  conn->connector_type == DRM_MODE_CONNECTOR_HDMIB;
      bool present = conn->connection == DRM_MODE_CONNECTED;
      *connected |= present;
      if (hdmi == (pass == 0) && present &&
          choose_modes(k, conn) && choose_crtc(k, res, conn))
        k->connector = conn->connector_id;
      drmModeFreeConnector(conn);
    }
  }
  drmModeFreeResources(res);
  if (!k->connector)
    return false;

  k->connector_crtc = prop(k->fd, k->connector, DRM_MODE_OBJECT_CONNECTOR,
                            "CRTC_ID", NULL);
  k->mode_id = prop(k->fd, k->crtc, DRM_MODE_OBJECT_CRTC, "MODE_ID", NULL);
  k->active_id = prop(k->fd, k->crtc, DRM_MODE_OBJECT_CRTC, "ACTIVE", NULL);
  k->fb_id = prop(k->fd, k->plane, DRM_MODE_OBJECT_PLANE, "FB_ID", NULL);
  k->plane_crtc = prop(k->fd, k->plane, DRM_MODE_OBJECT_PLANE, "CRTC_ID", NULL);
  const char *src[] = {"SRC_X", "SRC_Y", "SRC_W", "SRC_H"};
  const char *dst[] = {"CRTC_X", "CRTC_Y", "CRTC_W", "CRTC_H"};
  for (int i = 0; i < 4; i++) {
    k->src[i] = prop(k->fd, k->plane, DRM_MODE_OBJECT_PLANE, src[i], NULL);
    k->dst[i] = prop(k->fd, k->plane, DRM_MODE_OBJECT_PLANE, dst[i], NULL);
    if (!k->src[i] || !k->dst[i])
      return false;
  }
  return k->connector_crtc && k->mode_id && k->active_id && k->fb_id &&
         k->plane_crtc;
}

static bool open_card(struct kms *k, const char *path, bool *probed,
                      bool *connected) {
  k->device_id = libseat_open_device(k->seat, path, &k->fd);
  if (k->device_id < 0)
    return false;
  if (choose_output(k, probed, connected)) {
    fprintf(stderr, "HDMI KMS: %s connector %u\n", path, k->connector);
    return true;
  }
  libseat_close_device(k->seat, k->device_id);
  close(k->fd);
  k->device_id = -1;
  k->connector = 0;
  return false;
}

struct kms *kms_open(dev_t source_device, int width, int height, bool *waiting) {
  *waiting = false;
  struct kms *k = calloc(1, sizeof(*k));
  if (!k)
    return NULL;
  k->device_id = -1;
  k->width = width;
  k->height = height;
  k->seat = libseat_open_seat(&seat_events, k);
  if (!k->seat)
    goto fail;
  if (libseat_dispatch(k->seat, k->enabled ? 0 : 1000) < 0 || !k->enabled)
    goto fail;

  // Prefer the host's display card, then the renderer's primary node.
  bool probed = false, connected = false;
  const char *configured = getenv("WLR_DRM_DEVICES");
  if (configured && *configured && !strchr(configured, ':') &&
      open_card(k, configured, &probed, &connected))
    return k;

  drmDevicePtr drm;
  if (source_device && drmGetDeviceFromDevId(source_device, 0, &drm) == 0) {
    bool found = (drm->available_nodes & (1 << DRM_NODE_PRIMARY)) &&
                 open_card(k, drm->nodes[DRM_NODE_PRIMARY], &probed, &connected);
    drmFreeDevice(&drm);
    if (found)
      return k;
  }

  int count = drmGetDevices2(0, NULL, 0);
  if (count > 0) {
    drmDevicePtr *devices = calloc(count, sizeof(*devices));
    if (!devices)
      goto fail;
    count = drmGetDevices2(0, devices, count);
    bool found = false, primary = false;
    for (int i = 0; i < count && !found; i++) {
      if (!(devices[i]->available_nodes & (1 << DRM_NODE_PRIMARY)))
        continue;
      primary = true;
      found = open_card(k, devices[i]->nodes[DRM_NODE_PRIMARY], &probed,
                        &connected);
    }
    if (count > 0)
      drmFreeDevices(devices, count);
    free(devices);
    if (found)
      return k;
    *waiting = !connected && (probed || (count >= 0 && !primary));
  } else {
    *waiting = !connected && (probed || count == 0 || count == -ENOENT);
  }
fail:
  kms_close(k);
  return NULL;
}

bool kms_connected(const struct kms *k) {
  drmModeConnector *connector = drmModeGetConnector(k->fd, k->connector);
  if (!connector)
    return false;
  bool connected = connector->connection == DRM_MODE_CONNECTED;
  drmModeFreeConnector(connector);
  return connected;
}

int kms_fd(const struct kms *k) { return k->fd; }
int kms_seat_fd(const struct kms *k) { return libseat_get_fd(k->seat); }
bool kms_dispatch_seat(struct kms *k) {
  return libseat_dispatch(k->seat, 0) >= 0 && !k->revoked;
}
bool kms_flipping(const struct kms *k) { return k->flipping; }
bool kms_active(const struct kms *k) { return k->active; }

static void flip_done(int fd, unsigned frame, unsigned sec, unsigned usec,
                       void *data) {
  ((struct kms *)data)->flipping = false;
}

bool kms_dispatch_flip(struct kms *k) {
  drmEventContext ctx = {.version = 2, .page_flip_handler = flip_done};
  return drmHandleEvent(k->fd, &ctx) == 0;
}

struct gbm_device *kms_gbm(struct kms *k) {
  if (!k->gbm)
    k->gbm = gbm_create_device(k->fd);
  return k->gbm;
}

uint32_t kms_add_buffer(struct kms *k, struct gbm_bo *bo) {
  uint32_t handles[4] = {0}, pitches[4] = {0}, offsets[4] = {0}, fb = 0;
  uint64_t modifiers[4] = {0}, modifier = gbm_bo_get_modifier(bo);
  int count = gbm_bo_get_plane_count(bo);
  if (count < 1 || count > 4)
    return 0;
  for (int i = 0; i < count; i++) {
    handles[i] = gbm_bo_get_handle_for_plane(bo, i).u32;
    pitches[i] = gbm_bo_get_stride_for_plane(bo, i);
    offsets[i] = gbm_bo_get_offset(bo, i);
    modifiers[i] = modifier;
  }
  uint32_t format = gbm_bo_get_format(bo);
  if (modifier != DRM_FORMAT_MOD_INVALID &&
      drmModeAddFB2WithModifiers(k->fd, k->width, k->height, format, handles,
                                 pitches, offsets, modifiers, &fb,
                                 DRM_MODE_FB_MODIFIERS) == 0)
    return fb;
  if ((modifier == DRM_FORMAT_MOD_INVALID || modifier == DRM_FORMAT_MOD_LINEAR) &&
      drmModeAddFB2(k->fd, k->width, k->height, format, handles, pitches,
                    offsets, &fb, 0) == 0)
    return fb;
  return 0;
}

static bool commit_mode(struct kms *k, uint32_t fb,
                        const drmModeModeInfo *mode) {
  drmModeAtomicReq *req = drmModeAtomicAlloc();
  if (!req)
    return false;
  uint32_t blob;
  if (drmModeCreatePropertyBlob(k->fd, mode, sizeof(*mode), &blob) < 0) {
    drmModeAtomicFree(req);
    return false;
  }
  uint32_t w = mode->hdisplay, h = mode->vdisplay;
  if ((uint64_t)w * k->height > (uint64_t)h * k->width)
    w = (uint64_t)h * k->width / k->height;
  else
    h = (uint64_t)w * k->height / k->width;
  uint32_t src[] = {0, 0, k->width, k->height};
  uint32_t dst[] = {(mode->hdisplay - w) / 2, (mode->vdisplay - h) / 2, w, h};
  bool ok = drmModeAtomicAddProperty(req, k->plane, k->fb_id, fb) >= 0 &&
            drmModeAtomicAddProperty(req, k->connector, k->connector_crtc,
                                     k->crtc) >= 0 &&
            drmModeAtomicAddProperty(req, k->crtc, k->mode_id, blob) >= 0 &&
            drmModeAtomicAddProperty(req, k->crtc, k->active_id, 1) >= 0 &&
            drmModeAtomicAddProperty(req, k->plane, k->plane_crtc, k->crtc) >= 0;
  for (int i = 0; i < 4 && ok; i++)
    ok = drmModeAtomicAddProperty(req, k->plane, k->src[i],
                                  (uint64_t)src[i] << 16) >= 0 &&
         drmModeAtomicAddProperty(req, k->plane, k->dst[i], dst[i]) >= 0;
  uint32_t flags = DRM_MODE_ATOMIC_ALLOW_MODESET;
  ok = ok && drmModeAtomicCommit(k->fd, req, flags | DRM_MODE_ATOMIC_TEST_ONLY,
                                 NULL) == 0 &&
       drmModeAtomicCommit(k->fd, req, flags, NULL) == 0;
  int error = errno;
  drmModeAtomicFree(req);
  drmModeDestroyPropertyBlob(k->fd, blob);
  if (!ok) {
    errno = error;
    return false;
  }
  fprintf(stderr, "HDMI KMS scanout active: %dx%d -> %ux%u @ %u Hz\n",
          k->width, k->height, mode->hdisplay, mode->vdisplay, mode->vrefresh);
  k->active = true;
  return true;
}

bool kms_present(struct kms *k, uint32_t fb) {
  if (!k->active) {
    if (k->preferred.hdisplay) {
      if (commit_mode(k, fb, &k->preferred))
        return true;
      fprintf(stderr, "HDMI KMS preferred %ux%u @ %u Hz failed: %m\n",
              k->preferred.hdisplay, k->preferred.vdisplay,
              k->preferred.vrefresh);
    }
    return k->fallback.hdisplay && commit_mode(k, fb, &k->fallback);
  }
  drmModeAtomicReq *req = drmModeAtomicAlloc();
  if (!req)
    return false;
  bool ok = drmModeAtomicAddProperty(req, k->plane, k->fb_id, fb) >= 0 &&
            drmModeAtomicCommit(k->fd, req,
                                DRM_MODE_ATOMIC_NONBLOCK |
                                    DRM_MODE_PAGE_FLIP_EVENT,
                                k) == 0;
  drmModeAtomicFree(req);
  k->flipping = ok;
  return ok;
}

void kms_remove_buffer(struct kms *k, uint32_t fb) {
  if (fb)
    drmModeRmFB(k->fd, fb);
}

void kms_disable(struct kms *k) {
  if (!k->enabled || !k->active)
    return;
  // Release the primary plane before destroying the scanned-out framebuffer.
  drmModeSetCrtc(k->fd, k->crtc, 0, 0, 0, NULL, 0, NULL);
  k->active = false;
}

void kms_close(struct kms *k) {
  if (!k)
    return;
  if (k->gbm)
    gbm_device_destroy(k->gbm);
  if (k->device_id >= 0) {
    libseat_close_device(k->seat, k->device_id);
    close(k->fd);
  }
  if (k->seat)
    libseat_close_seat(k->seat);
  free(k);
}
