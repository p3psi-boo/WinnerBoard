use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel;
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::ClientId, protocol::wl_surface::WlSurface,
};
use winnerboard_session::SavedWindow;

use crate::{Role, State};

mod protocol {
    use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
    use smithay::reexports::wayland_server;
    mod __interfaces {
        use smithay::reexports::wayland_protocols::xdg::shell::server::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/xdg-session-management-v1.xml");
    }
    use __interfaces::*;
    wayland_scanner::generate_server_code!("protocols/xdg-session-management-v1.xml");
}

use protocol::{
    xdg_session_manager_v1::{self as manager, XdgSessionManagerV1 as Manager},
    xdg_session_v1::{self as session, XdgSessionV1 as Session},
    xdg_toplevel_session_v1::{self as window, XdgToplevelSessionV1 as Handle},
};

const MAX_SAVED: usize = 32;
const MAX_SESSIONS: usize = 128;
const MAX_WINDOWS: usize = 256;
const MAX_RESOURCES: usize = 512;

#[derive(Default)]
pub(crate) struct Sessions {
    entries: Vec<Entry>,
    resources: usize,
}

struct Entry {
    token: String,
    owner: Option<Session>,
    windows: Vec<Window>,
}

struct Window {
    name: String,
    saved: Option<SavedWindow>,
    binding: Option<Binding>,
}

struct Binding {
    toplevel: XdgToplevel,
    surface: WlSurface,
    handle: Handle,
    pending: bool,
}

impl Entry {
    fn release(&mut self) {
        self.owner = None;
        for window in &mut self.windows {
            window.binding = None;
        }
    }
}

impl Sessions {
    pub(crate) fn new(handle: &DisplayHandle) -> Self {
        handle.create_global::<State, Manager, _>(1, ());
        Self::default()
    }

    pub(crate) fn load(&mut self, records: Vec<(String, String, SavedWindow)>) {
        for (token, name, mut saved) in records.into_iter().take(MAX_SAVED) {
            if token.len() != 32
                || !token
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                || name.len() > 128
                || name.contains('\0')
            {
                continue;
            }
            let entry = match self.entries.iter_mut().find(|e| e.token == token) {
                Some(entry) => entry,
                None => {
                    self.entries.push(Entry {
                        token,
                        owner: None,
                        windows: Vec::new(),
                    });
                    self.entries.last_mut().unwrap()
                }
            };
            if !entry.windows.iter().any(|w| w.name == name) {
                saved.app.clear();
                entry.windows.push(Window {
                    name,
                    saved: Some(saved),
                    binding: None,
                });
            }
        }
    }

    pub(crate) fn snapshot(&self) -> Vec<(String, String, SavedWindow)> {
        self.entries
            .iter()
            .flat_map(|entry| {
                entry
                    .windows
                    .iter()
                    .filter(|w| w.name.len() <= 128)
                    .filter_map(|w| Some((entry.token.clone(), w.name.clone(), w.saved.clone()?)))
            })
            .take(MAX_SAVED)
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries
            .iter()
            .all(|e| e.owner.is_none() || e.windows.is_empty())
    }

    fn mapped(&mut self, surface: &WlSurface) -> Option<&mut Window> {
        self.entries
            .iter_mut()
            .flat_map(|e| &mut e.windows)
            .find(|w| {
                w.binding
                    .as_ref()
                    .is_some_and(|b| &b.surface == surface && b.toplevel.is_alive())
            })
    }

    pub(crate) fn update(&mut self, surface: &WlSurface, mut saved: SavedWindow) {
        if let Some(window) = self.mapped(surface) {
            saved.app.clear();
            window.saved = Some(saved);
        }
    }

    pub(crate) fn initial(&mut self, surface: &WlSurface) -> Option<SavedWindow> {
        let window = self.mapped(surface)?;
        let binding = window.binding.as_mut()?;
        if !std::mem::take(&mut binding.pending) {
            return None;
        }
        let saved = window.saved.clone()?;
        if binding.handle.is_alive() {
            binding.handle.restored();
        }
        Some(saved)
    }

    // Inert objects still consume a Wayland ID until their destructor or disconnect.
    fn reserve(&mut self, client: &Client, dh: &DisplayHandle) -> bool {
        self.resources += 1;
        if self.resources > MAX_RESOURCES {
            exhausted(client, dh);
            return false;
        }
        true
    }
}

