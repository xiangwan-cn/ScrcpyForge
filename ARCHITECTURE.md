# Architecture

```text
f-mon page / standalone UI / CLI
              |
       REST + WebSocket API
              |
          forge-daemon
              |
   device manager + event bus
     /          |          \
   ADB     scrcpy session   Lua runtime
             /       \
       video backend  control socket
```

The daemon is the single owner of devices and scrcpy sessions. Frontends can be
restarted independently and multiple clients can observe the same session.

The device inventory separates raw ADB transport state from usable Android
display devices (`manager/inventory.rs`). Display and identity probes are
cached per transport, including unsupported devices. Only confirmed eligible
routes enter device grouping, automatic capture and frontend card lists;
unavailable connections are reported as compact diagnostic counts.

Each device owns a bounded runtime: the async socket reader only parses packets,
a named decoder worker owns FFmpeg, a latest-frame slot feeds one Lua worker,
and a bounded InputWriter serializes control messages. The script slot is
latest-only and injects the newest already-decoded frame when a run attaches;
the worker can recheck that frame at a configured low rate when scrcpy has no
new packet; the default path waits for a new frame or cancellation without a
timer.

The session module follows those ownership boundaries:

- `session.rs`: per-device coordination and shutdown.
- `session/options.rs`: capture/preview configuration and server version.
- `session/transport.rs`: ADB forwards, server handshake, startup rollback.
- `session/video_flow.rs`: ordered packets, stream resets and decoder ownership.
- `session/frames.rs` and `frames/metrics.rs`: demand, frame generations,
  latest-only slots and rolling counters.
- `session/input.rs`: control message serialization, deadlines and run validity.

Session shutdown is explicit and idempotent; it terminates the server, input
writer, frame delivery and ADB forwards even while clients still hold session
references.

Frame demand has three states: `active` while a script or preview lease exists,
`idle_grace` for a short warm period, and `suspended` after demand disappears.
Suspended sessions keep the logical entry and scrcpy transport while dropping
media before FFmpeg, invalidating the old frame slots and releasing the decoder.
New demand uses scrcpy's video-reset control message and waits for a new session
header and keyframe, including on a static screen. Returning during the warm
grace period preserves the existing reference chain. No old keyframe is replayed
with missing delta frames. The connected-device scan recreates a dead session;
automatic deep-idle termination of the phone-side encoder is not implemented.
New sessions use the five-second preview mode; an explicit preview or script
lease wakes decoding.

## Cross-platform boundary

All process invocation uses argument arrays, never a platform shell. Runtime
paths come from configuration. The current portable decoder uses FFmpeg. Frames
remain in compact I420 after decoding; RGB and JPEG are generated lazily and
cached only when vision or a preview client requests them. This avoids a full
color conversion on every frame when preview is disabled.

Capture profiles are fixed (`eco`, `balanced`, `realtime`). The default is
eco, 720-pixel short edge, 15 FPS, 2 Mbps. Balanced uses short-edge 960p/30 FPS and realtime uses native display/60 FPS. The daemon resolves the long-edge argument from each device’s logical display size, checks encoder geometry, and disables encoder-error downsizing. Manual per-device capture choices are persisted and only switch while scripts are stopped. Scripts follow the capture stream; preview scheduling and vision backend selection
can adapt without changing capture geometry. An optional Lua header declares
script-owned geometry before execution; it does not change preset FPS/bitrate
or the saved per-device choice. Device-scoped operation locks serialize script
and capture transitions, while unrelated devices proceed concurrently. An
idle script-owned session restores the preset, guarded by its session ID.

`cv_backend.cpp` selects the coarse correlation backend; `cv/gpu/` owns the
optional wgpu compute context and shader. Large score maps can run on GPU
after a same-shape numerical and timing check. A single bounded workspace is
shared across devices; busy, unavailable, or slow GPU workloads use OpenCV.
The GPU receives the reduced search image, not a second full-resolution RGB
copy. Candidate refinement, ROI searches and thresholds remain on CPU. This is
not direct zero-copy import of FFmpeg hardware decode surfaces.

## Lua

Lua 5.4 is embedded with a vendored runtime. Scripts receive a `forge` table:

- `forge.serial()`
- `forge.log(message)`
- `forge.wait(milliseconds)`
- `forge.tap(x, y, radius)`
- `forge.swipe(x1, y1, x2, y2, duration_ms)`
- `forge.text(value)`
- `forge.key(code)`
- `frame:find`, `frame:find_fast`, `frame:find_first`, `frame:find_candidates`, `frame:find_multiscale`
- `frame:pixel`, `frame:save`, `frame:crop`

