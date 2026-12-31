use std::{
    collections::HashSet,
    mem,
    time::{Duration, Instant},
};

use crate::{Client, Role, State, wm::Placement};
use smithay::{
    backend::input::{
        Axis, AxisSource, ButtonState, KeyState, Keycode, TabletToolCapabilities,
        TabletToolDescriptor, TabletToolType, TouchSlot,
    },
    desktop::{Window, WindowSurfaceType},
    input::{
        Seat, SeatState,
        keyboard::FilterResult,
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
        touch::{self, TouchTarget},
    },
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size},
    wayland::tablet_manager::{TabletDescriptor, TabletHandle, TabletSeatTrait, TabletToolHandle},
};
use winnerboard_core::{DisplayId, RemoteInput, SeatId};

#[cfg(not(feature = "tty"))]
impl smithay::wayland::tablet_manager::TabletSeatHandler for State {}
#[cfg(not(feature = "tty"))]
smithay::delegate_tablet_manager!(State);

type Position = Point<f64, Logical>;

struct Hit {
    window: Window,
    location: Position,
    focus: (WlSurface, Position),
}

const BTN_STYLUS: u32 = 0x14b;

struct Pen {
    descriptor: TabletToolDescriptor,
    tool: TabletToolHandle,
    surface: Option<WlSurface>,
    down: bool,
    barrel: bool,
}

