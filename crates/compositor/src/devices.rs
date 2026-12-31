use std::collections::{HashMap, HashSet};

use smithay::{
    backend::{
        input::{
            ButtonState, Device, DeviceCapability, Event, InputEvent, PointerButtonEvent,
            ProximityState, Switch, SwitchState, SwitchToggleEvent, TabletToolButtonEvent,
            TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent, TabletToolTipEvent,
            TabletToolTipState,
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
    wayland::{
        compositor::with_states,
        shell::xdg::XdgToplevelSurfaceData,
        tablet_manager::{
            TabletDescriptor, TabletManagerState, TabletSeatHandler, TabletSeatTrait,
            TabletToolHandle,
        },
    },
};

use winnerboard_core::{PointerInfo, PointerOptions};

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
            |event, _, state| {
                let pending = std::mem::take(&mut state.redraw);
                state.device_event(event);
                if state.metrics.enabled
                    && !state
                        .tablet
                        .active
                        .values()
                        .any(|tool| tool.tip_down && tool.surface.is_some())
                {
                    state.metrics.pen.end_contact();
                }
                state.metrics.input_dispatched(state.redraw);
                state.redraw |= pending;
            },
        )
        .map_err(|err| err.error)?;
    Ok(context)
}

struct Pointer {
    device: PointerDevice,
    id: u32,
    touchpad: bool,
    key: Option<String>,
    temporary: PointerOptions,
    scroll_speed: u16,
    blocks_swipe: bool,
}

#[derive(Default)]
pub struct Tablet {
    pub pen_devices: usize,
    pub(crate) outputs: HashMap<String, Output>,
    tablet_switches: HashSet<String>,
    pointers: Vec<Pointer>,
    last_pointer_id: u32,
    active: HashMap<TabletToolDescriptor, Contact>,
    grab: Option<TabletToolDescriptor>,
    hover: Option<TabletToolDescriptor>,
}

impl Tablet {
    pub fn scroll_speed(&self, id: &str) -> Option<u16> {
        self.pointers
            .iter()
            .find(|p| p.device.sysname() == id)
            .map(|p| p.scroll_speed)
    }

    pub fn blocks_three_finger_swipe(&self, id: &str) -> bool {
        self.pointers
            .iter()
            .any(|p| p.device.sysname() == id && p.blocks_swipe)
    }

    pub(crate) fn pen_near(&self) -> bool {
        !self.active.is_empty()
    }

    pub(crate) fn pen_canvas(&self, surface: &WlSurface) -> bool {
        self.active
            .values()
            .any(|c| c.surface.as_ref() == Some(surface))
            && with_states(surface, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .is_some_and(|data| {
                        data.lock().unwrap().app_id.as_deref() == Some("dev.winnerboard.Ink")
                    })
            })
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

fn set_three_finger_drag(device: &mut PointerDevice, enabled: bool) -> Option<bool> {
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
            return None;
        }
        let count = std::mem::transmute::<*mut c_void, Fingers>(count);
        let set = std::mem::transmute::<*mut c_void, SetDrag>(set);
        (count(device.as_raw_mut()) >= 3).then(|| set(device.as_raw_mut(), enabled.into()) == 0)
    }
}

impl State {
    pub(crate) fn set_pointer(&mut self, id: u32, options: PointerOptions) -> bool {
        let Some(info) = self.desktop.pointers.iter().find(|p| p.id == id) else {
            return false;
        };
        let supported = info.values;
        if !options.valid()
            || options.speed.is_some() && supported.speed.is_none()
            || options.scroll_speed.is_some() && supported.scroll_speed.is_none()
            || options.natural_scroll.is_some() && supported.natural_scroll.is_none()
            || options.tap.is_some() && supported.tap.is_none()
            || options.disable_while_typing.is_some() && supported.disable_while_typing.is_none()
            || options.three_finger_drag.is_some() && supported.three_finger_drag.is_none()
        {
            return false;
        }
        let Some(pointer) = self.tablet.pointers.iter_mut().find(|p| p.id == id) else {
            return false;
        };
        let reset = options == PointerOptions::default();
        let profile = if let Some(key) = &pointer.key {
            if reset {
                self.pointer_profiles.remove(key);
                return true;
            }
            if self.pointer_profiles.len() >= 64 && !self.pointer_profiles.contains_key(key) {
                return false;
            }
            self.pointer_profiles.entry(key.clone()).or_default()
        } else {
            &mut pointer.temporary
        };
        *profile = if reset {
            PointerOptions::default()
        } else {
            PointerOptions {
                speed: options.speed.or(profile.speed),
                scroll_speed: options.scroll_speed.or(profile.scroll_speed),
                natural_scroll: options.natural_scroll.or(profile.natural_scroll),
                tap: options.tap.or(profile.tap),
                disable_while_typing: options
                    .disable_while_typing
                    .or(profile.disable_while_typing),
                three_finger_drag: options.three_finger_drag.or(profile.three_finger_drag),
            }
        };
        true
    }

