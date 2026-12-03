use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::{broadcast, Mutex, RwLock, Semaphore};

use crate::{
    adb::{mdns_instance, Adb, AdbTarget},
    session::{
        options::{CaptureProfile, SessionOptions},
        ScrcpySession,
    },
    DeviceInfo, DeviceState, ForgeEvent, InputAction, PairingService,
};

#[derive(Clone)]
pub struct DeviceManager {
    adb: Adb,
    devices: Arc<RwLock<Vec<DeviceInfo>>>,
    events: broadcast::Sender<ForgeEvent>,
    sessions: Arc<RwLock<HashMap<String, Arc<ScrcpySession>>>>,
    capture_preferences: Arc<std::sync::Mutex<BTreeMap<String, CaptureProfile>>>,
    default_capture: Arc<std::sync::Mutex<Option<CaptureProfile>>>,
    start_locks: Arc<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    // A scan can involve ADB plus an mDNS browse. Serialize all callers so a
    // button click cannot start a second expensive discovery while the
    // background poll is still running.
    scan_gate: Arc<Mutex<()>>,
    mdns_last_probe: Arc<std::sync::Mutex<Option<Instant>>>,
    mdns_services: Arc<Mutex<Vec<PairingService>>>,
    identities: Arc<Mutex<HashMap<AdbTarget, IdentityEntry>>>,
    stopping_all: Arc<AtomicBool>,
    // Incremented whenever stop-all starts. A start that was already in the
    // ADB/scrcpy connection phase must not insert its result after that stop
    // operation has drained the session map.
    start_epoch: Arc<std::sync::atomic::AtomicU64>,
    stop_all_gate: Arc<Mutex<()>>,
}

#[derive(Clone)]
struct IdentityEntry {
    id: Option<String>,
    checked_at: Instant,
    verified_at: Option<Instant>,
    ready: bool,
    product: Option<String>,
    model: Option<String>,
}

#[derive(serde::Serialize)]
pub struct PairOutcome {
    pub devices: Vec<DeviceInfo>,
    pub connected: bool,
}

impl DeviceManager {
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            adb: Adb::default(),
            devices: Arc::new(RwLock::new(Vec::new())),
            events,
            sessions: Default::default(),
            capture_preferences: Default::default(),
            default_capture: Default::default(),
            start_locks: Default::default(),
            scan_gate: Arc::new(Mutex::new(())),
            mdns_last_probe: Default::default(),
            mdns_services: Default::default(),
            identities: Default::default(),
            stopping_all: Arc::new(AtomicBool::new(false)),
            start_epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stop_all_gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ForgeEvent> {
        self.events.subscribe()
    }
    pub fn event_sender(&self) -> broadcast::Sender<ForgeEvent> {
        self.events.clone()
    }
    pub async fn devices(&self) -> Vec<DeviceInfo> {
        self.devices.read().await.clone()
    }
    pub fn adb(&self) -> &Adb {
        &self.adb
    }
    pub async fn device(&self, target: &str) -> Option<DeviceInfo> {
        find_device(&self.devices.read().await, target).cloned()
    }

    pub async fn session(&self, target: &str) -> Option<Arc<ScrcpySession>> {
        let devices = self.devices.read().await;
        let device = find_device(&devices, target)?;
        let sessions = self.sessions.read().await;
        sessions
            .get(device.key())
            .filter(|session| session_matches(session, device))
            .cloned()
    }

    pub async fn sessions(&self) -> Vec<(String, Arc<ScrcpySession>)> {
        self.snapshot().await.1
    }
    pub async fn snapshot(&self) -> (Vec<DeviceInfo>, Vec<(String, Arc<ScrcpySession>)>) {
        // Inventory and selected route are read at the same lock boundary.
        let devices = self.devices.read().await;
        let sessions = self.sessions.read().await;
        let active = devices
            .iter()
            .filter_map(|device| {
                sessions
                    .get(device.key())
                    .filter(|session| session_matches(session, device))
                    .map(|s| (device.serial.clone(), s.clone()))
            })
            .collect();
        (devices.clone(), active)
    }

    pub async fn start_session(
        &self,
        target: String,
        options: SessionOptions,
    ) -> Result<Arc<ScrcpySession>> {
        self.open_session(target, options, false, false).await
    }

