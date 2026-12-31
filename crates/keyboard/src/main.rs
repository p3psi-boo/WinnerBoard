mod keys;
mod pad;
mod recognition;

use pad::Pad;

use keys::{Key, Keys};
use rustix::event::{PollFd, PollFlags, poll};
use smithay_client_toolkit::{
    delegate_layer, delegate_output, delegate_pointer, delegate_registry, delegate_seat,
    delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{BTN_LEFT, PointerEvent, PointerEventKind, PointerHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};
use std::{
    env,
    fs::File,
    io::{self, Write},
    os::{
        fd::AsFd,
        unix::net::{UnixDatagram, UnixStream},
    },
    path::PathBuf,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop,
    globals::registry_queue_init,
    protocol::{
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_pointer::WlPointer,
        wl_seat::WlSeat,
        wl_shm::Format,
        wl_surface::WlSurface,
        wl_touch::{self, WlTouch},
    },
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_input_method_v2::{self, ZwpInputMethodV2},
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};
use winnerboard_input::{Phase, Sample, Tablet, TabletHandler, delegate_tablet};
use xkbcommon::xkb;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let (companion, handwriting) = match args.as_slice() {
        [] => (false, None),
        [flag] if flag == "--companion" => (true, None),
        [flag, program]
            if flag == "--handwriting" && std::path::Path::new(program).is_absolute() =>
        {
            (false, Some(PathBuf::from(program)))
        }
        _ => return Err("expected --companion or --handwriting /absolute/program".into()),
    };
    if env::var_os("WAYLAND_SOCKET").as_deref() != Some("0".as_ref()) {
        return Err("expected a dedicated WinnerBoard connection".into());
    }
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    if !socket.peer_addr()?.is_unnamed() || !socket.local_addr()?.is_unnamed() {
        return Err("expected a private WinnerBoard socket pair".into());
    }
    let conn = Connection::from_socket(socket)?;
    let (globals, mut queue) = registry_queue_init::<Keyboard>(&conn)?;
    let qh = queue.handle();
    let shm = Shm::bind(&globals, &qh)?;
    let companion = if companion {
        let channel = UnixDatagram::from(io::stdout().as_fd().try_clone_to_owned()?);
        if !channel.peer_addr()?.is_unnamed() || !channel.local_addr()?.is_unnamed() {
            return Err("expected a private WinnerBoard companion socket pair".into());
        }
        channel.set_nonblocking(true)?;
        Some(channel)
    } else {
        None
    };
    let mut state = Keyboard {
        registry: RegistryState::new(&globals),
        seats: SeatState::new(&globals, &qh),
        tablet: Tablet::new(&globals, &qh),
        pen_focus: false,
        outputs: OutputState::new(&globals, &qh),
        compositor: globals.bind(&qh, 4..=4, ())?,
        shell: LayerShell::bind(&globals, &qh)?,
        pool: SlotPool::new(4096, &shm)?,
        shm,
        companion,
        generation: 0,
        method: None,
        keyboard: None,
        serial: 0,
        before: None,
        pending_before: None,
        activation: None,
        layer: None,
        size: (0, 0),
        height: 192,
        keys: Keys::new(handwriting.is_some()),
        handwriting,
        pressed: None,
        touches: Vec::new(),
        dirty: false,
        exit: false,
    };
    queue.roundtrip(&mut state)?;
    let seat = state
        .seats
        .seats()
        .find(|seat| state.local(seat))
        .ok_or("missing seat0")?;
    let info = state.seats.info(&seat).unwrap();
    if info.has_pointer {
        state.seats.get_pointer(&qh, &seat)?;
    }
    if info.has_touch {
        seat.get_touch(&qh, ());
    }
    state.tablet.attach(&seat, &qh);
    if state.companion.is_some() {
        return state.run_companion(&conn, &mut queue);
    }
    let manager: ZwpInputMethodManagerV2 = globals.bind(&qh, 1..=1, ())?;
    state.method = Some(manager.get_input_method(&seat, &qh, ()));
    if let Ok(manager) = globals.bind::<ZwpVirtualKeyboardManagerV1, _, _>(&qh, 1..=1, ()) {
        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "us",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or("could not create keyboard map")?
        .get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let mut file = File::from(rustix::fs::memfd_create(
            c"keyboard",
            rustix::fs::MemfdFlags::CLOEXEC,
        )?);
        file.write_all(keymap.as_bytes())?;
        file.write_all(&[0])?;
        keyboard.keymap(1, file.as_fd(), (keymap.len() + 1) as u32);
        state.keyboard = Some(keyboard);
    }
    while !state.exit {
        queue.dispatch_pending(&mut state)?;
        if state.exit {
            break;
        }
        if state.dirty {
            state.draw()?;
        }
        let Some(pad) = state.keys.pad.as_mut().filter(|pad| pad.job.is_some()) else {
            queue.blocking_dispatch(&mut state)?;
            continue;
        };
        conn.flush()?;
        let Some(read) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [
            PollFd::new(&conn, PollFlags::IN),
            PollFd::from_borrowed_fd(pad.job.as_ref().unwrap().fd(), PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Err(rustix::io::Errno::INTR) => continue,
            result => result?,
        };
        if !fds[0].revents().is_empty() {
            read.read()?;
        } else {
            drop(read);
        }
        if !fds[1].revents().is_empty() {
            let readable = fds[1].revents().contains(PollFlags::IN);
            let job = pad.job.take().unwrap();
            if readable {
                pad.candidates = job.finish().unwrap_or_default();
            }
            pad.failed = pad.candidates.is_empty();
            state.dirty = true;
        }
    }
    Ok(())
}

struct Keyboard {
    registry: RegistryState,
    seats: SeatState,
    tablet: Tablet,
    pen_focus: bool,
    outputs: OutputState,
    compositor: WlCompositor,
    shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    companion: Option<UnixDatagram>,
    generation: u32,
    method: Option<ZwpInputMethodV2>,
    keyboard: Option<ZwpVirtualKeyboardV1>,
    serial: u32,
    before: Option<u32>,
    pending_before: Option<Option<u32>>,
    activation: Option<bool>,
    layer: Option<LayerSurface>,
    size: (i32, i32),
    height: u32,
    keys: Keys,
    handwriting: Option<PathBuf>,
    pressed: Option<Key>,
    touches: Vec<i32>,
    dirty: bool,
    exit: bool,
}

impl Keyboard {
    fn run_companion(&mut self, conn: &Connection, queue: &mut EventQueue<Self>) -> Result<()> {
        let qh = queue.handle();
        loop {
            let mut packet = [0; 5];
            loop {
                match self.companion.as_ref().unwrap().recv(&mut packet) {
                    Ok(4) => {
                        let generation = u32::from_le_bytes(packet[..4].try_into().unwrap());
                        if generation != self.generation {
                            self.hide();
                            self.generation = generation;
                            if generation != 0 {
                                self.show(&qh);
                            }
                        }
                    }
                    Ok(_) => return Err("invalid companion generation".into()),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            queue.dispatch_pending(self)?;
            if self.exit {
                return Ok(());
            }
            if self.dirty {
                self.draw()?;
            }
            conn.flush()?;
            let Some(read) = queue.prepare_read() else {
                continue;
            };
            let mut fds = [
                PollFd::new(conn, PollFlags::IN),
                PollFd::new(self.companion.as_ref().unwrap(), PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Err(rustix::io::Errno::INTR) => continue,
                result => result?,
            };
            if !fds[0].revents().is_empty() {
                read.read()?;
            }
            if fds[1]
                .revents()
                .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
            {
                return Err("companion channel closed".into());
            }
        }
    }

    fn local(&self, seat: &WlSeat) -> bool {
        self.seats.info(seat).and_then(|i| i.name).as_deref() == Some("seat0")
    }

    fn hide(&mut self) {
        self.layer = None;
        self.size = (0, 0);
        self.pressed = None;
        self.touches.clear();
        self.pen_focus = false;
        self.keys = Keys::new(self.handwriting.is_some());
        self.dirty = false;
    }

    fn show(&mut self, qh: &QueueHandle<Self>) {
        let layer = self.shell.create_layer_surface(
            qh,
            self.compositor.create_surface(qh, ()),
            Layer::Overlay,
            Some("winnerboard-keyboard"),
            None,
        );
        layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(0);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, self.height);
        layer.commit();
        self.layer = Some(layer);
    }

    fn draw(&mut self) -> Result<()> {
        self.dirty = false;
        let Some(layer) = &self.layer else {
            return Ok(());
        };
        let (w, h) = self.size;
        if w <= 0 || h <= 0 {
            return Ok(());
        }
        let (buffer, pixels) = self.pool.create_buffer(w, h, w * 4, Format::Argb8888)?;
        self.keys.draw(pixels, w, h, self.pressed)?;
        layer.wl_surface().damage_buffer(0, 0, w, h);
        buffer.attach_to(layer.wl_surface())?;
        layer.commit();
        Ok(())
    }

    fn hit(&self, (x, y): (f64, f64)) -> Option<Key> {
        let (w, h) = self.size;
        if w <= 0 || h <= 0 {
            return None;
        }
        self.keys.hit(x, y, w, h)
    }

    fn reset_pad(&mut self) {
        self.pressed = None;
        self.keys.pad = Pad::new(self.size).ok();
        self.dirty = true;
    }

    fn cancel(&mut self) {
        self.press(None);
        if self.keys.pad.is_some() {
            self.reset_pad();
        }
    }

    fn contact(&mut self, point: (f64, f64), start: bool) {
        let key = self.hit(point);
        if start {
            self.press(key);
        } else if self.pressed != key {
            self.press(None);
        }
        if self.pressed == Some(Key::Ink) {
            let pad = self.keys.pad.as_mut().unwrap();
            if pad.stroke(point, start).is_err() {
                self.cancel();
            }
            self.dirty = true;
        }
    }

    fn press(&mut self, key: Option<Key>) {
        self.dirty |= self.pressed != key;
        self.pressed = key;
    }

    fn release(&mut self, time: u32) {
        let Some(key) = self.pressed.take() else {
            return;
        };
        self.dirty = true;
        self.keys.press(key);
        if let Some(channel) = &self.companion {
            if self.generation == 0 || self.layer.is_none() {
                return;
            }
            let byte = match key {
                Key::Hide => return self.hide(),
                Key::Text(c) if c.is_ascii_graphic() => c as u8,
                Key::Space => b' ',
                Key::Backspace => 8,
                Key::Enter => 13,
                _ => return,
            };
            let [a, b, c, d] = self.generation.to_le_bytes();
            if !matches!(channel.send(&[a, b, c, d, byte]), Ok(5)) {
                self.exit = true;
            }
            return;
        }
        let Some(method) = &self.method else { return };
        match key {
            Key::Hide => return self.hide(),
            Key::Shift | Key::Symbols | Key::Ink => return,
            Key::Write | Key::Clear => return self.reset_pad(),
            Key::Back => {
                self.keys.pad = None;
                return;
            }
            Key::Recognize => {
                if let (Some(pad), Some(program)) = (&mut self.keys.pad, &self.handwriting) {
                    pad.failed = pad.recognize(program).is_err();
                }
                return;
            }
            Key::Candidate(i) => {
                let Some(text) = self.keys.pad.as_ref().and_then(|pad| pad.candidates.get(i))
                else {
                    return;
                };
                self.before = text.chars().next_back().map(|ch| ch.len_utf8() as u32);
                method.commit_string(text.clone());
                method.commit(self.serial);
                return self.reset_pad();
            }
            Key::Backspace if self.before.is_some() => {
                method.delete_surrounding_text(self.before.take().unwrap(), 0)
            }
            Key::Enter | Key::Text('\t') | Key::Backspace => {
                let (code, fallback) = match key {
                    Key::Enter => (28, "\n"),
                    Key::Text('\t') => (15, "\t"),
                    _ => (14, ""),
                };
                self.before = None;
                if let Some(keyboard) = &self.keyboard {
                    keyboard.key(time, code, 1);
                    keyboard.key(time, code, 0);
                    return;
                }
                if fallback.is_empty() {
                    return;
                }
                method.commit_string(fallback.into());
            }
            Key::Text(_) | Key::Space => {
                let ch = if let Key::Text(c) = key { c } else { ' ' };
                self.before = Some(ch.len_utf8() as u32);
                method.commit_string(ch.to_string());
            }
        }
        method.commit(self.serial);
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for Keyboard {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwp_input_method_v2::Event;
        match event {
            Event::Activate | Event::Deactivate => {
                if state.keys.pad.is_some() {
                    state.hide();
                }
                state.activation = Some(matches!(event, Event::Activate));
                state.pending_before = Some(None);
            }
            Event::SurroundingText {
                text,
                cursor,
                anchor,
            } if state.keys.pad.is_none() => {
                state.pending_before = Some(if cursor == anchor {
                    text.get(..cursor as usize)
                        .and_then(|s| s.chars().next_back())
                        .map(|c| c.len_utf8() as u32)
                } else {
                    None
                });
            }
            Event::Done => {
                state.serial = state.serial.wrapping_add(1);
                if let Some(before) = state.pending_before.take() {
                    state.before = before;
                }
                if let Some(active) = state.activation.take() {
                    state.hide();
                    if active {
                        state.show(qh);
                    }
                }
            }
            Event::Unavailable => {
                state.hide();
                state.exit = true;
            }
            _ => {}
        }
    }
}

impl LayerShellHandler for Keyboard {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self.layer.as_ref() == Some(layer) {
            self.hide();
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        if self.layer.as_ref() != Some(layer) {
            return;
        }
        let (w, h) = configure.new_size;
        let size = (w as i32, if h == 0 { self.height } else { h } as i32);
        if self.size != size {
            self.size = size;
            self.cancel();
            self.dirty = true;
        }
    }
}

impl PointerHandler for Keyboard {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        use PointerEventKind::*;
        for event in events {
            if self.pen_focus
                || !self.touches.is_empty()
                || self.layer.as_ref().map(WaylandSurface::wl_surface) != Some(&event.surface)
            {
                continue;
            }
            let key = self.hit(event.position);
            match event.kind {
                Press {
                    button: BTN_LEFT, ..
                } => self.contact(event.position, true),
                Release {
                    button: BTN_LEFT,
                    time,
                    ..
                } if key == self.pressed => self.release(time),
                Leave { .. } if self.pressed.is_some() => self.cancel(),
                Release {
                    button: BTN_LEFT, ..
                } => self.press(None),
                Motion { .. } if self.pressed.is_some() => self.contact(event.position, false),
                _ => {}
            }
        }
    }
}

impl Dispatch<WlTouch, ()> for Keyboard {
    fn event(
        state: &mut Self,
        _: &WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_touch::Event::*;
        if state.pen_focus {
            return;
        }
        match event {
            Down {
                id, surface, x, y, ..
            } if state.layer.as_ref().map(WaylandSurface::wl_surface) == Some(&surface) => {
                state.touches.push(id);
                if state.touches.len() == 1 {
                    state.contact((x, y), true);
                } else {
                    state.cancel();
                }
            }
            Motion { id, x, y, .. } if state.touches.contains(&id) && state.pressed.is_some() => {
                state.contact((x, y), false)
            }
            Up { id, time, .. } if state.touches.contains(&id) => {
                state.touches.retain(|&i| i != id);
                if state.touches.is_empty() {
                    state.release(time);
                }
            }
            Cancel => {
                state.touches.clear();
                state.cancel();
            }
            _ => {}
        }
    }
}

impl TabletHandler for Keyboard {
    fn tablet(&mut self) -> &mut Tablet {
        &mut self.tablet
    }

    fn pen_enter(&mut self, _: &WlSeat, surface: &WlSurface) {
        if self.layer.as_ref().map(WaylandSurface::wl_surface) == Some(surface) {
            self.touches.clear();
            if self.pressed.is_some() {
                self.cancel();
            }
            self.pen_focus = true;
        }
    }

    fn pen(&mut self, seat: &WlSeat, phase: Phase, sample: Sample, eraser: bool) {
        if !self.pen_focus {
            return;
        }
        match phase {
            Phase::Down if !eraser => self.contact((sample.x, sample.y), true),
            Phase::Move if self.pressed.is_some() => self.contact((sample.x, sample.y), false),
            Phase::Up
                if self.tablet.near(seat) && self.pressed == self.hit((sample.x, sample.y)) =>
            {
                self.release(sample.time);
            }
            Phase::Leave => {
                self.pen_focus = false;
                self.press(None);
            }
            Phase::Cancel | Phase::Button { pressed: true, .. } => self.cancel(),
            Phase::Up => self.press(None),
            _ => {}
        }
    }
}

impl OutputHandler for Keyboard {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, conn: &Connection, qh: &QueueHandle<Self>, output: WlOutput) {
        self.update_output(conn, qh, output);
    }
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: WlOutput) {
        let Some(info) = self.outputs.info(&output) else {
            return;
        };
        if info.name.as_deref().is_some_and(|name| name != "WB-1") {
            return;
        }
        let Some(h) = info.logical_size.map(|(_, h)| h).or_else(|| {
            info.modes
                .iter()
                .find(|m| m.current)
                .map(|m| m.dimensions.1 / info.scale_factor)
        }) else {
            return;
        };
        let height = (h * 38 / 100).clamp(96, 256).min(h * 42 / 100).max(1) as u32;
        if self.height != height {
            self.height = height;
            if let Some(layer) = &self.layer {
                layer.set_size(0, height);
                layer.commit();
            }
        }
    }
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl SeatHandler for Keyboard {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
    fn new_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat, _: Capability) {}
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        _: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: WlSeat) {
        if self.tablet.near(&seat) {
            self.pen_focus = false;
            self.press(None);
        }
        self.tablet.detach(&seat);
    }
}

impl ShmHandler for Keyboard {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}
impl ProvidesRegistryState for Keyboard {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}
delegate_registry!(Keyboard);
delegate_output!(Keyboard);
delegate_seat!(Keyboard);
delegate_pointer!(Keyboard);
delegate_tablet!(Keyboard);
delegate_layer!(Keyboard);
delegate_shm!(Keyboard);
delegate_noop!(Keyboard: ignore WlCompositor);
delegate_noop!(Keyboard: ignore WlSurface);
delegate_noop!(Keyboard: ignore ZwpInputMethodManagerV2);
delegate_noop!(Keyboard: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Keyboard: ignore ZwpVirtualKeyboardV1);
