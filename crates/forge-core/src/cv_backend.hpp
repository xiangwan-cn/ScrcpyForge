#pragma once
#include <cstdint>
#include <opencv2/core.hpp>

namespace forge {
// Only coarse, potentially expensive score maps are candidates for acceleration.
// The full-resolution refinement, thresholds and action coordinates stay on CPU.
void coarse_scores(const cv::Mat &image, const cv::Mat &templ, cv::Mat &scores,
                   uint64_t image_key);
}