    pub async fn start_preferred_session(
        &self,
        target: String,
        options: SessionOptions,
    ) -> Result<Arc<ScrcpySession>> {
        self.open_session(target, options, true, false).await
    }

    pub async fn replace_capture_session(
        &self,
        target: String,
        options: SessionOptions,
    ) -> Result<Arc<ScrcpySession>> {
        self.open_session(target, options, false, true).await
    }

    pub fn default_capture_profile(&self) -> Result<CaptureProfile> {
        match *self.default_capture.lock().unwrap() {
            Some(profile) => Ok(profile),
            None => CaptureProfile::from_env(),
        }
    }

    pub fn set_default_capture_profile(&self, profile: CaptureProfile) {
        *self.default_capture.lock().unwrap() = Some(profile);
    }

    pub fn capture_preference(&self, device_id: &str) -> Option<CaptureProfile> {
        self.capture_preferences
            .lock()
            .unwrap()
            .get(device_id)
            .copied()
    }

    pub fn capture_preferences(&self) -> BTreeMap<String, CaptureProfile> {
        self.capture_preferences.lock().unwrap().clone()
    }

    pub fn set_capture_preferences(&self, values: BTreeMap<String, CaptureProfile>) {
        *self.capture_preferences.lock().unwrap() = values;
    }

    async fn open_session(
        &self,
        target: String,
        mut options: SessionOptions,
        prefer: bool,
        replace: bool,
    ) -> Result<Arc<ScrcpySession>> {
        anyhow::ensure!(
            !self.stopping_all.load(Ordering::Acquire),
            "session manager is stopping all sessions"
        );
        let start_epoch = self.start_epoch.load(Ordering::Acquire);
        let key = self
            .device(&target)
            .await
            .filter(|d| d.state == DeviceState::Device)
            .map(|d| d.key().to_owned())
            .ok_or_else(|| anyhow::anyhow!("device is not online or is ambiguous"))?;
        let lock = self.device_lock(&key);
        let guard = lock.lock().await;
        let result = async {
            anyhow::ensure!(
                !self.stopping_all.load(Ordering::Acquire)
                    && self.start_epoch.load(Ordering::Acquire) == start_epoch,
                "session manager is stopping all sessions"
            );
            let device = self
                .device(&key)
                .await
                .filter(|d| d.state == DeviceState::Device)
                .ok_or_else(|| anyhow::anyhow!("device is no longer online"))?;
            // Resolve saved capture settings only after acquiring the same
            // per-device lock as a manual capture switch. A queued auto-start
            // can therefore never resurrect an earlier capture geometry.
            if prefer {
                if let Some(profile) = self
                    .capture_preference(&key)
                    .or(*self.default_capture.lock().unwrap())
                {
                    options = SessionOptions::with_capture_profile(profile);
                }
            }
            let mut preview = None;
            if let Some(existing) = self.session(&key).await {
                if !replace || options.matches_capture(existing.capture) {
                    return Ok(existing);
                }
                let (_, script_active, _, preview_profile, preview_mode) =
                    existing.frames.stable_state_now();
                anyhow::ensure!(
                    !script_active,
                    "stop the script before switching capture preset"
                );
                preview = Some((preview_profile, preview_mode));
                options.codec = existing.codec;
            }
            let old = self.sessions.write().await.remove(&key);
            if let Some(old) = old {
                let _ = old.shutdown().await;
                let _ = self.events.send(ForgeEvent::SessionChanged {
                    device_id: key.clone(),
                });
            }
            let session = Arc::new(ScrcpySession::connect_device(device.clone(), options).await?);
            if let Some((profile, mode)) = preview {
                session.frames.set_preview_profile_now(profile);
                session.frames.set_preview_mode_now(mode);
            }
            // The inventory could change during the scrcpy handshake. Publish
            // only if the selected physical device and exact route still match.
            let devices = self.devices.read().await;
            let current = find_device(&devices, &key);
            let mut sessions = self.sessions.write().await;
            if self.stopping_all.load(Ordering::Acquire)
                || self.start_epoch.load(Ordering::Acquire) != start_epoch
                || !current.is_some_and(|d| session_matches(&session, d))
            {
                drop(sessions);
                drop(devices);
                let _ = session.shutdown().await;
                anyhow::bail!("device route changed while starting a session");
            }
            sessions.insert(key.clone(), session.clone());
            let _ = self.events.send(ForgeEvent::SessionChanged {
                device_id: key.clone(),
            });
            Ok(session)
        }
        .await;
        drop(guard);
        self.prune_start_lock(&key, &lock);
        result
    }

