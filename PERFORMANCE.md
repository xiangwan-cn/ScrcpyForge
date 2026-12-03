# Performance validation

Performance depends on host CPU, device encoder, transport, frame dimensions,
template size, and scene complexity. Published results should therefore record
all of those variables instead of treating one device as a universal baseline.

For a reproducible recognition ceiling test:

1. Put the benchmark and its template in a local ignored script directory.
2. Select the `realtime` capture preset and turn preview off.
3. Use single-scale, full-screen matching without cooldown or ROI tracking.
4. Record decoded/script FPS, mean and P95 match time, dropped frames, control
   dispatch time, and end-to-end visual response separately.
5. Repeat with color and I420 gray matching when the target does not require
   color information.

Production scripts follow the fixed capture preset and consume the newest decoded
frame when ready. Prefer ROI tracking
when the workflow permits it, and enable preview only when an operator needs it;
preview JPEG encoding is intentionally independent from script processing.

## Compute backend comparison

The default capture preset is fixed at a 720-pixel short-edge ceiling and 15 FPS.
An optional script header changes geometry only, before the script starts; a
matching session is reused, and preset FPS/bitrate still apply. The
adaptive vision backend is independent of this preset. Small learned ROIs use
exact CPU matching; large coarse correlation maps may use the optional wgpu
backend (Vulkan, DX12 or Metal as available). No OpenCL driver is required.
Software adapters are excluded. Each eligible shape is qualified against the
same CPU score map and only enabled in `auto` when warmed GPU timings including
packing/readback are at least 15% faster. A busy, unavailable, failed, or
repeatedly slow GPU falls back to CPU. Full-resolution candidate verification
remains on OpenCV; no GPU scores directly authorize a script action.
The shared compute workspace uses memory-oriented allocation hints and is
released by the existing device polling loop after 30 seconds without GPU
matching. Qualified workload decisions remain cached, so it can reopen on demand.

Run the identical native-path benchmark in separate processes:

```sh
SCRCPYFORGE_CV_THREADS=2 SCRCPYFORGE_CV_BACKEND=cpu cargo test --release -p forge-core vision_backend_benchmark -- --ignored --nocapture
SCRCPYFORGE_CV_THREADS=2 SCRCPYFORGE_CV_BACKEND=auto cargo test --release -p forge-core vision_backend_benchmark -- --ignored --nocapture
SCRCPYFORGE_TEST_GPU=1 cargo test --release -p forge-core gpu_score_map_matches_reference_when_requested
```

The last command requires an actual compatible GPU, and fails if none is
available. CPU-only builds can use `cargo build --release -p forge-daemon
--no-default-features`. The `vision_acceleration` capability counters report
actual selected coarse maps, not just whether a driver was detected.

The desktop client marks only cards intersecting the scroll viewport as preview
consumers. Scrolling a card away releases its WebSocket lease and prevents its
five-second screenshot request until it returns; a hidden or unfocused window
releases every lease.

When all consumers release their leases, a session remains warm briefly and
then enters `suspended`: encoded packets are discarded before FFmpeg, the
decoder resources and old frames are released, and no RGB/JPEG work runs.
The phone-side scrcpy server and forwards remain connected. A new demand during
the warm grace period preserves the reference chain; after suspension it
requests a fresh session header/keyframe through the control channel. Measure
warm and suspended resume separately. Suspended host decoding does not imply
the phone-side encoder is stopped or that device energy consumption is zero.

The runtime exposes `SCRCPYFORGE_CV_THREADS` and
`SCRCPYFORGE_DECODE_THREADS`/`SCRCPYFORGE_DECODE_THREAD_TYPE` so a multi-device
host can keep OpenCV and FFmpeg within one CPU budget. `SCRCPYFORGE_ADB_TIMEOUT_MS`
puts a bound on control-plane subprocesses. `/api/v2/state` contains stable
session state, while `/api/v2/metrics` contains rolling counters. Compare
`latest_frame_age_ms`, `last_publish_us`, `script_rescans`, `input_failures`,
and video error counters before tuning a matching threshold.

For energy measurements, hold device brightness, network, temperature, and
scene constant. Compare ten-minute windows with no consumers, a hidden Web
page, and an active script. On Linux record CPU time and the powercap
`energy_uj` delta when available; on Android record the scrcpy/MediaCodec
process state and a fixed Perfetto or batterystats window. Report repeated runs
with the exact profile and frame dimensions instead of inferring savings from
FPS alone.

For tracking A/B runs, compare full-screen matching with tracking enabled on the
same captured frames. Include a static screen after script attach, a target move
of 10/50/150 pixels, a two-frame local miss, a geometry change, and a target
that remains visible after a tap. Accept the ROI path only when true hits and
false taps are no worse than the full-screen baseline and the recovery counters
show the expected global search until the persistent ROI is learned, followed
by strictly local searches. Moving outside a learned ROI must not trigger an
unconfigured full-screen search; clear that device's ROI state to relearn.
