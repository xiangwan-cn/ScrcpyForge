use eframe::egui::{self, ColorImage, Context, TextureHandle};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::client::IntoClientRequest;

const DEFAULT_API: &str = "http://127.0.0.1:27180/api/v2";

#[derive(Clone, Deserialize)]
struct Device {
    serial: String,
    device_id: String,
    state: String,
    model: Option<String>,
    wireless: bool,
}
#[derive(Deserialize)]
struct PairResult {
    devices: Vec<Device>,
    connected: bool,
}
#[derive(Clone, Deserialize)]
struct PairingService {
    name: String,
    endpoint: String,
}
#[derive(Clone, Deserialize)]
struct ScriptRun {
    run_id: String,
    serial: String,
    name: Option<String>,
    running: bool,
    #[serde(default)]
    stalled: bool,
}
#[derive(Clone, Deserialize, Default)]
struct Metrics {
    decoded_fps: f64,
    preview_fps: f64,
    script_fps: f64,
    average_script_ms: f64,
    script_p50_ms: f64,
    script_p95_ms: f64,
    dropped_script_frames: u64,
    #[serde(default)]
    script_rescans: u64,
    #[serde(default)]
    last_publish_us: u64,
    #[serde(default)]
    input_failures: u64,
    #[serde(default)]
    last_input_us: u64,
    #[serde(default)]
    video_packet_errors: u64,
    #[serde(default)]
    video_decode_errors: u64,
    #[serde(default)]
    latest_frame_seq: u64,
    #[serde(default)]
    preview_dropped_frames: u64,
    #[serde(default)]
    preview_leases: u64,
    #[serde(default)]
    activity_state: String,
    preview_profile: String,
}
#[derive(Clone, Deserialize)]
struct CaptureInfo {
    profile: String,
    short_edge: Option<u32>,
    #[serde(skip)]
    session_id: String,
    #[serde(skip)]
    script_active: bool,
    max_size: u32,
    script_size_override: bool,
    max_fps: u32,
}
impl CaptureInfo {
    fn label(&self) -> String {
        let preset = match self.profile.as_str() {
            "eco" => "节能",
            "balanced" => "均衡",
            "realtime" => "实时",
            _ => "采集",
        };
        let size = if let Some(short) = self.short_edge {
            format!("短边 {short}P")
        } else if self.max_size == 0 {
            "原机分辨率".into()
        } else {
            format!("最长边 {}", self.max_size)
        };
        let source = if self.script_size_override {
            "脚本指定 · "
        } else {
            ""
        };
        format!(
            "采集：{} · {}{} / {} FPS",
            preset, source, size, self.max_fps
        )
    }
}
#[derive(Clone, Deserialize)]
struct SessionStateSnapshot {
    serial: String,
    session_id: String,
    capture: CaptureInfo,
    script_active: bool,
    #[serde(default)]
    preview_mode: String,
}
#[derive(Deserialize)]
struct StateSnapshot {
    devices: Vec<Device>,
    excluded_transports: ExcludedTransports,
    sessions: Vec<SessionStateSnapshot>,
    runs: Vec<ScriptRun>,
    scripts: Vec<String>,
}
#[derive(Default, Deserialize)]
struct ExcludedTransports {
    offline: usize,
    unauthorized: usize,
    unsupported: usize,
    checking: usize,
    unknown: usize,
}
impl ExcludedTransports {
    fn label(&self) -> Option<String> {
        let counts = [
            ("待授权", self.unauthorized),
            ("离线", self.offline),
            ("不支持", self.unsupported),
            ("检查中", self.checking),
            ("状态未知", self.unknown),
        ]
        .into_iter()
        .filter(|(_, count)| *count != 0)
        .map(|(label, count)| format!("{label} {count}"))
        .collect::<Vec<_>>();
        (!counts.is_empty()).then(|| format!("其他 ADB 连接：{}", counts.join(" · ")))
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Realtime,
    FiveSeconds,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Inspect {
    None,
    Point,
    Region,
}
struct RegionSelection {
    serial: String,
    session_id: String,
    path: String,
    frame_size: [u32; 2],
    bounds: [u32; 4],
}
impl Mode {
    fn api(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Realtime => "realtime",
            Self::FiveSeconds => "five_seconds",
        }
    }
}
enum Command {
    Refresh,
    Connect(String),
    DiscoverPairingServices,
    Pair(String, String),
    StopSession(String),
    StopAllSessions,
    SetMode(String, Mode),
    SetPreviewProfile(String, String),
    SetCaptureProfile(String, String),
    RunScript(String, String),
    StopScript(String),
    StopAllScripts,
    SaveRegion(RegionSelection),
}
enum Event {
    Devices(Vec<Device>),
    ExcludedTransports(ExcludedTransports),
    PairingServices(Result<Vec<PairingService>, String>),
    PairingFinished(Result<bool, String>),
    Scripts(Vec<String>),
    Runs(Vec<ScriptRun>),
    Sessions(Vec<SessionStateSnapshot>),
    Metrics(HashMap<String, Metrics>),
    Saved(String, String),
    Status(String),
}

struct DecodedFrame {
    session_id: String,
    size: [usize; 2],
    rgba: Vec<u8>,
}
type LatestFrames = Arc<Mutex<HashMap<String, DecodedFrame>>>;

#[derive(Default)]
struct Visibility {
    ready: bool,
    serials: HashSet<String>,
}
type VisibleSerials = Arc<Mutex<Visibility>>;

fn store_decoded_frame(latest_frames: &LatestFrames, serial: String, frame: DecodedFrame) {
    latest_frames
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(serial, frame);
}

fn store_latest_frame(
    latest_frames: &LatestFrames,
    serial: String,
    session_id: String,
    bytes: Vec<u8>,
) -> bool {
    if let Ok(image) = image::load_from_memory(&bytes) {
        let rgba = image.to_rgba8();
        let decoded = DecodedFrame {
            session_id,
            size: [rgba.width() as usize, rgba.height() as usize],
            rgba: rgba.into_raw(),
        };
        store_decoded_frame(latest_frames, serial, decoded);
        true
    } else {
        false
    }
}

struct App {
    commands: mpsc::SyncSender<Command>,
    events: mpsc::Receiver<Event>,
    latest_frames: LatestFrames,
    visible_serials: VisibleSerials,
    devices: Vec<Device>,
    excluded_transports: ExcludedTransports,
    scripts: Vec<String>,
    runs: HashMap<String, ScriptRun>,
    sessions: HashMap<String, CaptureInfo>,
    selected: HashMap<String, String>,
    textures: HashMap<String, TextureHandle>,
    modes: HashMap<String, Mode>,
    metrics: HashMap<String, Metrics>,
    inspect: HashMap<String, Inspect>,
    points: HashMap<String, (u32, u32)>,
    paths: HashMap<String, String>,
    drag_starts: HashMap<String, egui::Pos2>,
    endpoint: String,
    pairing_open: bool,
    pairing_endpoint: String,
    pairing_code: String,
    pairing_services: Vec<PairingService>,
    pairing_status: String,
    pairing_busy: bool,
    status: String,
    last_tick: Instant,
}
impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure(&cc.egui_ctx);
        // Bounded channels keep a slow backend or a paused UI from retaining
        // an unbounded backlog of stale refresh and preview events.
        let (commands, rx) = mpsc::sync_channel(128);
        let (tx, events) = mpsc::sync_channel(256);
        let latest_frames = LatestFrames::default();
        let visible_serials = VisibleSerials::default();
        spawn_backend(
            rx,
            tx,
            latest_frames.clone(),
            visible_serials.clone(),
            cc.egui_ctx.clone(),
        );
        let _ = commands.try_send(Command::Refresh);
        Self {
            commands,
            events,
            latest_frames,
            visible_serials,
            devices: vec![],
            excluded_transports: ExcludedTransports::default(),
            scripts: vec![],
            runs: HashMap::new(),
            sessions: HashMap::new(),
            selected: HashMap::new(),
            textures: HashMap::new(),
            modes: HashMap::new(),
            metrics: HashMap::new(),
            inspect: HashMap::new(),
            points: HashMap::new(),
            paths: HashMap::new(),
            drag_starts: HashMap::new(),
            endpoint: String::new(),
            pairing_open: false,
            pairing_endpoint: String::new(),
            pairing_code: String::new(),
            pairing_services: vec![],
            pairing_status: String::new(),
            pairing_busy: false,
            status: "正在连接后端…".into(),
            last_tick: Instant::now(),
        }
    }
    fn queue_command(&self, command: Command) {
        // UI callbacks must never wait for a backend request that may be
        // blocked on a device. Dropping a stale refresh is harmless; control
        // commands are bounded by the same queue and the next state refresh
        // makes their result visible.
        let _ = self.commands.try_send(command);
    }
    fn receive(&mut self, ctx: &Context) -> bool {
        let mut changed = false;
        while let Ok(event) = self.events.try_recv() {
            changed = true;
            match event {
                Event::Devices(mut v) => {
                    v.retain(|device| device.state == "device");
                    self.devices = v;
                }
                Event::ExcludedTransports(value) => self.excluded_transports = value,
                Event::PairingServices(result) => match result {
                    Ok(services) => {
                        self.pairing_services = services;
                        if let Some(service) = self.pairing_services.first() {
                            self.pairing_endpoint = service.endpoint.clone();
                            self.pairing_status =
                                format!("发现 {} 个配对服务", self.pairing_services.len());
                        } else {
                            self.pairing_status = "未自动发现设备，请手动输入手机显示的地址".into();
                        }
                    }
                    Err(error) => {
                        self.pairing_services.clear();
                        self.pairing_status = format!("搜索失败：{error}");
                    }
                },
                Event::PairingFinished(result) => {
                    self.pairing_busy = false;
                    self.pairing_code.clear();
                    match result {
                        Ok(connected) => {
                            self.pairing_open = false;
                            self.status = if connected {
                                "无线调试配对并连接成功".into()
                            } else {
                                "配对成功，请填写手机无线调试连接地址".into()
                            };
                            self.queue_command(Command::Refresh);
                        }
                        Err(error) => {
                            self.pairing_status = format!("配对失败：{error}");
                        }
                    }
                }
                Event::Scripts(v) => self.scripts = v,
                Event::Runs(v) => {
                    self.runs = v
                        .into_iter()
                        .filter(|r| r.running)
                        .map(|r| (r.serial.clone(), r))
                        .collect()
                }
                Event::Sessions(v) => {
                    for session in &v {
                        if self
                            .sessions
                            .get(&session.serial)
                            .is_some_and(|old| old.session_id != session.session_id)
                        {
                            self.textures.remove(&session.serial);
                            self.points.remove(&session.serial);
                            self.drag_starts.remove(&session.serial);
                        }
                        self.modes
                            .entry(session.serial.clone())
                            .or_insert(Mode::FiveSeconds);
                    }
                    self.sessions = v
                        .into_iter()
                        .map(|mut session| {
                            session.capture.script_active = session.script_active;
                            session.capture.session_id = session.session_id;
                            (session.serial, session.capture)
                        })
                        .collect();
                    self.textures
                        .retain(|serial, _| self.sessions.contains_key(serial));
                    self.points
                        .retain(|serial, _| self.sessions.contains_key(serial));
                    self.drag_starts
                        .retain(|serial, _| self.sessions.contains_key(serial));
                }
                Event::Metrics(v) => self.metrics = v,
                Event::Status(v) => self.status = v,
                Event::Saved(serial, path) => {
                    self.status = format!("{serial} 模板已保存：{path}");
                }
            }
        }
        let frames = {
            let mut latest = self
                .latest_frames
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *latest)
        };
        changed |= !frames.is_empty();
        for (serial, frame) in frames {
            if !self
                .sessions
                .get(&serial)
                .is_some_and(|capture| capture.session_id == frame.session_id)
            {
                continue;
            }
            let color = ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba);
            if let Some(texture) = self.textures.get_mut(&serial) {
                texture.set(color, egui::TextureOptions::LINEAR)
            } else {
                self.textures.insert(
                    serial.clone(),
                    ctx.load_texture(
                        format!("device-{serial}"),
                        color,
                        egui::TextureOptions::LINEAR,
                    ),
                );
            }
        }
        changed
    }
}