    pub async fn stop_session(&self, target: &str) -> bool {
        let Some(key) = self.device(target).await.map(|d| d.key().to_owned()) else {
            return false;
        };
        let lock = self.device_lock(&key);
        let guard = lock.lock().await;
        let session = self.sessions.write().await.remove(&key);
        let stopped = if let Some(session) = session {
            let _ = session.shutdown().await;
            true
        } else {
            false
        };
        drop(guard);
        self.prune_start_lock(&key, &lock);
        if stopped {
            let _ = self
                .events
                .send(ForgeEvent::SessionChanged { device_id: key });
        }
        stopped
    }

    fn device_lock(&self, key: &str) -> Arc<Mutex<()>> {
        self.start_locks
            .lock()
            .unwrap()
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    async fn prune_stale_sessions(&self) {
        let keys = self
            .sessions
            .read()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            let lock = self.device_lock(&key);
            let guard = lock.lock().await;
            let devices = self.devices.read().await;
            let mut sessions = self.sessions.write().await;
            let removed = if sessions.get(&key).is_some_and(|s| {
                !find_device(&devices, &key).is_some_and(|d| session_matches(s, d))
            }) {
                sessions.remove(&key)
            } else {
                None
            };
            drop(sessions);
            drop(devices);
            if let Some(session) = removed {
                let _ = session.shutdown().await;
                let _ = self.events.send(ForgeEvent::SessionChanged {
                    device_id: key.clone(),
                });
            }
            drop(guard);
            self.prune_start_lock(&key, &lock);
        }
    }

    pub async fn stop_all_sessions(&self) {
        let _stop_all_guard = self.stop_all_gate.lock().await;
        self.start_epoch.fetch_add(1, Ordering::AcqRel);
        self.stopping_all.store(true, Ordering::Release);
        let _reset = StopAllFlag(self.stopping_all.clone());
        let sessions = self
            .sessions
            .write()
            .await
            .drain()
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        let concurrency = std::env::var("SCRCPYFORGE_SESSION_STOP_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 16);
        let permits = Arc::new(Semaphore::new(concurrency));
        let mut tasks = tokio::task::JoinSet::new();
        for session in sessions {
            let permit = permits.clone().acquire_owned().await;
            let Ok(permit) = permit else { break };
            tasks.spawn(async move {
                let _permit = permit;
                let _ = session.shutdown().await;
            });
        }
        while tasks.join_next().await.is_some() {}
        let locks = self
            .start_locks
            .lock()
            .unwrap()
            .iter()
            .map(|(serial, lock)| (serial.clone(), lock.clone()))
            .collect::<Vec<_>>();
        for (serial, lock) in locks {
            self.prune_start_lock(&serial, &lock);
        }
    }

    pub async fn scan(&self, connect_mdns: bool) -> Result<Vec<DeviceInfo>> {
        let _guard = self.scan_gate.lock().await;
        self.scan_inner(connect_mdns).await
    }

    async fn refresh_mdns(&self, force: bool) -> Vec<PairingService> {
        let due = force
            || self
                .mdns_last_probe
                .lock()
                .unwrap()
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(10));
        if due {
            *self.mdns_last_probe.lock().unwrap() = Some(Instant::now());
            let services =
                tokio::time::timeout(Duration::from_secs(6), self.adb.mdns_connect_services())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
            *self.mdns_services.lock().await = services;
        }
        self.mdns_services.lock().await.clone()
    }

