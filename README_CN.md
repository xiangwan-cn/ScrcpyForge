# ScrcpyForge

简体中文 | [English](README.md)

ScrcpyForge 是基于 ADB、scrcpy 5.0.1、FFmpeg 和内嵌 Lua 5.4 构建的跨平台
Android 自动化运行时。无界面后端统一持有设备及媒体/控制连接，桌面端、命令行、
浏览器界面和其他客户端均通过同一套有版本的本地 REST/WebSocket API 工作。

## 功能

- 发现 USB 和无线 ADB 设备，包括配对码无线配对和通过 mDNS 连接已配对设备。
- 使用 H.264、H.265 或 AV1 建立 scrcpy 视频会话，并始终提供最新画面。
- 设备上线后自动建立并保持 scrcpy 会话，新会话默认使用五秒一图预览。
- 无线扫描跳过已在线的连接；闲置仅暂停解码，保留 server 与转发。
- 启动时校验手机已有 server 的 SHA-256，相同文件不再推送；仅首次推送允许亮屏。
- 支持桌面端、模板获取浏览器页面、命令行和纯 API 使用方式。
- 为每台设备独立运行 Lua 自动化，提供原生模板匹配和输入控制。
- Linux VA-API 硬解失败时回退软件解码；大型粗匹配支持 wgpu 通用 GPU 计算，按实测收益启用，小 ROI 与精确确认仍使用 CPU/OpenCV。
- 采集档位固定为 Eco、Balanced、Realtime，默认短边 720P、15 FPS；不会根据负载改变脚本依赖的画面尺寸。
- 脚本自动跟随采集帧率，识别跟不上时只取最新帧；可在 Lua 文件头用 `-- @capture_size long_edge=1280` 指定自己的画面大小，仍使用所选档位的 FPS，停止脚本后恢复档位尺寸；预览档位独立配置。
- 支持实时 JPEG WebSocket 预览、每五秒一帧或关闭预览。
- 运行资源路径可移植，不包含构建设备或特定机型配置。

## 环境要求

- Rust stable 工具链和 C/C++ 编译器。
- `adb` 位于 `PATH` 中（也可设置 `SCRCPYFORGE_ADB`）。
- `ffmpeg-next` 所需的 FFmpeg 开发库和运行库。
- 原生视觉桥接所需的 OpenCV 头文件和库。
- 已开启 USB 调试或无线调试的 Android 设备。

不同操作系统和发行版的 FFmpeg/OpenCV 软件包名称不同。仓库不提交 scrcpy
server；启动会话前需下载并校验固定版本的官方 v5.0.1 文件。

## 快速开始

```sh
git clone https://github.com/xiangwan-cn/ScrcpyForge.git
cd ScrcpyForge
./tools/fetch-server.sh
cargo build --release --workspace
./target/release/forge-daemon
```

在另一个终端中运行：

```sh
cargo run -p forge-cli -- scan
cargo run -p forge-cli -- devices
cargo run -p forge-desktop
```

后端默认监听 `127.0.0.1:27180`。访问根地址即可使用完整 Web 控制台，包括设备扫描和配对、
按需预览、手动控制、亮屏/息屏、命名脚本、采集档位、冻结帧模板管理、性能指标和事件日志。
可信局域网访问通过原有 `network.json` 中的域名和令牌开启。设备发现按已验证的物理身份
合并连接，保留正在运行的会话所使用的连接。

内置 Web 监听器使用 HTTP（例如 `http://<配置的域名>:27180/`），不直接提供 TLS。
若同一局域网地址在不同浏览器中表现不同，先检查客户端的本地域名解析与代理设置，
而不是修改采集服务的监听或授权规则。

## 典型流程

1. 启动后端；后端会自动扫描已连接设备。
2. 如设备尚未配对，在桌面端选择“无线配对”，或通过 API 输入 Android 显示的六位
   配对码。
3. 后端为在线设备建立并保持 scrcpy 会话。闲置暂停解码，有预览或脚本需求时直接
   恢复；已有连接和相同 server 均复用，首次推送以外的会话启动不自动亮屏。
4. 预览默认每五秒一帧；只有需要时再选择其他预览模式和性能档位。
5. 运行命名 Lua 脚本，或通过 API 直接提交 Lua 源码。
6. 通过 `/api/v2/events` 接收脚本日志和生命周期事件。