impl eframe::App for App {
    #[allow(clippy::possible_missing_else)]
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let commands = self.commands.clone();
        let visible_serials = self.visible_serials.clone();
        {
            let mut visibility = visible_serials.lock().unwrap();
            // The backend treats the short interval before the current frame
            // is painted as visible-all. This avoids tearing down a stream
            // during a scroll/layout pass, then narrows demand once cards are
            // measured against the actual clip rectangle below.
            visibility.ready = false;
            visibility.serials.clear();
        }
        let window_active = viewport_active(&ctx);
        if self.receive(&ctx) && window_active {
            ctx.request_repaint();
        }
        if window_active && !self.pairing_busy && self.last_tick.elapsed() > Duration::from_secs(2)
        {
            let _ = commands.try_send(Command::Refresh);
            self.last_tick = Instant::now();
        }
        egui::Frame::NONE.show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.heading("ScrcpyForge");
                ui.separator();
                ui.label(&self.status);
                if ui.button("刷新").clicked() {
                    let _ = commands.try_send(Command::Refresh);
                }
                if ui.button("停止全部会话").clicked() {
                    let _ = commands.try_send(Command::StopAllSessions);
                }
                if ui.button("停止全部脚本").clicked() {
                    let _ = commands.try_send(Command::StopAllScripts);
                }
            });
            ui.horizontal(|ui| {
                ui.label("无线设备");
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.endpoint)
                        .id_source("wireless-endpoint")
                        .hint_text("192.168.1.10:端口")
                        .desired_width(220.0),
                );
                let submit = ui.button("连接").clicked()
                    || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if submit && !self.endpoint.trim().is_empty() {
                    let _ = commands.try_send(Command::Connect(self.endpoint.trim().to_owned()));
                }
                if ui.button("无线配对").clicked() {
                    self.pairing_open = true;
                    self.pairing_code.clear();
                    self.pairing_status = "正在搜索附近的配对服务…".into();
                    let _ = commands.try_send(Command::DiscoverPairingServices);
                }
            });
            if let Some(label) = self.excluded_transports.label() {
                ui.small(label);
            }
            ui.add_space(6.0);
        });
        if self.pairing_open {
            self.pairing_code
                .retain(|character| character.is_ascii_digit());
            self.pairing_code.truncate(self.pairing_code.len().min(6));
            let mut open = self.pairing_open;
            egui::Window::new("无线调试配对")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(420.0)
                .show(&ctx, |ui| {
                    ui.label("先在 Android 的“无线调试”中选择“使用配对码配对设备”。");
                    ui.small("配对端口与连接端口通常不同，成功后会自动查找连接端口。");
                    ui.add_space(8.0);
                    ui.label("发现的配对服务");
                    let selected = self
                        .pairing_services
                        .iter()
                        .find(|service| service.endpoint == self.pairing_endpoint)
                        .map(|service| format!("{} · {}", service.name, service.endpoint))
                        .unwrap_or_else(|| "手动输入配对地址".into());
                    egui::ComboBox::from_id_salt("pairing-service")
                        .selected_text(selected)
                        .width(390.0)
                        .show_ui(ui, |ui| {
                            for service in self.pairing_services.clone() {
                                let label = format!("{} · {}", service.name, service.endpoint);
                                if ui
                                    .selectable_label(
                                        self.pairing_endpoint == service.endpoint,
                                        label,
                                    )
                                    .clicked()
                                {
                                    self.pairing_endpoint = service.endpoint;
                                }
                            }
                        });
                    if ui
                        .add_enabled(!self.pairing_busy, egui::Button::new("重新搜索"))
                        .clicked()
                    {
                        self.pairing_status = "正在搜索附近的配对服务…".into();
                        let _ = commands.try_send(Command::DiscoverPairingServices);
                    }
                    ui.add_space(6.0);
                    ui.label("配对地址");
                    ui.add_enabled(
                        !self.pairing_busy,
                        egui::TextEdit::singleline(&mut self.pairing_endpoint)
                            .id_source("pairing-endpoint")
                            .hint_text("192.168.1.10:配对端口")
                            .desired_width(390.0),
                    );
                    ui.label("六位配对码");
                    ui.add_enabled(
                        !self.pairing_busy,
                        egui::TextEdit::singleline(&mut self.pairing_code)
                            .id_source("pairing-code")
                            .password(true)
                            .char_limit(6)
                            .hint_text("000000")
                            .desired_width(180.0),
                    );
                    if !self.pairing_status.is_empty() {
                        ui.small(&self.pairing_status);
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let valid = !self.pairing_busy
                            && endpoint_looks_valid(self.pairing_endpoint.trim())
                            && self.pairing_code.len() == 6;
                        if ui
                            .add_enabled(
                                valid,
                                egui::Button::new(if self.pairing_busy {
                                    "正在配对…"
                                } else {
                                    "配对"
                                }),
                            )
                            .clicked()
                        {
                            let endpoint = self.pairing_endpoint.trim().to_owned();
                            let code = std::mem::take(&mut self.pairing_code);
                            self.pairing_busy = true;
                            self.pairing_status = "正在配对并查找连接端口…".into();
                            let _ = commands.try_send(Command::Pair(endpoint, code));
                        }
                        if ui
                            .add_enabled(!self.pairing_busy, egui::Button::new("取消"))
                            .clicked()
                        {
                            self.pairing_code.clear();
                            self.pairing_open = false;
                        }
                    });
                });
            if !open {
                self.pairing_code.clear();
            }
            self.pairing_open &= open;
        }
        egui::Frame::central_panel(ui.style()).show(ui,|ui|{egui::ScrollArea::vertical().show(ui,|ui|{if self.devices.is_empty(){ui.vertical_centered(|ui|{ui.add_space(80.0);ui.heading("未发现设备");ui.label("请连接 USB 或无线 ADB 设备");});return;}
   let columns=if ui.available_width()<620.0{1}else if ui.available_width()<980.0{2}else{3};let width=(ui.available_width()-12.0*(columns-1)as f32)/columns as f32;
   for row in self.devices.chunks(columns){ui.horizontal_top(|ui|{for device in row{let serial=&device.serial;let session_running=self.sessions.contains_key(serial);let run=self.runs.get(serial);
    let card_response=ui.allocate_ui_with_layout(egui::vec2(width,ui.available_height()),egui::Layout::top_down(egui::Align::Center),|ui|{egui::Frame::group(ui.style()).show(ui,|ui|{ui.set_width(width-16.0);let aspect=self.textures.get(serial).map(|t|t.aspect_ratio()).unwrap_or(0.5);let h=((width-24.0)/aspect).min(520.0);
     if let Some(texture)=self.textures.get(serial){let pixels=texture.size();let response=ui.add(egui::Image::new(texture).fit_to_exact_size(egui::vec2(width-24.0,h)).sense(egui::Sense::click_and_drag()));let inspect=*self.inspect.entry(serial.clone()).or_insert(Inspect::None);if inspect==Inspect::Point&&response.clicked(){if let Some(pos)=response.interact_pointer_pos(){self.points.insert(serial.clone(),screen_to_pixel(pos,response.rect,pixels));}}
      if inspect==Inspect::Region{if response.drag_started(){if let Some(pos)=response.interact_pointer_pos(){self.drag_starts.insert(serial.clone(),pos);}}if let(Some(start),Some(current))=(self.drag_starts.get(serial).copied(),response.interact_pointer_pos()){let rect=egui::Rect::from_two_pos(start,current).intersect(response.rect);ui.painter().rect_stroke(rect,0.0_f32,egui::Stroke::new(2.0_f32,egui::Color32::LIGHT_GREEN),egui::StrokeKind::Inside);}if response.drag_stopped(){if let(Some(start),Some(end))=(self.drag_starts.remove(serial),response.interact_pointer_pos()){let(a,b)=(screen_to_pixel(start,response.rect,pixels),screen_to_pixel(end,response.rect,pixels));let(x1,x2)=(a.0.min(b.0),a.0.max(b.0));let(y1,y2)=(a.1.min(b.1),a.1.max(b.1));if x2>x1&&y2>y1{let path=self.paths.entry(serial.clone()).or_insert_with(||default_template_name(serial)).clone();if let Some(capture)=self.sessions.get(serial){let _=commands.try_send(Command::SaveRegion(RegionSelection {serial:serial.clone(),session_id:capture.session_id.clone(),path,frame_size:[pixels[0] as u32,pixels[1] as u32],bounds:[x1,y1,x2,y2]}));}}}}}
     }else{ui.allocate_ui(egui::vec2(width-24.0,h.min(360.0)),|ui|{ui.centered_and_justified(|ui|{ui.label(if session_running{"等待视频帧"}else{"会话自动启动中"});});});}
     ui.horizontal(|ui|{ui.strong(device.model.as_deref().unwrap_or(serial));ui.label(if device.wireless{"无线"}else{"USB"});ui.label(if session_running{"● 会话运行中"}else{"○ 会话自动启动中"});});ui.small(format!("{} · {}",serial,device.state));
     ui.horizontal_wrapped(|ui|{if !session_running{ui.label("会话自动启动中");}else if ui.button("停止会话").clicked(){let _=commands.try_send(Command::StopSession(serial.clone()));}let mode=self.modes.entry(serial.clone()).or_insert(Mode::FiveSeconds);egui::ComboBox::from_id_salt(format!("mode-{serial}")).selected_text(match mode{Mode::Realtime=>"实时预览",Mode::FiveSeconds=>"五秒一图",Mode::Off=>"关闭预览"}).show_ui(ui,|ui|{for(value,label)in[(Mode::Realtime,"实时预览"),(Mode::FiveSeconds,"五秒一图"),(Mode::Off,"关闭预览")]{if ui.selectable_value(mode,value,label).changed(){let _=commands.try_send(Command::SetMode(serial.clone(),value));}}});});
     if let Some(metric)=self.metrics.get(&device.device_id){ui.small(format!("解码 {:.1} · 预览 {:.1} · 脚本 {:.1} FPS｜均值 {:.1}ms · P50 {:.1} · P95 {:.1} · 脚本丢帧 {} · 预览丢帧 {} · 重检 {} · 发布 {}μs · 输入 {}μs（失败 {}）· 视频错误 {} · 帧序 {} · {} 租约 {}",metric.decoded_fps,metric.preview_fps,metric.script_fps,metric.average_script_ms,metric.script_p50_ms,metric.script_p95_ms,metric.dropped_script_frames,metric.preview_dropped_frames,metric.script_rescans,metric.last_publish_us,metric.last_input_us,metric.input_failures,metric.video_packet_errors+metric.video_decode_errors,metric.latest_frame_seq,metric.activity_state,metric.preview_leases));}
     ui.horizontal_wrapped(|ui| {
         // An encoder may reject a high preset. Keep selection available on
         // online devices even if no capture session (or metrics) exists.
         let capture = self.sessions.get(serial);
         let enabled = device.state == "device" && run.is_none()
             && capture.is_none_or(|capture| !capture.script_active);
         ui.add_enabled_ui(enabled, |ui| {
             let mut selected = capture.map(|capture| capture.profile.clone()).unwrap_or_default();
             egui::ComboBox::from_id_salt(format!("capture-profile-{serial}"))
                 .selected_text(capture.map(CaptureInfo::label).unwrap_or_else(|| "采集：选择档位".into()))
                 .show_ui(ui, |ui| {
                     for (value, label) in [("eco", "节能"), ("balanced", "均衡"), ("realtime", "实时")] {
                         if ui.selectable_value(&mut selected, value.to_owned(), label).changed() {
                             let _ = commands.try_send(Command::SetCaptureProfile(serial.clone(), value.to_owned()));
                         }
                     }
                 });
         });
         if let Some(metric) = self.metrics.get(&device.device_id) {
             let mut preview_profile = metric.preview_profile.clone();
             egui::ComboBox::from_id_salt(format!("preview-profile-{serial}"))
                 .selected_text(format!("预览：{}", preview_profile))
                 .show_ui(ui, |ui| {
                     for (value, label) in [("auto", "自动"), ("eco", "节能"), ("balanced", "均衡"), ("realtime", "实时")] {
                         if ui.selectable_value(&mut preview_profile, value.to_owned(), label).changed() {
                             let _ = commands.try_send(Command::SetPreviewProfile(serial.clone(), value.to_owned()));
                         }
                     }
                 });
         }
     });
     ui.horizontal_wrapped(|ui|{let inspect=self.inspect.entry(serial.clone()).or_insert(Inspect::None);if ui.selectable_label(*inspect==Inspect::Point,"点选坐标").clicked(){*inspect=if *inspect==Inspect::Point{Inspect::None}else{Inspect::Point};}if ui.selectable_label(*inspect==Inspect::Region,"框选模板").clicked(){*inspect=if *inspect==Inspect::Region{Inspect::None}else{Inspect::Region};}if let Some((x,y))=self.points.get(serial){ui.label(format!("坐标：{x}, {y}"));}});
     ui.horizontal(|ui|{ui.label("保存位置");ui.add(egui::TextEdit::singleline(self.paths.entry(serial.clone()).or_insert_with(||default_template_name(serial))).id_source(("template-path",serial)));});
     ui.separator();ui.horizontal_wrapped(|ui|{let default=self.scripts.first().cloned().unwrap_or_default();let choice=self.selected.entry(serial.clone()).or_insert(default);egui::ComboBox::from_id_salt(format!("script-{serial}")).selected_text(if choice.is_empty(){"无可用脚本"}else{choice.as_str()}).show_ui(ui,|ui|{for name in &self.scripts{ui.selectable_value(choice,name.clone(),name);}});if let Some(active)=run{ui.colored_label(if active.stalled{egui::Color32::LIGHT_RED}else{egui::Color32::LIGHT_GREEN},format!("{} {}",if active.stalled{"⚠ 疑似卡顿"}else{"●"},active.name.as_deref().unwrap_or("脚本"))).on_hover_text(format!("运行 ID: {}",active.run_id));if ui.button("停止脚本").clicked(){let _=commands.try_send(Command::StopScript(serial.clone()));}}else{let enabled=device.state=="device"&&!choice.is_empty();if ui.add_enabled(enabled,egui::Button::new("运行脚本")).clicked(){let _=commands.try_send(Command::RunScript(serial.clone(),choice.clone()));}}});
    });});if card_response.response.rect.intersects(ui.clip_rect()){visible_serials.lock().unwrap().serials.insert(serial.clone());}}});ui.add_space(10.0);}
  });});
        visible_serials.lock().unwrap().ready = true;
        if window_active {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }
}