    async fn scan_inner(&self, connect_mdns: bool) -> Result<Vec<DeviceInfo>> {
        let mut raw = self.adb.devices().await?;
        let probe_due = self
            .mdns_last_probe
            .lock()
            .unwrap()
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(10));
        let services = self.refresh_mdns(false).await;
        if connect_mdns && probe_due {
            let mut attempted = HashSet::new();
            let mut tasks = tokio::task::JoinSet::new();
            let permits = Arc::new(Semaphore::new(4));
            // Do not open an IP transport when the exact advertised mDNS
            // service is already registered by ADB (including conflict names).
            for service in services.iter().take(32) {
                if service_connected(service, &raw) || !attempted.insert(service.endpoint.clone()) {
                    continue;
                }
                let permit = permits.clone().acquire_owned().await?;
                let adb = self.adb.clone();
                let endpoint = service.endpoint.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ = adb.connect(&endpoint).await;
                });
            }
            while tasks.join_next().await.is_some() {}
            if !attempted.is_empty() {
                raw = self.adb.devices().await?;
            }
        }
        self.publish_inventory(raw, &services).await
    }

    async fn publish_inventory(
        &self,
        mut raw: Vec<DeviceInfo>,
        services: &[PairingService],
    ) -> Result<Vec<DeviceInfo>> {
        let now = Instant::now();
        let live_routes = self
            .sessions
            .read()
            .await
            .values()
            .filter(|s| s.is_alive())
            .map(|s| s.target.clone())
            .collect::<HashSet<_>>();
        let mut cache = self.identities.lock().await;
        let present = raw
            .iter()
            .map(AdbTarget::from_device)
            .collect::<HashSet<_>>();
        cache.retain(|route, _| present.contains(route));
        let mut probes = tokio::task::JoinSet::new();
        let permits = Arc::new(Semaphore::new(4));
        for device in &raw {
            let target = AdbTarget::from_device(device);
            let ready = device.state == DeviceState::Device;
            if !ready {
                if let Some(entry) = cache.get_mut(&target) {
                    entry.ready = false;
                }
                continue;
            }
            let fresh = cache.get(&target).is_some_and(|entry| {
                entry.ready
                    && entry.product == device.product
                    && entry.model == device.model
                    && entry.checked_at.elapsed()
                        < if entry.id.is_some() {
                            Duration::from_secs(300)
                        } else {
                            Duration::from_secs(15)
                        }
            });
            if fresh {
                continue;
            }
            let permit = permits.clone().acquire_owned().await?;
            let adb = self.adb.clone();
            let device = device.clone();
            probes.spawn(async move {
                let _permit = permit;
                let id = adb.physical_identity(&device).await;
                (target, device, id)
            });
        }
        while let Some(result) = probes.join_next().await {
            if let Ok((target, device, id)) = result {
                // A brief probe failure on an unchanged, still-live route
                // must not split a known physical device into two sessions.
                let previous = cache.get(&target).filter(|entry| {
                    entry.ready
                        && entry.product == device.product
                        && entry.model == device.model
                        && (entry
                            .verified_at
                            .is_some_and(|when| when.elapsed() < Duration::from_secs(600))
                            || live_routes.contains(&target))
                });
                let verified_at = if id.is_some() {
                    Some(now)
                } else {
                    previous.and_then(|entry| entry.verified_at)
                };
                let id = id.or_else(|| previous.and_then(|entry| entry.id.clone()));
                cache.insert(
                    target,
                    IdentityEntry {
                        id,
                        checked_at: now,
                        verified_at,
                        ready: true,
                        product: device.product,
                        model: device.model,
                    },
                );
            }
        }
        for device in &mut raw {
            let target = AdbTarget::from_device(device);
            device.device_id = cache
                .get(&target)
                .and_then(|entry| entry.id.clone())
                .unwrap_or_else(|| fallback_id(&target));
            for service in services {
                if service_matches(service, device) && device.serial != service.endpoint {
                    device.aliases.push(service.endpoint.clone());
                }
            }
        }
        drop(cache);
        let mut current = self.devices.write().await;
        let sessions = self.sessions.read().await;
        let active = sessions
            .iter()
            .filter(|(_, session)| session.is_alive())
            .map(|(key, session)| {
                (
                    key.clone(),
                    ActiveRoute {
                        target: session.target.clone(),
                        script_active: session.frames.stable_state_now().1,
                    },
                )
            })
            .collect();
        let devices = group_devices(raw, &current, &active);
        let changed = *current != devices;
        *current = devices.clone();
        drop(sessions);
        drop(current);
        // Removal of an old route is serialized with the next session start.
        self.prune_stale_sessions().await;
        self.start_locks
            .lock()
            .unwrap()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        if changed {
            let _ = self.events.send(ForgeEvent::DeviceSnapshot {
                devices: devices.clone(),
            });
        }
        Ok(devices)
    }

    pub async fn connect(&self, endpoint: &str) -> Result<Vec<DeviceInfo>> {
        let _guard = self.scan_gate.lock().await;
        let raw = self.adb.devices().await?;
        let services = self.refresh_mdns(true).await;
        if !endpoint_connected(endpoint, &raw)
            && !services
                .iter()
                .any(|s| endpoints_equal(&s.endpoint, endpoint) && service_connected(s, &raw))
        {
            self.adb.connect(endpoint).await?;
        }
        let devices = self.scan_inner(false).await?;
        anyhow::ensure!(
            devices.iter().any(|d| d.state == DeviceState::Device
                && (endpoints_equal(&d.serial, endpoint)
                    || d.aliases.iter().any(|a| endpoints_equal(a, endpoint)))),
            "ADB did not report the requested endpoint as online"
        );
        Ok(devices)
    }

    pub async fn pairing_services(&self) -> Result<Vec<PairingService>> {
        self.adb.pairing_services().await
    }

    pub async fn pair(&self, endpoint: &str, code: &str) -> Result<PairOutcome> {
        let _guard = self.scan_gate.lock().await;
        let guid = self.adb.pair(endpoint, code).await?;
        let host = endpoint_host(endpoint);
        let services = self.refresh_mdns(true).await;
        let candidates = pairing_candidates(&services, &host, guid.as_deref());
        // adb may connect automatically before its separate connect service
        // is browsed. Use the verified pairing GUID or the matching service.
        let connected = |raw: &[DeviceInfo]| {
            raw.iter().any(|d| {
                d.state == DeviceState::Device
                    && guid.as_deref().is_some_and(|g| {
                        mdns_instance(&d.serial).is_some_and(|name| instance_matches_guid(name, g))
                    })
            }) || candidates.iter().any(|s| service_connected(s, raw))
        };
        let mut raw = self.adb.devices().await?;
        for _ in 0..4 {
            if connected(&raw) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            raw = self.adb.devices().await?;
        }
        if !connected(&raw) {
            // Without a matching GUID, never guess between multiple devices
            // sharing one host. The caller can use the explicit connect address.
            if let Some(service) = candidates.first() {
                let _ = self.adb.connect(&service.endpoint).await;
                raw = self.adb.devices().await?;
            }
        }
        let is_connected = connected(&raw);
        let devices = self.publish_inventory(raw, &services).await?;
        Ok(PairOutcome {
            devices,
            connected: is_connected,
        })
    }

    pub async fn screenshot(&self, target: &str) -> Result<Vec<u8>> {
        let device = self
            .device(target)
            .await
            .filter(|d| d.state == DeviceState::Device)
            .ok_or_else(|| anyhow::anyhow!("device is not online or is ambiguous"))?;
        self.adb
            .screenshot_target(&AdbTarget::from_device(&device))
            .await
    }
    pub async fn input(&self, target: &str, action: &InputAction) -> Result<()> {
        let device = self
            .device(target)
            .await
            .filter(|d| d.state == DeviceState::Device)
            .ok_or_else(|| anyhow::anyhow!("device is not online or is ambiguous"))?;
        self.adb
            .input_target(&AdbTarget::from_device(&device), action)
            .await
    }

    fn prune_start_lock(&self, serial: &str, lock: &Arc<tokio::sync::Mutex<()>>) {
        let mut locks = self.start_locks.lock().unwrap();
        if locks
            .get(serial)
            .is_some_and(|current| Arc::ptr_eq(current, lock) && Arc::strong_count(current) == 2)
        {
            // One reference belongs to the map and one to the caller. Waiting
            // starters keep extra references, so their lock is never removed
            // while it can still serialize a new session.
            locks.remove(serial);
        }
    }
}

