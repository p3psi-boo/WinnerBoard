use smithay::{
    output::Output,
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_group_handle_v1::{self as group, ExtWorkspaceGroupHandleV1 as Group},
            ext_workspace_handle_v1::{self as workspace, ExtWorkspaceHandleV1 as Workspace},
            ext_workspace_manager_v1::{self as manager, ExtWorkspaceManagerV1 as Manager},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId, protocol::wl_output::WlOutput,
        },
    },
};
use winnerboard_core::{Action, WorkspaceId};

use crate::{State, outputs::Extra};

pub struct Workspaces(Vec<Binding>);

struct Binding {
    manager: Manager,
    groups: Vec<OutputGroup>,
    handles: Vec<Desk>,
    pending: Option<WorkspaceId>,
}

// Keep destroyed resources as empty slots until the underlying object disappears.
struct OutputGroup {
    output: Output,
    handle: Option<Group>,
    announced: Vec<WlOutput>,
}

struct Desk {
    id: WorkspaceId,
    handle: Option<Workspace>,
    output: Output,
    name: String,
    coords: [u32; 2],
    active: bool,
}

impl Workspaces {
    pub fn new(handle: &DisplayHandle) -> Self {
        handle.create_global::<State, Manager, _>(1, ());
        Self(Vec::new())
    }

