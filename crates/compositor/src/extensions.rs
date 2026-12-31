use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::element::RenderElementStates,
    delegate_fractional_scale, delegate_presentation, delegate_xdg_activation,
    desktop::utils::SurfacePresentationFeedback,
    input::Seat,
    output::Output,
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
        wayland_server::{DisplayHandle, Resource, Weak, protocol::wl_surface::WlSurface},
    },
    utils::{Clock, ClockSource, Monotonic, Serial},
    wayland::{
        compositor::with_states,
        fractional_scale::{
            FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale,
        },
        presentation::{PresentationState, Refresh},
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
        },
    },
};

use crate::{State, wm::Placement};

const CLOCK_ID: u32 = Monotonic::ID as u32;
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Extensions {
    activation: XdgActivationState,
    input: Option<(Serial, Weak<WlSurface>, Instant)>,
    scaled: HashSet<Weak<WlSurface>>,
    pending: HashMap<Weak<WlSurface>, SurfacePresentationFeedback>,
    owners: HashMap<Weak<WlSurface>, Output>,
    submitted: HashMap<Output, Vec<SurfacePresentationFeedback>>,
    #[cfg(feature = "tty")]
    pub(crate) physical_frames: Vec<(Output, RenderElementStates)>,
}

impl Extensions {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        FractionalScaleManagerState::new::<State>(display);
        PresentationState::new::<State>(display, CLOCK_ID);
        Self {
            activation: XdgActivationState::new::<State>(display),
            input: None,
            scaled: HashSet::new(),
            pending: HashMap::new(),
            owners: HashMap::new(),
            submitted: HashMap::new(),
            #[cfg(feature = "tty")]
            physical_frames: Vec::new(),
        }
    }
}

impl State {
    pub(crate) fn activation_input(&mut self, serial: Serial, surface: &WlSurface) {
        self.extensions.input =
            (!self.lock.active()).then(|| (serial, surface.downgrade(), Instant::now()));
    }

    pub(crate) fn surface_commit_extensions(&mut self, surface: &WlSurface) {
        let pending = &mut self.extensions.pending;
        pending.remove(&surface.downgrade());
        if let Some(feedback) = with_states(surface, |states| {
            SurfacePresentationFeedback::from_states(states, Kind::empty())
        }) {
            pending.insert(surface.downgrade(), feedback);
        }
    }

    pub(crate) fn scale_changed(&mut self) {
        let ext = &mut self.extensions;
        ext.owners.clear();
        if ext.scaled.is_empty() && ext.pending.is_empty() {
            return;
        }
        for (output, desk) in self.extra.outputs() {
            if let Some(space) = self.wm.desk_space(desk) {
                for window in space.elements() {
                    window.with_surfaces(|surface, _| {
                        ext.owners.insert(surface.downgrade(), output.clone());
                    });
                }
            }
        }
        if self.lock.active() {
            ext.pending
                .retain(|surface, _| !ext.owners.contains_key(surface));
        }
        ext.scaled.retain(|weak| {
            let Ok(surface) = weak.upgrade() else {
                return false;
            };
            let output = ext.owners.get(weak).unwrap_or(&self.output);
            with_states(&surface, |states| {
                with_fractional_scale(states, |state| {
                    state.set_preferred_scale(output.current_scale().fractional_scale())
                })
            });
            true
        });
    }

    pub(crate) fn presentation_submitted(&mut self, output: &Output, states: &RenderElementStates) {
        if output == &self.output {
            self.metrics.sample_clients(states);
            self.metrics.submitted(
                Instant::now(),
                self.wm.slide.is_animating() || crate::animation::moving(output),
            );
        }
        let ext = &mut self.extensions;
        let submitted = ext.submitted.entry(output.clone()).or_default();
        submitted.clear();
        for (surface, feedback) in ext
            .pending
            .extract_if(|surface, _| ext.owners.get(surface).unwrap_or(&self.output) == output)
        {
            if let Ok(surface) = surface.upgrade()
                && states.element_was_presented(&surface)
            {
                submitted.push(feedback);
            }
        }
        self.release_fifo(output, states);
    }