struct StopAllFlag(Arc<AtomicBool>);

impl Drop for StopAllFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Default for DeviceManager {
    fn default() -> Self {
        Self::new()
    }
}

fn find_device<'a>(devices: &'a [DeviceInfo], target: &str) -> Option<&'a DeviceInfo> {
    if let Some(device) = devices
        .iter()
        .find(|d| !d.device_id.is_empty() && d.device_id == target)
    {
        return Some(device);
    }
    let mut matches = devices.iter().filter(|d| d.matches_target(target));
    let first = matches.next()?;
    // Never silently direct an ambiguous alias to a different phone.
    if matches.next().is_some() {
        None
    } else {
        Some(first)
    }
}

fn session_matches(session: &ScrcpySession, device: &DeviceInfo) -> bool {
    session.is_alive()
        && device.state == DeviceState::Device
        && session.target == AdbTarget::from_device(device)
}

fn fallback_id(target: &AdbTarget) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"scrcpyforge-transport-v1\0");
    hash.update(target.serial.as_bytes());
    hash.update(b"\0");
    hash.update(target.transport_id.as_deref().unwrap_or("").as_bytes());
    format!("sf-link-{:x}", hash.finalize())
}

#[derive(Clone)]
struct ActiveRoute {
    target: AdbTarget,
    script_active: bool,
}