Cancellation is cooperative and checked by every API call and wait interval.
`forge.wait` remains available for ordinary sequential scripts; frame-driven
vision policies use per-target cooldowns so a callback never sleeps for a
business delay. Computer-vision functions remain native Rust/OpenCV operations
exposed to Lua, so image processing does not execute in the interpreter.

`forge.vision.compile` builds a reusable policy plan. Native template caches are
invalidated when a template file is overwritten. Color matching is available
for color-sensitive targets, while `find_gray` and `find_fast_gray` operate
directly on the I420 Y plane and avoid full-frame RGB conversion. Color searches
can convert only an even-aligned ROI. Candidates return one best result per
template, so the policy layer can compare targets without priority-order early
return. Declarative vision has two search paths: full-frame matching until
three nearby-position hits establish a persistent ROI, then matching only
inside that ROI. The saved ROI is device-scoped, twice the template width by
three times its height; misses do not expand it or fall back to a full-screen
search. Devices using the same script keep separate state files.

Frame-driven scripts define `on_frame(frame)`. Delivery is a single replaceable
slot: while a callback runs, older pending frames are discarded and the next
callback always receives the newest frame. This bounds latency and memory. The
consumer claims the slot under the same lock as publication, so replacing an
unconsumed frame is counted independently of timer rescans or an in-flight
callback.
Preview has its own performance profile and lossy WebSocket channel, independent
from script delivery. A `VideoFrame` caches its JPEG with a single initialization
path so multiple preview clients share the encoded bytes. `five_seconds` emits
one preview every five seconds, and `off` performs no preview JPEG encoding.
The desktop frontend reports the cards intersecting its scroll viewport; the
backend keeps realtime sockets and five-second JPEG requests only for those
cards while the window is visible.
The daemon reports rolling five-second FPS, recent P50/P95 callback latency,
latest-frame sequence/rescans, input completion timing, publish timing, video
errors and dropped-frame counts through the aggregate `/api/v2/metrics` route
and the per-session metrics route. Stable session state stays in `/state`, so
rolling counters do not invalidate its ETag.
Lua has a 64 MiB memory limit, instruction-level cooperative cancellation and a
five-second cooperative callback deadline. Native OpenCV and blocking host
calls are not preemptible until they return. Every captured frame replaces the
latest-only script slot; slow callbacks skip pending frames instead of creating
a queue or changing capture geometry.

### Built-in Web console

The daemon embeds the Web shell, CSS and small ES modules and applies the same
API authentication middleware. The LAN allowlist exposes the supported console
operations only. A visible real-time Web workspace subscribes to bounded H264 access units,
independently of the decoded FrameHub, and remuxes them with existing
libavformat into fragmented MP4. Native browser MSE handles decoding.
No packet copy or muxer exists without direct viewers. A lagged or changed
stream ends at the HTTP boundary instead of delivering obsolete deltas.
H264 uses scrcpy's native two-second keyframe interval. The bounded GOP
cache covers the supported capture rates within its byte budget. A browser
joining a shared stream waits for a natural keyframe; browser demand alone
does not reset an active decoded stream. Browser playback counters are
sampled on a low-frequency timer only while direct preview is active.
The optional Web match-box overlay observes successful results already returned
by the Lua template matching APIs. Per-session latest-only diagnostics are
bounded and independent of the shared PD event channel. The JPEG frame sequence
or the actual per-response MP4 presentation timeline identifies the displayed
frame. A recent positive result may briefly remain as an explicitly dashed,
historical box; a subsequent real failed scan clears it. Unmapped results
update diagnostic status only. Closing the overlay
releases both subscriptions without changing capture or script demand.
Other preview modes and unsupported direct playback use conditional latest
JPEGs with at most one in flight; no change is made to the shared session
preview mode. Browser controls carry a session ID and displayed geometry, and
share the device operation lock with script/capture transitions. Manual touches,
keys, text and screen-power commands also work during a script, through its
same serialized control writer; rotation is locked to preserve script geometry.
Template selection explicitly retains a bounded, expiring decoded frame and uses the
existing atomic PNG writer. Browser events subscribe to the existing broadcast
channel through a bounded HTTP stream. There is no separate Web process,
decoder, periodic preview producer or event history when the console is unused.
