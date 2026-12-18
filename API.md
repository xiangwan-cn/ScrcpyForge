# Local API v2

Default local base URL: `http://127.0.0.1:27180/api/v2`. Optional trusted-LAN Web console access uses the hostname and token in `~/.config/scrcpyforge/network.json`. It exposes the supported browser operations, not the unrestricted local integration API.

All request and response bodies are JSON unless a route states otherwise.

API v2 is the current contract. It does not expose a v1 route alias. Aggregate
metrics use stable device IDs, pairing returns an explicit JSON result, and
state includes the recent-run list without a separate compatibility flag.
Serials are path parameters and must be URL-encoded (wireless and IPv6 serials
can contain `:`, `[` and `]`). Successful action-only responses generally use
`204 No Content` or `202 Accepted`.

Errors use an HTTP status and the form:

```json
{"error":{"code":"invalid_request","message":"human-readable message","request_id":"…"}}
```

Every response carries an `X-Request-Id` header. Include it when reporting a
failure so the matching server log entry can be located without exposing
request bodies or credentials.

`400` is used for invalid input, `404` for a missing device/session/script,
`409` for a state conflict, `429` for a busy or rate-limited request, and
`500` for an unexpected server error (whose response message is deliberately
generic; details are logged server-side). The daemon accepts at most 512 KiB per
request body; scripts are limited to 512 KiB, text input to 4 KiB, swipe and
long-press duration to 60 seconds, tap randomization radius to 4096 pixels,
and multi-touch to 10 pointers. Named script directories are limited to 128
bytes and template paths to 1024 bytes.

The default listener is `127.0.0.1:27180`. An explicit non-loopback
listener requires `SCRCPYFORGE_AUTH_TOKEN` (at least 16 ASCII graphic bytes).
Protect remote deployments with TLS, normally through a reverse proxy. Every
non-public route, including WebSocket upgrades, requires the bearer token when
configured. Local tokenless requests require a loopback Host and matching
browser Origin. Health and the root UI with its exact static assets remain public.

## Service

### `GET /health`

Returns service state, crate version, and the effective Web console URL. The URL comes from the configured LAN hostname when enabled, otherwise the actual local listener.

```json
{"status":"ok","version":"0.1.0","web_url":"http://127.0.0.1:27180/"}
```

LAN web mode restricts non-loopback clients to private/link-local TCP peers and the configured hostname. All non-public console routes require the configured LAN bearer token. Named script operations and typed browser control are available; raw Lua submission, unrestricted integration input and daemon shutdown remain outside the LAN allowlist.

### `GET /capabilities`

Returns the API version, scrcpy server version, codecs, vision modes, Lua
version, preview modes and profiles, fixed capture profiles, ETag support,
and latest-frame script delivery (`script_delivery: "latest_capture_frame"`).

`capture_profiles` contains the three fixed presets. `default_capture_profile`
and `default_capture` reflect the configured preset and its short-edge ceiling/FPS/bitrate (`short_edge: null` means native). Per-session `capture.max_size` is the resolved scrcpy long-edge argument, zero for unscaled native capture. `capture.script_size_override` indicates a script-owned geometry different from the preset; the profile, FPS and bitrate are unchanged.
`script_capture_size` lists the supported Lua header size modes.
`vision_acceleration` reports the configured compute mode, GPU availability
after probing, number of coarse score maps actually used from CPU/GPU,
qualification probes, fallbacks, and qualified CPU/GPU workload shapes.
`gpu_workspace_active` distinguishes an allocated GPU workspace from a
previously qualified device whose idle resources have been released.
These process-wide diagnostic counters do not count GPU warmup maps or small
ROI matches and do not change the capture configuration.

### `GET /state`

Returns one consistent snapshot for devices, running sessions, active script
runs, and available named scripts. Session entries contain only stable state,
including the current preview mode, decoded dimensions (`frame_width`,
`frame_height`), `video_codec`, and `requested_screen_power` (the last command, not an Android
physical-display acknowledgement). The root includes the default capture profile
and saved per-device capture preferences. Rolling counters and frame identity are served by the aggregate `/metrics`
endpoint. Desktop and browser clients should prefer these two aggregate
endpoints over issuing one request per device during refresh. The response
includes an `ETag`; send it as `If-None-Match` to receive `304 Not Modified`
when the stable state has not changed.

