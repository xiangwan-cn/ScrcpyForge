#include "cv_backend.hpp"
#include <array>
#include <atomic>
#include <chrono>
#include <opencv2/imgproc.hpp>
#include <algorithm>
#include <cmath>

extern "C" {
int32_t forge_gpu_backend_mode();
int32_t forge_gpu_score_map(const uint8_t *, int32_t, int32_t, int32_t,
                           const uint8_t *, int32_t, int32_t, int32_t, int32_t,
                           float *, size_t, uint64_t);
}
namespace {
using Clock = std::chrono::steady_clock;
enum Decision : int { Unknown, Probing, Cpu, Gpu };
// Exact dimensions matter: a GPU that wins for a small template may lose
// for a bigger one. A bounded table shares decisions across devices and
// templates of the same shape; unknown shapes beyond its limit stay on CPU.
struct Policy {
  std::atomic<uint64_t> key{0};
  std::atomic<int> decision{Unknown};
  std::atomic<uint64_t> cpu_us{0};
  std::atomic<unsigned> slow_streak{0};
};
std::array<Policy, 64> policies;
std::atomic<uint64_t> cpu_maps{0}, gpu_maps{0}, probes{0}, fallbacks{0};
// -1 unprobed, 0 no working GPU, 1 usable GPU.
std::atomic<int> availability{-1};

Policy *policy_for(const cv::Mat &image, const cv::Mat &templ) {
  // Four dimensions below 8192 and one channel flag fit in 57 bits.
  const auto key = (static_cast<uint64_t>(image.cols) << 43) |
                   (static_cast<uint64_t>(image.rows) << 29) |
                   (static_cast<uint64_t>(templ.cols) << 15) |
                   (static_cast<uint64_t>(templ.rows) << 1) |
                   (image.channels() == 3 ? 1 : 0);
  for (auto &policy : policies) {
    uint64_t current = policy.key.load();
    if (current == key || (current == 0 &&
        (policy.key.compare_exchange_strong(current, key) || current == key)))
      return &policy;
  }
  return nullptr;
}

bool eligible(const cv::Mat &image, const cv::Mat &templ) {
  const size_t positions = static_cast<size_t>(image.cols - templ.cols + 1) *
                           (image.rows - templ.rows + 1);
  const size_t area = templ.total();
  if (positions < 16384 || image.total() > 1048576 || area < 16 ||
      area > 4096 || positions > (128 * 1024 * 1024) / area)
    return false;
  // Avoid probing constant or almost constant templates repeatedly.
  cv::Scalar mean, deviation;
  cv::meanStdDev(templ, mean, deviation);
  return deviation.dot(deviation) >= 4.0;
}

int gpu_score(const cv::Mat &image, const cv::Mat &templ, cv::Mat &scores,
              uint64_t image_key) {
  scores.create(image.rows - templ.rows + 1, image.cols - templ.cols + 1, CV_32F);
  const int result = forge_gpu_score_map(image.ptr<uint8_t>(), image.cols, image.rows,
      static_cast<int32_t>(image.step), templ.ptr<uint8_t>(), templ.cols, templ.rows,
      static_cast<int32_t>(templ.step), image.channels(), scores.ptr<float>(),
      scores.total(), image_key);
  if (result == 1)
    availability.store(1, std::memory_order_relaxed);
  else if (result == 0 || result == -2)
    availability.store(0, std::memory_order_relaxed);
  return result;
}

void cpu_score(const cv::Mat &image, const cv::Mat &templ, cv::Mat &scores) {
  cv::matchTemplate(image, templ, scores, cv::TM_CCOEFF_NORMED);
}

double milliseconds(Clock::time_point start) {
  return std::chrono::duration<double, std::milli>(Clock::now() - start).count();
}

// Use the CPU result for the first request. Time the same workload after
// GPU warmup, including packing, transfers, dispatch and score readback.
// A speed-only comparison without checking the correlation map could change
// which coarse candidates make it to the final CPU verification.
void qualify(Policy &policy, const cv::Mat &image, const cv::Mat &templ,
             const cv::Mat &reference, double initial_cpu_ms, int mode) {
  try {
    cv::Mat gpu, cpu;
    const int warm = gpu_score(image, templ, gpu, 0);
    if (warm != 1) {
      policy.decision.store(warm == -1 || warm == -3 ? Unknown : Cpu);
      return;
    }
    probes.fetch_add(1, std::memory_order_relaxed);
    if (cv::norm(reference, gpu, cv::NORM_INF) > 0.004) {
      policy.decision.store(Cpu);
      fallbacks.fetch_add(1, std::memory_order_relaxed);
      return;
    }
    double fastest_cpu = initial_cpu_ms;
    double slowest_gpu = 0.0;
    for (int i = 0; i < 2; ++i) {
      auto start = Clock::now();
      cpu_score(image, templ, cpu);
      fastest_cpu = std::min(fastest_cpu, milliseconds(start));
      start = Clock::now();
      const int result = gpu_score(image, templ, gpu, 0);
      slowest_gpu = std::max(slowest_gpu, milliseconds(start));
      if (result != 1 || cv::norm(cpu, gpu, cv::NORM_INF) > 0.004) {
        policy.decision.store(result == -1 ? Unknown : Cpu);
        if (result != -1) fallbacks.fetch_add(1, std::memory_order_relaxed);
        return;
      }
    }
    // Demand a real margin rather than switching on timer noise. A forced
    // diagnostic GPU mode still requires the numerical comparison above.
    policy.cpu_us.store(static_cast<uint64_t>(fastest_cpu * 1000.0));
    policy.decision.store(mode == 2 || slowest_gpu < fastest_cpu * 0.85 ? Gpu : Cpu);
  } catch (...) {
    policy.decision.store(Cpu);
    fallbacks.fetch_add(1, std::memory_order_relaxed);
  }
}
}

