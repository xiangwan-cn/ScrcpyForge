# Lua 实时脚本 API

每台设备拥有独立的 Lua 状态和脚本任务。脚本处理期间到达的新画面会覆盖旧画面，
所以下一次回调始终取得最新帧，不会因识别速度低于视频帧率而不断增加延迟。

脚本有两种等价的写法：

- `forge.vision { ... }`：声明目标和策略，由通用调度层处理优先级、批量匹配、
  节流和动作。适合绝大多数模板识别脚本。
- `on_frame(frame)`：直接使用每帧底层 API，适合状态机、像素算法或其他特殊逻辑。

声明式 API 是 Lua 标准库，不包含应用或游戏的业务硬编码。完整可运行的中文注释
见 `scripts/example_all_api/script.lua`。

## 脚本指定采集尺寸

如果模板和像素坐标依赖特定画面大小，可在文件开头的普通 Lua 注释中声明一次：

```lua
-- @capture_size long_edge=1280
function on_frame(frame)
    -- 使用实际 frame.width / frame.height
end
```

也可以声明 `-- @capture_size short_edge=720` 或 `-- @capture_size native`。
长边/短边参数为 240–8192 像素的上限，按设备实际显示比例计算，不裁切、不拉伸、不放大。
声明必须位于任何 Lua 语句或长注释之前；不声明则使用设备选定档位的尺寸。
**FPS 和码率始终由采集档位决定**（节能 15、均衡 30、实时 60 FPS），脚本不能覆盖它们。
后端在执行任何 Lua 代码之前准备所需采集会话，配置相同时复用会话；脚本停止或异常退出后恢复所选档位的尺寸。
脚本的尺寸覆盖不会写入设备档位偏好，也不会在运行途中动态切换。
`forge.screen_size()` 可在脚本启动时读取实际编码后的宽高。

## 可移植资源

命名脚本位于 `scripts/<脚本名>/script.lua`，模板建议放在相同目录或其子目录：

```lua
local button = forge.asset("images/button.png")
```

`forge.asset()` 只接受脚本目录内的相对路径，拒绝绝对路径和 `..`，因此脚本包可在
Linux、Windows、macOS 间直接迁移。`forge.script_dir` 提供当前脚本目录。通过
`/api/v2/scripts/run` 直接提交的匿名源码没有可信资源根目录，不能使用该函数。

## 声明式识别

```lua
forge.vision {
    threshold = 0.85,                 -- 默认匹配阈值
    -- roi 可省略，默认全屏；指定区域时按当前 frame.width/frame.height 计算
    action_delay_ms = 500,            -- 命中后等待 500ms 再执行动作
    action = {type = "tap", radius = 4},
    targets = {                       -- 顺序就是匹配优先级
        {name = "确认", template = forge.asset("confirm.png")},
        {name = "返回", template = forge.asset("back.png"), threshold = 0.9},
    },
    on_match = function(target, match, frame)
        forge.log(target.name .. " " .. match.confidence)
    end,
}
```

单个脚本最多注册 16 个声明式视觉 engine，每个 engine 最多 64 个目标。目标可覆盖
`threshold`、`roi`、`multiscale`、`cooldown_ms`、`action`，也可设置
`enabled = bool/function` 和 `on_match(match, frame, target)`。目标 `on_match` 会替代
默认动作；顶层 `on_match(target, match, frame)` 是动作完成后的统一通知。

内置动作支持：

- `{type="tap", radius=4, offset_x=0, offset_y=0}`
- `{type="key", code=forge.KEY_BACK, long_press=false}`
- `{type="swipe", x1=0, y1=0, x2=0, y2=0, duration_ms=300}`
- `"none"` 或 Lua 函数

当所有可用目标使用相同阈值、ROI 和单尺度模式时，调度器自动调用一次
`frame:find_candidates()`，共享帧颜色转换并为每个模板保留最佳候选。

默认每个视频回调都走全屏 `scan_global`，不会因为 frame sequence 重复或画面签名相同而
跳过匹配。目标连续三次命中且中心距离不超过 `tracking.position_tolerance_px` 后，
以三次中心的平均位置建立 ROI：宽度为模板宽度的 2 倍，高度为模板高度的 3 倍。
该 ROI 按设备写入命名脚本目录下的设备专属状态文件，下次运行且屏幕尺寸一致时直接复用；
不同设备不会共享 ROI，移动脚本目录时位置记忆也会随之移动。复用后只走
`scan_persistent_roi`，不会在 miss 时自动扩大或回退全屏。删除对应设备的状态文件即可重新学习位置。
`tracking = false` 可关闭位置记忆并始终使用全屏路径。

