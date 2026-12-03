#import <CoreVideo/CoreVideo.h>
#import <IOSurface/IOSurface.h>
#import <Foundation/Foundation.h>
#include <string.h>

#include "rd_rgba_desktop_v1.h"
#import "texture_rgba_renderer/texture_rgba_renderer-Swift.h"

enum {
    kWidth = 1280,
    kHeight = 720,
    kActiveRowBytes = kWidth * 4,
    kMaxImageBytes = 4 * 1024 * 1024,
    kMaxImages = 8,
};

static int32_t obtain_image(CVPixelBufferPoolRef pool, NSDictionary *limits,
                            CVPixelBufferRef *out) {
    CVPixelBufferRef image = NULL;
    CVReturn status = CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(
        kCFAllocatorDefault, pool, (__bridge CFDictionaryRef)limits, &image);
    if (status != kCVReturnSuccess || image == NULL) {
        if (image != NULL) {
            CVPixelBufferRelease(image);
        }
        return status == kCVReturnWouldExceedAllocationThreshold ? RD_DESKTOP_LIMIT : RD_DESKTOP_FAILED;
    }

    IOSurfaceRef surface = CVPixelBufferGetIOSurface(image);
    size_t stride = CVPixelBufferGetBytesPerRow(image);
    size_t dataSize = CVPixelBufferGetDataSize(image);
    size_t surfaceSize = surface != NULL ? IOSurfaceGetAllocSize(surface) : 0;
    size_t rowsSize;
    if (CVPixelBufferGetWidth(image) != kWidth || CVPixelBufferGetHeight(image) != kHeight ||
        CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferIsPlanar(image) || stride < kActiveRowBytes ||
        __builtin_mul_overflow(stride, (size_t)kHeight, &rowsSize) ||
        rowsSize > dataSize || dataSize > kMaxImageBytes ||
        rowsSize > surfaceSize || surfaceSize > kMaxImageBytes) {
        CVPixelBufferRelease(image);
        return RD_DESKTOP_FAILED;
    }

    *out = image;
    return RD_DESKTOP_OK;
}

static CVPixelBufferPoolRef image_pool(NSDictionary **limits) {
    static CVPixelBufferPoolRef pool;
    static NSDictionary *threshold;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        threshold = @{(__bridge NSString *)kCVPixelBufferPoolAllocationThresholdKey: @(kMaxImages)};
        NSDictionary *attributes = @{
            (__bridge NSString *)kCVPixelBufferWidthKey: @(kWidth),
            (__bridge NSString *)kCVPixelBufferHeightKey: @(kHeight),
            (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
            (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
            (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
            (__bridge NSString *)kCVPixelBufferBytesPerRowAlignmentKey: @64,
        };
        CVPixelBufferPoolRef candidate = NULL;
        CVReturn status = CVPixelBufferPoolCreate(kCFAllocatorDefault, NULL,
                                                 (__bridge CFDictionaryRef)attributes, &candidate);
        if (status == kCVReturnSuccess && candidate != NULL) {
            CVPixelBufferRef probe = NULL;
            if (obtain_image(candidate, threshold, &probe) == RD_DESKTOP_OK) {
                CVPixelBufferRelease(probe);
                pool = candidate;
                return;
            }
        }
        if (candidate != NULL) {
            CVPixelBufferPoolRelease(candidate);
        }
    });
    *limits = threshold;
    return pool;
}

static int32_t prepare_bgra(const uint8_t *source, uint64_t len, uint32_t width,
                            uint32_t height, uint32_t rowBytes, RdImage *out) {
    if (out == NULL) {
        return RD_DESKTOP_INVALID;
    }
    *out = NULL;
    size_t sourceSize;
    if (source == NULL || width != kWidth || height != kHeight || rowBytes < kActiveRowBytes ||
        __builtin_mul_overflow((size_t)rowBytes, (size_t)(kHeight - 1), &sourceSize) ||
        __builtin_add_overflow(sourceSize, (size_t)kActiveRowBytes, &sourceSize) ||
        sourceSize > PTRDIFF_MAX || sourceSize > len) {
        return RD_DESKTOP_INVALID;
    }

    CVPixelBufferRef image = NULL;
    @try {
        NSDictionary *limits = nil;
        CVPixelBufferPoolRef pool = image_pool(&limits);
        if (pool == NULL) {
            return RD_DESKTOP_FAILED;
        }
        int32_t status = obtain_image(pool, limits, &image);
        if (status != RD_DESKTOP_OK) {
            return status;
        }
        if (CVPixelBufferLockBaseAddress(image, 0) == kCVReturnSuccess) {
            uint8_t *target = CVPixelBufferGetBaseAddress(image);
            if (target != NULL) {
                size_t targetStride = CVPixelBufferGetBytesPerRow(image);
                for (size_t row = 0; row < kHeight; row++) {
                    memcpy(target + row * targetStride, source + row * rowBytes, kActiveRowBytes);
                }
            }
            if (CVPixelBufferUnlockBaseAddress(image, 0) == kCVReturnSuccess && target != NULL) {
                *out = image;
                return RD_DESKTOP_OK;
            }
        }
    } @catch (NSException *exception) {
        (void)exception;
    }
    if (image != NULL) {
        CVPixelBufferRelease(image);
    }
    return RD_DESKTOP_FAILED;
}

static void retain_image(RdImage image) {
    if (image != NULL) {
        CVPixelBufferRetain(image);
    }
}

static void release_image(RdImage image) {
    if (image != NULL) {
        CVPixelBufferRelease(image);
    }
}

static int32_t install(const RdDesktopCallbacksV1 *callbacks) {
    if (callbacks == NULL || callbacks->abi_version != RD_DESKTOP_ABI_V1 ||
        callbacks->struct_size < sizeof(*callbacks) || callbacks->will_mark == NULL ||
        callbacks->copy_for_engine == NULL || callbacks->view_closed == NULL) {
        return RD_DESKTOP_INVALID;
    }
    @try {
        NSDictionary *limits = nil;
        if (image_pool(&limits) == NULL) {
            return RD_DESKTOP_FAILED;
        }
        return [RdDesktopTextureV1 installCallbacks:callbacks];
    } @catch (NSException *exception) {
        return RD_DESKTOP_FAILED;
    }
}

static int32_t queue_mark(RdView view, RdTicket ticket) {
    @try {
        return [RdDesktopTextureV1 enqueueMarkForView:view ticket:ticket];
    } @catch (NSException *exception) {
        return RD_DESKTOP_FAILED;
    }
}

const RdDesktopRendererV1 *rd_rgba_desktop_get_v1(void) {
    static const RdDesktopRendererV1 renderer = {
        .abi_version = RD_DESKTOP_ABI_V1,
        .struct_size = sizeof(RdDesktopRendererV1),
        .install = install,
        .prepare_bgra = prepare_bgra,
        .retain_image = retain_image,
        .release_image = release_image,
        .queue_mark = queue_mark,
    };
    return &renderer;
}