```json
{
  "devices": [],
  "excluded_transports": {"offline": 0, "unauthorized": 0, "unsupported": 0, "checking": 0, "unknown": 0},
  "sessions": [],
  "runs": [],
  "scripts": ["example_all_api"],
  "script_catalog_available": true
}
```

`devices` contains only confirmed online capture devices. The separate
`excluded_transports` object counts unavailable, unauthorized, unsupported,
unconfirmed, or unknown ADB connections without exposing them as devices.
Its values count transports (not physical phones) and participate in the
state ETag. Clients should show these counts as a compact diagnostic rather
than allocate preview or script cards for them.

### `GET /metrics`

Returns the current metrics for every tracked session as an object keyed by
stable `device_id`. This representation is intentionally separate from `/state`, so its
rolling FPS, frame sequence, and counters can update without invalidating the
stable state ETag.

```json
{"DEVICE_ID":{"decoded_fps":59.8,"latest_frame_seq":1200,"activity_state":"active"}}
```

### `POST /shutdown`

Requests graceful daemon shutdown. Returns `202 Accepted`.

## Devices

### `GET /devices`

Returns the most recent device snapshot. The daemon refreshes it every five
seconds.

```json
[
  {
    "serial":"DEVICE_SERIAL",
    "device_id":"sf-OPAQUE_PHYSICAL_ID",
    "aliases":[],
    "state":"device",
    "product":"product_name",
    "model":"model_name",
    "transport_id":"1",
    "wireless":false
  }
]
```

`state` is `device` in the published inventory. ADB's raw online status is
not sufficient: a valid Android display size must be confirmed first. Optional
ADB metadata fields may be `null`. Verified ADB transports for the same physical
phone are grouped into one `device_id`; `serial` is its current selected
transport and `aliases` lists other known connection names/endpoints. Device
and session routes accept the stable ID or an unambiguous current transport
name. An active session retains its route while it remains online. Identity
and display probes are cached by exact transport, including negative results.
Unverified identities require a second successful display probe before a
transport fallback is admitted, and an unverified alternative to an exact
verified advertised endpoint is withheld. Unrelated same-model phones are not
merged.

### `POST /devices/scan`

Refreshes ADB devices, tries paired wireless-debugging mDNS endpoints when
appropriate, and returns the new device array.

### `POST /devices/connect`

Connects a reachable wireless ADB endpoint, rescans, and returns the device
array only after the requested endpoint appears in the confirmed inventory.
If still being checked, it may appear on a subsequent scan. An already
connected mDNS alias does not need a second IP transport.

```json
{"endpoint":"192.168.1.10:5555"}
```

### `GET /devices/pairing-services`

Discovers Android wireless-debugging pairing services advertised as
`_adb-tls-pairing._tcp`. The response can be empty when mDNS is unavailable;
clients should allow manual entry of the pairing endpoint shown by Android.

```json
[
  {"name":"adb-123456","endpoint":"192.168.1.10:37123"}
]
```

### `POST /devices/pair`

Pairs with the endpoint shown by Android's “Pair device with pairing code”
dialog. The code must contain exactly six digits. The daemon sends it to
`adb pair` over standard input, never as a command-line argument.

```json
{"endpoint":"192.168.1.10:37123","code":"123456"}
```

After pairing, the daemon waits for ADB's automatic connection. If necessary,
it discovers the separate `_adb-tls-connect._tcp` endpoint for the same host,
connects it, and returns an object containing the refreshed `devices` array
and a `connected` boolean. When `connected` is false, pairing succeeded but
clients should request the separate connection address. Pairing and
connection ports are not interchangeable. The state
response includes recent script terminal/error records and a script catalogue
availability flag; session IDs also scope frame validators across reconnects.

### `GET /devices/{serial}/screenshot`

Returns an ADB screenshot as `image/png`. This route does not require a running
scrcpy session.

### `POST /devices/{serial}/input`

Sends one input action. Tap, swipe, text, and key use the scrcpy control socket
when a session exists; ADB is used only when no session is running. Returns
`204 No Content`.

```json
{"type":"tap","x":320,"y":640}
```

```json
{"type":"swipe","x1":100,"y1":500,"x2":100,"y2":100,"duration_ms":300}
```

```json
{"type":"text","value":"hello world"}
```

```json
{"type":"key","code":4}
```

## Sessions

