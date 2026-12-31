use std::collections::{HashMap, HashSet};

use smithay::{
    backend::{
        input::{
            ButtonState, Device, DeviceCapability, Event, InputEvent, PointerButtonEvent,
            ProximityState, TabletToolButtonEvent, TabletToolDescriptor, TabletToolEvent,
            TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState,
        },
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        session::{Session, libseat::LibSeatSession},
    },
    delegate_tablet_manager,
    output::Output,
    reexports::{
        calloop::EventLoop,
        input::{AsRaw, Device as PointerDevice, Libinput, ffi::libinput_device},
        wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    },
    utils::SERIAL_COUNTER,
    wayland::tablet_manager::{
        TabletDescriptor, TabletManagerState, TabletSeatHandler, TabletSeatTrait, TabletToolHandle,
    },
};

use crate::{Result, State, frame::Part};

const BTN_STYLUS: u32 = 0x14b;

pub fn init(handle: &DisplayHandle) {
    TabletManagerState::new::<State>(handle);
}

impl TabletSeatHandler for State {}
delegate_tablet_manager!(State);

pub fn attach(session: LibSeatSession, events: &EventLoop<State>) -> Result<Libinput> {
    let seat = session.seat();
    let mut context = Libinput::new_with_udev(LibinputSessionInterface::from(session));
    context
        .udev_assign_seat(&seat)
        .map_err(|()| format!("libinput cannot assign seat {seat}"))?;
    events
        .handle()
        .insert_source(
            LibinputInputBackend::new(context.clone()),
            |event, _, state| state.device_event(event),
        )
        .map_err(|err| err.error)?;
    Ok(context)
}

#[derive(Default)]
pub struct Tablet {
    pub pen_devices: usize,
    pub(crate) outputs: HashMap<String, Output>,
    pointers: Vec<(PointerDevice, bool)>,
    active: HashMap<TabletToolDescriptor, Contact>,
    grab: Option<TabletToolDescriptor>,
    hover: Option<TabletToolDescriptor>,
}

impl Tablet {
    pub fn is_mouse(&self, id: &str) -> bool {
        self.pointers
            .iter()
            .any(|(device, touchpad)| !touchpad && device.sysname() == id)
    }

    pub(crate) fn pen_near(&self) -> bool {
        !self.active.is_empty()
    }

    pub(crate) fn frame_grabbed(&self) -> bool {
        self.grab.is_some()
    }

    pub(crate) fn clear_frame_grab(&mut self) {
        self.grab = None;
    }
}

struct Contact {
    tablet: TabletDescriptor,
    tool: TabletToolHandle,
    surface: Option<WlSurface>,
    buttons: HashSet<u32>,
    tip_down: bool,
    frame_tip: bool,
    consent_tip: Option<std::time::Instant>,
}

impl Contact {
    fn leave(&mut self, time: u32) {
        for button in self.buttons.drain() {
            self.tool.button(
                button,
                ButtonState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
            );
        }
        // Smithay groups a held tip's up with proximity_out in the same frame.
        self.tool.proximity_out(time);
        self.surface = None;
    }
}

fn set_three_finger_drag(device: &mut PointerDevice, enabled: bool) -> bool {
    use std::ffi::{c_char, c_int, c_uint, c_void};

    #[link(name = "dl")]
    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    type Fingers = unsafe extern "C" fn(*mut libinput_device) -> c_int;
    type SetDrag = unsafe extern "C" fn(*mut libinput_device, c_uint) -> c_uint;

    // The Rust bindings predate libinput 1.27. Resolve both optional symbols
    // from the linked library and keep the device alive across both calls.
    unsafe {
        let count = dlsym(
            std::ptr::null_mut(),
            c"libinput_device_config_3fg_drag_get_finger_count".as_ptr(),
        );
        let set = dlsym(
            std::ptr::null_mut(),
            c"libinput_device_config_3fg_drag_set_enabled".as_ptr(),
        );
        if count.is_null() || set.is_null() {
            return false;
        }
        let count = std::mem::transmute::<*mut c_void, Fingers>(count);
        let set = std::mem::transmute::<*mut c_void, SetDrag>(set);
        count(device.as_raw_mut()) >= 3 && set(device.as_raw_mut(), enabled.into()) == 0
    }
}

