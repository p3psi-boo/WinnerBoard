use std::collections::HashSet;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixDatagram;

use anyhow::{Result, bail};
use futures_util::StreamExt;
use ironrdp_server::BitmapUpdate;
use reis::ei::{self, button::ButtonState, keyboard::KeyState};
use reis::enumflags2::BitFlags;
use reis::event::{Connection, Device, DeviceCapability as Cap, EiEvent, Region};
use rustix::time::{ClockId, clock_gettime};
use tokio::sync::watch;
use winnerboard_core::RemoteInput;

#[derive(Default)]
struct Emulation {
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
    touches: HashSet<u32>,
    touch_pending: HashSet<u32>,
    positioned: bool,
}

fn frame(device: &Device, serial: u32) {
    let now = clock_gettime(ClockId::Monotonic);
    device.device().frame(
        serial,
        now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1000,
    );
}

impl Emulation {
    fn cancel(&mut self, device: &Device, serial: u32) {
        if !self.touch_pending.is_empty() {
            frame(device, serial);
            self.touch_pending.clear();
        }
        if !self.touches.is_empty()
            && let Some(touch) = device.interface::<ei::Touchscreen>()
        {
            for id in self.touches.drain() {
                if touch.version() >= 2 {
                    touch.cancel(id);
                } else {
                    touch.up(id);
                }
            }
            frame(device, serial);
        }
    }

    fn stop(mut self, device: &Device, serial: u32) {
        self.cancel(device, serial);
        if let Some(keyboard) = device.interface::<ei::Keyboard>() {
            for code in self.keys {
                keyboard.key(code, KeyState::Released);
            }
        }
        if let Some(button) = device.interface::<ei::Button>() {
            for code in self.buttons {
                button.button(code, ButtonState::Released);
            }
        }
        frame(device, serial);
        device.device().stop_emulating(serial);
    }
}

struct Sender {
    connection: Connection,
    devices: Vec<(Device, Option<Emulation>)>,
    sequence: u32,
}

impl Sender {
    fn stop(&mut self) {
        for (device, state) in &mut self.devices {
            if let Some(active) = state.take() {
                active.stop(device, self.connection.serial());
            }
        }
    }

    fn input(
        &mut self,
        input: RemoteInput,
        caps: BitFlags<Cap>,
        mapping: Option<&str>,
        bitmap: Option<&BitmapUpdate>,
    ) {
        use RemoteInput::*;
        let cap = match input {
            Key { .. } => Cap::Keyboard,
            Motion { .. } | Button { .. } | Scroll { .. } => Cap::PointerAbsolute,
            Touch { .. } | TouchCancel | TouchFrame => Cap::Touch,
            _ => return,
        };
        if !caps.contains(cap) {
            return;
        }

        // A keyboard may have no spatial regions. Never select a relative pointer
        // for buttons or scrolling, even when it is the only button device.
        let mut targets = self.devices.iter_mut().filter(|(device, _)| {
            if !device.has_capability(cap) {
                return false;
            }
            if cap == Cap::Keyboard && device.regions().is_empty() {
                return true;
            }
            mapping.is_some()
                && device
                    .regions()
                    .iter()
                    .any(|r| r.mapping_id.as_deref() == mapping)
        });
        let Some((device, state)) = targets.next() else {
            return;
        };
        if targets.next().is_some() {
            return;
        }
        let mut regions = device
            .regions()
            .iter()
            .filter(|r| r.mapping_id.as_deref() == mapping);
        let region = regions.next();
        if regions.next().is_some() {
            return;
        }
        let position = |x, y| {
            let (x, y) = coordinates(region?, bitmap?, x, y)?;
            let hits = device.regions().iter().filter(|r| {
                (r.x as f64..r.x as f64 + r.width as f64).contains(&f64::from(x))
                    && (r.y as f64..r.y as f64 + r.height as f64).contains(&f64::from(y))
            });
            (hits.count() == 1).then_some((x, y))
        };
        let serial = self.connection.serial();
        let start = || {
            self.sequence = self.sequence.wrapping_add(1);
            device.device().start_emulating(serial, self.sequence);
            Emulation::default()
        };
        match input {
            Key { code, pressed } => {
                let Some(keyboard) = device.interface::<ei::Keyboard>() else {
                    return;
                };
                if pressed {
                    if !state.get_or_insert_with(start).keys.insert(code) {
                        return;
                    }
                    keyboard.key(code, KeyState::Press);
                } else {
                    if !state.as_mut().is_some_and(|s| s.keys.remove(&code)) {
                        return;
                    }
                    keyboard.key(code, KeyState::Released);
                }
            }
            Motion { x, y } => {
                let Some((x, y)) = position(x, y) else {
                    if let Some(active) = state.take() {
                        active.stop(device, serial);
                    }
                    return;
                };
                let Some(pointer) = device.interface::<ei::PointerAbsolute>() else {
                    return;
                };
                state.get_or_insert_with(start).positioned = true;
                pointer.motion_absolute(x, y);
            }
            Button { code, pressed } => {
                let Some(active) = state.as_mut().filter(|s| s.positioned) else {
                    return;
                };
                let Some(button) = device.interface::<ei::Button>() else {
                    return;
                };
                if pressed && active.buttons.insert(code) {
                    button.button(code, ButtonState::Press);
                } else if !pressed && active.buttons.remove(&code) {
                    button.button(code, ButtonState::Released);
                } else {
                    return;
                }
            }
            Scroll { x, y } if state.as_ref().is_some_and(|s| s.positioned) => {
                let Some(scroll) = device.interface::<ei::Scroll>() else {
                    return;
                };
                scroll.scroll_discrete(x, y);
            }
            Touch { id, x, y, down } => {
                let Some(touch) = device.interface::<ei::Touchscreen>() else {
                    return;
                };
                if let Some(active) = state
                    && active.touch_pending.contains(&id)
                {
                    frame(device, serial);
                    active.touch_pending.clear();
                }
                if down {
                    let Some((x, y)) = position(x, y) else {
                        if let Some(active) = state {
                            active.cancel(device, serial);
                        }
                        return;
                    };
                    let active = state.get_or_insert_with(start);
                    if active.touches.insert(id) {
                        touch.down(id, x, y);
                    } else {
                        touch.motion(id, x, y);
                    }
                    active.touch_pending.insert(id);
                } else if let Some(active) = state
                    && active.touches.remove(&id)
                {
                    touch.up(id);
                    active.touch_pending.insert(id);
                }
                return;
            }
            TouchCancel => {
                if let Some(active) = state {
                    active.cancel(device, serial);
                }
                return;
            }
            TouchFrame if state.as_ref().is_some_and(|s| !s.touch_pending.is_empty()) => {}
            _ => return,
        }
        if let Some(active) = state {
            active.touch_pending.clear();
        }
        frame(device, serial);
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.stop();
        let _ = self.connection.flush();
    }
}

