use crate::{Role, State};
use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::{
            ext_session_lock_manager_v1::ExtSessionLockManagerV1,
            ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
            ext_session_lock_v1::{Error, ExtSessionLockV1, Request},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource,
            backend::{ClientId, ObjectId},
            delegate_dispatch, delegate_global_dispatch,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{Physical, SERIAL_COUNTER, Size},
    wayland::session_lock::{
        ExtLockSurfaceUserData, LockSurface, SessionLockHandler, SessionLockManagerGlobalData,
        SessionLockManagerState, SessionLockState, SessionLocker,
    },
};
use std::collections::HashMap;

pub struct Lock {
    manager: SessionLockManagerState,
    pub(crate) owner: Option<ExtSessionLockV1>,
    pending: Option<SessionLocker>,
    surface: Option<LockSurface>,
    extra: HashMap<Output, LockSurface>,
    resources: HashMap<ObjectId, ObjectId>,
    shell_focus: Option<WlSurface>,
}

impl Lock {
    pub fn new(handle: &DisplayHandle) -> Self {
        Self {
            manager: SessionLockManagerState::new::<State, _>(handle, |client| {
                client
                    .get_data::<crate::Client>()
                    .is_some_and(|data| data.role == Role::Locker)
            }),
            owner: None,
            pending: None,
            surface: None,
            extra: HashMap::new(),
            resources: HashMap::new(),
            shell_focus: None,
        }
    }

    pub fn active(&self) -> bool {
        self.owner.is_some()
    }

    pub fn surface(&self) -> Option<WlSurface> {
        self.surface
            .as_ref()
            .filter(|s| s.alive())
            .map(|s| s.wl_surface().clone())
    }

    pub fn resize(&self, size: Size<i32, Physical>) {
        if let Some(surface) = self.surface.as_ref().filter(|s| s.alive()) {
            surface.with_pending_state(|state| {
                state.size = Some((size.w as u32, size.h as u32).into())
            });
            surface.send_configure();
        }
    }

    pub fn resize_extra(&self, output: &Output) {
        if let Some(surface) = self.extra.get(output).filter(|s| s.alive()) {
            let size = crate::outputs::logical_size(output);
            surface.with_pending_state(|state| {
                state.size = Some((size.w as u32, size.h as u32).into())
            });
            surface.send_configure();
        }
    }

    pub fn remove_output(&mut self, output: &Output) {
        self.extra.remove(output);
    }

    pub fn confirmed(&self) -> bool {
        !self.pending() && self.owner.as_ref().is_some_and(Resource::is_alive)
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn presented(&mut self) {
        if let Some(confirmation) = self.pending.take() {
            confirmation.lock();
        }
    }
}

impl State {
    fn clear_lock_input(&mut self) {
        self.cancel_input();
        let keyboard = self.seat.get_keyboard().unwrap();
        keyboard.unset_grab(self);
        keyboard.set_focus(self, None, SERIAL_COUNTER.next_serial());
        self.lock.surface = None;
        self.redraw = true;
    }
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.lock.manager
    }

    fn lock(&mut self, confirmation: SessionLocker) {
        if self.lock.owner.as_ref().is_some_and(Resource::is_alive) {
            return;
        }
        self.redraw |= self.power.wake();
        self.stop_remote();
        self.disconnect_clipboard_client();
        self.clear_clip_history();
        self.clear_clipboard_selection();
        if !self.lock.active() && !self.windows_visible() {
            self.lock.shell_focus = self.seat.get_keyboard().unwrap().current_focus();
        }
        self.lock.extra.clear();
        self.transitions.suspend();
        self.lock.owner = Some(confirmation.ext_session_lock().clone());
        self.lock.pending = Some(confirmation);
        self.sync_widget_activity();
        self.clear_lock_input();
    }