fn exhausted(client: &Client, dh: &DisplayHandle) {
    let backend = dh.backend_handle();
    let mut display = None;
    if backend
        .with_all_objects_for(client.id(), |id| {
            if id.protocol_id() == 1 {
                display = Some(id);
            }
        })
        .is_ok()
        && let Some(id) = display
    {
        // wl_display.error.no_memory; wayland-server does not expose wl_display.
        backend.post_error(id, 2, c"session storage unavailable".into());
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn can_view(client: Client, _: &()) -> bool {
        client
            .get_data::<crate::Client>()
            .is_some_and(|c| c.role == Role::Application && c.context.is_none())
    }

    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        id: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(id, ());
        state.sessions.reserve(client, dh);
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let manager::Request::GetSession {
            id,
            reason,
            session_id,
        } = request
        else {
            return;
        };
        let owner = init.init(id, ());
        let sessions = &mut state.sessions;
        if !sessions.reserve(client, dh) {
            return;
        }
        if matches!(reason, WEnum::Unknown(_)) {
            manager.post_error(manager::Error::InvalidReason, "invalid session reason");
            return;
        }
        if session_id
            .as_ref()
            .is_some_and(|s| s.len() > 4096 || s.contains(char::REPLACEMENT_CHARACTER))
        {
            manager.post_error(manager::Error::InvalidSessionId, "invalid session id");
            return;
        }
        if let Some(entry) = sessions
            .entries
            .iter_mut()
            .find(|e| Some(&e.token) == session_id.as_ref())
        {
            if let Some(old) = &entry.owner {
                if old.id().same_client_as(&owner.id()) {
                    manager.post_error(manager::Error::InUse, "session already in use");
                    return;
                }
                old.replaced();
                entry.release();
            }
            owner.restored();
            entry.owner = Some(owner);
        } else {
            let mut bytes = [0; 16];
            if getrandom::fill(&mut bytes).is_err() {
                exhausted(client, dh);
                return;
            }
            let token = format!("{:032x}", u128::from_be_bytes(bytes));
            if sessions.entries.len() == MAX_SESSIONS {
                let Some(i) = sessions.entries.iter().position(|e| e.owner.is_none()) else {
                    exhausted(client, dh);
                    return;
                };
                sessions.entries.remove(i);
            }
            owner.created(token.clone());
            sessions.entries.push(Entry {
                token,
                owner: Some(owner),
                windows: Vec::new(),
            });
        }
        state.wm.changed = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &Manager, _: &()) {
        state.sessions.resources -= 1;
    }
}

fn valid_name(owner: &Session, name: &str) -> bool {
    if name.len() > 4096 || name.contains(char::REPLACEMENT_CHARACTER) {
        owner.post_error(session::Error::InvalidName, "invalid window name");
        return false;
    }
    true
}

impl Dispatch<Session, ()> for State {
    fn request(
        state: &mut Self,
        client: &Client,
        owner: &Session,
        request: session::Request,
        _: &(),
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let sessions = &mut state.sessions;
        let index = sessions
            .entries
            .iter()
            .position(|e| e.owner.as_ref() == Some(owner));
        let restore = matches!(request, session::Request::RestoreToplevel { .. });
        let (id, toplevel, name) = match request {
            session::Request::AddToplevel { id, toplevel, name }
            | session::Request::RestoreToplevel { id, toplevel, name } => (id, toplevel, name),
            session::Request::Remove => {
                if let Some(i) = index {
                    sessions.entries.remove(i);
                    state.wm.changed = true;
                }
                return;
            }
            session::Request::RemoveToplevel { name } => {
                if let Some(i) = index
                    && valid_name(owner, &name)
                {
                    sessions.entries[i].windows.retain(|w| w.name != name);
                    state.wm.changed = true;
                }
                return;
            }
            _ => return,
        };
        let handle = init.init(id, ());
        if !sessions.reserve(client, dh) {
            return;
        }
        let Some(i) = index else { return };
        if !valid_name(owner, &name) {
            return;
        }
        let Some(surface) = state.xdg.get_toplevel(&toplevel) else {
            return;
        };
        if restore && surface.is_initial_configure_sent() {
            owner.post_error(
                session::Error::AlreadyMapped,
                "restore after initial commit",
            );
            return;
        }
        if sessions
            .entries
            .iter()
            .flat_map(|e| &e.windows)
            .any(|w| w.binding.as_ref().is_some_and(|b| b.toplevel == toplevel))
        {
            owner.post_error(
                session::Error::AlreadyAdded,
                "toplevel already in a session",
            );
            return;
        }
        let full = sessions
            .entries
            .iter()
            .map(|e| e.windows.len())
            .sum::<usize>()
            >= MAX_WINDOWS;
        let windows = &mut sessions.entries[i].windows;
        let binding = Binding {
            toplevel,
            surface: surface.wl_surface().clone(),
            handle,
            pending: restore && !state.lock.active() && !state.lock_requested,
        };
        if let Some(window) = windows.iter_mut().find(|w| w.name == name) {
            if !restore
                || window
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.toplevel.is_alive())
            {
                owner.post_error(session::Error::NameInUse, "window name already in use");
                return;
            }
            window.binding = Some(binding);
        } else {
            if full {
                exhausted(client, dh);
                return;
            }
            windows.push(Window {
                name,
                saved: None,
                binding: Some(Binding {
                    pending: false,
                    ..binding
                }),
            });
        }
        state.wm.changed = true;
    }

    fn destroyed(state: &mut Self, _: ClientId, owner: &Session, _: &()) {
        state.sessions.resources -= 1;
        if let Some(entry) = state
            .sessions
            .entries
            .iter_mut()
            .find(|e| e.owner.as_ref() == Some(owner))
        {
            entry.release();
            state.wm.changed = true;
        }
    }
}

impl Dispatch<Handle, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        handle: &Handle,
        request: window::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let window::Request::Rename { name } = request else {
            return;
        };
        for entry in &mut state.sessions.entries {
            let Some(owner) = &entry.owner else { continue };
            let Some(i) = entry
                .windows
                .iter()
                .position(|w| w.binding.as_ref().is_some_and(|b| &b.handle == handle))
            else {
                continue;
            };
            if !valid_name(owner, &name) {
                return;
            }
            if entry.windows.iter().any(|w| w.name == name) {
                owner.post_error(session::Error::NameInUse, "window name already in use");
                return;
            }
            entry.windows[i].name = name;
            state.wm.changed = true;
            return;
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &Handle, _: &()) {
        state.sessions.resources -= 1;
    }
}