    pub(crate) fn presentation_shown(
        &mut self,
        output: &Output,
        time: Duration,
        sequence: u64,
        hardware: bool,
    ) {
        let flags = if hardware {
            Kind::Vsync | Kind::HwClock | Kind::HwCompletion
        } else {
            Kind::empty()
        };
        let primary = output == &self.output;
        let refresh = if hardware {
            Refresh::fixed(crate::outputs::frame_interval(output, i32::MAX))
        } else if !primary || self.wm.kind == winnerboard_core::DisplayKind::Virtual {
            Refresh::fixed(crate::outputs::frame_interval(
                output,
                self.refresh_limit(primary),
            ))
        } else {
            Refresh::Unknown
        };
        if primary {
            self.metrics.shown(
                Instant::now(),
                hardware,
                match refresh {
                    Refresh::Fixed(period) if hardware => Some((time, sequence, period)),
                    _ => None,
                },
            );
        }
        for mut feedback in self
            .extensions
            .submitted
            .remove(output)
            .into_iter()
            .flatten()
        {
            feedback.presented(output, CLOCK_ID, time, refresh, sequence, flags);
        }
    }

    pub(crate) fn virtual_frame(
        &mut self,
        output: &Output,
        states: &RenderElementStates,
        damaged: bool,
        time: Duration,
    ) {
        if damaged {
            self.presentation_submitted(output, states);
            self.presentation_shown(output, Clock::<Monotonic>::new().now().into(), 0, false);
        } else {
            self.discard_output(output);
        }
        self.extra_frame(output, states, time);
    }

    pub(crate) fn extra_frame(
        &self,
        output: &Output,
        states: &RenderElementStates,
        time: Duration,
    ) {
        if self.lock.active() {
            return;
        }
        if let Some(space) = self
            .extra
            .outputs()
            .find(|(candidate, _)| *candidate == output)
            .and_then(|(_, desk)| self.wm.desk_space(desk))
        {
            for window in space.elements() {
                window.send_frame(output, time, None, |surface, _| {
                    states
                        .element_was_presented(surface)
                        .then(|| output.clone())
                });
            }
        }
    }

    pub(crate) fn discard_output(&mut self, output: &Output) {
        if output == &self.output {
            self.metrics.discard();
        }
        self.discard_feedback(output);
    }

    pub(crate) fn discard_feedback(&mut self, output: &Output) {
        let ext = &mut self.extensions;
        ext.submitted.remove(output);
        ext.pending
            .retain(|surface, _| ext.owners.get(surface).unwrap_or(&self.output) != output);
    }

    #[cfg(feature = "tty")]
    pub(crate) fn discard_flip(&mut self, output: &Output) {
        if output == &self.output {
            self.metrics.discard();
        }
        self.extensions.submitted.remove(output);
    }

    #[cfg(feature = "tty")]
    pub(crate) fn discard_presentation(&mut self) {
        self.metrics.discard();
        self.extensions.submitted.clear();
        self.extensions.pending.clear();
    }
}

impl FractionalScaleHandler for State {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        self.extensions.scaled.insert(surface.downgrade());
        self.scale_changed();
    }
}

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.extensions.activation
    }

    fn token_created(&mut self, _: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        self.extensions
            .activation
            .retain_tokens(|_, token| token.timestamp.elapsed() < ACTIVATION_TIMEOUT);
        let Some((serial, seat)) = data.serial else {
            return false;
        };
        let keyboard = self.seat.get_keyboard().unwrap();
        let (Some(focus), Some(enter)) = (keyboard.current_focus(), keyboard.last_enter()) else {
            return false;
        };
        if self.lock.active()
            || !seat.is_alive()
            || Seat::from_resource(&seat).as_ref() != Some(&self.seat)
            || focus
                .client()
                .is_none_or(|client| Some(client.id()) != data.client_id)
            || data
                .surface
                .as_ref()
                .is_some_and(|surface| surface != &focus)
            || !self
                .extensions
                .input
                .as_ref()
                .is_some_and(|(event, surface, at)| {
                    *event == serial && *surface == focus && at.elapsed() < ACTIVATION_TIMEOUT
                })
        {
            return false;
        }
        data.user_data.insert_if_missing(|| enter);
        self.extensions.input = None;
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if self.extensions.activation.remove_token(&token)
            && !self.lock.active()
            && data.timestamp.elapsed() < ACTIVATION_TIMEOUT
            && let Some(enter) = data.user_data.get::<Serial>()
            && self.seat.get_keyboard().unwrap().last_enter() == Some(*enter)
            && let Some(window) = self.wm.find(&surface)
        {
            self.focus_window(window.user_data().get::<Placement>().unwrap().id);
        }
    }
}

delegate_xdg_activation!(State);
delegate_fractional_scale!(State);
delegate_presentation!(State);
