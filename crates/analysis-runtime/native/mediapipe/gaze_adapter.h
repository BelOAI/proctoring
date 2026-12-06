#ifndef PROCTORING_GAZE_ADAPTER_H
#define PROCTORING_GAZE_ADAPTER_H

#include <stddef.h>
#include <stdint.h>

#if defined(_WIN32)
#define PROCTORING_GAZE_EXPORT __declspec(dllexport)
#else
#define PROCTORING_GAZE_EXPORT __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* Copy any model bytes needed after returning. Return 0 with a non-null
 * owned handle, or an error with a null handle. Handles may move between
 * threads. Calls with a given handle are serialized by the caller. */
PROCTORING_GAZE_EXPORT int32_t proctoring_gaze_v1_create(
    const uint8_t *model, size_t model_len, void **handle);

/* Input is packed BGR 320 by 320. Return 0 with 478 normalized MediaPipe
 * landmarks as interleaved x,y,z floats and an independently validated gaze
 * confidence in [0,1]. Return 1 when no usable face is present, or -1 for an
 * inference error. Never retain pointers into caller-owned frame or output
 * buffers. Do not unwind across the ABI. */
PROCTORING_GAZE_EXPORT int32_t proctoring_gaze_v1_landmarks(
    void *handle, const uint8_t *bgr, size_t bgr_len,
    float *xyz, size_t xyz_len, float *confidence);

PROCTORING_GAZE_EXPORT void proctoring_gaze_v1_destroy(void *handle);

#ifdef __cplusplus
}
#endif
#endif
