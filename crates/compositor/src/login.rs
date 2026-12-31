use std::{collections::HashSet, os::unix::net::UnixDatagram, path::PathBuf};

use smithay::{
    backend::input::*,
    output::Output,
    utils::{Physical, Point, Rectangle, Transform},
};
use winnerboard_core::{DisplayId, RemoteInput};

use crate::State;

pub(crate) fn screen(state: &State, x: u32, y: u32) -> Option<(&Output, Point<f64, Physical>)> {
    let point = Point::from((f64::from(x), f64::from(y)));
    let count = state.extra.login_monitors;
    let outputs = std::iter::once(&state.output)
        .chain((2..=count).filter_map(|id| state.extra.output(DisplayId(id))));
    for output in outputs {
        let local = if count > 1 {
            point - output.current_location().to_f64().to_physical(1.0)
        } else {
            point
        };
        let size = output
            .current_transform()
            .transform_size(output.current_mode()?.size);
        if Rectangle::from_size(size.to_f64()).contains(local) {
            return Some((output, local));
        }
    }
    None
}

pub(crate) struct Input {
    pub(crate) socket: UnixDatagram,
    device: LoginDevice,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
    positioned: bool,
    touches: HashSet<u32>,
    ignored: HashSet<u32>,
    pending_frame: bool,
}

impl Input {
    pub(crate) fn new(grants: &str, socket: UnixDatagram) -> Self {
        let granted = |source| grants.split(',').any(|grant| grant == source);
        Self {
            socket,
            device: LoginDevice {
                id: "rdp-session",
                keyboard: granted("keyboard"),
                pointer: granted("pointer"),
                touch: granted("touch"),
            },
            keys: HashSet::new(),
            buttons: HashSet::new(),
            positioned: false,
            touches: HashSet::new(),
            ignored: HashSet::new(),
            pending_frame: false,
        }
    }

    pub(crate) fn reset(&mut self, resizing: bool) {
        self.keys.clear();
        self.buttons.clear();
        self.positioned = false;
        if resizing {
            self.ignored.extend(self.touches.drain());
        } else {
            self.touches.clear();
            self.ignored.clear();
        }
        self.pending_frame = false;
    }

    pub(crate) fn ignore_contact(&mut self, event: RemoteInput) {
        match event {
            RemoteInput::Touch { id, down, .. } => {
                transition(&mut self.ignored, id, down);
            }
            RemoteInput::TouchCancel => self.ignored.clear(),
            _ => {}
        }
    }

    pub(crate) fn dispatch(&mut self, state: &mut State, event: RemoteInput, time: u32) {
        if state.lock.active() || state.lock_requested || state.consent.is_some() {
            return;
        }

        let mut mapped = None;
        let mut position = |x, y| {
            let (output, point) = screen(state, x, y)?;
            mapped = (output != &state.output).then(|| output.clone());
            let transform = output.current_transform();
            let size = transform
                .transform_size(output.current_mode()?.size)
                .to_f64();
            // Reflections are self-inverse, including the two diagonal flips.
            let inverse = match transform {
                Transform::_90 | Transform::_270 => transform.invert(),
                _ => transform,
            };
            Some(inverse.transform_point_in(point, &size))
        };
        let mut event_data = Packet {
            device: self.device,
            time,
            ..Default::default()
        };
        let input = match event {
            RemoteInput::Key { code, pressed }
                if self.device.keyboard && (1..=247).contains(&code) =>
            {
                if !transition(&mut self.keys, code, pressed) {
                    return;
                }
                event_data.code = code;
                event_data.pressed = pressed;
                event_data.count = self.keys.len() as u32;
                InputEvent::Keyboard { event: event_data }
            }
            RemoteInput::Motion { x, y } if self.device.pointer => {
                let Some(point) = position(x, y) else {
                    self.positioned = false;
                    return;
                };
                self.positioned = true;
                event_data.position = point;
                InputEvent::PointerMotionAbsolute { event: event_data }
            }
            RemoteInput::Button { code, pressed }
                if self.device.pointer
                    && (!pressed || self.positioned)
                    && (0x110..=0x117).contains(&code) =>
            {
                if !transition(&mut self.buttons, code, pressed) {
                    return;
                }
                event_data.code = code;
                event_data.pressed = pressed;
                InputEvent::PointerButton { event: event_data }
            }
            RemoteInput::Scroll { x, y }
                if self.device.pointer && self.positioned && (x != 0 || y != 0) =>
            {
                event_data.scroll = [x, y].map(|v| (v != 0).then_some(f64::from(v)));
                InputEvent::PointerAxis { event: event_data }
            }
            RemoteInput::Touch { id, x, y, down } if self.device.touch && id <= i32::MAX as u32 => {
                if self.ignored.contains(&id) {
                    if !down {
                        self.ignored.remove(&id);
                    }
                    return;
                }
                let Some(point) = position(x, y) else {
                    if self.touches.contains(&id) {
                        self.ignored.extend(&self.touches);
                        self.cancel_touches(state, event_data);
                    }
                    if down {
                        self.ignored.insert(id);
                    } else {
                        self.ignored.remove(&id);
                    }
                    return;
                };
                event_data.code = id;
                event_data.position = point;
                let input = if !down {
                    if !self.touches.remove(&id) {
                        return;
                    }
                    InputEvent::TouchUp { event: event_data }
                } else if self.touches.insert(id) {
                    InputEvent::TouchDown { event: event_data }
                } else {
                    InputEvent::TouchMotion { event: event_data }
                };
                self.pending_frame = true;
                input
            }
            RemoteInput::TouchFrame
                if self.device.touch && std::mem::take(&mut self.pending_frame) =>
            {
                InputEvent::TouchFrame { event: event_data }
            }
            RemoteInput::TouchCancel if self.device.touch => {
                self.ignored.clear();
                self.cancel_touches(state, event_data);
                return;
            }
            _ => return,
        };
        state.input_event::<LoginDevice>(input, mapped.as_ref());
    }

