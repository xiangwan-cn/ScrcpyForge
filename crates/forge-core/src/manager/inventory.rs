//! Project registered ADB transports into usable capture devices. ADB's
//! "device" state alone does not imply an Android display or a physical ID.
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::sync::Semaphore;

use super::{endpoints_equal, fallback_id, service_matches};
use crate::{
    adb::{Adb, AdbTarget, DisplaySupport},
    DeviceInfo, DeviceState, ExcludedTransports, PairingService,
};

const VERIFIED_TTL: Duration = Duration::from_secs(300);
const VERIFIED_GRACE: Duration = Duration::from_secs(600);
const FALLBACK_TTL: Duration = Duration::from_secs(15);
const CHECKING_TTL: Duration = Duration::from_secs(5);
const PROBE_ERROR_TTL: Duration = Duration::from_secs(15);
const UNSUPPORTED_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct DeviceProbes {
    entries: HashMap<AdbTarget, ProbeEntry>,
}

struct ProbeEntry {
    display: DisplaySupport,
    display_verified_at: Option<Instant>,
    id: Option<String>,
    identity_verified_at: Option<Instant>,
    // A truly identity-less Android device remains usable, but don't publish
    // a new transport as a second device on the first failed identity probe.
    display_confirmations: u8,
    checked_at: Instant,
    ready: bool,
    product: Option<String>,
    model: Option<String>,
}

impl ProbeEntry {
    fn same_ready_route(&self, device: &DeviceInfo) -> bool {
        self.ready && self.product == device.product && self.model == device.model
    }

    fn admitted(&self) -> bool {
        self.display == DisplaySupport::Confirmed
            && (self.id.is_some() || self.display_confirmations >= 2)
    }

    fn fresh(&self, device: &DeviceInfo) -> bool {
        self.same_ready_route(device)
            && self.checked_at.elapsed()
                < match self.display {
                    DisplaySupport::Confirmed if self.id.is_some() => VERIFIED_TTL,
                    DisplaySupport::Confirmed if self.admitted() => FALLBACK_TTL,
                    DisplaySupport::Unsupported => UNSUPPORTED_TTL,
                    DisplaySupport::Checking => PROBE_ERROR_TTL,
                    _ => CHECKING_TTL,
                }
    }

    fn update(
        device: &DeviceInfo,
        display: DisplaySupport,
        id: Option<String>,
        previous: Option<&Self>,
        live: bool,
        now: Instant,
    ) -> Self {
        let previous = previous.filter(|entry| entry.same_ready_route(device));
        let retain = |when: Option<Instant>| {
            when.filter(|when| live || now.saturating_duration_since(*when) < VERIFIED_GRACE)
        };
        let display_verified_at = if display == DisplaySupport::Confirmed {
            Some(now)
        } else {
            previous.and_then(|entry| retain(entry.display_verified_at))
        };
        // A brief probe failure on the unchanged route must not disconnect a
        // running session or repeatedly replace a previously verified card.
        let identity_verified_at = if id.is_some() {
            Some(now)
        } else if display_verified_at.is_some() {
            previous.and_then(|entry| retain(entry.identity_verified_at))
        } else {
            None
        };
        let id = id.or_else(|| {
            identity_verified_at.and_then(|_| previous.and_then(|entry| entry.id.clone()))
        });
        let display_confirmations = if display_verified_at.is_some() {
            let prior = previous.map_or(0, |entry| entry.display_confirmations);
            (prior + u8::from(display == DisplaySupport::Confirmed)).min(2)
        } else {
            0
        };
        Self {
            display: if display_verified_at.is_some() {
                DisplaySupport::Confirmed
            } else {
                display
            },
            display_verified_at,
            id,
            identity_verified_at,
            display_confirmations,
            checked_at: now,
            ready: true,
            product: device.product.clone(),
            model: device.model.clone(),
        }
    }
}

