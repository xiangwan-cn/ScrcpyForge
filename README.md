# ScrcpyForge

[简体中文](README_CN.md) | English

ScrcpyForge is a cross-platform Android automation runtime built on ADB,
scrcpy 5.0.1, FFmpeg, and embedded Lua 5.4. A headless daemon owns every device
and media/control socket, while the desktop UI, CLI, browser UI, and other
clients use one versioned local REST/WebSocket API.

## Features

- USB and wireless-ADB discovery, including pairing-code setup and
  paired-device mDNS discovery.
- H.264, H.265, and AV1 scrcpy video sessions with latest-frame delivery.
- Linux VA-API decoding with software fallback; CPU frames remain available for vision and previews.
- Optional cross-vendor GPU coarse template matching using wgpu and the native graphics driver, with measured CPU fallback and exact CPU refinement.
- Ready devices retain their scrcpy session, with five-second previews by default.
  Idle suspends decoding while preserving the server and forwarded transport.
- Desktop, template-capture browser page, CLI, and headless API workflows.
- Per-device Lua automation with native template matching and input control.
- Fixed device capture presets with latest-frame script processing and independent preview scheduling. Scripts may declare `-- @capture_size long_edge=1280` (or a short edge/native size) while retaining the selected preset's FPS and bitrate.
- Real-time JPEG WebSocket preview, five-second preview, or preview disabled.
- Portable runtime paths with no build-machine or device-specific settings.

## Requirements

- Rust stable toolchain and a C/C++ compiler.
- `adb` available on `PATH` (or set `SCRCPYFORGE_ADB`).
- FFmpeg development/runtime libraries supported by `ffmpeg-next`.
- OpenCV headers and libraries required by the native vision bridge.
- An Android device with USB debugging or wireless debugging enabled.

The exact FFmpeg/OpenCV package names vary by operating system and
distribution. The scrcpy server is not committed to the repository; fetch the
pinned official v5.0.1 artifact before starting a session.

## Quick start

```sh
git clone https://github.com/xiangwan-cn/ScrcpyForge.git
cd ScrcpyForge
./tools/fetch-server.sh
cargo build --release --workspace
./target/release/forge-daemon
```

In another terminal:

```sh
cargo run -p forge-cli -- scan
cargo run -p forge-cli -- devices
cargo run -p forge-desktop
```

The daemon listens on `127.0.0.1:27180` by default. An explicitly configured
The optional LAN template web mode is configured in `network.json` and uses its own token. A non-loopback full-control listener requires `SCRCPYFORGE_AUTH_TOKEN` and a TLS reverse proxy. The bundled browser page is limited
to template acquisition. Device discovery groups verified transports by
physical identity and preserves the active session's route.

## Typical workflow

1. Start the daemon; it scans for connected devices automatically.
2. For an unpaired device, choose **Wireless pairing** in the desktop client
   or use the API and enter Android's six-digit pairing code.
3. The daemon starts and retains a scrcpy session for each ready device. Idle
   suspends decoding; previews and scripts resume the same server and transport.
4. Preview defaults to one frame every five seconds; choose another preview or
   performance profile only when needed.
5. Run a named Lua script or submit Lua source through the API.
6. Observe script logs and lifecycle events over `/api/v2/events`.

The explicit session start endpoint remains available for retries or clients
that want to override capture options:

```sh
curl -X POST http://127.0.0.1:27180/api/v2/sessions/DEVICE_SERIAL/start \
  -H 'content-type: application/json' \
  -d '{"profile":"eco"}'
```

See [API.md](API.md) for every endpoint and request shape. See
[LUA_API.md](LUA_API.md) and `scripts/example_all_api/script.lua` for Lua
automation.

## Components

- `forge-core`: ADB discovery, session lifecycle, decoding, vision, control,
  and Lua runtime.
- `forge-daemon`: REST/WebSocket backend and integration boundary.
- `forge-cli`: portable command-line API client.
- `forge-desktop`: standalone desktop client.

The daemon is the only owner of ADB and scrcpy sockets. Clients can restart or
coexist without terminating active device sessions.

Wireless scans skip already connected transports. Healthy sessions stay alive
while idle, with decoding suspended. Startup compares the remote server SHA-256
and uploads only a missing or different artifact. Only a fresh upload enables
scrcpy startup screen power-on; recovery using an existing server is passive.

## Configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| `SCRCPYFORGE_ADDR` | `127.0.0.1:27180` | Daemon listen address; also used by the CLI. |
| `SCRCPYFORGE_API` | `http://127.0.0.1:27180/api/v2` | Desktop launch helper API URL. |
| `SCRCPYFORGE_ADB` | `adb` | ADB executable path or command name. |
| `SCRCPYFORGE_SERVER_JAR` | auto-discovered | scrcpy server v5.0.1 artifact. |
| `SCRCPYFORGE_DATA_DIR` | platform user-data directory | Root for mutable runtime data. |
| `SCRCPYFORGE_SCRIPTS_DIR` | `<data>/scripts` | Named Lua script packages. |
| `SCRCPYFORGE_TEMPLATES_DIR` | `<data>/templates` | Saved image regions/templates. |
| `SCRCPYFORGE_ADB_TIMEOUT_MS` | `15000` | Timeout for one ADB subprocess command. |
| `SCRCPYFORGE_MDNS_TIMEOUT_MS` | `2000` | One mDNS discovery wait, clamped to 500–4000 ms. |
| `SCRCPYFORGE_CV_THREADS` | host-dependent, max `4` by default | OpenCV matching thread budget. |
| `SCRCPYFORGE_CV_BACKEND` | `auto` | Select CPU or GPU coarse correlation after a same-shape correctness and timing probe. `cpu` disables GPU probing; `gpu` is a diagnostic override that still checks correctness and falls back on errors. Does not change capture size or FPS. |
| `SCRCPYFORGE_DECODE_THREADS` | host parallelism capped at `2` | FFmpeg decoder thread count per session. |
| `SCRCPYFORGE_CAPTURE_PROFILE` | `eco` | Default fixed capture preset: `eco` (720p short edge/15 FPS/2 Mbps), `balanced` (960p short edge/30 FPS/4 Mbps), or `realtime` (native display/60 FPS/8 Mbps). The device aspect ratio determines the scrcpy long-edge limit at startup. Saved per-device choices take precedence over the default. |
| `SCRCPYFORGE_DECODE_THREAD_TYPE` | `slice` | FFmpeg threading mode (`slice`, `frame`, or `none`). |
| `SCRCPYFORGE_HWDEC` | `auto` | On Linux, try VA-API and fall back to software. Accepts `auto`, `vaapi`, or `disabled`. |
| `SCRCPYFORGE_VAAPI_DEVICE` | FFmpeg auto-detection | Optional DRM render-node path for VA-API. |
| `SCRCPYFORGE_AUTH_TOKEN` | unset | Optional; when set, protects all non-public API routes with a Bearer token (at least 16 bytes). |
| `SCRCPYFORGE_FONT` | platform CJK font discovery | Optional UI font file. |
| `RUST_LOG` | daemon info logs | Standard tracing filter. |

Portable bundles may place `scripts/`, `templates/`, and
`resources/scrcpy-server-v5.0.1.jar` beside the executable. The repository
ignores user scripts and their image assets except for the portable API example.

## Automation and performance

Each device has an independent Lua state. Frame delivery uses a replaceable
latest-frame slot: if a callback is slower than the video stream, old pending
frames are discarded instead of accumulating latency. Frames stay in I420 after
decoding; RGB and JPEG are generated lazily only when vision or preview needs
them. Static screens do not wake the frame callback unless a script explicitly
sets a rescan interval.

Declarative vision scripts scan the full frame on every callback until a target
has three nearby-position hits. They then save a device-scoped ROI sized at
twice the template width and three times its height under the named script
directory and use only that ROI. Each device gets a separate state file, so
devices cannot reuse one another's learned positions and moving the script
directory moves the learned state with it. Misses never expand the ROI or fall
back to a full scan; delete the corresponding device state file to relearn. Cooldown is disabled by default; when configured, only a
successful action starts it.
A script may opt into periodic checks of a
static latest frame without building a historical frame queue.

Scripts automatically consume the newest frame at the actual capture cadence;
there is no separate script profile. Preview profiles remain independently configurable. Performance depends on the host, encoder, transport,
frame dimensions, templates, and scene; no model-specific tuning is selected at
compile time or runtime.

## Documentation

- [Local API v1](API.md)
- [Lua API](LUA_API.md)
- [Architecture](ARCHITECTURE.md)
- [Performance validation](PERFORMANCE.md)

## Security

The default control API listens on loopback. To enable LAN template acquisition,
copy `network.example.json` to `~/.config/scrcpyforge/network.json`, set
`lan.enabled`, the LAN DNS hostname, and a private token, then restrict the file
to the current user (`chmod 600`). `SCRCPYFORGE_NETWORK_CONFIG` can select another
file. LAN connections must come from private/link-local addresses and use the
configured hostname; the web page prompts for the token. Only device state,
frame acquisition and template saving are available over this LAN entry. The
full control API remains local. Use a strong token and TLS for untrusted LANs;
short tokens are rate-limited but are not a substitute for HTTPS. Omit or disable
`lan` to keep loopback-only operation. A separately configured non-loopback
control listener still requires a strong `SCRCPYFORGE_AUTH_TOKEN`.

## License

The Rust crates are licensed under MIT. The downloaded scrcpy server remains
subject to the upstream scrcpy license.