fn coordinates(region: &Region, bitmap: &BitmapUpdate, x: u32, y: u32) -> Option<(f32, f32)> {
    let axis = |value: u32, pixels: u16, offset: u32, size: u32| {
        let end = offset.checked_add(size)?;
        let point =
            (f64::from(offset) + f64::from(value) * f64::from(size) / f64::from(pixels)) as f32;
        (f64::from(point) >= f64::from(offset) && f64::from(point) < f64::from(end))
            .then_some(point)
    };
    Some((
        axis(x, bitmap.width.get(), region.x, region.width)?,
        axis(y, bitmap.height.get(), region.y, region.height)?,
    ))
}

pub async fn control(
    fd: OwnedFd,
    socket: UnixDatagram,
    grants: &str,
    mapping: Option<&str>,
    mut frames: watch::Receiver<Option<crate::DesktopFrame>>,
) -> Result<()> {
    let mut caps = BitFlags::empty();
    for grant in grants.split(',') {
        match grant {
            "keyboard" => caps |= Cap::Keyboard,
            "pointer" => caps |= Cap::PointerAbsolute | Cap::Button | Cap::Scroll,
            "touch" => caps |= Cap::Touch,
            _ => bail!("unsupported EIS grant"),
        }
    }
    let mapping = mapping.filter(|id| !id.is_empty());
    socket.set_nonblocking(true)?;
    let socket = tokio::net::UnixDatagram::from_std(socket)?;
    let context = ei::Context::new(fd.into())?;
    let (connection, mut events) = context
        .handshake_tokio("WinnerBoard", ei::handshake::ContextType::Sender)
        .await?;
    let mut sender = Sender {
        connection,
        devices: Vec::new(),
        sequence: 0,
    };
    let mut connected = false;
    let mut bytes = [0; 1024];
    loop {
        tokio::select! {
            biased;
            event = events.next() => match event.transpose()? {
                None | Some(EiEvent::Disconnected(_)) => bail!("EIS disconnected"),
                Some(EiEvent::SeatAdded(event)) => event.seat.bind_capabilities(caps),
                Some(EiEvent::SeatRemoved(event)) => sender.devices.retain(|(d,_)| d.seat() != &event.seat),
                Some(EiEvent::DeviceResumed(event)) => {
                    sender.stop();
                    sender.devices.push((event.device, None));
                }
                Some(EiEvent::DevicePaused(event)) => sender.devices.retain(|(d,_)| *d != event.device),
                Some(EiEvent::DeviceRemoved(event)) => sender.devices.retain(|(d,_)| *d != event.device),
                _ => {}
            },
            changed = frames.changed() => {
                changed?;
                if frames.borrow().is_none() { sender.stop(); }
            }
            size = socket.recv(&mut bytes) => {
                let size = size?;
                if size == bytes.len() { bail!("oversized remote input"); }
                match serde_json::from_slice(&bytes[..size]).map_err(|_| anyhow::anyhow!("invalid remote input"))? {
                    RemoteInput::Connected(_) => {
                        sender.stop();
                        connected = true;
                    }
                    RemoteInput::Disconnected => {
                        sender.stop();
                        connected = false;
                    }
                    input if connected => sender.input(input, caps, mapping, frames.borrow().as_ref().and_then(|frame| frame.pixels.bitmap())),
                    _ => {}
                }
            }
        }
        sender.connection.flush()?;
    }
}