impl State {
    pub(crate) fn apply_input_settings(&mut self) -> bool {
        let settings = &self.desktop.settings;
        let mut drag_available = false;
        for (device, touchpad) in &mut self.tablet.pointers {
            let (speed, natural) = if *touchpad {
                if device.config_tap_finger_count() > 0
                    && let Err(err) = device.config_tap_set_enabled(settings.tap)
                {
                    eprintln!("libinput tap: {err:?}");
                }
                if device.config_dwt_is_available()
                    && let Err(err) = device.config_dwt_set_enabled(settings.disable_while_typing)
                {
                    eprintln!("libinput disable while typing: {err:?}");
                }
                drag_available |= set_three_finger_drag(device, settings.three_finger_drag);
                (settings.touchpad_speed, settings.natural_scroll)
            } else {
                (settings.mouse_speed, settings.mouse_natural_scroll)
            };
            if device.config_accel_is_available()
                && let Err(err) = device.config_accel_set_speed(f64::from(speed) / 100.0)
            {
                eprintln!("libinput speed: {err:?}");
            }
            if device.config_scroll_has_natural_scroll()
                && let Err(err) = device.config_scroll_set_natural_scroll_enabled(natural)
            {
                eprintln!("libinput natural scrolling: {err:?}");
            }
        }
        drag_available
    }

    fn clear_missing_pen(&mut self) {
        if self
            .tablet
            .hover
            .as_ref()
            .is_some_and(|pen| !self.tablet.active.contains_key(pen))
        {
            self.tablet.hover = None;
            if self.tablet.frame_grabbed() || !self.frame_input.active() {
                self.cancel_frame();
            }
        }
    }

    pub fn cancel_tablet(&mut self) {
        if self.consent_pen {
            self.decide(false);
        }
        for (_, mut contact) in self.tablet.active.drain() {
            contact.leave(0);
        }
        self.clear_missing_pen();
    }

