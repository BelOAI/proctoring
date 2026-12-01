#include <opencv2/objdetect.hpp>
#include <opencv2/core.hpp>
#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cmath>
#include <utility>
#include <exception>

#if defined(_WIN32)
#define BELOAI_EXPORT __declspec(dllexport)
#else
#define BELOAI_EXPORT __attribute__((visibility("default")))
#endif

namespace {
constexpr std::size_t kFrameBytes = 320u * 320u * 3u;
}

extern "C" {
BELOAI_EXPORT int beloai_yunet_create(const char* model_path, void** output) {
    if (!model_path || !output) return 1;
    *output = nullptr;
    try {
        auto detector = cv::FaceDetectorYN::create(model_path, "", cv::Size(320, 320), 0.60f, 0.30f, 32);
        if (!detector) return 2;
        *output = new cv::Ptr<cv::FaceDetectorYN>(std::move(detector));
        return 0;
    } catch (...) { return 3; }
}

BELOAI_EXPORT void beloai_yunet_destroy(void* handle) {
    delete static_cast<cv::Ptr<cv::FaceDetectorYN>*>(handle);
}

BELOAI_EXPORT int beloai_yunet_detect(void* handle, const std::uint8_t* bgr,
                                      std::size_t length, std::uint8_t* count,
                                      float* strongest_score) {
    if (!handle || !bgr || !count || !strongest_score || length != kFrameBytes) return 1;
    *count = 0;
    *strongest_score = 0.0f;
    try {
        // Borrow the caller's pixels only for this synchronous invocation.
        cv::Mat image(320, 320, CV_8UC3, const_cast<std::uint8_t*>(bgr));
        cv::Mat faces;
        auto* detector = static_cast<cv::Ptr<cv::FaceDetectorYN>*>(handle);
        (*detector)->setInputSize(image.size());
        (*detector)->detect(image, faces);
        if (faces.empty()) return 0;
        const int rows = std::min(faces.rows, 32);
        float strongest = 0.0f;
        for (int row = 0; row < rows; ++row) {
            const float score = faces.at<float>(row, 14);
            if (!std::isfinite(score) || score < 0.0f || score > 1.0f) return 2;
            strongest = std::max(strongest, score);
        }
        *count = static_cast<std::uint8_t>(rows);
        *strongest_score = strongest;
        return 0;
    } catch (...) { return 3; }
}
}
