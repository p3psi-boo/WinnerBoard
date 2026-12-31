use crate::State;
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    delegate_idle_inhibit, delegate_idle_notify,
    desktop::{WindowSurfaceType, layer_map_for_output},
    reexports::{
        calloop::EventLoop,
        wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    },
    utils::Rectangle,
    wayland::{
        compositor::get_parent,
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
    },
};
use std::time::{Duration, Instant};

pub struct Idle {
    notifier: IdleNotifierState<State>,
    inhibitors: Vec<WlSurface>,
    pub(crate) last_activity: Instant,
    inhibited: bool,
}

impl Idle {
    pub fn new(handle: &DisplayHandle, events: &EventLoop<'static, State>) -> Self {
        IdleInhibitManagerState::new::<State>(handle);
        Self {
            notifier: IdleNotifierState::new(handle, events.handle()),
            inhibitors: Vec::new(),
            last_activity: Instant::now(),
            inhibited: false,
        }
    }
}

impl State {
    pub fn idle_activity(&mut self) {
        self.redraw |= self.power.wake();
        self.idle.last_activity = Instant::now();
        self.idle.notifier.notify_activity(&self.seat);
    }

    pub fn idle_deadline(&self) -> Option<Instant> {
        let minutes = self.desktop.settings.auto_lock_minutes;
        (minutes != 0
            && self.locker.is_some()
            && !self.locker_running
            && !self.lock_requested
            && !self.lock.active()
            && !self.idle.inhibited)
            .then(|| self.idle.last_activity + Duration::from_secs(u64::from(minutes) * 60))
    }

    pub fn check_idle(&mut self) {
        self.idle.inhibitors.retain(Resource::is_alive);
        let inhibited = self
            .idle
            .inhibitors
            .iter()
            .any(|surface| self.inhibitor_visible(surface));
        if inhibited != self.idle.inhibited {
            self.idle.inhibited = inhibited;
            self.idle.notifier.set_is_inhibited(inhibited);
            if !inhibited {
                self.idle.last_activity = Instant::now();
            }
        }
        let now = Instant::now();
        if self.idle_deadline().is_some_and(|deadline| now >= deadline) {
            self.lock_requested = true;
            // A failed locker launch must not immediately schedule another attempt.
            self.idle.last_activity = now;
        }
    }

    fn inhibitor_visible(&self, surface: &WlSurface) -> bool {
        let mut root = surface.clone();
        loop {
            if with_renderer_surface_state(&root, |state| state.surface_size())
                .flatten()
                .is_none()
            {
                return false;
            }
            let Some(parent) = get_parent(&root) else {
                break;
            };
            root = parent;
        }
        if self.lock.active() {
            return self.lock.surface().as_ref() == Some(&root);
        }
        if layer_map_for_output(&self.output)
            .layer_for_surface(surface, WindowSurfaceType::ALL)
            .is_some()
        {
            return true;
        }
        if !self.windows_visible() && self.panel_clip.is_none() {
            return false;
        }
        let space = self.wm.space();
        let full = self.wm.front_fullscreen();
        let size = if full && self.windows_visible() {
            self.usable_area().size
        } else {
            self.wm.work_area()
        };
        for window in space.elements().rev() {
            let mut found = false;
            window.with_surfaces(|candidate, _| found |= candidate == surface);
            if found {
                let mut bounds = window.bbox_with_popups();
                bounds.loc += space.element_geometry(window).unwrap().loc - window.geometry().loc;
                return bounds
                    .intersection(Rectangle::from_size(size))
                    .is_some_and(|visible| {
                        self.panel_clip
                            .as_ref()
                            .is_none_or(|clip| clip.iter().any(|rect| rect.overlaps(visible)))
                    });
            }
            if full {
                break;
            }
        }
        false
    }
}

impl IdleNotifierHandler for State {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle.notifier
    }
}

impl IdleInhibitHandler for State {
    fn inhibit(&mut self, surface: WlSurface) {
        self.idle.inhibitors.push(surface);
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Some(index) = self.idle.inhibitors.iter().position(|s| s == &surface) {
            self.idle.inhibitors.swap_remove(index);
        }
    }
}

delegate_idle_notify!(State);
delegate_idle_inhibit!(State);
