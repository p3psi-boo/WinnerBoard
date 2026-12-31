use std::{collections::HashSet, os::unix::net::UnixDatagram, path::PathBuf};

use smithay::{
    backend::input::*,
    utils::{Physical, Point, Rectangle, Transform},
};
use winnerboard_core::RemoteInput;

use crate::State;

pub(crate) struct Input {
    pub(crate) socket: UnixDatagram,
    device: LoginDevice,
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
    positioned: bool,
    touches: HashSet<u32>,
    pending_frame: bool,
}

impl Input {
    pub(crate) fn new(grants: &str, socket: UnixDatagram) -> Self {
        let granted = |source| grants.split(',').any(|grant| grant == source);
        Self {
            socket,
            device: LoginDevice {
                keyboard: granted("keyboard"),
                pointer: granted("pointer"),
                touch: granted("touch"),
            },
            keys: HashSet::new(),
            buttons: HashSet::new(),
            positioned: false,
            touches: HashSet::new(),
            pending_frame: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.keys.clear();
        self.buttons.clear();
        self.positioned = false;
        self.touches.clear();
        self.pending_frame = false;
    }

    pub(crate) fn dispatch(&mut self, state: &mut State, event: RemoteInput, time: u32) {
        if state.lock.active() || state.lock_requested || state.consent.is_some() {
            return;
        }

        let position = |x: u32, y: u32| {
            let transform = state.output.current_transform();
            let size = transform
                .transform_size(state.output.current_mode()?.size)
                .to_f64();
            let point = (f64::from(x), f64::from(y)).into();
            if !Rectangle::from_size(size).contains(point) {
                return None;
            }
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
            code: 0,
            pressed: false,
            count: 0,
            position: Point::default(),
            scroll: (0, 0),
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
                event_data.scroll = (x, y);
                InputEvent::PointerAxis { event: event_data }
            }
            RemoteInput::Touch { id, x, y, down } if self.device.touch && id <= i32::MAX as u32 => {
                let Some(point) = position(x, y) else { return };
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
                self.pending_frame = false;
                for id in self.touches.drain() {
                    state.input_event::<LoginDevice>(
                        InputEvent::TouchCancel {
                            event: Packet {
                                code: id,
                                ..event_data
                            },
                        },
                        None,
                    );
                }
                return;
            }
            _ => return,
        };
        state.input_event::<LoginDevice>(input, None);
    }
}

fn transition(held: &mut HashSet<u32>, code: u32, pressed: bool) -> bool {
    if pressed {
        held.insert(code)
    } else {
        held.remove(&code)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LoginDevice {
    keyboard: bool,
    pointer: bool,
    touch: bool,
}

impl Device for LoginDevice {
    fn id(&self) -> String {
        "rdp-session".into()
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

struct Packet {
    device: LoginDevice,
    time: u32,
    code: u32,
    pressed: bool,
    count: u32,
    position: Point<f64, Physical>,
    scroll: (i32, i32),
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
        AxisSource::Wheel
    }
    fn relative_direction(&self, _: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
    fn amount(&self, _: Axis) -> Option<f64> {
        None
    }
    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        let value = match axis {
            Axis::Horizontal => self.scroll.0,
            Axis::Vertical => self.scroll.1,
        };
        (value != 0).then_some(f64::from(value))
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
