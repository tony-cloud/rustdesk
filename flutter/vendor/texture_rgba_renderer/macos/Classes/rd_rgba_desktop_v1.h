#ifndef RD_RGBA_DESKTOP_V1_H
#define RD_RGBA_DESKTOP_V1_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef uint64_t RdView;    // One Rust-issued ID per texture creation.
typedef uint64_t RdTicket;  // Strictly increasing IDs issued by Rust for candidates.
typedef void *RdImage;

enum {
  RD_DESKTOP_ABI_V1 = 1,
  RD_DESKTOP_OK = 0,
  RD_DESKTOP_GONE = 1,
  RD_DESKTOP_LIMIT = 2,
  RD_DESKTOP_INVALID = 3,
  RD_DESKTOP_FAILED = 4,
};

typedef struct {
  uint32_t abi_version, struct_size;
  int32_t (*will_mark)(RdView, RdTicket);
  // Returns one owned CVPixelBufferRef or NULL on the raster thread.
  RdImage (*copy_for_engine)(RdView);
  void (*view_closed)(RdView);
} RdDesktopCallbacksV1;

typedef struct {
  uint32_t abi_version, struct_size;
  // Copies the callback table and accepts an identical reinstall.
  int32_t (*install)(const RdDesktopCallbacksV1 *);
  // Borrows input through return and transfers one owned image on success.
  int32_t (*prepare_bgra)(const uint8_t *, uint64_t len, uint32_t width,
                          uint32_t height, uint32_t row_bytes, RdImage *out);
  void (*retain_image)(RdImage);
  void (*release_image)(RdImage);
  // OK acknowledges a platform wake, with no image transfer.
  int32_t (*queue_mark)(RdView, RdTicket);
} RdDesktopRendererV1;

__attribute__((visibility("default")))
const RdDesktopRendererV1 *rd_rgba_desktop_get_v1(void);

#ifdef __cplusplus
}
#endif

#endif