fn group_devices(
    raw: Vec<DeviceInfo>,
    previous: &[DeviceInfo],
    active: &HashMap<String, ActiveRoute>,
) -> Vec<DeviceInfo> {
    let mut groups = HashMap::<String, Vec<DeviceInfo>>::new();
    for device in raw {
        groups
            .entry(device.key().to_owned())
            .or_default()
            .push(device);
    }
    let mut devices = Vec::new();
    for (physical_key, mut routes) in groups {
        // If identity probing initially failed, a session may already be
        // running under a conservative transport key. Learning its verified
        // identity later must not tear down that session or split its aliases.
        // Keep its key until the live route ends. Never carry a verified key
        // into a different verified physical identity.
        let active_key = active
            .iter()
            .filter(|(key, route)| {
                (key.as_str() == physical_key || key.starts_with("sf-link-"))
                    && routes.iter().any(|d| {
                        d.state == DeviceState::Device && AdbTarget::from_device(d) == route.target
                    })
            })
            .min_by(|(a_key, a), (b_key, b)| {
                (
                    !a.script_active,
                    a_key.as_str() != physical_key,
                    a_key.as_str(),
                )
                    .cmp(&(
                        !b.script_active,
                        b_key.as_str() != physical_key,
                        b_key.as_str(),
                    ))
            })
            .map(|(key, _)| key.clone());
        // Keep a fallback key for the lifetime of its exact registered
        // transport, even after an explicit session stop. Otherwise the
        // stop-suppression key would change under the autostart policy.
        let prior_fallback = previous
            .iter()
            .filter(|d| {
                d.key().starts_with("sf-link-")
                    && routes.iter().any(|route| {
                        route.state == DeviceState::Device
                            && AdbTarget::from_device(route) == AdbTarget::from_device(d)
                    })
            })
            .map(|d| d.key().to_owned())
            .min();
        let key = active_key.or(prior_fallback).unwrap_or(physical_key);
        let previous = previous
            .iter()
            .find(|d| d.key() == key)
            .map(AdbTarget::from_device);
        routes.sort_by(|a, b| {
            let rank = |d: &DeviceInfo| {
                let target = AdbTarget::from_device(d);
                (
                    d.state != DeviceState::Device,
                    active.get(&key).is_none_or(|route| route.target != target),
                    previous.as_ref() != Some(&target),
                    d.wireless,
                    mdns_instance(&d.serial).is_some(),
                )
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.serial.cmp(&b.serial))
                .then_with(|| a.transport_id.cmp(&b.transport_id))
        });
        let mut primary = routes.remove(0);
        primary.device_id = key;
        for route in routes {
            primary.aliases.push(route.serial);
            primary.aliases.extend(route.aliases);
        }
        primary.aliases.retain(|alias| alias != &primary.serial);
        primary.aliases.sort();
        primary.aliases.dedup();
        devices.push(primary);
    }
    devices.sort_by(|a, b| a.key().cmp(b.key()));
    devices
}