void forge::coarse_scores(const cv::Mat &image, const cv::Mat &templ,
                          cv::Mat &scores, uint64_t image_key) {
  const int mode = forge_gpu_backend_mode();
  if (mode && availability.load(std::memory_order_relaxed) != 0 && eligible(image, templ)) {
    auto *qualified = policy_for(image, templ);
    if (!qualified) {
      cpu_score(image, templ, scores);
      cpu_maps.fetch_add(1, std::memory_order_relaxed);
      return;
    }
    auto &policy = *qualified;
    int decision = policy.decision.load();
    if (decision == Gpu) {
      int result = -2;
      const auto start = Clock::now();
      try { result = gpu_score(image, templ, scores, image_key); } catch (...) {}
      if (result == 1) {
        // A loaded GPU or changed power state can erase the startup gain.
        // Revert this shape after repeated slow dispatches, never mid-frame.
        if (mode == 1 && milliseconds(start) * 1000.0 >
            policy.cpu_us.load() * 1.15 + 200.0) {
          if (policy.slow_streak.fetch_add(1) >= 2)
            policy.decision.store(Cpu);
        } else {
          policy.slow_streak.store(0);
        }
        gpu_maps.fetch_add(1, std::memory_order_relaxed);
        return;
      }
      if (result != -1 && result != -3) policy.decision.store(Cpu);
      fallbacks.fetch_add(1, std::memory_order_relaxed);
    } else if (decision == Unknown && policy.decision.compare_exchange_strong(decision, Probing)) {
      const auto start = Clock::now();
      try {
        cpu_score(image, templ, scores);
        const double cpu_ms = milliseconds(start);
        qualify(policy, image, templ, scores, cpu_ms, mode);
      } catch (...) {
        policy.decision.store(Cpu);
        throw;
      }
      cpu_maps.fetch_add(1, std::memory_order_relaxed);
      return;
    }
  }
  cpu_score(image, templ, scores);
  cpu_maps.fetch_add(1, std::memory_order_relaxed);
}

extern "C" void forge_cv_backend_stats(uint64_t *values) {
  values[0] = cpu_maps.load(std::memory_order_relaxed);
  values[1] = gpu_maps.load(std::memory_order_relaxed);
  values[2] = probes.load(std::memory_order_relaxed);
  values[3] = fallbacks.load(std::memory_order_relaxed);
  values[4] = static_cast<uint64_t>(std::count_if(policies.begin(), policies.end(),
      [](const Policy &p) { return p.decision.load() == Gpu; }));
  values[5] = static_cast<uint64_t>(std::count_if(policies.begin(), policies.end(),
      [](const Policy &p) { return p.decision.load() == Cpu; }));
  values[6] = static_cast<uint64_t>(availability.load(std::memory_order_relaxed) + 1);
}