如需重试或覆盖采集参数，仍可显式调用启动会话端点：

```sh
curl -X POST http://127.0.0.1:27180/api/v2/sessions/DEVICE_SERIAL/start \
  -H 'content-type: application/json' \
  -d '{"profile":"eco"}'
```

全部端点及请求格式见 [API.md](API.md)。Lua 自动化说明见
[LUA_API.md](LUA_API.md) 和 `scripts/example_all_api/script.lua`。

## 组件

- `forge-core`：ADB 发现、会话生命周期、解码、视觉、控制及 Lua 运行时。
- `forge-daemon`：REST/WebSocket 后端及外部集成边界。
- `forge-cli`：可移植的命令行 API 客户端。
- `forge-desktop`：独立桌面客户端。

后端是 ADB 和 scrcpy 连接的唯一持有者。客户端可以重启或同时运行，而不会终止
正在工作的设备会话。

## 配置

| 环境变量 | 默认值 | 用途 |
| --- | --- | --- |
| `SCRCPYFORGE_ADDR` | `127.0.0.1:27180` | 后端监听地址，命令行也使用该地址。 |
| `SCRCPYFORGE_API` | `http://127.0.0.1:27180/api/v2` | 桌面启动辅助脚本使用的 API 地址。 |
| `SCRCPYFORGE_ADB` | `adb` | ADB 可执行文件路径或命令名。 |
| `SCRCPYFORGE_SERVER_JAR` | 自动发现 | scrcpy server v5.0.1 文件。 |
| `SCRCPYFORGE_DATA_DIR` | 平台用户数据目录 | 可变运行数据根目录。 |
| `SCRCPYFORGE_SCRIPTS_DIR` | `<数据目录>/scripts` | 命名 Lua 脚本包目录。 |
| `SCRCPYFORGE_TEMPLATES_DIR` | `<数据目录>/templates` | 保存的截图区域/模板目录。 |
| `SCRCPYFORGE_ADB_TIMEOUT_MS` | `15000` | 单次 ADB 子进程命令超时（毫秒）。 |
| `SCRCPYFORGE_MDNS_TIMEOUT_MS` | `2000` | 单次 mDNS 发现等待时间，限制在 500–4000 毫秒。 |
| `SCRCPYFORGE_CV_THREADS` | 依主机而定，默认最多 `4` | OpenCV 模板匹配线程预算。 |
| `SCRCPYFORGE_CV_BACKEND` | `auto` | CPU/GPU 粗匹配计算后端；对同尺寸任务验证分数和耗时后选择 GPU。`cpu` 禁用 GPU 尝试；`gpu` 用于诊断，仍验证结果、失败回退。不会改变采集尺寸或 FPS。 |
| `SCRCPYFORGE_DECODE_THREADS` | 主机并行度，最多 `2` | 每个会话的 FFmpeg 解码线程数。 |
| `SCRCPYFORGE_CAPTURE_PROFILE` | `eco` | 固定采集默认档位：`eco`（短边 720P/15 FPS/2 Mbps）、`balanced`（短边 960P/30 FPS/4 Mbps）、`realtime`（原机分辨率/60 FPS/8 Mbps）。启动时按设备逻辑显示尺寸等比计算 scrcpy 长边限制，不会放大小屏幕；已保存的设备档位优先。 |
| `SCRCPYFORGE_DECODE_THREAD_TYPE` | `slice` | FFmpeg 线程模式：`slice`、`frame` 或 `none`。 |
| `SCRCPYFORGE_HWDEC` | `auto` | Linux 优先使用 VA-API，失败时回退软件解码；接受 `auto`、`vaapi`、`disabled`。 |
| `SCRCPYFORGE_VAAPI_DEVICE` | FFmpeg 自动发现 | 可选的 VA-API DRM render 节点路径。 |
| `SCRCPYFORGE_AUTH_TOKEN` | 未设置 | 可选；设置后所有非公开 API 需要 Bearer token（至少 16 字节）。 |
| `SCRCPYFORGE_FONT` | 自动查找平台中文字体 | 可选的界面字体文件。 |
| `RUST_LOG` | 后端 info 日志 | 标准 tracing 日志过滤器。 |