fn viewport_active(ctx: &Context) -> bool {
    ctx.input(|input| {
        input.viewport().visible().unwrap_or(true) && input.viewport().focused.unwrap_or(true)
    })
}

fn preview_visible(visibility: &VisibleSerials, serial: &str) -> bool {
    let visibility = visibility.lock().unwrap();
    !visibility.ready || visibility.serials.contains(serial)
}

fn configure(ctx: &Context) {
    let font = std::env::var_os("SCRCPYFORGE_FONT")
        .map(std::path::PathBuf::from)
        .into_iter()
        .chain(
            [
                "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
                "/usr/share/fonts/droid-nonlatin/DroidSansFallbackFull.ttf",
                "/usr/share/fonts/droid-nonlatin/DroidSansFallback.ttf",
                "/System/Library/Fonts/PingFang.ttc",
                "C:\\Windows\\Fonts\\msyh.ttc",
            ]
            .into_iter()
            .map(Into::into),
        )
        .find(|path| path.is_file());
    if let Some(path) = font {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".into(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".into());
            ctx.set_fonts(fonts);
        }
    }
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = egui::Color32::from_rgb(14, 17, 22);
    visuals.window_corner_radius = 12.into();
    ctx.set_visuals(visuals);
}
fn screen_to_pixel(pos: egui::Pos2, rect: egui::Rect, size: [usize; 2]) -> (u32, u32) {
    let x = ((pos.x - rect.left()) / rect.width() * size[0] as f32)
        .clamp(0.0, (size[0].saturating_sub(1)) as f32);
    let y = ((pos.y - rect.top()) / rect.height() * size[1] as f32)
        .clamp(0.0, (size[1].saturating_sub(1)) as f32);
    (x.round() as u32, y.round() as u32)
}
fn default_template_name(serial: &str) -> String {
    format!(
        "{}-template.png",
        serial
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            })
            .collect::<String>()
    )
}
fn endpoint_looks_valid(endpoint: &str) -> bool {
    let parts = if let Some(rest) = endpoint.strip_prefix('[') {
        rest.split_once(']')
            .and_then(|(host, suffix)| suffix.strip_prefix(':').map(|port| (host, port)))
    } else {
        endpoint.rsplit_once(':')
    };
    parts.is_some_and(|(host, port)| {
        !host.is_empty()
            && !host.chars().any(char::is_whitespace)
            && port.parse::<u16>().is_ok_and(|value| value > 0)
    })
}
fn spawn_backend(
    commands: mpsc::Receiver<Command>,
    events: mpsc::SyncSender<Event>,
    latest_frames: LatestFrames,
    visible_serials: VisibleSerials,
    ctx: Context,
) {
    thread::spawn(move || {
        let api = std::env::var("SCRCPYFORGE_API").unwrap_or_else(|_| DEFAULT_API.into());
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .default_headers(auth_headers())
            .build()
            .unwrap();
        let mut modes: HashMap<String, (Mode, Instant)> = HashMap::new();
        let mut preview_profiles: HashMap<String, String> = HashMap::new();
        let mut streams: HashMap<String, Arc<AtomicBool>> = HashMap::new();
        let mut session_ids: HashMap<String, String> = HashMap::new();
        let mut state_etag: Option<String> = None;
        let mut frame_etags: HashMap<String, String> = HashMap::new();
        loop {
            let command_wait = if viewport_active(&ctx) {
                Duration::from_millis(80)
            } else {
                Duration::from_millis(500)
            };
            match commands.recv_timeout(command_wait) {
                Ok(Command::Refresh) => {
                    match get_state::<StateSnapshot>(
                        &client,
                        &format!("{api}/state"),
                        &mut state_etag,
                    ) {
                        Ok(Some(snapshot)) => {
                            let StateSnapshot {
                                devices: d,
                                excluded_transports,
                                sessions: session_snapshots,
                                runs: r,
                                scripts: sc,
                            } = snapshot;
                            let se = session_snapshots
                                .iter()
                                .map(|session| session.serial.clone())
                                .collect::<Vec<_>>();
                            let new_ids = session_snapshots.iter()
                                .map(|session| (session.serial.clone(), session.session_id.clone()))
                                .collect::<HashMap<_, _>>();
                            for (serial, old_id) in &session_ids {
                                if new_ids.get(serial) != Some(old_id) {
                                    if let Some(token) = streams.remove(serial) {
                                        token.store(false, Ordering::Relaxed);
                                    }
                                    frame_etags.remove(serial);
                                    modes.remove(serial);
                                }
                            }
                            session_ids = new_ids;
                            for session in &session_snapshots {
                                let mode = match session.preview_mode.as_str() {
                                    "off" => Mode::Off,
                                    "realtime" => Mode::Realtime,
                                    "five_seconds" => Mode::FiveSeconds,
                                    _ => Mode::FiveSeconds,
                                };
                                modes
                                    .entry(session.serial.clone())
                                    .or_insert((mode, Instant::now() - Duration::from_secs(10)));
                            }
                            modes.retain(|serial, _| se.contains(serial));
                            latest_frames
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .retain(|serial, frame| session_ids.get(serial) == Some(&frame.session_id));
                            preview_profiles.retain(|serial, _| se.contains(serial));
                            frame_etags.retain(|serial, _| se.contains(serial));
                            for event in [Event::Devices(d), Event::ExcludedTransports(excluded_transports), Event::Scripts(sc), Event::Runs(r), Event::Sessions(session_snapshots)] {
                                if events.try_send(event).is_err() {
                                    // A missed bounded-channel snapshot must
                                    // be retried instead of retained by ETag.
                                    state_etag = None;
                                }
                            }
                            let _ = events.try_send(Event::Status("后端运行中".into()));
                        }
                        Ok(None) => {}
                        _ => {
                            let _ = events.try_send(Event::Status("后端不可用".into()));
                        }
                    }
                    if let Ok(metrics) =
                        get::<HashMap<String, Metrics>>(&client, &format!("{api}/metrics"))
                    {
                        for (serial, metric) in &metrics {
                            preview_profiles.insert(serial.clone(), metric.preview_profile.clone());
                        }
                        let _ = events.try_send(Event::Metrics(metrics));
                    }
                }
                Ok(Command::Connect(endpoint)) => {
                    let result = post(
                        &client,
                        &format!("{api}/devices/connect"),
                        serde_json::json!({"endpoint":endpoint}),
                    );
                    let _ = events.try_send(Event::Status(match result {
                        Ok(()) => format!("已连接 {endpoint}"),
                        Err(e) => format!("连接失败：{e}"),
                    }));
                }
                Ok(Command::DiscoverPairingServices) => {
                    let result = get::<Vec<PairingService>>(
                        &client,
                        &format!("{api}/devices/pairing-services"),
                    )
                    .map_err(|error| error.to_string());
                    let _ = events.try_send(Event::PairingServices(result));
                }
                Ok(Command::Pair(endpoint, code)) => {
                    let result = client
                        .post(format!("{api}/devices/pair"))
                        .json(&serde_json::json!({"endpoint":endpoint,"code":code}))
                        .send()
                        .and_then(|response| response.error_for_status())
                        .and_then(|response| response.json::<PairResult>());
                    match result {
                        Ok(result) => {
                            let _ = events.try_send(Event::Devices(result.devices));
                            let _ = events.try_send(Event::PairingFinished(Ok(result.connected)));
                        }
                        Err(error) => {
                            let _ = events.try_send(Event::PairingFinished(Err(error.to_string())));
                        }
                    }
                }
                Ok(Command::SetCaptureProfile(serial, profile)) => {
                    let result = client
                        .post(format!("{api}/sessions/{}/capture-profile", url(&serial)))
                        .timeout(Duration::from_secs(45))
                        .json(&serde_json::json!({"profile":profile}))
                        .send()
                        .and_then(|response| response.error_for_status());
                    let message = match result {
                        Ok(_) => "采集档位已更新".into(),
                        Err(error) => format!("采集切换失败：{error}"),
                    };
                    let _ = events.try_send(Event::Status(message));
                    state_etag = None;
                }
                Ok(Command::SetPreviewProfile(serial, profile)) => {
                    let result = post(
                        &client,
                        &format!("{api}/sessions/{}/preview-profile", url(&serial)),
                        serde_json::json!({"profile":profile}),
                    );
                    if result.is_ok() {
                        preview_profiles.insert(serial, profile);
                    } else if let Err(e) = result {
                        let _ = events.try_send(Event::Status(format!("预览性能设置失败：{e}")));
                    }
                }
                Ok(Command::StopSession(serial)) => {
                    let _ = client
                        .post(format!("{api}/sessions/{}/stop", url(&serial)))
                        .send();
                    modes.remove(&serial);
                    if let Some(token) = streams.remove(&serial) {
                        token.store(false, Ordering::Relaxed);
                    }
                    latest_frames
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&serial);
                    frame_etags.remove(&serial);
                }
                Ok(Command::StopAllSessions) => {
                    let _ = client.post(format!("{api}/sessions/stop-all")).send();
                    modes.clear();
                    for (_, token) in streams.drain() {
                        token.store(false, Ordering::Relaxed);
                    }
                    latest_frames
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clear();
                    frame_etags.clear();
                }
                Ok(Command::StopAllScripts) => {
                    let _ = client.post(format!("{api}/scripts/stop-all")).send();
                }
                Ok(Command::RunScript(serial, name)) => {
                    let result = client
                        .post(format!("{api}/scripts/run-named"))
                        .timeout(Duration::from_secs(60))
                        .json(&serde_json::json!({"serial":serial,"name":name}))
                        .send()
                        .and_then(|response| response.error_for_status());
                    let status = match result {
                        Ok(_) => format!("{serial} 脚本已启动"),
                        Err(error) => format!("脚本启动失败：{error}"),
                    };
                    let _ = events.try_send(Event::Status(status));
                    state_etag = None;
                }
                Ok(Command::StopScript(serial)) => {
                    let _ = client
                        .post(format!("{api}/scripts/devices/{}/stop", url(&serial)))
                        .send();
                }
                Ok(Command::SaveRegion(RegionSelection { serial, session_id, path, frame_size: [frame_width, frame_height], bounds: [x1, y1, x2, y2] })) => {
                    match client
                        .post(format!("{api}/sessions/{}/regions", url(&serial)))
                        .json(&serde_json::json!({"session_id":session_id,"frame_width":frame_width,"frame_height":frame_height,"path":path,"x1":x1,"y1":y1,"x2":x2,"y2":y2}))
                        .send()
                        .and_then(|r| r.error_for_status())
                        .and_then(|r| r.json::<serde_json::Value>())
                    {
                        Ok(v) => {
                            let saved = v
                                .get("path")
                                .and_then(|v| v.as_str())
                                .unwrap_or("模板")
                                .to_owned();
                            let _ = events.try_send(Event::Saved(serial, saved));
                        }
                        Err(e) => {
                            let _ = events.try_send(Event::Status(format!("模板保存失败：{e}")));
                        }
                    }
                }
                Ok(Command::SetMode(serial, mode)) => {
                    let _ = post(
                        &client,
                        &format!("{api}/sessions/{}/preview-mode", url(&serial)),
                        serde_json::json!({"mode":mode.api()}),
                    );
                    if mode != Mode::Realtime {
                        if let Some(token) = streams.remove(&serial) {
                            token.store(false, Ordering::Relaxed);
                        }
                        latest_frames
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&serial);
                        frame_etags.remove(&serial);
                    }
                    modes.insert(serial, (mode, Instant::now() - Duration::from_secs(10)));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if !viewport_active(&ctx) {
                for token in streams.values() {
                    token.store(false, Ordering::Relaxed);
                }
                streams.clear();
                latest_frames
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                continue;
            }
            streams.retain(|serial, token| {
                let keep = modes
                    .get(serial)
                    .is_some_and(|(mode, _)| *mode == Mode::Realtime)
                    && preview_visible(&visible_serials, serial)
                    && token.load(Ordering::Relaxed);
                if !keep {
                    token.store(false, Ordering::Relaxed);
                }
                keep
            });
            for (serial, (mode, last)) in &mut modes {
                if *mode == Mode::Realtime
                    && preview_visible(&visible_serials, serial)
                    && !streams.contains_key(serial)
                    && last.elapsed() >= Duration::from_secs(1)
                {
                    let token = Arc::new(AtomicBool::new(true));
                    spawn_preview_ws(
                        api.clone(),
                        serial.clone(),
                        match session_ids.get(serial) {
                            Some(id) => id.clone(),
                            None => continue,
                        },
                        latest_frames.clone(),
                        token.clone(),
                        ctx.clone(),
                    );
                    streams.insert(serial.clone(), token);
                    *last = Instant::now();
                }
            }
            for (serial, (mode, last)) in &mut modes {
                let due = matches!(mode, Mode::FiveSeconds)
                    && preview_visible(&visible_serials, serial)
                    && last.elapsed() >= Duration::from_secs(5);
                if due {
                    let mut request =
                        client.get(format!("{api}/sessions/{}/frame.jpg", url(serial)));
                    if let Some(etag) = frame_etags.get(serial) {
                        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
                    }
                    if let Ok(response) = request.send() {
                        if response.status().as_u16() != 304 {
                            let session_id = response
                                .headers()
                                .get("x-scrcpyforge-session-id")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            let Some(session_id) =
                                session_id.filter(|id| session_ids.get(serial) == Some(id))
                            else {
                                state_etag = None;
                                *last = Instant::now();
                                continue;
                            };
                            let etag = response
                                .headers()
                                .get(reqwest::header::ETAG)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned);
                            if let Ok(response) = response.error_for_status() {
                                if let Ok(bytes) = response.bytes() {
                                    if store_latest_frame(
                                        &latest_frames,
                                        serial.clone(),
                                        session_id,
                                        bytes.to_vec(),
                                    ) && viewport_active(&ctx)
                                    {
                                        ctx.request_repaint();
                                    }
                                    if let Some(etag) = etag {
                                        frame_etags.insert(serial.clone(), etag);
                                    }
                                }
                            }
                        }
                    }
                    *last = Instant::now();
                }
            }
        }
    });
}
fn spawn_preview_ws(
    api: String,
    serial: String,
    session_id: String,
    latest_frames: LatestFrames,
    running: Arc<AtomicBool>,
    ctx: Context,
) {
    thread::spawn(move || {
        let base = if let Some(rest) = api.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = api.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            api
        };
        let endpoint = format!("{base}/sessions/{}/preview", url(&serial));
        let mut request = match endpoint.as_str().into_client_request() {
            Ok(request) => request,
            Err(_) => {
                running.store(false, Ordering::Relaxed);
                return;
            }
        };
        if let Some(token) = std::env::var_os("SCRCPYFORGE_AUTH_TOKEN") {
            if let Ok(value) = format!("Bearer {}", token.to_string_lossy()).parse() {
                request
                    .headers_mut()
                    .insert(reqwest::header::AUTHORIZATION.as_str(), value);
            }
        }
        if let Ok((mut socket, response)) = tungstenite::connect(request) {
            if response
                .headers()
                .get("x-scrcpyforge-session-id")
                .and_then(|value| value.to_str().ok())
                != Some(session_id.as_str())
            {
                let _ = socket.close(None);
                running.store(false, Ordering::Relaxed);
                return;
            }
            if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
            }
            while running.load(Ordering::Relaxed) {
                match socket.read() {
                    Ok(message) if message.is_binary() => {
                        if store_latest_frame(
                            &latest_frames,
                            serial.clone(),
                            session_id.clone(),
                            message.into_data().to_vec(),
                        ) && viewport_active(&ctx)
                        {
                            ctx.request_repaint();
                        }
                    }
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error))
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        continue
                    }
                    Err(_) => break,
                }
            }
            let _ = socket.close(None);
        }
        running.store(false, Ordering::Relaxed);
    });
}
fn get<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<T, reqwest::Error> {
    client.get(url).send()?.error_for_status()?.json()
}

