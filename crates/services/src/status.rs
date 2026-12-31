use crate::{audio, brightness};
use std::{fs, os::unix::net::UnixDatagram, path::Path, sync::mpsc, thread, time::Duration};
use winnerboard_session::{Event, Request};

pub fn start_controls(channel: UnixDatagram) -> mpsc::SyncSender<Request> {
    let (tx, rx) = mpsc::sync_channel(32);
    thread::spawn(move || {
        let send = |event| channel.send(&serde_json::to_vec(&event)?);
        for request in rx {
            if !matches!(request, Request::RefreshControls)
                && !crate::ALLOW_SYSTEM.load(std::sync::atomic::Ordering::Acquire)
            {
                continue;
            }
            let result = match request {
                Request::SetVolume(percent) => audio::set_volume(percent),
                Request::SetMuted(muted) => audio::set_muted(muted),
                Request::SetBrightness(percent) => brightness::set(percent),
                Request::RefreshControls => Ok(()),
                _ => continue,
            };
            if result.is_err() && send(Event::Error("Could not update controls".into())).is_err() {
                break;
            }
            let (volume, muted) = audio::read().unzip();
            if send(Event::Controls {
                volume,
                muted: muted.unwrap_or(false),
                brightness: brightness::read(),
            })
            .is_err()
            {
                break;
            }
        }
    });
    tx
}

fn attribute(path: &Path, name: &str) -> Option<String> {
    Some(fs::read_to_string(path.join(name)).ok()?.trim().to_owned())
}

fn battery() -> Option<(u8, bool)> {
    fs::read_dir("/sys/class/power_supply")
        .ok()?
        .find_map(|entry| {
            let path = entry.ok()?.path();
            if attribute(&path, "type")? != "Battery"
                || attribute(&path, "scope").as_deref() == Some("Device")
                || attribute(&path, "present").as_deref() == Some("0")
            {
                return None;
            }
            let level = attribute(&path, "capacity")?.parse::<u8>().ok()?;
            (level <= 100).then(|| {
                (
                    level,
                    attribute(&path, "status").as_deref() == Some("Charging"),
                )
            })
        })
}

fn temperature() -> Option<i16> {
    fs::read_dir("/sys/class/thermal")
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            entry
                .file_name()
                .to_str()?
                .strip_prefix("thermal_zone")?
                .parse::<u32>()
                .ok()?;
            let path = entry.path();
            let kind = attribute(&path, "type")?.to_ascii_lowercase();
            if !kind.split(['-', '_', ' ']).any(|part| {
                matches!(
                    part.trim_end_matches(|c: char| c.is_ascii_digit()),
                    "cpu" | "soc" | "skin" | "chassis" | "battery" | "pkg" | "acpitz"
                )
            }) {
                return None;
            }
            let value = attribute(&path, "temp")?.parse::<i32>().ok()?;
            (-40_000..=150_000).contains(&value).then_some(value)
        })
        .max()
        .map(|value| (value / 1000) as i16)
}

fn connection() -> Option<&'static str> {
    let mut ethernet = false;
    let mut down = false;
    let mut unknown = false;
    for entry in fs::read_dir("/sys/class/net").ok()? {
        let path = entry.ok()?.path();
        // Virtual bridges and tunnels do not indicate a physical link.
        if !path.join("device").try_exists().ok()? {
            continue;
        }
        match attribute(&path, "operstate").as_deref() {
            Some("up") if path.join("wireless").is_dir() || path.join("phy80211").exists() => {
                return Some("Wi-Fi");
            }
            Some("up") if attribute(&path, "type").as_deref() == Some("1") => ethernet = true,
            Some("down" | "lowerlayerdown" | "notpresent") => down = true,
            _ => unknown = true,
        }
    }
    if ethernet {
        Some("Ethernet")
    } else if down && !unknown {
        Some("Offline")
    } else {
        None
    }
}

pub fn start(channel: UnixDatagram) {
    thread::spawn(move || {
        let mut previous = None;
        let mut low_battery = false;
        let mut hot = false;
        loop {
            let (battery, charging) = battery().unzip();
            let charging = charging.unwrap_or(false);
            let temperature = temperature();
            low_battery = !charging
                && battery.is_some_and(|level| if low_battery { level < 20 } else { level <= 15 });
            hot = temperature.is_some_and(|degrees| if hot { degrees > 75 } else { degrees >= 85 });
            let Ok(bytes) = serde_json::to_vec(&Event::Status {
                battery,
                charging,
                temperature,
                constrained: low_battery || hot,
                connection: connection().map(String::from),
            }) else {
                break;
            };
            if previous.as_ref() != Some(&bytes) {
                if channel.send(&bytes).is_err() {
                    break;
                }
                previous = Some(bytes);
            }
            thread::sleep(Duration::from_secs(60));
        }
    });
}