    pub(crate) fn apply_input_settings(&mut self) {
        let settings = &self.desktop.settings;
        self.desktop.pointers.clear();
        let mut drag_available = false;
        for pointer in &mut self.tablet.pointers {
            let device = &mut pointer.device;
            let profile = pointer
                .key
                .as_ref()
                .and_then(|key| self.pointer_profiles.get(key))
                .copied()
                .unwrap_or(pointer.temporary);
            let (speed, natural, scroll) = if pointer.touchpad {
                (
                    settings.touchpad_speed,
                    settings.natural_scroll,
                    settings.scroll_speed,
                )
            } else {
                (
                    settings.mouse_speed,
                    settings.mouse_natural_scroll,
                    settings.mouse_scroll_speed,
                )
            };
            pointer.scroll_speed = profile.scroll_speed.unwrap_or(scroll);
            let mut values = PointerOptions {
                scroll_speed: Some(pointer.scroll_speed),
                ..PointerOptions::default()
            };
            if pointer.touchpad {
                if device.config_tap_finger_count() > 0 {
                    let tap = profile.tap.unwrap_or(settings.tap);
                    match device.config_tap_set_enabled(tap) {
                        Ok(()) => values.tap = Some(tap),
                        Err(err) => eprintln!("libinput tap: {err:?}"),
                    }
                }
                if device.config_dwt_is_available() {
                    let dwt = profile
                        .disable_while_typing
                        .unwrap_or(settings.disable_while_typing);
                    match device.config_dwt_set_enabled(dwt) {
                        Ok(()) => values.disable_while_typing = Some(dwt),
                        Err(err) => eprintln!("libinput disable while typing: {err:?}"),
                    }
                }
                let drag = profile
                    .three_finger_drag
                    .unwrap_or(settings.three_finger_drag);
                pointer.blocks_swipe = match set_three_finger_drag(device, drag) {
                    None => false,
                    Some(false) => true,
                    Some(true) => {
                        drag_available = true;
                        values.three_finger_drag = Some(drag);
                        drag
                    }
                };
            }
            if device.config_accel_is_available() {
                let speed = profile.speed.unwrap_or(speed);
                match device.config_accel_set_speed(f64::from(speed) / 100.0) {
                    Ok(()) => values.speed = Some(speed),
                    Err(err) => eprintln!("libinput speed: {err:?}"),
                }
            }
            if device.config_scroll_has_natural_scroll() {
                let natural = profile.natural_scroll.unwrap_or(natural);
                match device.config_scroll_set_natural_scroll_enabled(natural) {
                    Ok(()) => values.natural_scroll = Some(natural),
                    Err(err) => eprintln!("libinput natural scrolling: {err:?}"),
                }
            }
            if pointer.id != 0 && self.desktop.pointers.len() < 16 {
                self.desktop.pointers.push(PointerInfo {
                    id: pointer.id,
                    touchpad: pointer.touchpad,
                    customized: profile != PointerOptions::default(),
                    persistent: pointer.key.is_some(),
                    values,
                });
            }
        }
        self.desktop.can_drag_three = drag_available;
        self.wm.changed = true;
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
            InputEvent::SwitchToggle { event }
                if SwitchToggleEvent::switch(event) == Some(Switch::TabletMode) =>
            {
                let device = event.device();
                if SwitchToggleEvent::state(event) == SwitchState::On {
                    self.tablet
                        .tablet_switches
                        .insert(device.sysname().to_owned());
                } else {
                    self.tablet.tablet_switches.remove(device.sysname());
                }
            }
            InputEvent::DeviceRemoved { device } => {
                self.tablet.tablet_switches.remove(device.sysname());
            }
            _ => {}
        }
        let tablet_mode = !self.tablet.tablet_switches.is_empty();
        if self.desktop.tablet_mode != tablet_mode {
            self.desktop.tablet_mode = tablet_mode;
            self.wm.changed = true;
            self.redraw = true;
        }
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
                self.metrics.pen_input();
            }
            InputEvent::DeviceAdded { device }
                if Device::has_capability(device, DeviceCapability::Pointer) =>
            {
                // attach creates this device through libinput's own udev context.
                let udev = unsafe { device.udev_device() };
                let touchpad = udev
                    .as_ref()
                    .and_then(|dev| {
                        dev.property_value("ID_INPUT_TOUCHPAD")
                            .map(|value| value == "1")
                    })
                    .unwrap_or_else(|| device.config_tap_finger_count() > 0);
                let key = udev
                    .as_ref()
                    .and_then(|dev| dev.property_value("ID_PATH"))
                    .and_then(|path| path.to_str())
                    .filter(|path| !path.trim().is_empty() && !path.chars().any(char::is_control))
                    .map(|path| {
                        format!(
                            "{}:{:04x}:{:04x}:{path}",
                            if touchpad { "touchpad" } else { "mouse" },
                            device.id_vendor(),
                            device.id_product()
                        )
                    })
                    .filter(|key| key.len() <= 256);
                // Keep routing input after ID exhaustion without reusing a Shell handle.
                let id = self.tablet.last_pointer_id.checked_add(1).unwrap_or(0);
                self.tablet.last_pointer_id = self.tablet.last_pointer_id.max(id);
                self.tablet.pointers.push(Pointer {
                    device: device.clone(),
                    id,
                    touchpad,
                    key,
                    temporary: PointerOptions::default(),
                    scroll_speed: 100,
                    blocks_swipe: false,
                });
                self.apply_input_settings();
            }
            InputEvent::DeviceRemoved { device } => {
                if let Some(index) = self
                    .tablet
                    .pointers
                    .iter()
                    .position(|p| &p.device == device)
                {
                    self.tablet.pointers.remove(index);
                    self.apply_input_settings();
                }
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
        if contact.tip_down {
            self.metrics.pen.forward(&surface);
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