impl DeviceProbes {
    pub(super) async fn project(
        &mut self,
        adb: &Adb,
        raw: Vec<DeviceInfo>,
        services: &[PairingService],
        live_routes: &HashSet<AdbTarget>,
    ) -> anyhow::Result<(Vec<DeviceInfo>, ExcludedTransports)> {
        let present = raw
            .iter()
            .map(AdbTarget::from_device)
            .collect::<HashSet<_>>();
        self.entries.retain(|route, _| present.contains(route));
        let mut probes = tokio::task::JoinSet::new();
        let permits = Arc::new(Semaphore::new(4));
        for device in &raw {
            let target = AdbTarget::from_device(device);
            if device.state != DeviceState::Device {
                if let Some(entry) = self.entries.get_mut(&target) {
                    entry.ready = false;
                }
                continue;
            }
            if self
                .entries
                .get(&target)
                .is_some_and(|entry| entry.fresh(device))
            {
                continue;
            }
            let permit = permits.clone().acquire_owned().await?;
            let adb = adb.clone();
            let device = device.clone();
            probes.spawn(async move {
                let _permit = permit;
                let display = adb.display_support(&target).await;
                let id = if display == DisplaySupport::Confirmed {
                    adb.physical_identity(&device).await
                } else {
                    None
                };
                (target, device, display, id)
            });
        }
        while let Some(result) = probes.join_next().await {
            if let Ok((target, device, display, id)) = result {
                let entry = ProbeEntry::update(
                    &device,
                    display,
                    id,
                    self.entries.get(&target),
                    live_routes.contains(&target),
                    Instant::now(),
                );
                self.entries.insert(target, entry);
            }
        }

        let mut eligible = Vec::new();
        let mut excluded = ExcludedTransports::default();
        for mut device in raw {
            match device.state {
                DeviceState::Offline => excluded.offline += 1,
                DeviceState::Unauthorized => excluded.unauthorized += 1,
                DeviceState::Unknown => excluded.unknown += 1,
                DeviceState::Device => {
                    let target = AdbTarget::from_device(&device);
                    match self
                        .entries
                        .get(&target)
                        .filter(|entry| entry.same_ready_route(&device))
                    {
                        Some(entry) if entry.admitted() => {
                            device.device_id =
                                entry.id.clone().unwrap_or_else(|| fallback_id(&target));
                            for service in services {
                                if service_matches(service, &device)
                                    && device.serial != service.endpoint
                                {
                                    device.aliases.push(service.endpoint.clone());
                                }
                            }
                            eligible.push(device);
                        }
                        Some(entry) if entry.display == DisplaySupport::Unsupported => {
                            excluded.unsupported += 1;
                        }
                        _ => excluded.checking += 1,
                    }
                }
            }
        }

        defer_ambiguous_alternatives(&mut eligible, &mut excluded, live_routes);
        Ok((eligible, excluded))
    }
}

fn names(device: &DeviceInfo) -> impl Iterator<Item = &String> {
    std::iter::once(&device.serial).chain(&device.aliases)
}

fn overlaps(device: &DeviceInfo, endpoints: &[String]) -> bool {
    names(device).any(|name| {
        endpoints
            .iter()
            .any(|endpoint| endpoints_equal(name, endpoint))
    })
}