fn endpoints_equal(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
        || matches!((a.parse::<std::net::SocketAddr>(), b.parse::<std::net::SocketAddr>()), (Ok(a), Ok(b)) if a == b)
}
fn endpoint_connected(endpoint: &str, devices: &[DeviceInfo]) -> bool {
    devices
        .iter()
        .any(|d| d.state == DeviceState::Device && endpoints_equal(&d.serial, endpoint))
}
fn service_matches(service: &PairingService, device: &DeviceInfo) -> bool {
    endpoints_equal(&service.endpoint, &device.serial)
        || mdns_instance(&device.serial)
            .is_some_and(|name| name.eq_ignore_ascii_case(&service.name))
}
fn service_connected(service: &PairingService, devices: &[DeviceInfo]) -> bool {
    devices
        .iter()
        .any(|d| d.state == DeviceState::Device && service_matches(service, d))
}
fn instance_matches_guid(name: &str, guid: &str) -> bool {
    name.eq_ignore_ascii_case(guid)
        || name
            .strip_suffix(')')
            .and_then(|v| v.rsplit_once(" ("))
            .is_some_and(|(base, n)| {
                !n.is_empty()
                    && n.bytes().all(|b| b.is_ascii_digit())
                    && base.eq_ignore_ascii_case(guid)
            })
}
fn pairing_candidates<'a>(
    services: &'a [PairingService],
    host: &str,
    guid: Option<&str>,
) -> Vec<&'a PairingService> {
    let matching = services
        .iter()
        .filter(|s| {
            endpoint_host(&s.endpoint).eq_ignore_ascii_case(host)
                && guid.is_none_or(|g| instance_matches_guid(&s.name, g))
        })
        .collect::<Vec<_>>();
    if guid.is_none()
        && matching
            .iter()
            .map(|s| &s.name)
            .collect::<HashSet<_>>()
            .len()
            > 1
    {
        vec![]
    } else {
        matching
    }
}

