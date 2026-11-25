#pragma once

#include <stdbool.h>
#include <stdint.h>
#include <sys/types.h>

struct gbm_bo;
struct gbm_device;
struct kms;

struct kms *kms_open(dev_t source_device, int width, int height, bool *waiting);
bool kms_connected(const struct kms *kms);
int kms_fd(const struct kms *kms);
int kms_seat_fd(const struct kms *kms);
bool kms_dispatch_seat(struct kms *kms);
bool kms_dispatch_flip(struct kms *kms);
bool kms_flipping(const struct kms *kms);
struct gbm_device *kms_gbm(struct kms *kms);
uint32_t kms_add_buffer(struct kms *kms, struct gbm_bo *bo);
bool kms_present(struct kms *kms, uint32_t fb);
bool kms_active(const struct kms *kms);
void kms_remove_buffer(struct kms *kms, uint32_t fb);
void kms_disable(struct kms *kms);
void kms_close(struct kms *kms);