    fn device_event(&mut self, event: InputEvent<LibinputInputBackend>) {
        match &event {
            InputEvent::DeviceAdded { device }
                if Device::has_capability(device, DeviceCapability::TabletTool) =>
            {
                self.tablet.pen_devices += 1;
                self.wm.changed = true;
            }
            InputEvent::DeviceRemoved { device }
                if Device::has_capability(device, DeviceCapability::TabletTool) =>
            {
                if self.consent.is_some() {
                    self.decide(false);
                }
                self.tablet.pen_devices = self.tablet.pen_devices.saturating_sub(1);
                self.wm.changed = true;
            }
            _ => {}
        }
        match &event {
            InputEvent::TabletToolProximity { .. }
            | InputEvent::TabletToolAxis { .. }
            | InputEvent::TabletToolTip { .. }
            | InputEvent::TabletToolButton { .. } => {
                self.idle_activity();
                self.metrics.input(std::time::Instant::now());
            }
            InputEvent::DeviceAdded { device }
                if Device::has_capability(device, DeviceCapability::Pointer) =>
            {
                // attach creates this device through libinput's own udev context.
                let touchpad = unsafe { device.udev_device() }
                    .and_then(|dev| {
                        dev.property_value("ID_INPUT_TOUCHPAD")
                            .map(|value| value == "1")
                    })
                    .unwrap_or_else(|| device.config_tap_finger_count() > 0);
                self.tablet.pointers.push((device.clone(), touchpad));
                self.apply_input_settings();
            }
            InputEvent::DeviceRemoved { device } => {
                self.tablet
                    .pointers
                    .retain(|(pointer, _)| pointer != device);
            }
            _ => {}
        }
        if self.lock.active() {
            self.cancel_tablet();
        }
        match event {
            InputEvent::TabletToolProximity { event } => {
                let desc = event.tool();
                let tablet = TabletDescriptor::from(&event.device());
                if event.state() == ProximityState::Out {
                    if let std::collections::hash_map::Entry::Occupied(entry) =
                        self.tablet.active.entry(desc)
                        && entry.get().tablet == tablet
                    {
                        let mut contact = entry.remove();
                        contact.leave(event.time_msec());
                        if self.consent_pen
                            && contact.consent_tip.is_some_and(|deadline| {
                                self.consent
                                    .as_ref()
                                    .is_some_and(|dialog| dialog.deadline == deadline)
                            })
                        {
                            self.decide(false);
                        }
                        self.clear_missing_pen();
                    }
                } else if !self.lock.active() && !self.tablet.active.contains_key(&desc) {
                    let tool = self
                        .seat
                        .tablet_seat()
                        .add_tool(self, &self.handle.clone(), &desc);
                    self.tablet.active.insert(
                        desc,
                        Contact {
                            tablet,
                            tool,
                            surface: None,
                            buttons: HashSet::new(),
                            tip_down: false,
                            frame_tip: false,
                            consent_tip: None,
                        },
                    );
                    self.tablet_motion(&event, None, None);
                }
            }
            InputEvent::TabletToolAxis { event } => {
                self.tablet_motion(&event, None, None);
            }
            InputEvent::TabletToolTip { event } => {
                let tip = TabletToolTipEvent::tip_state(&event);
                let down = tip == TabletToolTipState::Down;
                if let Some(contact) = self.tablet_motion(&event, Some(tip), None) {
                    if down {
                        contact
                            .tool
                            .tip_down(SERIAL_COUNTER.next_serial(), event.time_msec());
                    } else {
                        contact.tool.tip_up(event.time_msec());
                    }
                }
            }
            InputEvent::TabletToolButton { event } => {
                let state = TabletToolButtonEvent::button_state(&event);
                let button = event.button();
                let pressed = (state == ButtonState::Pressed).then_some(button);
                if let Some(contact) = self.tablet_motion(&event, None, pressed) {
                    let changed = match state {
                        ButtonState::Pressed => contact.buttons.insert(button),
                        ButtonState::Released => contact.buttons.remove(&button),
                    };
                    if changed {
                        contact.tool.button(
                            button,
                            state,
                            SERIAL_COUNTER.next_serial(),
                            event.time_msec(),
                        );
                    }
                }
            }
            other => {
                match &other {
                    InputEvent::PointerMotion { .. }
                    | InputEvent::PointerMotionAbsolute { .. }
                    | InputEvent::PointerButton { .. }
                    | InputEvent::TouchDown { .. }
                        if !self.tablet.frame_grabbed() =>
                    {
                        self.tablet.hover = None
                    }
                    InputEvent::DeviceAdded { device }
                        if Device::has_capability(device, DeviceCapability::TabletTool) =>
                    {
                        self.seat
                            .tablet_seat()
                            .add_tablet::<State>(&self.handle, &device.into());
                    }
                    InputEvent::DeviceRemoved { device }
                        if Device::has_capability(device, DeviceCapability::TabletTool) =>
                    {
                        let tablet = TabletDescriptor::from(device);
                        self.tablet.active.retain(|_, contact| {
                            if contact.tablet == tablet {
                                contact.leave(0);
                                return false;
                            }
                            true
                        });
                        self.clear_missing_pen();
                        let seat = self.seat.tablet_seat();
                        seat.remove_tablet(&tablet);
                        if seat.count_tablets() == 0 {
                            seat.clear_tools();
                        }
                    }
                    _ => {}
                }
                let device = match &other {
                    InputEvent::TouchDown { event } => Some(event.device()),
                    InputEvent::TouchMotion { event } => Some(event.device()),
                    InputEvent::PointerMotionAbsolute { event } => Some(event.device()),
                    InputEvent::PointerMotion { event } => Some(event.device()),
                    InputEvent::PointerButton { event }
                        if event.state() == ButtonState::Pressed =>
                    {
                        Some(event.device())
                    }
                    InputEvent::PointerAxis { event } => Some(event.device()),
                    _ => None,
                };
                let mapped = if let Some(name) =
                    device.as_ref().and_then(PointerDevice::output_name)
                {
                    let Some(output) = self.tablet.outputs.get(name) else {
                        return;
                    };
                    if output != &self.output && (self.lock.active() || self.consent.is_some()) {
                        return;
                    }
                    if matches!(
                        other,
                        InputEvent::PointerButton { .. } | InputEvent::PointerAxis { .. }
                    ) && !smithay::utils::Rectangle::new(
                        output.current_location(),
                        crate::outputs::logical_size(output),
                    )
                    .to_f64()
                    .contains(self.seat.get_pointer().unwrap().current_location())
                    {
                        return;
                    }
                    Some(output.clone())
                } else {
                    None
                };
                self.input_event(other, mapped.as_ref());
            }
        }
    }