fn auth_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    if let Some(token) = std::env::var_os("SCRCPYFORGE_AUTH_TOKEN") {
        if let Ok(value) = format!("Bearer {}", token.to_string_lossy()).parse() {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
    }
    headers
}
fn get_state<T: serde::de::DeserializeOwned>(
    client: &reqwest::blocking::Client,
    url: &str,
    etag: &mut Option<String>,
) -> Result<Option<T>, reqwest::Error> {
    let mut request = client.get(url);
    if let Some(value) = etag.as_deref() {
        request = request.header(reqwest::header::IF_NONE_MATCH, value);
    }
    let response = request.send()?;
    if response.status().as_u16() == 304 {
        return Ok(None);
    }
    let value = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let response = response.error_for_status()?;
    let result = response.json()?;
    if value.is_some() {
        *etag = value;
    }
    Ok(Some(result))
}
fn post(
    client: &reqwest::blocking::Client,
    url: &str,
    body: serde_json::Value,
) -> Result<(), reqwest::Error> {
    client.post(url).json(&body).send()?.error_for_status()?;
    Ok(())
}
fn url(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}
fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ScrcpyForge")
            .with_inner_size([520.0, 780.0])
            .with_min_inner_size([340.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native(
        "ScrcpyForge",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::{endpoint_looks_valid, store_decoded_frame, DecodedFrame, LatestFrames};

    #[test]
    fn validates_pairing_endpoints() {
        assert!(endpoint_looks_valid("192.168.1.2:37123"));
        assert!(endpoint_looks_valid("[fe80::1]:37123"));
        assert!(!endpoint_looks_valid("192.168.1.2"));
        assert!(!endpoint_looks_valid("192.168.1.2:0"));
    }

    #[test]
    fn keeps_only_latest_frame_per_device() {
        let frames = LatestFrames::default();
        let frame = |value| DecodedFrame {
            session_id: "session".into(),
            size: [1, 1],
            rgba: vec![value, 0, 0, 255],
        };
        store_decoded_frame(&frames, "device-1".into(), frame(1));
        store_decoded_frame(&frames, "device-1".into(), frame(2));
        store_decoded_frame(&frames, "device-2".into(), frame(3));

        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames["device-1"].rgba, vec![2, 0, 0, 255]);
        assert_eq!(frames["device-2"].rgba, vec![3, 0, 0, 255]);
    }
}