A session launches the pinned scrcpy server on one device, establishes video
and control sockets, and starts FFmpeg decoding.

### `GET /sessions`

Returns the serials of running sessions.

```json
["DEVICE_SERIAL"]
```

### `POST /sessions/{serial}/start`

All fields are optional. Unknown codec strings return `400`.

```json
{
  "profile":"eco"
}
```

The server jar is selected by daemon configuration (`SCRCPYFORGE_SERVER_JAR`)
and cannot be supplied by a request. Defaults are H.264, short-edge ceiling 720p, 2 Mbps, 15 FPS, automatic encoder, and stay-awake disabled. `profile`
may be `eco`, `balanced`, or `realtime` to
select the corresponding fixed capture defaults; omitted `profile` uses the
saved per-device preset, or the configured default (eco). `auto` is not a capture preset; it
remains a preview scheduling mode only. Explicit `max_size` overrides the preset with a long-edge limit (zero for native); the daemon normally derives the limit from the logical display size. Explicitly supplied size, bitrate,
or FPS values take precedence. Starting an already-running session is
idempotent and returns its actual `capture` settings; it does not resize or
restart the stream. Stop and start the session to change its capture preset.
The daemon automatically starts a default session when a connected
device is discovered; this endpoint remains available for an explicit retry or
capture override. New sessions use `five_seconds` preview mode by default.

```json
{"device_name":"Android device","codec":"H264"}
```

### `POST /sessions/{serial}/stop`

Stops the device script first, then shuts down the session and its ADB forward.
Returns `204`, or `404` when no session exists.

### `POST /sessions/start-all`

Starts default sessions concurrently for every device in the current snapshot.
Connected devices are normally started automatically; this endpoint is useful
for an explicit retry after a manual stop or a startup failure.

```json
{"started":["SERIAL_A"],"failed":{"SERIAL_B":"error message"}}
```

### `POST /sessions/stop-all`

Stops every tracked script and session, including sessions whose device has
already disappeared from the latest ADB scan. Returns `204 No Content`.

### `POST /sessions/{serial}/capture-profile`

```json
{"profile":"balanced"}
```

Presets: `eco` (short edge 720p/15 FPS), `balanced` (short edge 960p/30 FPS),
`realtime` (native/60 FPS). Saves the selection by physical device ID in
`capture-profiles.json` under the daemon data directory. A different preset
rebuilds the session while preserving preview settings; a running script
returns `409` and must be stopped first. A failed rebuild retains the saved
choice for the next automatic connection. Encoder-error downsizing is disabled.

### `POST /sessions/{serial}/preview-mode`

```json
{"mode":"realtime"}
```

Modes are `realtime`, `five_seconds`, and `off`. An unknown value returns `400`.
Returns `204 No Content`.

### `POST /sessions/{serial}/preview-profile`

Sets JPEG preview performance independently of capture and scripts.

```json
{"profile":"eco"}
```

Profiles are `auto`, `eco`, `balanced`, and `realtime`. Returns `204`.

### `GET /sessions/{serial}/metrics`

Returns cumulative counts and rolling performance data. `latest_frame_seq` is
the decoder sequence used by frame-driven scripts; `preview_leases` reports
active WebSocket/HTTP preview consumers, and `activity_state` is `active`,
`idle_grace`, or `suspended`.

`dropped_script_frames` counts published pending frames that were replaced
or invalidated before the script claimed them. Every decoded frame is offered
to the single latest-only script slot; an in-flight callback and timer rescans
are counted separately.

```json
{
  "source_packets":1200,
  "source_fps":60.0,
  "last_packet_age_ms":4.2,
  "decoded_frames":1200,
  "preview_frames":150,
  "script_frames":420,
  "dropped_script_frames":12,
  "decoded_fps":59.8,
  "preview_fps":10.0,
  "script_fps":30.0,
  "latest_frame_age_ms":8.2,
  "average_script_ms":3.4,
  "script_p50_ms":3.0,
  "script_p95_ms":5.8,
  "script_published":450,
  "script_rescans":30,
  "script_source_seq":1180,
  "script_generation":2,
  "last_publish_us":180,
  "input_batches":14,
  "input_failures":0,
  "last_input_us":2400,
  "video_packet_errors":0,
  "video_decode_errors":0,
  "video_dimension_changes":1,
  "video_epoch":3,
  "video_resets":1,
  "last_video_error":null,
  "latest_frame_seq":1200,
  "preview_leases":1,
  "preview_dropped_frames":0,
  "script_active":true,
  "activity_state":"active",
  "idle_for_ms":0,
  "preview_profile":"eco"
}
```