fn defer_ambiguous_alternatives(
    eligible: &mut Vec<DeviceInfo>,
    excluded: &mut ExcludedTransports,
    live_routes: &HashSet<AdbTarget>,
) {
    // On wireless reconnect, an IP route and a DNS-SD route can refer to the
    // exact same advertised endpoint. Defer ambiguous alternatives rather
    // than guessing a physical identity or starting conflicting sessions.
    let fallback = |d: &DeviceInfo| d.device_id.starts_with("sf-link-");
    let live = |d: &DeviceInfo| live_routes.contains(&AdbTarget::from_device(d));
    let verified = eligible
        .iter()
        .filter(|d| !fallback(d))
        .flat_map(names)
        .cloned()
        .collect::<Vec<_>>();
    let live_fallback = eligible
        .iter()
        .filter(|d| fallback(d) && live(d))
        .flat_map(names)
        .cloned()
        .collect::<Vec<_>>();
    let live_verified = eligible
        .iter()
        .filter(|d| !fallback(d) && live(d))
        .map(|d| d.device_id.clone())
        .collect::<HashSet<_>>();
    // If a fallback already has a live session, withhold a newly discovered
    // verified alias (including its other routes) until identity is resolved.
    // Never tear down an already-live verified device to settle ambiguity.
    let deferred = eligible
        .iter()
        .filter(|d| {
            !fallback(d) && !live_verified.contains(&d.device_id) && overlaps(d, &live_fallback)
        })
        .map(|d| d.device_id.clone())
        .collect::<HashSet<_>>();
    eligible.retain(|d| {
        let duplicate = !live(d)
            && if fallback(d) {
                overlaps(d, &verified) || overlaps(d, &live_fallback)
            } else {
                deferred.contains(&d.device_id)
            };
        excluded.checking += usize::from(duplicate);
        !duplicate
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DeviceInfo {
        DeviceInfo {
            serial: "device-a".into(),
            device_id: String::new(),
            aliases: vec![],
            state: DeviceState::Device,
            product: None,
            model: None,
            transport_id: Some("1".into()),
            wireless: false,
        }
    }

    #[test]
    fn requires_display_and_confirms_identityless_devices_before_admission() {
        let device = device();
        let now = Instant::now();
        let unsupported =
            ProbeEntry::update(&device, DisplaySupport::Unsupported, None, None, false, now);
        assert!(!unsupported.admitted());
        assert!(unsupported.fresh(&device));
        let first = ProbeEntry::update(&device, DisplaySupport::Confirmed, None, None, false, now);
        assert!(!first.admitted());
        let failed = ProbeEntry::update(
            &device,
            DisplaySupport::Checking,
            None,
            Some(&first),
            false,
            now,
        );
        assert!(!failed.admitted());
        let second = ProbeEntry::update(
            &device,
            DisplaySupport::Confirmed,
            None,
            Some(&first),
            false,
            now,
        );
        assert!(second.admitted());
    }

    #[test]
    fn verified_live_route_survives_transient_probe_failure_but_not_changed_route() {
        let mut device = device();
        let now = Instant::now();
        let previous = ProbeEntry::update(
            &device,
            DisplaySupport::Confirmed,
            Some("sf-confirmed".into()),
            None,
            false,
            now,
        );
        assert!(previous.admitted());
        let recovered = ProbeEntry::update(
            &device,
            DisplaySupport::Checking,
            None,
            Some(&previous),
            true,
            now,
        );
        assert!(recovered.admitted());
        assert_eq!(recovered.id.as_deref(), Some("sf-confirmed"));
        device.model = Some("different".into());
        let changed = ProbeEntry::update(
            &device,
            DisplaySupport::Checking,
            None,
            Some(&previous),
            true,
            now,
        );
        assert!(!changed.admitted());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probation_hides_duplicate_routes_but_admits_a_real_identityless_display() {
        use std::os::unix::fs::PermissionsExt;
        let path =
            std::env::temp_dir().join(format!("forge-display-test-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"#!/bin/sh
case "$4" in
  wm) echo "Physical size: 1080x2400";;
  getprop) if [ "$2" = 1 ]; then echo DEVICE-A; else echo; fi;;
  *) exit 2;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let adb = Adb::test_program(path.to_string_lossy().into_owned());
        let mut a = device();
        a.serial = "adb-a._adb-tls-connect._tcp".into();
        a.wireless = true;
        let mut duplicate = device();
        duplicate.serial = "192.0.2.10:5555".into();
        duplicate.transport_id = Some("2".into());
        duplicate.wireless = true;
        let mut separate = device();
        separate.serial = "display-without-serial".into();
        separate.transport_id = Some("3".into());
        let services = [PairingService {
            name: "adb-a".into(),
            endpoint: duplicate.serial.clone(),
        }];
        let duplicate_target = AdbTarget::from_device(&duplicate);
        let raw = vec![a.clone(), duplicate, separate.clone()];
        let mut probes = DeviceProbes::default();
        let first = probes
            .project(&adb, raw.clone(), &services, &HashSet::new())
            .await;
        for entry in probes.entries.values_mut() {
            if !entry.admitted() {
                entry.checked_at -= CHECKING_TTL;
            }
        }
        let second = probes
            .project(&adb, raw.clone(), &services, &HashSet::new())
            .await;
        let with_live_fallback = probes
            .project(
                &adb,
                raw,
                &services,
                &[duplicate_target.clone()].into_iter().collect(),
            )
            .await;
        let _ = std::fs::remove_file(&path);
        let (devices, excluded) = first.unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].serial, a.serial);
        assert_eq!(excluded.checking, 2);
        let (devices, excluded) = second.unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|d| d.serial == separate.serial));
        assert_eq!(excluded.checking, 1);
        let (devices, excluded) = with_live_fallback.unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices
            .iter()
            .any(|d| AdbTarget::from_device(d) == duplicate_target));
        assert!(!devices.iter().any(|d| d.serial == a.serial));
        assert_eq!(excluded.checking, 1);
    }
}
