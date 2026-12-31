use std::collections::HashMap;

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols_wlr::output_power_management::v1::server::{
            zwlr_output_power_manager_v1::{self as manager, ZwlrOutputPowerManagerV1 as Manager},
            zwlr_output_power_v1::{self as control, Mode, ZwlrOutputPowerV1 as Control},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
        },
    },
};

use crate::State;

struct Screen {
    actual: Mode,
    off_owner: Option<Control>,
    controls: Vec<Control>,
}

pub struct Power {
    screens: HashMap<Output, Screen>,
}

impl Power {
    pub fn new(handle: &DisplayHandle, tty: bool) -> Self {
        if tty {
            handle.create_global::<State, Manager, _>(1, ());
        }
        Self {
            screens: HashMap::new(),
        }
    }

    pub fn wake(&mut self) -> bool {
        let mut changed = false;
        for screen in self.screens.values_mut() {
            changed |= screen.off_owner.take().is_some() || screen.actual == Mode::Off;
        }
        changed
    }

    #[cfg(feature = "tty")]
    pub fn requested(&self, output: &Output) -> bool {
        self.screens
            .get(output)
            .is_none_or(|screen| screen.off_owner.is_none())
    }

    #[cfg(feature = "tty")]
    pub fn applied(&mut self, output: &Output, on: bool) {
        let mode = if on { Mode::On } else { Mode::Off };
        if let Some(screen) = self.screens.get_mut(output)
            && screen.actual != mode
        {
            screen.actual = mode;
            for control in &screen.controls {
                control.mode(mode);
            }
        }
    }

    #[cfg(feature = "tty")]
    pub fn failed(&mut self, output: &Output) {
        if let Some(screen) = self.screens.get_mut(output) {
            screen.off_owner = None;
            for control in screen.controls.drain(..) {
                control.failed();
            }
        }
    }

    #[cfg(feature = "tty")]
    pub fn remove(&mut self, output: &Output) {
        self.failed(output);
        self.screens.remove(output);
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn can_view(client: Client, _: &()) -> bool {
        client
            .get_data::<crate::Client>()
            .is_some_and(|c| c.role == crate::Role::PowerManager)
    }

    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let manager::Request::GetOutputPower { id, output } = request {
            let control = init.init(id, ());
            let Some(output) = Output::from_resource(&output).filter(|output| {
                output == &state.output
                    || state
                        .extra
                        .outputs()
                        .any(|(head, desk)| head == output && state.extra.physical_desk(desk))
            }) else {
                control.failed();
                return;
            };
            let screen = state.power.screens.entry(output).or_insert_with(|| Screen {
                actual: Mode::On,
                off_owner: None,
                controls: Vec::new(),
            });
            control.mode(screen.actual);
            screen.controls.push(control);
        }
    }
}

impl Dispatch<Control, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        control: &Control,
        request: control::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let control::Request::SetMode { mode } = request else {
            return;
        };
        let Some(screen) = state
            .power
            .screens
            .values_mut()
            .find(|s| s.controls.contains(control))
        else {
            return;
        };
        match mode {
            WEnum::Value(Mode::On) => screen.off_owner = None,
            WEnum::Value(Mode::Off) => {
                if state.lock.active()
                    || state.lock_requested
                    || state.locker_running
                    || state.consent.is_some()
                {
                    state.redraw |= state.power.wake();
                    return;
                }
                screen.off_owner = Some(control.clone());
            }
            _ => {
                control.post_error(control::Error::InvalidMode, "invalid output power mode");
                return;
            }
        }
        state.redraw = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, control: &Control, _: &()) {
        for screen in state.power.screens.values_mut() {
            screen.controls.retain(|resource| resource != control);
            if screen.off_owner.as_ref() == Some(control) {
                screen.off_owner = None;
                state.redraw = true;
            }
        }
    }
}