    fn cancel_touches(&mut self, state: &mut State, event: Packet) {
        self.pending_frame = false;
        for code in self.touches.drain() {
            state.input_event::<LoginDevice>(
                InputEvent::TouchCancel {
                    event: Packet { code, ..event },
                },
                None,
            );
        }
    }
}

fn transition(held: &mut HashSet<u32>, code: u32, pressed: bool) -> bool {
    if pressed {
        held.insert(code)
    } else {
        held.remove(&code)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct LoginDevice {
    pub(crate) id: &'static str,
    pub(crate) keyboard: bool,
    pub(crate) pointer: bool,
    pub(crate) touch: bool,
}

impl Device for LoginDevice {
    fn id(&self) -> String {
        self.id.into()
    }
    fn name(&self) -> String {
        self.id()
    }
    fn has_capability(&self, capability: DeviceCapability) -> bool {
        match capability {
            DeviceCapability::Keyboard => self.keyboard,
            DeviceCapability::Pointer => self.pointer,
            DeviceCapability::Touch => self.touch,
            _ => false,
        }
    }
    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }
    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

impl InputBackend for LoginDevice {
    type Device = Self;
    type KeyboardKeyEvent = Packet;
    type PointerAxisEvent = Packet;
    type PointerButtonEvent = Packet;
    type PointerMotionEvent = UnusedEvent;
    type PointerMotionAbsoluteEvent = Packet;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type TouchDownEvent = Packet;
    type TouchUpEvent = Packet;
    type TouchMotionEvent = Packet;
    type TouchCancelEvent = Packet;
    type TouchFrameEvent = Packet;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = UnusedEvent;
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Packet {
    pub(crate) device: LoginDevice,
    pub(crate) time: u32,
    pub(crate) code: u32,
    pub(crate) pressed: bool,
    pub(crate) count: u32,
    pub(crate) position: Point<f64, Physical>,
    pub(crate) scroll: [Option<f64>; 2],
    pub(crate) continuous: bool,
}

impl Event<LoginDevice> for Packet {
    fn time(&self) -> u64 {
        u64::from(self.time) * 1000
    }
    fn device(&self) -> LoginDevice {
        self.device
    }
}

impl KeyboardKeyEvent<LoginDevice> for Packet {
    fn key_code(&self) -> Keycode {
        Keycode::from(self.code + 8)
    }
    fn state(&self) -> KeyState {
        if self.pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        }
    }
    fn count(&self) -> u32 {
        self.count
    }
}

impl PointerButtonEvent<LoginDevice> for Packet {
    fn button_code(&self) -> u32 {
        self.code
    }
    fn state(&self) -> ButtonState {
        if self.pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        }
    }
}

impl PointerAxisEvent<LoginDevice> for Packet {
    fn source(&self) -> AxisSource {
        if self.continuous {
            AxisSource::Continuous
        } else {
            AxisSource::Wheel
        }
    }
    fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
    fn amount(&self, axis: Axis) -> Option<f64> {
        self.scroll[usize::from(axis == Axis::Vertical)].filter(|_| self.continuous)
    }
    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        self.scroll[usize::from(axis == Axis::Vertical)].filter(|_| !self.continuous)
    }
}

impl AbsolutePositionEvent<LoginDevice> for Packet {
    fn x(&self) -> f64 {
        self.position.x
    }
    fn y(&self) -> f64 {
        self.position.y
    }
    fn x_transformed(&self, _: i32) -> f64 {
        self.x()
    }
    fn y_transformed(&self, _: i32) -> f64 {
        self.y()
    }
}

impl TouchEvent<LoginDevice> for Packet {
    fn slot(&self) -> TouchSlot {
        TouchSlot::from(Some(self.code))
    }
}

impl PointerMotionAbsoluteEvent<LoginDevice> for Packet {}
impl TouchDownEvent<LoginDevice> for Packet {}
impl TouchMotionEvent<LoginDevice> for Packet {}
impl TouchUpEvent<LoginDevice> for Packet {}
impl TouchCancelEvent<LoginDevice> for Packet {}
impl TouchFrameEvent<LoginDevice> for Packet {}
