use std::{
    fs::{self, File},
    io::{self, Write},
};

fn backlight() -> Option<(File, u64, u64)> {
    let mut devices = fs::read_dir("/sys/class/backlight")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    devices.sort();
    devices.into_iter().find_map(|device| {
        let read_value = |name: &str| {
            fs::read_to_string(device.join(name))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
                .map(u64::from)
        };
        let max = read_value("max_brightness")?;
        let current = read_value("brightness")?;
        if max == 0 || current > max {
            return None;
        }
        let file = File::options()
            .write(true)
            .open(device.join("brightness"))
            .ok()?;
        Some((file, current, max))
    })
}

pub fn read() -> Option<u8> {
    let (_, current, max) = backlight()?;
    Some(((current * 100 + max / 2) / max) as u8)
}

pub fn set(percent: u8) -> io::Result<()> {
    if !(1..=100).contains(&percent) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Brightness must be 1..=100",
        ));
    }
    let (mut file, _, max) = backlight()
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "No writable backlight"))?;
    let value = ((max * u64::from(percent) + 50) / 100).max(1);
    file.write_all(value.to_string().as_bytes())
}