fn endpoint_host(endpoint: &str) -> String {
    if let Ok(address) = endpoint.parse::<std::net::SocketAddr>() {
        return address.ip().to_string();
    }
    if let Some(rest) = endpoint.strip_prefix('[') {
        return rest
            .split_once(']')
            .map(|(host, _)| host.to_owned())
            .unwrap_or_else(|| endpoint.to_owned());
    }
    endpoint
        .rsplit_once(':')
        .map(|(host, _)| host.to_owned())
        .unwrap_or_else(|| endpoint.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{endpoint_connected, endpoint_host};
    use crate::{DeviceInfo, DeviceState};

    #[test]
    fn discovery_skips_only_ready_matching_transports() {
        let device = |serial: &str, state| DeviceInfo {
            serial: serial.into(),
            device_id: String::new(),
            aliases: vec![],
            state,
            product: None,
            model: None,
            transport_id: None,
            wireless: true,
        };
        assert!(endpoint_connected(
            "192.168.1.2:37123",
            &[device("192.168.1.2:37123", DeviceState::Device)]
        ));
        assert!(endpoint_connected(
            "[::1]:37123",
            &[device("[0:0:0:0:0:0:0:1]:37123", DeviceState::Device)]
        ));
        assert!(!endpoint_connected(
            "192.168.1.2:37123",
            &[device("192.168.1.2:37123", DeviceState::Offline)]
        ));
        assert!(!endpoint_connected(
            "192.168.1.2:37124",
            &[device("192.168.1.2:37123", DeviceState::Device)]
        ));
    }

    #[test]
    fn groups_verified_identity_but_preserves_same_model_devices_and_active_route() {
        let make = |serial: &str, id: &str, t: &str, state| DeviceInfo {
            serial: serial.into(),
            device_id: id.into(),
            aliases: vec![],
            state,
            product: Some("same".into()),
            model: Some("same".into()),
            transport_id: Some(t.into()),
            wireless: true,
        };
        let first = make("192.0.2.10:5555", "physical-a", "3", DeviceState::Device);
        let second = make(
            "adb-a (2)._adb-tls-connect._tcp",
            "physical-a",
            "2",
            DeviceState::Device,
        );
        let third = make(
            "adb-b._adb-tls-connect._tcp",
            "physical-b",
            "1",
            DeviceState::Device,
        );
        let active = [(
            "physical-a".into(),
            super::ActiveRoute {
                target: super::AdbTarget::from_device(&second),
                script_active: true,
            },
        )]
        .into_iter()
        .collect();
        let grouped =
            super::group_devices(vec![first.clone(), second.clone(), third], &[], &active);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].serial, second.serial);
        assert_eq!(
            super::find_device(&grouped, &first.serial).unwrap().key(),
            "physical-a"
        );
        let mut offline = second;
        offline.state = DeviceState::Offline;
        let next = super::group_devices(vec![first.clone(), offline], &grouped, &active);
        assert_eq!(next[0].serial, first.serial);
    }
    #[test]
    fn identity_upgrade_keeps_a_running_fallback_route_and_merges_aliases() {
        let make = |serial: &str, transport: &str| DeviceInfo {
            serial: serial.into(),
            device_id: "sf-verified".into(),
            aliases: vec![],
            state: DeviceState::Device,
            product: Some("p".into()),
            model: Some("m".into()),
            transport_id: Some(transport.into()),
            wireless: true,
        };
        let a = make("192.0.2.10:5555", "2");
        let b = make("adb-a._adb-tls-connect._tcp", "1");
        let active = [(
            "sf-link-old".into(),
            super::ActiveRoute {
                target: super::AdbTarget::from_device(&b),
                script_active: true,
            },
        )]
        .into_iter()
        .collect();
        let grouped = super::group_devices(vec![a, b.clone()], &[], &active);
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].key(), "sf-link-old");
        assert_eq!(grouped[0].serial, b.serial);
        let next = super::group_devices(vec![b], &grouped, &Default::default());
        assert_eq!(next[0].key(), "sf-link-old"); // explicit stop retains its suppression identity
    }
    #[test]
    fn discovery_recognizes_mdns_alias_without_an_extra_ip_connection() {
        let device = DeviceInfo {
            serial: "adb-a (2)._adb-tls-connect._tcp".into(),
            device_id: "a".into(),
            aliases: vec![],
            state: DeviceState::Device,
            product: None,
            model: None,
            transport_id: Some("2".into()),
            wireless: true,
        };
        let service = crate::PairingService {
            name: "adb-a (2)".into(),
            endpoint: "192.0.2.10:5555".into(),
        };
        assert!(super::service_connected(&service, &[device]));
        assert!(super::instance_matches_guid("adb-a (2)", "adb-a"));
        assert!(!super::instance_matches_guid("adb-b", "adb-a"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scan_groups_realistic_transport_output_and_caches_identity_probes() {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("forge-inventory-test-{}", uuid::Uuid::new_v4()));
        let log = path.with_extension("log");
        let script = format!(
            r#"#!/bin/sh
case "$1" in
  devices) printf 'List of devices attached\n192.0.2.10:5555 device product:p model:m transport_id:3\nadb-a (2)._adb-tls-connect._tcp device product:p model:m transport_id:2\nadb-a._adb-tls-connect._tcp device product:p model:m transport_id:1\nadb-b._adb-tls-connect._tcp device product:p model:m transport_id:4\n';;
  mdns) printf 'List of discovered mdns services\nadb-a (2)\t_adb-tls-connect._tcp\t192.0.2.10:5555\nadb-a\t_adb-tls-connect._tcp\t192.0.2.10:5556\nadb-b\t_adb-tls-connect._tcp\t192.0.2.11:5555\n';;
  -t) printf '%s\n' "$2" >> '{}'; if [ "$2" = 4 ]; then echo DEVICE-B; else echo DEVICE-A; fi;;
  *) exit 2;;
esac
"#,
            log.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut manager = super::DeviceManager::new();
        manager.adb = super::Adb::test_program(path.to_string_lossy().to_string());
        let first = manager.scan(false).await;
        let second = manager.scan(false).await;
        let probes = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&log);
        let first = first.unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(first, second.unwrap());
        assert_eq!(probes.lines().count(), 4);
        let physical = first
            .iter()
            .find(|d| d.serial == "192.0.2.10:5555")
            .unwrap();
        assert_eq!(physical.aliases.len(), 3);
        assert!(physical.matches_target("adb-a (2)._adb-tls-connect._tcp"));
    }

    #[test]
    fn extracts_endpoint_hosts() {
        assert_eq!(endpoint_host("192.168.1.2:37001"), "192.168.1.2");
        assert_eq!(endpoint_host("[fe80::1]:37001"), "fe80::1");
        assert_eq!(endpoint_host("phone.local:37001"), "phone.local");
    }
}
