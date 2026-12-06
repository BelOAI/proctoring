#include "gaze_adapter.h"
#include <stdlib.h>

int32_t proctoring_gaze_v1_create(
    const uint8_t *model, size_t model_len, void **handle) {
    if (model_len != 1 || model[0] != 42) {
        return -1;
    }
    *handle = malloc(1);
    return *handle ? 0 : -1;
}

int32_t proctoring_gaze_v1_landmarks(
    void *handle, const uint8_t *bgr, size_t bgr_len,
    float *xyz, size_t xyz_len, float *confidence) {
    if (!handle || bgr_len != 320 * 320 * 3 || xyz_len != 478 * 3) {
        return -1;
    }
    if (bgr[0] != 0) {
        return 1;
    }
    for (size_t point = 0; point < 478; ++point) {
        xyz[point * 3] = 0.5f;
        xyz[point * 3 + 1] = 0.5f;
        xyz[point * 3 + 2] = 0.0f;
    }
    xyz[263 * 3] = xyz[33 * 3] = 0.4f;
    xyz[249 * 3] = xyz[7 * 3] = 0.6f;
    xyz[390 * 3 + 1] = xyz[163 * 3 + 1] = 0.45f;
    xyz[373 * 3 + 1] = xyz[144 * 3 + 1] = 0.55f;
    *confidence = 0.75f;
    return 0;
}

void proctoring_gaze_v1_destroy(void *handle) {
    free(handle);
}