    pub fn sync(
        &mut self,
        display: &DisplayHandle,
        desks: &[(WorkspaceId, String)],
        primary: &Output,
        active: WorkspaceId,
        (extra, vertical, grid): (&Extra, bool, u8),
    ) {
        if self.0.is_empty() {
            return;
        }
        let extras: Vec<_> = extra.outputs().collect();
        let output_for = |id| {
            extras
                .iter()
                .find(|(_, key)| *key == id)
                .map_or(primary, |(output, _)| *output)
        };
        for binding in &mut self.0 {
            let Some(client) = binding.manager.client() else {
                continue;
            };
            let mut changed = false;
            binding.handles.retain(|desk| {
                let keep = desks.iter().any(|(id, _)| *id == desk.id);
                if !keep && binding.pending == Some(desk.id) {
                    binding.pending = None;
                }
                if let Some(handle) = &desk.handle {
                    if (!keep || desk.output != *output_for(desk.id))
                        && let Some(group) = binding
                            .groups
                            .iter()
                            .find(|g| g.output == desk.output)
                            .and_then(|g| g.handle.as_ref())
                    {
                        group.workspace_leave(handle);
                        changed = true;
                    }
                    if !keep {
                        handle.removed();
                        changed = true;
                    }
                }
                keep
            });
            binding.groups.retain(|group| {
                if group.output == *primary || extras.iter().any(|(o, _)| **o == group.output) {
                    return true;
                }
                if let Some(handle) = &group.handle {
                    for output in &group.announced {
                        if output.is_alive() {
                            handle.output_leave(output);
                        }
                    }
                    handle.removed();
                    changed = true;
                }
                false
            });
            for output in std::iter::once(primary).chain(extras.iter().map(|(o, _)| *o)) {
                let group = match binding.groups.iter_mut().find(|g| g.output == *output) {
                    Some(group) => group,
                    None => {
                        let Ok(handle) = client.create_resource::<Group, _, State>(display, 1, ())
                        else {
                            continue;
                        };
                        binding.manager.workspace_group(&handle);
                        handle.capabilities(group::GroupCapabilities::empty());
                        changed = true;
                        binding.groups.push(OutputGroup {
                            output: output.clone(),
                            handle: Some(handle),
                            announced: Vec::new(),
                        });
                        binding.groups.last_mut().unwrap()
                    }
                };
                let Some(handle) = &group.handle else {
                    continue;
                };
                group.announced.retain(Resource::is_alive);
                for wl_output in output.client_outputs(&client) {
                    if !group.announced.contains(&wl_output) {
                        handle.output_enter(&wl_output);
                        group.announced.push(wl_output);
                        changed = true;
                    }
                }
            }
            let mut index = 0u32;
            for (id, name) in desks {
                let output = output_for(*id);
                let coords = if output != primary {
                    [0, 0]
                } else {
                    let coords = match u32::from(grid) {
                        0 if vertical => [0, index],
                        0 => [index, 0],
                        width => [index % width, index / width],
                    };
                    index += 1;
                    coords
                };
                let is_active = output != primary || *id == active;
                let existing = binding.handles.iter_mut().find(|d| d.id == *id);
                let new = existing.is_none();
                let desk = match existing {
                    Some(desk) => desk,
                    None => {
                        let Ok(handle) =
                            client.create_resource::<Workspace, _, State>(display, 1, *id)
                        else {
                            continue;
                        };
                        binding.manager.workspace(&handle);
                        handle.id(id.0.to_string());
                        handle.capabilities(workspace::WorkspaceCapabilities::Activate);
                        binding.handles.push(Desk {
                            id: *id,
                            handle: Some(handle),
                            output: output.clone(),
                            name: name.clone(),
                            coords,
                            active: is_active,
                        });
                        binding.handles.last_mut().unwrap()
                    }
                };
                let Some(handle) = &desk.handle else { continue };
                if new || desk.name != *name {
                    handle.name(name.clone());
                    desk.name.clone_from(name);
                    changed = true;
                }
                if new || desk.coords != coords {
                    handle.coordinates(coords.into_iter().flat_map(u32::to_ne_bytes).collect());
                    desk.coords = coords;
                    changed = true;
                }
                if new || desk.active != is_active {
                    handle.state(if is_active {
                        workspace::State::Active
                    } else {
                        workspace::State::empty()
                    });
                    desk.active = is_active;
                    changed = true;
                }
                if new || desk.output != *output {
                    if let Some(group) = binding
                        .groups
                        .iter()
                        .find(|g| g.output == *output)
                        .and_then(|g| g.handle.as_ref())
                    {
                        group.workspace_enter(handle);
                        changed = true;
                    }
                    desk.output = output.clone();
                }
            }
            if changed {
                binding.manager.done();
            }
        }
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn can_view(client: Client, _: &()) -> bool {
        client
            .get_data::<crate::Client>()
            .is_some_and(|data| data.role == crate::Role::Workspace)
    }

    fn bind(
        state: &mut Self,
        display: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let manager = init.init(resource, ());
        state.workspaces.0.push(Binding {
            manager,
            groups: Vec::new(),
            handles: Vec::new(),
            pending: None,
        });
        state.workspaces.sync(
            display,
            &state.wm.desks,
            &state.output,
            state.wm.active_id(),
            (
                &state.extra,
                state.desktop.settings.vertical,
                state.desktop.settings.grid,
            ),
        );
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::Commit => {
                if let Some(id) = state
                    .workspaces
                    .0
                    .iter_mut()
                    .find(|b| b.manager == *manager)
                    .and_then(|b| b.pending.take())
                {
                    state.command(Action::ActivateWorkspace(id));
                }
            }
            manager::Request::Stop => {
                state.workspaces.0.retain(|b| b.manager != *manager);
                manager.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, manager: &Manager, _: &()) {
        state.workspaces.0.retain(|b| b.manager != *manager);
    }
}

impl Dispatch<Workspace, WorkspaceId> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        handle: &Workspace,
        request: workspace::Request,
        id: &WorkspaceId,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        for binding in &mut state.workspaces.0 {
            if let Some(desk) = binding
                .handles
                .iter_mut()
                .find(|d| d.handle.as_ref() == Some(handle))
            {
                match request {
                    workspace::Request::Activate => binding.pending = Some(*id),
                    workspace::Request::Destroy => {
                        desk.handle = None;
                        if binding.pending == Some(*id) {
                            binding.pending = None;
                        }
                    }
                    _ => {}
                }
                break;
            }
        }
    }
}

impl Dispatch<Group, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        handle: &Group,
        request: group::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let group::Request::Destroy = request
            && let Some(group) = state
                .workspaces
                .0
                .iter_mut()
                .flat_map(|b| &mut b.groups)
                .find(|g| g.handle.as_ref() == Some(handle))
        {
            group.handle = None;
            group.announced.clear();
        }
    }
}