impl Pen {
    fn leave(&mut self, time: u32) {
        if mem::take(&mut self.barrel) {
            self.tool.button(
                BTN_STYLUS,
                ButtonState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
        self.down = false;
        if self.surface.take().is_some() {
            self.tool.proximity_out(time);
        }
    }
}

pub struct Remote {
    display: DisplayId,
    login: Option<crate::login::Input>,
    can_resize: bool,
    pending_resize: Option<(Instant, Vec<Size<i32, Physical>>)>,
    pub(crate) changing_monitors: bool,
    seats: SeatState<State>,
    seat: Seat<State>,
    pub(crate) connection: Option<u32>,
    start: Instant,
    focus: Option<Window>,
    position: Option<(u32, u32)>,
    buttons: HashSet<u32>,
    touch_surface: Option<WlSurface>,
    touches: HashSet<u32>,
    ignored: HashSet<u32>,
    tablet: Option<TabletHandle>,
    pen_id: Option<u8>,
    pen_blocked: bool,
    pen: Option<Pen>,
}

fn application(surface: &WlSurface) -> bool {
    surface.is_alive()
        && surface.client().is_some_and(|client| {
            client
                .get_data::<Client>()
                .is_some_and(|data| data.role == Role::Application)
        })
}

impl Remote {
    pub fn new(
        state: &mut State,
        output: DisplayId,
        grants: &str,
        socket: &std::os::unix::net::UnixDatagram,
    ) -> crate::Result<Self> {
        if state.remote.is_some()
            || state.lock.active()
            || state.lock_requested
            || (!state.desktop.rdp_session && state.remote_space(output).is_none())
        {
            return Err("remote display unavailable".into());
        }
        let mut sources = HashSet::new();
        for source in grants.split(',') {
            if !matches!(source, "pointer" | "keyboard" | "touch" | "pen" | "resize")
                || !sources.insert(source)
            {
                return Err("invalid remote input grants".into());
            }
        }
        let can_resize = sources.contains("resize");
        if can_resize && state.virtual_output(output).is_none() {
            return Err("Remote resizing requires a virtual output".into());
        }
        // Smithay looks up handles in SeatHandler::seat_state and cannot remove individual seats.
        let mut seats = SeatState::new();
        let mut seat = if state.desktop.rdp_session {
            state.seat.clone()
        } else {
            seats.new_wl_seat(&state.handle, "remote")
        };
        if !state.desktop.rdp_session
            && sources.contains("keyboard")
            && let Err(error) = seat.add_keyboard(Default::default(), 250, 25)
        {
            if let Some(global) = seat.global() {
                state.handle.remove_global::<State>(global)
            }
            return Err(error.into());
        }
        if !state.desktop.rdp_session && sources.contains("pointer") {
            seat.add_pointer();
        }
        if !state.desktop.rdp_session && sources.contains("touch") {
            seat.add_touch();
        }
        let tablet = sources.contains("pen").then(|| {
            seat.tablet_seat().add_tablet::<State>(
                &state.handle,
                &TabletDescriptor {
                    name: "Remote pen".into(),
                    usb_id: None,
                    syspath: None,
                },
            )
        });
        Ok(Self {
            display: output,
            login: if state.desktop.rdp_session {
                Some(crate::login::Input::new(grants, socket.try_clone()?))
            } else {
                None
            },
            can_resize,
            pending_resize: None,
            changing_monitors: false,
            seats,
            seat,
            connection: None,
            start: Instant::now(),
            focus: None,
            position: None,
            buttons: HashSet::new(),
            touch_surface: None,
            touches: HashSet::new(),
            ignored: HashSet::new(),
            tablet,
            pen_id: None,
            pen_blocked: false,
            pen: None,
        })
    }

    pub fn disconnect(&self) -> std::io::Result<()> {
        if let (Some(login), Some(connection)) = (&self.login, self.connection) {
            login.socket.send(&connection.to_le_bytes())?;
        }
        Ok(())
    }

    pub fn display(&self) -> DisplayId {
        self.display
    }

    pub fn resize_deadline(&self) -> Option<Instant> {
        self.pending_resize.as_ref().map(|(deadline, _)| *deadline)
    }
    pub fn model(&self) -> winnerboard_core::Seat {
        winnerboard_core::Seat {
            id: SeatId(2),
            display: self.display,
            focus: self
                .focus
                .as_ref()
                .and_then(|w| w.user_data().get::<Placement>())
                .map(|p| p.id),
        }
    }

    fn hit(&self, state: &State, x: u32, y: u32) -> Option<Hit> {
        let (space, output) = state.remote_space(self.display)?;
        let area = crate::occlusion::usable(output).to_f64();
        let position = Point::<f64, Physical>::from((f64::from(x), f64::from(y)))
            .to_logical(output.current_scale().fractional_scale());
        if !area.contains(position) {
            return None;
        }
        let local = position - area.loc;
        if output == &state.output
            && !state.wm.front_fullscreen()
            && !Rectangle::from_size(state.wm.work_area())
                .to_f64()
                .contains(local)
        {
            return None;
        }
        let location = space.output_geometry(output)?.loc.to_f64() + local;
        let (window, origin) = crate::animation::window_under(space, location)?;
        if !space.outputs_for_element(window).contains(output)
            || !application(window.toplevel()?.wl_surface())
        {
            return None;
        }
        let (surface, offset) = window.surface_under(location - origin, WindowSurfaceType::ALL)?;
        application(&surface).then(|| Hit {
            window: window.clone(),
            location,
            focus: (surface, origin + offset.to_f64()),
        })
    }

    fn select(&mut self, state: &mut State, window: Window) {
        if let Some(keyboard) = self.seat.get_keyboard() {
            if !keyboard.pressed_keys().is_empty() || keyboard.is_grabbed() {
                return;
            }
            keyboard.set_focus(
                state,
                window.toplevel().map(|t| t.wl_surface().clone()),
                SERIAL_COUNTER.next_serial(),
            );
        }
        self.focus = Some(window);
    }

    fn cancel_pointer(&mut self, state: &mut State, time: u32) {
        self.position = None;
        if let Some(pointer) = self.seat.get_pointer() {
            for button in self.buttons.drain() {
                pointer.button(
                    state,
                    &ButtonEvent {
                        button,
                        state: ButtonState::Released,
                        time,
                        serial: SERIAL_COUNTER.next_serial(),
                    },
                );
            }
            pointer.motion(
                state,
                None,
                &MotionEvent {
                    location: pointer.current_location(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            pointer.frame(state);
        }
    }

    fn cancel_touch(&mut self, state: &mut State) {
        // Use TouchTarget throughout: Smithay’s slot cancel skips already framed contacts.
        if let Some(surface) = self.touch_surface.take() {
            surface.cancel(&self.seat, state, SERIAL_COUNTER.next_serial());
        }
        self.ignored.extend(self.touches.drain());
    }

    fn dispatch(&mut self, state: &mut State, event: RemoteInput) {
        let time = self.start.elapsed().as_millis() as u32;
        if self.changing_monitors {
            // RDPEI motion also carries an in-contact bit. Do not reinterpret a
            // held contact as a new press when the desktop starts accepting input.
            match event {
                RemoteInput::LayoutReady if self.pending_resize.is_none() => {
                    self.changing_monitors = false;
                }
                RemoteInput::Pen {
                    id, down, barrel, ..
                } if self.pen_id.is_none_or(|active| active == id) => {
                    self.pen_blocked = down || barrel;
                    self.pen_id = self.pen_blocked.then_some(id);
                }
                RemoteInput::PenOut(id) if self.pen_id == Some(id) => {
                    self.pen_id = None;
                    self.pen_blocked = false;
                }
                _ => {
                    if let Some(input) = &mut self.login {
                        input.ignore_contact(event);
                    }
                }
            }
            return;
        }
        if let RemoteInput::MonitorLayout(sizes) = event {
            if self.can_resize
                && self.login.is_some()
                && state.consent.is_none()
                && state.extra.login_monitors as usize == sizes.len()
                && winnerboard_core::rdp_desktop_size(&sizes).is_some()
            {
                state.release_login_input(self, true);
                self.pending_resize = Some((
                    Instant::now(),
                    sizes
                        .into_iter()
                        .map(|[w, h]| (i32::from(w), i32::from(h)).into())
                        .collect(),
                ));
            }
            return;
        }
        if let RemoteInput::Resize { width, height } = event {
            if self.can_resize
                && state.extra.login_monitors == 0
                && state.consent.is_none()
                && (200..=4096).contains(&width)
                && (200..=4096).contains(&height)
                && width.is_multiple_of(2)
                && width * height <= 3840 * 2400
            {
                let deadline = self
                    .resize_deadline()
                    .unwrap_or_else(|| Instant::now() + Duration::from_millis(80));
                self.pending_resize = Some((deadline, vec![(width as i32, height as i32).into()]));
            }
            return;
        }
        if let Some(input) = &mut self.login
            && !matches!(event, RemoteInput::Pen { .. } | RemoteInput::PenOut(_))
        {
            input.dispatch(state, event, time);
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        match event {
            RemoteInput::Key { code, pressed } if (1..=247).contains(&code) => {
                let Some(keyboard) = self.seat.get_keyboard() else {
                    return;
                };
                let key = Keycode::from(code + 8);
                if keyboard.is_grabbed() || keyboard.pressed_keys().contains(&key) == pressed {
                    return;
                }
                if self.focus.is_none() {
                    let Some(window) =
                        state
                            .remote_space(self.display)
                            .and_then(|(space, output)| {
                                space
                                    .elements()
                                    .next_back()
                                    .filter(|window| {
                                        space.outputs_for_element(window).contains(output)
                                            && window
                                                .toplevel()
                                                .is_some_and(|t| application(t.wl_surface()))
                                    })
                                    .cloned()
                            })
                    else {
                        return;
                    };
                    self.select(state, window);
                }
                let Some(target) = self.focus.as_ref().and_then(Window::toplevel) else {
                    return;
                };
                if keyboard.current_focus().as_ref() != Some(target.wl_surface()) {
                    return;
                }
                keyboard.input::<(), _>(
                    state,
                    key,
                    if pressed {
                        KeyState::Pressed
                    } else {
                        KeyState::Released
                    },
                    serial,
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
            RemoteInput::Motion { x, y } => {
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                let Some(hit) = self.hit(state, x, y) else {
                    self.cancel_pointer(state, time);
                    return;
                };
                self.position = Some((x, y));
                if !self.buttons.is_empty()
                    && Some(&hit.focus.0) != pointer.current_focus().as_ref()
                {
                    return;
                }
                pointer.motion(
                    state,
                    Some(hit.focus),
                    &MotionEvent {
                        location: hit.location,
                        serial,
                        time,
                    },
                );
                pointer.frame(state);
            }
            RemoteInput::Button { .. } | RemoteInput::Scroll { .. } => {
                let Some(pointer) = self.seat.get_pointer() else {
                    return;
                };
                let hit = self
                    .position
                    .and_then(|(x, y)| self.hit(state, x, y))
                    .filter(|hit| Some(&hit.focus.0) == pointer.current_focus().as_ref());
                match event {
                    RemoteInput::Button { code, pressed } if (0x110..=0x117).contains(&code) => {
                        if pressed {
                            let Some(hit) = hit else { return };
                            if !self.buttons.insert(code) {
                                return;
                            }
                            self.select(state, hit.window);
                        } else if !self.buttons.remove(&code) {
                            return;
                        }
                        pointer.button(
                            state,
                            &ButtonEvent {
                                serial,
                                time,
                                button: code,
                                state: if pressed {
                                    ButtonState::Pressed
                                } else {
                                    ButtonState::Released
                                },
                            },
                        );
                    }
                    RemoteInput::Scroll { x, y } if hit.is_some() && (x != 0 || y != 0) => {
                        let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
                        for (axis, value) in [(Axis::Horizontal, x), (Axis::Vertical, y)] {
                            if value != 0 {
                                frame = frame.v120(axis, value).value(axis, f64::from(value) / 8.0);
                            }
                        }
                        pointer.axis(state, frame);
                    }
                    _ => return,
                }
                pointer.frame(state);
            }
            RemoteInput::Touch { id, x, y, down } if id <= i32::MAX as u32 => {
                if self.seat.get_touch().is_none() {
                    return;
                }
                let slot = TouchSlot::from(Some(id));
                if !down {
                    self.ignored.remove(&id);
                    if self.touches.remove(&id)
                        && let Some(surface) = &self.touch_surface
                    {
                        surface.up(
                            &self.seat,
                            state,
                            &touch::UpEvent { slot, serial, time },
                            serial,
                        );
                    }
                    return;
                }
                if self.ignored.contains(&id) {
                    return;
                }
                let Some(hit) = self.hit(state, x, y).filter(|hit| {
                    self.touch_surface
                        .as_ref()
                        .is_none_or(|s| s == &hit.focus.0)
                }) else {
                    if self.touches.contains(&id) {
                        self.cancel_touch(state);
                    } else {
                        self.ignored.insert(id);
                    }
                    return;
                };
                let (surface, origin) = hit.focus;
                let location = hit.location - origin;
                if self.touches.insert(id) {
                    self.select(state, hit.window);
                    surface.down(
                        &self.seat,
                        state,
                        &touch::DownEvent {
                            slot,
                            location,
                            serial,
                            time,
                        },
                        serial,
                    );
                    self.touch_surface = Some(surface);
                } else {
                    surface.motion(
                        &self.seat,
                        state,
                        &touch::MotionEvent {
                            slot,
                            location,
                            time,
                        },
                        serial,
                    );
                }
            }
            RemoteInput::TouchFrame => {
                if let Some(surface) = &self.touch_surface {
                    surface.frame(&self.seat, state, serial);
                    if self.touches.is_empty() {
                        self.touch_surface = None;
                    }
                }
            }
            RemoteInput::TouchCancel => {
                self.cancel_touch(state);
                self.ignored.clear();
            }
            RemoteInput::PenOut(id) if self.pen_id == Some(id) => {
                self.pen_id = None;
                self.pen_blocked = false;
                if let Some(mut pen) = self.pen.take() {
                    pen.leave(time);
                    self.seat.tablet_seat().clear_tools();
                }
            }
            RemoteInput::Pen {
                id,
                x,
                y,
                down,
                pressure,
                tilt,
                rotation,
                eraser,
                barrel,
            } if self.tablet.is_some() && self.pen_id.is_none_or(|active| active == id) => {
                self.pen_id = Some(id);
                if !down && !barrel {
                    self.pen_blocked = false;
                }
                if self.pen_blocked {
                    return;
                }
                let target = if state.desktop.rdp_session {
                    crate::login::screen(state, x, y).and_then(|(output, point)| {
                        let location = output.current_location().to_f64()
                            + point.to_logical(output.current_scale().fractional_scale());
                        state.hit(location).map(|focus| (location, focus, None))
                    })
                } else {
                    self.hit(state, x, y)
                        .map(|hit| (hit.location, hit.focus, Some(hit.window)))
                };
                let Some((location, focus, window)) = target else {
                    self.pen_blocked = down || barrel;
                    if let Some(pen) = &mut self.pen {
                        pen.leave(time);
                    }
                    return;
                };
                let mut capabilities = self
                    .pen
                    .as_ref()
                    .map_or(TabletToolCapabilities::empty(), |pen| {
                        pen.descriptor.capabilities
                    });
                if pressure.is_some() {
                    capabilities |= TabletToolCapabilities::PRESSURE;
                }
                if tilt.is_some() {
                    capabilities |= TabletToolCapabilities::TILT;
                }
                if rotation.is_some() {
                    capabilities |= TabletToolCapabilities::ROTATION;
                }
                let descriptor = TabletToolDescriptor {
                    tool_type: if eraser {
                        TabletToolType::Eraser
                    } else {
                        TabletToolType::Pen
                    },
                    hardware_serial: 0,
                    hardware_id_wacom: 0,
                    capabilities,
                };
                if let Some(pen) = &mut self.pen {
                    if pen.surface.as_ref() != Some(&focus.0) {
                        let held = pen.down || pen.barrel;
                        pen.leave(time);
                        if held {
                            self.pen_blocked = down || barrel;
                            return;
                        }
                    }
                    if pen.descriptor != descriptor {
                        pen.leave(time);
                        self.pen = None;
                        self.seat.tablet_seat().clear_tools();
                    }
                }
                if self.pen.as_ref().is_none_or(|p| !p.down && !p.barrel) && (down || barrel) {
                    if let Some(window) = window {
                        self.select(state, window);
                    } else {
                        state.focus_at(location);
                    }
                }
                let Some(tablet) = &self.tablet else { return };
                let pen = self.pen.get_or_insert_with(|| Pen {
                    tool: self.seat.tablet_seat().add_tool(
                        state,
                        &state.handle.clone(),
                        &descriptor,
                    ),
                    descriptor,
                    surface: None,
                    down: false,
                    barrel: false,
                });
                let tool = &pen.tool;
                if pen.surface.is_none() {
                    tool.proximity_in(location, focus.clone(), tablet, serial, time);
                    pen.surface = Some(focus.0.clone());
                }
                if let Some(value) = pressure {
                    tool.pressure(f64::from(value) / f64::from(u16::MAX));
                }
                if let Some([x, y]) = tilt {
                    tool.tilt((f64::from(x), f64::from(y)));
                }
                if let Some(value) = rotation {
                    tool.rotation(f64::from(value));
                }
                tool.motion(
                    location,
                    Some(focus),
                    tablet,
                    SERIAL_COUNTER.next_serial(),
                    time,
                );
                if pen.down != down {
                    if down {
                        tool.tip_down(SERIAL_COUNTER.next_serial(), time);
                    } else {
                        tool.tip_up(time);
                    }
                    pen.down = down;
                }
                if pen.barrel != barrel {
                    tool.button(
                        BTN_STYLUS,
                        if barrel {
                            ButtonState::Pressed
                        } else {
                            ButtonState::Released
                        },
                        SERIAL_COUNTER.next_serial(),
                        time,
                    );
                    pen.barrel = barrel;
                }
            }
            _ => {}
        }
    }
}

impl State {
    pub(crate) fn apply_remote_resize(&mut self, backend: &mut crate::display::Backend) {
        let Some(remote) = &mut self.remote else {
            return;
        };
        let Some((_, requested)) = remote
            .pending_resize
            .take_if(|(at, _)| *at <= Instant::now())
        else {
            return;
        };
        if remote.connection.is_none()
            || self.lock.active()
            || self.lock_requested
            || self.consent.is_some()
            || self.extra.pending.is_some()
        {
            return;
        }
        if remote.changing_monitors {
            let mut left = 0;
            let changes = requested
                .into_iter()
                .enumerate()
                .map(|(index, size)| {
                    let position = Some([left, 0]);
                    left += size.w;
                    winnerboard_core::DisplayConfig {
                        id: DisplayId(index as u32 + 1),
                        size: [size.w, size.h],
                        scale: 100,
                        rotation: 0,
                        refresh: None,
                        position,
                    }
                })
                .collect::<Vec<_>>();
            if let Err(error) = self.configure_displays(Some(backend), &changes) {
                eprintln!("Remote monitor layout: {error}");
                if let Some(remote) = &self.remote
                    && let Err(error) = remote.disconnect()
                {
                    eprintln!("Remote disconnect: {error}");
                }
            }
            return;
        }
        let display = remote.display;
        let Some(output) = self.virtual_output(display) else {
            return;
        };
        let transform = output.current_transform();
        let size = transform.invert().transform_size(requested[0]);
        if output.current_mode().is_some_and(|mode| mode.size != size) {
            let scale = (output.current_scale().fractional_scale() * 100.0).round() as u16;
            if let Err(error) = self.configure_displays(
                Some(backend),
                &[winnerboard_core::DisplayConfig {
                    id: display,
                    size: [size.w, size.h],
                    scale,
                    rotation: transform.degrees() as u16,
                    refresh: None,
                    position: None,
                }],
            ) {
                eprintln!("Remote display: {error}");
            }
        }
    }

    fn release_login_input(&mut self, remote: &mut Remote, resizing: bool) {
        self.cancel_input();
        if let Some(input) = &mut remote.login {
            input.reset(resizing);
        }
        if let Some(mut pen) = remote.pen.take() {
            remote.pen_blocked |= pen.down || pen.barrel;
            pen.leave(remote.start.elapsed().as_millis() as u32);
            remote.seat.tablet_seat().clear_tools();
        }
        if !resizing || !remote.pen_blocked {
            remote.pen_id = None;
            remote.pen_blocked = false;
        }
        remote.pending_resize = None;
        remote.changing_monitors = resizing;
    }

    pub fn remote_event(&mut self, event: RemoteInput) {
        let Some(mut remote) = self.remote.take() else {
            return;
        };
        if !self.desktop.rdp_session {
            mem::swap(&mut self.seats, &mut remote.seats);
        }
        let valid = !self.lock.active()
            && !self.lock_requested
            && (self.desktop.rdp_session
                || self
                    .remote_space(remote.display)
                    .is_some_and(|(space, output)| {
                        remote.focus.as_ref().is_none_or(|window| {
                            space.outputs_for_element(window).contains(output)
                                && window
                                    .toplevel()
                                    .is_some_and(|t| application(t.wl_surface()))
                        })
                    }));
        let stop = !valid
            || match event {
                RemoteInput::Connected(id) if remote.connection.is_none() => {
                    remote.connection = Some(id);
                    false
                }
                RemoteInput::Disconnected if self.desktop.rdp_session => {
                    self.release_login_input(&mut remote, false);
                    remote.connection = None;
                    false
                }
                RemoteInput::Connected(_) | RemoteInput::Disconnected => true,
                _ if remote.connection.is_some() => {
                    remote.dispatch(self, event);
                    false
                }
                _ => false,
            };
        if !self.desktop.rdp_session {
            mem::swap(&mut self.seats, &mut remote.seats);
        }
        self.remote = Some(remote);
        if stop {
            self.stop_remote();
        }
    }

    pub fn stop_remote(&mut self) {
        self.close_clipboard();
        let Some(mut remote) = self.remote.take() else {
            return;
        };
        if self.desktop.rdp_session {
            self.release_login_input(&mut remote, false);
            if remote.tablet.is_some() {
                remote.seat.tablet_seat().clear_tablets();
            }
            return;
        }
        mem::swap(&mut self.seats, &mut remote.seats);
        let time = remote.start.elapsed().as_millis() as u32;
        if let Some(keyboard) = remote.seat.get_keyboard() {
            keyboard.unset_grab(self);
            for key in keyboard.pressed_keys() {
                keyboard.input::<(), _>(
                    self,
                    key,
                    KeyState::Released,
                    SERIAL_COUNTER.next_serial(),
                    time,
                    |_, _, _| FilterResult::Forward,
                );
            }
            keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
            remote.seat.remove_keyboard();
        }
        remote.cancel_pointer(self, time);
        if remote.seat.get_pointer().is_some() {
            remote.seat.remove_pointer();
        }
        if remote.seat.get_touch().is_some() {
            remote.cancel_touch(self);
            remote.seat.remove_touch();
        }
        if let Some(mut pen) = remote.pen {
            pen.leave(time);
            remote.seat.tablet_seat().clear_tools();
        }
        if remote.tablet.is_some() {
            remote.seat.tablet_seat().clear_tablets();
        }
        if let Some(global) = remote.seat.global() {
            self.handle.remove_global::<State>(global);
        }
        mem::swap(&mut self.seats, &mut remote.seats);
    }
}
