use std::{io, process::Command, sync::atomic::Ordering};

const SINK: &str = "@DEFAULT_AUDIO_SINK@";

fn wpctl(args: &[&str]) -> io::Result<String> {
    let output = Command::new("wpctl")
        .env("LC_ALL", "C")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "wpctl {} failed: {}",
            args[0], output.status
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

pub fn read() -> Option<(u8, bool)> {
    let output = wpctl(&["get-volume", SINK]).ok()?;
    let value = output.trim().strip_prefix("Volume: ")?;
    let muted = value.strip_suffix(" [MUTED]");
    let volume = muted.unwrap_or(value).parse::<f64>().ok()?;
    if !volume.is_finite() || volume < 0.0 {
        return None;
    }
    Some(((volume.min(1.0) * 100.0).round() as u8, muted.is_some()))
}

pub fn outputs() -> Vec<(String, bool, u32)> {
    let status = wpctl(&["status"]).unwrap_or_default();
    let mut sinks: Vec<_> = status
        .lines()
        .skip_while(|line| *line != "Audio")
        .take_while(|line| *line != "Video")
        .skip_while(|line| line.trim() != "├─ Sinks:")
        .skip(1)
        .map_while(|line| line.trim_start().strip_prefix('│'))
        .filter_map(|line| {
            let line = line.trim_start();
            let (id, label) = line.trim_start_matches('*').trim_start().split_once(". ")?;
            let name = label
                .rsplit_once(" [vol:")
                .map_or(label, |(name, _)| name)
                .trim();
            if name.is_empty() || name.len() > 160 || name.contains(char::is_control) {
                return None;
            }
            Some((
                name.to_owned(),
                line.starts_with('*'),
                id.parse::<u32>().ok()?,
            ))
        })
        .collect();
    sinks.sort_by(|a, b| a.0.cmp(&b.0));
    for group in sinks.chunk_by_mut(|a, b| a.0 == b.0) {
        if group.len() > 1 {
            for (name, _, id) in group {
                *name = format!("{name} ({id})");
            }
        }
    }
    sinks.sort_by_key(|(_, current, _)| !current);
    sinks.truncate(32);
    sinks
}

pub fn select_output(name: &str) -> Result<(), &'static str> {
    let (_, current, id) = outputs()
        .into_iter()
        .find(|(label, _, _)| label == name)
        .ok_or("Audio output no longer available")?;
    if current {
        return Ok(());
    }
    if !crate::ALLOW_SYSTEM.load(Ordering::Acquire) {
        return Err("System control not permitted");
    }
    wpctl(&["set-default", &id.to_string()])
        .map(|_| ())
        .map_err(|_| "Could not switch audio output")
}

pub fn set_volume(percent: u8) -> io::Result<()> {
    wpctl(&["set-volume", SINK, &format!("{}%", percent.min(100))]).map(|_| ())
}

pub fn set_muted(muted: bool) -> io::Result<()> {
    wpctl(&["set-mute", SINK, if muted { "1" } else { "0" }]).map(|_| ())
}
