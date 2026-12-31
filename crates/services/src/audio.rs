use std::io;
use std::process::Command;

fn wpctl(action: &str) -> Command {
    let mut command = Command::new("wpctl");
    command
        .env("LC_ALL", "C")
        .args([action, "@DEFAULT_AUDIO_SINK@"]);
    command
}

pub fn read() -> Option<(u8, bool)> {
    let output = wpctl("get-volume").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .strip_prefix("Volume: ")?;
    let muted = value.strip_suffix(" [MUTED]");
    let volume = muted.unwrap_or(value).parse::<f64>().ok()?;
    if !volume.is_finite() || volume < 0.0 {
        return None;
    }
    Some(((volume.min(1.0) * 100.0).round() as u8, muted.is_some()))
}

fn set(action: &str, value: &str) -> io::Result<()> {
    let output = wpctl(action).arg(value).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "wpctl {action} failed: {}",
            output.status
        )));
    }
    Ok(())
}

pub fn set_volume(percent: u8) -> io::Result<()> {
    set("set-volume", &format!("{}%", percent.min(100)))
}

pub fn set_muted(muted: bool) -> io::Result<()> {
    set("set-mute", if muted { "1" } else { "0" })
}