    fn tablet_motion(
        &mut self,
        event: &impl TabletToolEvent<LibinputInputBackend>,
        tip: Option<TabletToolTipState>,
        pressed_button: Option<u32>,
    ) -> Option<&mut Contact> {
        let desc = event.tool();
        let tablet = &self.tablet.active.get(&desc)?.tablet;
        if *tablet != TabletDescriptor::from(&event.device()) {
            return None;
        }
        let handle = self.seat.tablet_seat().get_tablet(tablet)?;
        self.input.pointer_active = false;
        let output = match event.device().output_name() {
            Some(name) => self.tablet.outputs.get(name)?,
            None => &self.output,
        };
        if output != &self.output && self.consent.is_some() {
            return None;
        }
        let location = crate::outputs::input_position(
            output,
            event.position_transformed(output.current_mode()?.size.to_logical(1)),
        );
        let time = event.time_msec();
        let contact = self.tablet.active.get_mut(&desc)?;
        if self.consent.is_some() || contact.consent_tip.is_some() {
            contact.leave(time);
            let was_down = contact.tip_down;
            if let Some(tip) = tip {
                contact.tip_down = tip == TabletToolTipState::Down;
                contact.frame_tip = false;
            }
            let owner = contact.consent_tip;
            if !contact.tip_down {
                contact.consent_tip = None;
            }
            let deadline = self.consent.as_ref()?.deadline;
            if contact.tip_down {
                contact.consent_tip.get_or_insert(deadline);
            }
            if pressed_button.is_some() {
                self.decide(false);
                return None;
            }
            let tip = tip?;
            let available = self.consent_ready
                && self.tablet_frame_available()
                && !self.frame_input.active()
                && !self.tablet.frame_grabbed()
                && !self.tablet.active.iter().any(|(pen, contact)| {
                    pen != &desc && (contact.tip_down || !contact.buttons.is_empty())
                });
            match tip {
                TabletToolTipState::Down if self.consent_pen => self.decide(false),
                TabletToolTipState::Down if available && !was_down => {
                    self.consent.as_mut()?.press(location);
                    self.consent_pen = true;
                }
                TabletToolTipState::Up if self.consent_pen && owner == Some(deadline) => {
                    self.consent_pen = false;
                    if !available {
                        self.decide(false);
                    } else if let Some(allow) = self.consent.as_mut()?.release(location) {
                        self.decide(allow);
                    }
                }
                _ => {}
            }
            return None;
        }
        if let Some(tip) = tip {
            contact.tip_down = tip == TabletToolTipState::Down;
        }
        if self.menu.is_some() {
            contact.leave(time);
            match tip {
                Some(TabletToolTipState::Down) => {
                    contact.frame_tip = true;
                    self.menu_button(location, true);
                }
                Some(TabletToolTipState::Up) if contact.frame_tip => {
                    contact.frame_tip = false;
                    self.menu_button(location, false);
                }
                _ => self.menu_motion(location),
            }
            return None;
        }
        // Consume the whole stroke even if focus loss or a refused press ends the grab.
        if contact.frame_tip {
            let up = tip == Some(TabletToolTipState::Up);
            contact.frame_tip = !up;
            if self.tablet.grab.as_ref() == Some(&desc) {
                if up {
                    self.frame_release(location, time);
                } else {
                    self.frame_motion(location);
                }
            }
            return None;
        }
        if let Some(hit) = self.frame_hit(location) {
            let down = tip == Some(TabletToolTipState::Down);
            let contact = self.tablet.active.get_mut(&desc)?;
            contact.leave(time);
            contact.frame_tip = down;
            if !self.frame_input.active() && self.tablet_frame_available() {
                if pressed_button == Some(BTN_STYLUS)
                    && self.tablet.hover.as_ref() == Some(&desc)
                    && !self
                        .tablet
                        .active
                        .values()
                        .any(|pen| pen.tip_down || !pen.buttons.is_empty())
                    && matches!(hit.part, Part::Caption | Part::Menu)
                {
                    self.open_window_menu(hit.window, location.to_i32_round());
                    return None;
                }
                self.tablet.hover = Some(desc.clone());
                if down {
                    self.frame_press(hit, location, time);
                    if self.frame_input.active() {
                        self.tablet.grab = Some(desc);
                    }
                } else {
                    self.frame_motion(location);
                }
            }
            return None;
        }
        if self.tablet.hover.as_ref() == Some(&desc) {
            self.tablet.hover = None;
            if !self.frame_input.active() {
                self.frame_motion(location);
            }
        }
        let hit = self.hit(location);
        if pressed_button == Some(BTN_STYLUS)
            && !self.lock.active()
            && self.tablet_frame_available()
            && self.menu.is_none()
            && self.keyboard_area().is_none()
            && self
                .desktop
                .apps
                .iter()
                .any(|app| app.id == "winnerboard-ink")
            && self
                .tablet
                .active
                .values()
                .all(|pen| !pen.tip_down && pen.buttons.is_empty())
            && hit.as_ref().is_some_and(|(surface, _)| {
                use smithay::reexports::wayland_server::Resource;
                surface
                    .client()
                    .and_then(|client| client.get_data::<crate::Client>().map(|client| client.role))
                    == Some(crate::Role::Shell)
            })
        {
            self.open_pen_tools();
            return None;
        }
        if (tip == Some(TabletToolTipState::Down) || pressed_button.is_some()) && hit.is_some() {
            self.focus_at(location);
        }
        let contact = self.tablet.active.get_mut(&desc)?;
        let Some((surface, origin)) = hit else {
            contact.leave(time);
            return None;
        };
        // Smithay flushes pending axes only on motion within the current surface.
        if contact.surface.as_ref() != Some(&surface) {
            contact.leave(time);
            contact.tool.proximity_in(
                location,
                (surface.clone(), origin),
                &handle,
                SERIAL_COUNTER.next_serial(),
                time,
            );
            contact.surface = Some(surface.clone());
        }
        let tool = &contact.tool;
        if event.pressure_has_changed() {
            tool.pressure(event.pressure());
        }
        if event.distance_has_changed() {
            tool.distance(event.distance());
        }
        if event.tilt_x_has_changed() || event.tilt_y_has_changed() {
            tool.tilt((event.tilt_x(), event.tilt_y()));
        }
        if event.rotation_has_changed() {
            tool.rotation(event.rotation());
        }
        if event.slider_has_changed() {
            tool.slider_position(event.slider_position());
        }
        if event.wheel_has_changed() {
            tool.wheel(event.wheel_delta(), event.wheel_delta_discrete());
        }
        tool.motion(
            location,
            Some((surface, origin)),
            &handle,
            SERIAL_COUNTER.next_serial(),
            time,
        );
        Some(contact)
    }
}