### `GET /sessions/{serial}/frame.jpg`

Returns the latest decoded frame as `image/jpeg` with an ETag derived from the
session and `frame_seq`. Send `If-None-Match` to avoid re-encoding an unchanged
frame and receive `304 Not Modified`. A request temporarily keeps frame demand
active, including when preview mode is `off`, and waits up to three seconds for
a fresh decoded frame after a suspended session resumes.

### `GET /sessions/{serial}/preview`

Upgrades to WebSocket. Every binary message is one complete JPEG image. Frame
frequency follows the preview mode/profile; slow clients may skip frames. The
daemon limits preview and event WebSockets to 64 concurrent connections, uses
a 5-second write timeout, and rejects event messages larger than 64 KiB or
preview JPEGs larger than 8 MiB. The browser console uses H264 direct playback for compatible real-time
views, conditional still-frame requests for other modes, and never alters
this shared WebSocket preview mode.

### `POST /sessions/{serial}/regions`

Crops the latest decoded frame and saves a PNG. The capture request temporarily
keeps frame demand active even when preview mode is `off`. Coordinates are
`x1,y1,x2,y2`. Include the `session_id` from the captured frame's
`X-ScrcpyForge-Session-Id` HTTP/preview-WebSocket response header, and its
decoded `frame_width`/`frame_height`. A changed session or geometry returns
`409 Conflict` so an old selection cannot crop a new capture size. Supply
either a safe template `name` or `path`; `path` must be a
relative `.png` path under the templates directory. Absolute paths, parent
components, symbolic-link parents, and symbolic-link outputs are rejected.

```json
{"session_id":"550e8400-e29b-41d4-a716-446655440000","frame_width":1280,"frame_height":720,"name":"confirm_button","x1":100,"y1":200,"x2":300,"y2":260}
```

```json
{
  "path":"/resolved/templates/confirm_button.png",
  "serial":"DEVICE_SERIAL",
  "region":[100,200,300,260]
}
```

## Built-in Web console

The following routes reuse the same service, stable device identities and
session lifecycle. They are included in the trusted-LAN Web allowlist.

- `GET /web/devices/{serial}/video.mp4?session_id=...`: authenticated H264
  fragmented-MP4 stream, with an exact codec MIME type and session-ID header.
  Waits for a natural IDR. Only a lone viewer without decoded-frame demand
  may request a rate-limited reset; a new viewer does not restart a shared
  stream or an active script. H264 uses scrcpy's native two-second keyframe
  interval, with a byte- and packet-bounded bootstrap.
  It has its own bounded subscription and does not lease the decoder. When
  headers change or packets are dropped, the response ends so the browser
  reconnects at a fresh keyframe or falls back to JPEG. Aggregate and
  per-session metrics expose `direct_preview_clients` and
  `direct_preview_bytes` (source payload published once, not summed over clients).
  The browser separately measures actual delivered bytes.
- The authenticated Web-only match overlay is an opt-in, read-only diagnostic
  stream for an existing capture session. It uses the direct response's
  preview identity (or the JPEG frame sequence). It never starts recognition
  or input, changes capture demand, or includes image/template contents.
  The metrics field `match_overlay_clients` reports current subscriptions.
- `POST /web/devices/{serial}/control`: typed input into an existing session,
  with `session_id` and `type`. Tap/swipe also require `frame_width` and
  `frame_height`, matching the displayed image; swipe duration is 1–2000 ms.
  Other types are `back`, `home`, `recent`, `rotate`, `text` (`value`)
  and `screen_power` (`on`: boolean). Clicks, swipes, keys, text and display
  power remain available during a running script; entire gestures share the
  serialized control writer. Only rotation requires the script to be
  stopped. No ADB fallback is performed. A request rejected before dispatch
  returns HTTP 409 with code `input_not_dispatched`; it must not be replayed
  automatically.
- `POST /web/devices/{serial}/snapshot`: supply `session_id`; returns JPEG
  with `X-ScrcpyForge-Snapshot-Id` and `X-ScrcpyForge-Session-Id`. The
  server retains the corresponding original decoded frame for two minutes
  (at most 8 snapshots and 96 MiB estimated frame storage globally).
