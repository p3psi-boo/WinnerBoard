use std::collections::HashMap;

use smithay::{
    delegate_foreign_toplevel_list,
    reexports::wayland_server::DisplayHandle,
    wayland::foreign_toplevel_list::{
        ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
    },
};
use winnerboard_core::{Session, WindowId};

use crate::{Client, Role, State};

pub struct Toplevels {
    list: ForeignToplevelListState,
    handles: HashMap<(u32, u32), ForeignToplevelHandle>,
}

impl Toplevels {
    pub fn new(handle: &DisplayHandle) -> Self {
        Self {
            list: ForeignToplevelListState::new_with_filter::<State>(handle, |client| {
                client
                    .get_data::<Client>()
                    .is_some_and(|data| data.role == Role::Shell)
            }),
            handles: HashMap::new(),
        }
    }

    pub fn resolve(&self, handle: &ForeignToplevelHandle) -> Option<WindowId> {
        if handle.is_closed() {
            return None;
        }
        self.handles.iter().find_map(|(&(_, id), current)| {
            std::ptr::eq(current.user_data(), handle.user_data()).then_some(WindowId(id))
        })
    }

    pub(crate) fn title(&self, id: WindowId) -> Option<String> {
        self.handles
            .iter()
            .find(|((_, window), _)| *window == id.0)
            .map(|(_, handle)| handle.title())
    }

    pub fn sync(&mut self, session: &mut Session) {
        let mut previous = std::mem::take(&mut self.handles);
        for window in session
            .workspaces
            .iter_mut()
            .flat_map(|workspace| &mut workspace.windows)
        {
            let key = (session.id.0, window.id.0);
            let app_id = window.app_id.as_deref().unwrap_or_default();
            let handle = if let Some(handle) = previous.remove(&key) {
                if handle.title() != window.title || handle.app_id() != app_id {
                    handle.send_title(&window.title);
                    handle.send_app_id(app_id);
                    handle.send_done();
                }
                handle
            } else {
                self.list.new_toplevel::<State>(&window.title, app_id)
            };
            window.identifier = handle.identifier();
            self.handles.insert(key, handle);
        }
        for handle in previous.values() {
            self.list.remove_toplevel(handle);
        }
    }
}

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.toplevels.list
    }
}

delegate_foreign_toplevel_list!(State);