便携包可在可执行文件旁放置 `scripts/`、`templates/` 和
`resources/scrcpy-server-v5.0.1.jar`。除可移植 API 示例外，仓库默认忽略用户脚本
及其图片资源。

## 自动化与性能

每台设备拥有独立 Lua 状态。画面通过可替换的“最新帧槽”传递：回调速度低于视频
帧率时，旧的待处理帧会被丢弃，不会堆积延迟。画面解码后保持 I420，仅在视觉识别
或预览需要时延迟生成 RGB/JPEG。静止画面默认不会唤醒帧回调；脚本显式设置
`rescan_interval_ms` 后才会按配置重检。

声明式视觉脚本默认每帧全屏匹配；目标在相近位置连续命中三次后，记录模板宽度 2 倍、
高度 3 倍的 ROI，并按设备写入脚本目录下的专属状态文件。之后只在该 ROI 匹配。
不同设备不会共享位置记忆，移动脚本目录时位置记忆也会随之移动；不会因 miss 自动扩大
或回退全屏，删除对应设备的状态文件即可重新学习位置。冷却默认关闭，只有显式配置
正数且动作成功才进入冷却等待。脚本可选择用最新帧低频重检静止画面，不建立历史帧队列。

脚本直接跟随采集档位及实际视频帧率，不再设置独立脚本档位；预览仍可独立调整。性能取决于
主机、设备编码器、传输方式、画面尺寸、模板和场景；编译或运行时均不会选择针对
某个机型的优化。

## Web 预览与设置

设备工作台的「匹配框」默认关闭。启用时只在 Web 的透明覆盖层显示脚本已有的成功模板
匹配结果及置信度，不改变手机画面、原始视频、模板截图或脚本执行。按实际显示帧对齐，
低频匹配结果会短暂以虚线「上次」提示保留，避免只显示一帧；零阈值的候选评分不视为命中。
切换设备、停止脚本、隐藏页面或关闭预览时自动清理。无订阅时不收集匹配结果。

Web 实时预览默认直传已有 H264 码流：使用 libavformat 无损封装为 fragmented MP4，
由浏览器原生 Media Source Extensions 播放，跟随设备实际采集帧率和码率，无需为了
该观看者唤醒服务端解码器或重新编码 JPEG。压缩包订阅有界，落后时从新关键帧恢复。
浏览器或设备编码不兼容、重复播放失败时自动回退 JPEG；也可显式选择 JPEG 帧率。
每五秒预览仍使用条件 JPEG。离开设备工作台、隐藏或关闭页面即停止 Web 视频需求，
不修改 PD 的预览策略或脚本的采集档位。脚本运行时可手动点击、滑动、按键与输入文字，
通过同一个串行控制通道执行；旋转和改变采集几何仍要求停止脚本。

模板框选冻结一帧原始解码画面（最多两分钟），最终保存该帧的 PNG 裁切；模板列表分页并
按需加载图片。Web 可保存服务端默认采集档位至用户数据目录下的
`default-capture-profile.json`，已有单设备档位优先；预览偏好仅对当前浏览器有效。

## 文档

- [本地 API v2](API.md)
- [Lua API](LUA_API.md)
- [架构](ARCHITECTURE.md)
- [性能验证](PERFORMANCE.md)

## 安全说明

默认控制 API 仅监听回环地址。需要可信局域网 Web 控制台时，将 `network.example.json`
复制到 `~/.config/scrcpyforge/network.json`，配置 `lan.enabled`、局域网域名和访问令牌，
并将文件权限设为 `600`。可用 `SCRCPYFORGE_NETWORK_CONFIG` 指定其他文件。局域网入口
只接受私有/链路本地 TCP 来源及配置域名，使用同一个配置令牌授权完整 Web 功能。
任意 Lua 源码提交、集成端通用输入接口和后端关停不在局域网 Web 的接口范围内。
令牌仅保留在当前网页内存，短令牌有失败次数限制；HTTP 模式仅适用于可信局域网，
不要对公网暴露短令牌控制台或无令牌回环 API。不可信网络请使用强令牌及 TLS。
禁用 `lan` 即恢复仅本机监听。另行暴露集成控制 API 仍须使用强 `SCRCPYFORGE_AUTH_TOKEN`。

## 许可证

Rust crates 使用 MIT 许可证。下载的 scrcpy server 仍遵循 scrcpy 上游许可证。