`action_delay_ms`（或目标同名配置）只延迟动作执行，延迟期间仍会继续匹配并更新中心；
目标消失、禁用或者视频参考链重置时取消待执行动作，到期时必须在当前帧再次命中。
`cooldown_ms` 默认为 0（不等待），目标未配置时继承顶层值，显式 0 可覆盖顶层冷却；
配置为正数时，只有动作成功后才开始该等待，
等待期间不匹配；动作失败或没有动作不会启动等待。
指定的 ROI 如果无法与当前帧相交，则跳过该目标，不自动扩大到全屏；
彩色 ROI 匹配也严格使用指定边界。
目标默认 `rearm = "disappear"`，等待结束后需连续若干次未命中才允许同一实例再次点击；
需要固定周期点击且目标持续存在时可改为 `rearm = "timer"`。设置 `rescan_interval_ms`
后，声明式引擎会在没有新视频帧时低频重检同一最新帧（非零值限制在 50–60000ms）。

`forge.vision()` 返回 engine，可手动调用 `engine:process(frame)`，或读取
`engine:stats()` 的 `scans`、`matches`、`below_threshold`、
`global_scans`、`roi_scans`、`roi_locks`、`roi_misses`、`persisted_loads`、
`persisted_saves` 和逐目标 `persistent_roi`、`scan_mode`、`last_decision`、
`last_score`、`pending_action_at`、`wait_until_ms` 状态。保留的
`duplicate_frames_skipped`、`scene_gate_skipped` 和各类 backoff 计数在当前策略中为零，
用于兼容旧客户端。
注册后默认自动生成 `on_frame`；脚本随后定义
自己的 `on_frame` 即可接管调度，底层能力不会被限制。

## 帧 API

- `frame.width`、`frame.height`、`frame.pts_us`、`frame.frame_seq`
- `frame.video_epoch`：当前视频参考链代次，重置或恢复时变化
- `frame.rescan` / `frame.rescan_reason`：静止画面的定时重检及原因
- `frame:pixel(x, y)`：返回 RGBA
- `frame:find(path, threshold [, roi])`：单尺度最佳匹配
- `frame:find_fast(path, threshold [, roi])`：只精修两个粗候选的极速单尺度匹配
- `frame:find_gray(path, threshold [, roi])` / `frame:find_fast_gray(...)`：直接匹配 I420 亮度平面，跳过整帧 RGB 转换
- `frame:find_first(paths, threshold [, roi])`：按优先级批量匹配
- `frame:find_candidates(paths, threshold [, roi])`：为每个模板返回最佳候选，结果含
  `index`、`position`、`x`、`y`、`w`、`h`、`confidence`
- `frame:find_multiscale(path, threshold [, roi])`：多尺度匹配
- `frame:find_all(path, threshold [, roi])`：全部匹配
- `frame:save(path)`、`frame:crop(path, x1, y1, x2, y2)`

视觉策略可按目标启用 `gray_gate = true`（或在顶层配置），先用 Y 平面快速筛选，
只有候选通过 `gray_threshold` 才执行彩色确认；该开关默认关闭以保持召回率。

匹配结果包含中心坐标 `x/y`、模板尺寸 `w/h` 和 `confidence`；批量结果还包含
从 1 开始的 `index`。

## 设备与输入 API

- `forge.tap(x, y [, radius_px])`：精确点击或圆形半径内随机点击，半径最多 4096px
- `forge.swipe(...)`、`forge.long_press(...)`、`forge.multi_tap(...)`
- `forge.press_key(...)`、`forge.press_back()`、`forge.input_text(text)`
- `forge.screen_size()`、`forge.wait(ms)`
- `forge.serial()`、`forge.device_name`、`forge.monotonic_ms()`、`forge.log(text)`
- `forge.capture_settings()`：当前会话固定采集参数表 `{profile, short_edge, max_size, max_fps, bit_rate, script_size_override}`，`profile` 为 `eco/balanced/realtime`，`short_edge` 为请求上限（未指定短边时为 nil），`max_size` 为换算后的 scrcpy 长边限制（0 为不缩放），`script_size_override` 表示脚本请求的尺寸与档位默认尺寸不同。
- `forge.KEY_BACK`、`KEY_HOME`、`KEY_ENTER` 等 Android 键值常量

输入优先使用当前 scrcpy 控制通道，不为每次动作创建 ADB 子进程。单次滑动/长按最多
持续 60 秒，文本最多 4 KiB，多指最多 10 个指针；超限会在动作发送前失败。脚本文件每次启动
时重新读取，修改后无需重启后端；可用 `SCRCPYFORGE_SCRIPTS_DIR` 更改脚本根目录。

声明式视觉匹配按每个回调执行，自动接收最新解码帧。脚本慢于采集时覆盖待处理槽，
不积压旧帧；`interval_ms` 仅用于策略调度统计，不另设脚本限帧档位。
`preview-profile` 只影响 JPEG/WebSocket 刷新率，降低或关闭预览不会降低脚本接收帧率。

声明式视觉不会使用 `scene_gate` 或相同 `frame_seq` 跳过模板匹配；设置
`rescan_interval_ms` 后仍可对没有新视频帧的静止画面按需重检。