- `POST /web/devices/{serial}/region`: send the same geometry and coordinates
  as `/sessions/{serial}/regions`, plus `snapshot_id` and relative PNG
  `path`. Saves the exact frozen source; omitted `overwrite` is false,
  and an existing file returns a conflict until explicitly replaced.
- `DELETE /web/snapshots/{id}`: release an unused frozen frame early.
- `GET /web/templates`: bounded PNG catalog, with relative paths, dimensions,
  sizes and a truncation indicator. `GET /web/templates/image?path=...` reads
  a template image. `DELETE /web/templates?path=...` removes that PNG.
  Arbitrary paths, hidden files and symbolic links are rejected.
- `GET /web/scripts/{name}`: reads the named script's capture-size declaration
  without running it or returning its source.
- `POST /web/default-capture-profile`: `{"profile":"eco"}` persists the
  default for future sessions without a per-device preference. Does not
  restart an existing session.
- `GET /web/events`: bearer-authorized newline-delimited JSON stream of
  existing daemon events. A blank line is a heartbeat, and an
  `events_lagged` event signals a skipped backlog. No extra event producer
  or persistent history is created when there are no connected consoles.

## Scripts

Only one frame-driven script is active per device. Starting another script for
the same serial cancels and replaces the previous one. Named scripts use
`scripts/<name>/script.lua`; names may contain ASCII letters, digits, `-`, and
`_` only.

### `GET /scripts`

Returns sorted names of valid script directories.

```json
["example_all_api"]
```

### `POST /scripts/run`

Runs submitted Lua source on an online device, creating or replacing the
capture session first if necessary. The optional
`name` also selects that named script directory as the trusted `forge.asset()`
root; omit it for anonymous source.

```json
{"serial":"DEVICE_SERIAL","source":"function on_frame(frame) end","name":null}
```

The optional first-header directive `-- @capture_size long_edge=1280`,
`-- @capture_size short_edge=720`, or `-- @capture_size native` requests a
script-owned capture size. It is validated before the previous run is stopped.
The selected device preset still determines FPS and bitrate. Without a
directive, use the preset geometry. A stopped or failed script releases its
override; the daemon restores the selected preset asynchronously. Invalid
directives return `400 Bad Request`; an unavailable requested geometry is not
silently replaced with a smaller capture.

Returns `202 Accepted`:

```json
{"run_id":"550e8400-e29b-41d4-a716-446655440000"}
```

### `POST /scripts/run-named`

Loads the current named file contents and runs it on one online device, using
the same capture preparation and optional Lua header as `/scripts/run`.

```json
{"serial":"DEVICE_SERIAL","name":"example_all_api"}
```

Returns the same `202` response as `/scripts/run`.

### `POST /scripts/run-all`

Runs one named script on every online device, preparing its capture independently.

```json
{"name":"example_all_api"}
```

```json
{"run_ids":["550e8400-e29b-41d4-a716-446655440000"],"failed":{}}
```

### `GET /scripts/runs`

Returns tracked script runs and their health.

```json
[
  {
    "run_id":"550e8400-e29b-41d4-a716-446655440000",
    "serial":"DEVICE_SERIAL",
    "name":"example_all_api",
    "running":true,
    "stalled":false,
    "error":null
  }
]
```

### `POST /scripts/{run_id}/stop`

Cancels one run. Returns `202`, or `404` when the run is not tracked.

### `POST /scripts/devices/{serial}/stop`

Cancels the active script for a device. Returns `202`, or `404` if absent.

### `POST /scripts/stop-all`

Cancels all tracked scripts and returns `202 Accepted`.

## Events

### `GET /events`

Upgrades to WebSocket. Each text message contains one tagged JSON event:

```json
{"type":"device_snapshot","devices":[],"excluded_transports":{"offline":0,"unauthorized":0,"unsupported":0,"checking":0,"unknown":0}}
```

```json
{"type":"script_started","run_id":"...","serial":"DEVICE_SERIAL"}
```

```json
{"type":"script_log","run_id":"...","message":"matched"}
```

```json
{"type":"script_stopped","run_id":"...","error":null}
```

Lagging event clients skip old messages and continue with new events.

## Versioning

The `/api/v2` prefix is the compatibility boundary between the daemon and its
independently updated clients. Additive fields may appear within v1; clients
should ignore fields they do not recognize.