    fn unlock(&mut self) {
        self.clear_lock_input();
        self.lock.extra.clear();
        self.lock.owner = None;
        self.sync_widget_activity();
        self.idle_activity();
        if let Some(surface) = self.lock.shell_focus.take().filter(Resource::is_alive) {
            self.seat.get_keyboard().unwrap().set_focus(
                self,
                Some(surface),
                SERIAL_COUNTER.next_serial(),
            );
            self.wm.changed = true;
        } else {
            let top = self.wm.space().elements().next_back().cloned();
            self.focus(top);
        }
    }

    fn new_surface(&mut self, surface: LockSurface, output: WlOutput) {
        let Some(output) = Output::from_resource(&output) else {
            return;
        };
        if output != self.output {
            self.lock.extra.insert(output.clone(), surface);
            self.lock.resize_extra(&output);
            return;
        }
        self.lock.surface = Some(surface);
        self.lock.resize(self.output.current_mode().unwrap().size);
        self.seat.get_keyboard().unwrap().set_focus(
            self,
            self.lock.surface(),
            SERIAL_COUNTER.next_serial(),
        );
        self.redraw = true;
    }
}

delegate_global_dispatch!(State: [ExtSessionLockManagerV1: SessionLockManagerGlobalData] => SessionLockManagerState);
delegate_dispatch!(State: [ExtSessionLockManagerV1: ()] => SessionLockManagerState);

impl Dispatch<ExtSessionLockV1, SessionLockState> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        lock: &ExtSessionLockV1,
        request: Request,
        data: &SessionLockState,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let owner = state.lock.owner.as_ref() == Some(lock);
        match &request {
            Request::UnlockAndDestroy if !owner || !state.lock.confirmed() => {
                lock.post_error(Error::InvalidUnlock, "Lock not confirmed");
                return;
            }
            Request::GetLockSurface {
                surface, output, ..
            } => {
                if !owner
                    || !Output::from_resource(output).is_some_and(|output| {
                        if output == state.output {
                            state.lock.surface.is_none()
                        } else {
                            state.extra.outputs().any(|(o, _)| o == &output)
                                && !state.lock.extra.contains_key(&output)
                        }
                    })
                {
                    lock.post_error(Error::DuplicateOutput, "Output unavailable");
                    return;
                }

                // Smithay hides the role resource. Track the newly allocated id
                // until destruction, even across output removal or unlock.
                let mut role = None;
                if handle
                    .backend_handle()
                    .with_all_objects_for(client.id(), |id| {
                        if id.interface().name == ExtSessionLockSurfaceV1::interface().name
                            && !state.lock.resources.contains_key(&id)
                        {
                            role = Some(id);
                        }
                    })
                    .is_err()
                {
                    return;
                }
                let Some(role) = role else {
                    lock.post_error(Error::DuplicateOutput, "Lock surface unavailable");
                    return;
                };
                state.lock.resources.insert(role, surface.id());
            }
            _ => {}
        }
        <SessionLockManagerState as Dispatch<_, _, Self>>::request(
            state, client, lock, request, data, handle, init,
        );
    }

    fn destroyed(state: &mut Self, _: ClientId, lock: &ExtSessionLockV1, _: &SessionLockState) {
        if state.lock.owner.as_ref() == Some(lock) {
            state.lock.pending = None;
            state.lock.extra.clear();
            state.clear_lock_input();
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, ExtLockSurfaceUserData> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ExtSessionLockSurfaceV1,
        request: ext_session_lock_surface_v1::Request,
        data: &ExtLockSurfaceUserData,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        <SessionLockManagerState as Dispatch<_, _, Self>>::request(
            state, client, resource, request, data, handle, init,
        );
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &ExtSessionLockSurfaceV1,
        _: &ExtLockSurfaceUserData,
    ) {
        let Some(id) = state.lock.resources.remove(&resource.id()) else {
            return;
        };
        if state
            .lock
            .surface
            .as_ref()
            .is_some_and(|s| s.wl_surface().id() == id)
        {
            state.clear_lock_input();
        } else {
            state.lock.extra.retain(|_, s| s.wl_surface().id() != id);
        }
    }
}
