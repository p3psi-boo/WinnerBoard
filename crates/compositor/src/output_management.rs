use std::sync::Mutex;

use smithay::{
    output::{Mode, Output},
    reexports::{
        wayland_protocols_wlr::output_management::v1::server::{
            zwlr_output_configuration_head_v1::{
                self as settings, ZwlrOutputConfigurationHeadV1 as Settings,
            },
            zwlr_output_configuration_v1::{self as config, ZwlrOutputConfigurationV1 as Config},
            zwlr_output_head_v1::{self as head, ZwlrOutputHeadV1 as Head},
            zwlr_output_manager_v1::{self as manager, ZwlrOutputManagerV1 as Manager},
            zwlr_output_mode_v1::{self as mode, ZwlrOutputModeV1 as OutputMode},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::{ClientId, ObjectId},
            protocol::wl_output::Transform,
        },
    },
    utils::Transform as Rotation,
};

use crate::{State, display::Backend};
use winnerboard_core::{DisplayConfig, DisplayId};

#[derive(Default)]
pub struct OutputManagement {
    serial: u32,
    bindings: Vec<Binding>,
    outputs: Vec<Snapshot>,
    pending: Vec<(Config, u32, Vec<DisplayConfig>)>,
}

#[derive(PartialEq)]
struct Snapshot {
    output: Output,
    mode: Mode,
    position: (i32, i32),
    scale: u16,
    rotation: u16,
}

struct Binding {
    manager: Manager,
    heads: Vec<Published>,
    retired: Vec<ObjectId>,
}

struct Published {
    output: Output,
    head: Head,
    mode: OutputMode,
}

struct Draft {
    manager: Manager,
    serial: u32,
    heads: Vec<HeadDraft>,
    used: bool,
}

struct HeadDraft {
    head: Head,
    child: Option<ObjectId>,
    unsupported: bool,
    size: Option<[i32; 2]>,
    refresh: Option<i32>,
    position: Option<(i32, i32)>,
    rotation: Option<u16>,
    scale: Option<u16>,
}

impl OutputManagement {
    pub fn new(handle: &DisplayHandle, headless: bool) -> Self {
        if headless {
            handle.create_global::<State, Manager, _>(3, ());
        }
        Self {
            serial: 1,
            ..Self::default()
        }
    }
}

impl Binding {
    fn publish(
        &mut self,
        display: &DisplayHandle,
        old: &[Snapshot],
        outputs: &[Snapshot],
        serial: u32,
    ) -> Option<()> {
        let client = self.manager.client()?;
        let version = self.manager.version();
        self.heads.retain(|published| {
            if outputs.iter().any(|o| o.output == published.output) {
                return true;
            }
            published.mode.finished();
            published.head.finished();
            if version < 3 {
                self.retired
                    .extend([published.mode.id(), published.head.id()]);
            }
            false
        });
        for current in outputs {
            let previous = old.iter().find(|o| o.output == current.output);
            if previous == Some(current) {
                continue;
            }
            let mut retired = None;
            let published =
                if let Some(p) = self.heads.iter_mut().find(|p| p.output == current.output) {
                    if previous?.mode != current.mode {
                        let mode = client
                            .create_resource::<OutputMode, _, State>(display, version, ())
                            .ok()?;
                        retired = Some(std::mem::replace(&mut p.mode, mode));
                    }
                    p
                } else {
                    let head = client
                        .create_resource::<Head, _, State>(display, version, ())
                        .ok()?;
                    let mode = client
                        .create_resource::<OutputMode, _, State>(display, version, ())
                        .ok()?;
                    self.manager.head(&head);
                    head.name(current.output.name());
                    head.description(current.output.description());
                    if version >= 2 {
                        let properties = current.output.physical_properties();
                        head.make(properties.make);
                        head.model(properties.model);
                    }
                    head.enabled(1);
                    self.heads.push(Published {
                        output: current.output.clone(),
                        head,
                        mode,
                    });
                    self.heads.last_mut()?
                };
            if previous.is_none_or(|o| o.mode != current.mode) {
                published.head.mode(&published.mode);
                published
                    .mode
                    .size(current.mode.size.w, current.mode.size.h);
                published.mode.refresh(current.mode.refresh);
                published.mode.preferred();
                published.head.current_mode(&published.mode);
                if let Some(mode) = retired {
                    mode.finished();
                    if version < 3 {
                        self.retired.push(mode.id());
                    }
                }
            }
            if previous.is_none_or(|o| o.position != current.position) {
                published
                    .head
                    .position(current.position.0, current.position.1);
            }
            published.head.transform(match current.rotation {
                90 => Transform::_90,
                180 => Transform::_180,
                270 => Transform::_270,
                _ => Transform::Normal,
            });
            published.head.scale(f64::from(current.scale) / 100.0);
        }
        self.manager.done(serial);
        Some(())
    }
}

impl State {
    fn sync_output_management(&mut self) {
        let management = &mut self.output_management;
        let outputs: Vec<_> = std::iter::once(&self.output)
            .chain(self.extra.outputs().map(|(o, _)| o))
            .map(|output| Snapshot {
                output: output.clone(),
                mode: output.current_mode().unwrap(),
                position: output.current_location().into(),
                scale: (output.current_scale().fractional_scale() * 100.0).round() as u16,
                rotation: match output.current_transform() {
                    Rotation::_90 => 90,
                    Rotation::_180 => 180,
                    Rotation::_270 => 270,
                    _ => 0,
                },
            })
            .collect();
        if outputs == management.outputs {
            return;
        }
        management.serial = management.serial.wrapping_add(1);
        management.bindings.retain_mut(|b| {
            b.publish(
                &self.handle,
                &management.outputs,
                &outputs,
                management.serial,
            )
            .is_some()
        });
        management.outputs = outputs;
    }

    pub fn apply_pending_output(&mut self, backend: &mut Backend) {
        if self.output_management.bindings.is_empty() && self.output_management.pending.is_empty() {
            self.output_management.outputs.clear();
            return;
        }
        self.sync_output_management();
        for (config, serial, changes) in std::mem::take(&mut self.output_management.pending) {
            if !config.is_alive() {
                continue;
            }
            if serial != self.output_management.serial {
                config.cancelled();
            } else if self.configure_displays(Some(backend), &changes).is_err() {
                config.failed();
            } else {
                config.succeeded();
                self.save_settings();
                self.sync_output_management();
            }
        }
    }
}

impl GlobalDispatch<Manager, ()> for State {
    fn can_view(client: Client, _: &()) -> bool {
        client
            .get_data::<crate::Client>()
            .is_some_and(|c| c.role == crate::Role::OutputManager)
    }

    fn bind(
        state: &mut Self,
        display: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        state.sync_output_management();
        let management = &mut state.output_management;
        let mut binding = Binding {
            manager: init.init(resource, ()),
            heads: Vec::new(),
            retired: Vec::new(),
        };
        if binding
            .publish(display, &[], &management.outputs, management.serial)
            .is_some()
        {
            management.bindings.push(binding);
        }
    }
}

impl Dispatch<Manager, ()> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        display: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateConfiguration { id, serial } => {
                // Versions 1 and 2 lack release. A fresh serial acknowledges the preceding
                // finished events; reusing server IDs before then breaks queued clients.
                if serial == state.output_management.serial
                    && let Some(binding) = state
                        .output_management
                        .bindings
                        .iter_mut()
                        .find(|b| b.manager == *manager)
                {
                    for id in binding.retired.drain(..) {
                        let _ = display.backend_handle().destroy_object::<State>(&id);
                    }
                }
                init.init(
                    id,
                    Mutex::new(Draft {
                        serial,
                        manager: manager.clone(),
                        heads: Vec::new(),
                        used: false,
                    }),
                );
            }
            manager::Request::Stop => {
                state
                    .output_management
                    .bindings
                    .retain(|b| b.manager != *manager);
                manager.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, manager: &Manager, _: &()) {
        state
            .output_management
            .bindings
            .retain(|b| b.manager != *manager);
    }
}

impl Dispatch<Config, Mutex<Draft>> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        config: &Config,
        request: config::Request,
        data: &Mutex<Draft>,
        display: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use config::{Error, Request};
        let mut draft = data.lock().unwrap();

        if matches!(request, Request::Destroy) {
            for id in draft.heads.iter().filter_map(|h| h.child.as_ref()) {
                let _ = display.backend_handle().destroy_object::<Self>(id);
            }
            return;
        }
        let test = matches!(request, Request::Test);
        let entry = match request {
            Request::EnableHead { id, head } => {
                Some((head, Some(init.init(id, config.clone()).id())))
            }
            Request::DisableHead { head } => Some((head, None)),
            Request::Apply | Request::Test => None,
            _ => return,
        };
        if draft.used {
            config.post_error(Error::AlreadyUsed, "configuration already submitted");
            return;
        }
        if let Some((head, child)) = entry {
            if draft.heads.iter().any(|h| h.head == head) {
                config.post_error(Error::AlreadyConfiguredHead, "head already configured");
                return;
            }
            draft.heads.push(HeadDraft {
                head,
                child,
                unsupported: false,
                size: None,
                refresh: None,
                position: None,
                rotation: None,
                scale: None,
            });
            return;
        }
        draft.used = true;
        state.sync_output_management();
        let management = &mut state.output_management;
        let Some(binding) = management
            .bindings
            .iter()
            .find(|b| b.manager == draft.manager)
        else {
            config.cancelled();
            return;
        };
        if draft.serial != management.serial {
            config.cancelled();
            return;
        }
        if draft
            .heads
            .iter()
            .any(|h| h.child.is_none() || h.unsupported)
            || draft.heads.len() > binding.heads.len()
        {
            config.failed();
            return;
        }
        let mut changes = Vec::new();
        for published in &binding.heads {
            let Some(h) = draft.heads.iter().find(|h| h.head == published.head) else {
                config.post_error(Error::UnconfiguredHead, "missing output head");
                return;
            };
            let current = management
                .outputs
                .iter()
                .find(|o| o.output == published.output)
                .unwrap();
            let position = h.position.filter(|&p| p != current.position);
            let old = [current.mode.size.w, current.mode.size.h];
            let size = h.size.unwrap_or(old);
            let scale = h.scale.unwrap_or(current.scale);
            let rotation = h.rotation.unwrap_or(current.rotation);
            let mode_changed = size != old || h.refresh.is_some_and(|r| r != current.mode.refresh);
            if position.is_none()
                && !mode_changed
                && (scale, rotation) == (current.scale, current.rotation)
            {
                continue;
            }
            let Some(id) = current
                .output
                .name()
                .strip_prefix("WB-")
                .and_then(|n| n.parse().ok())
            else {
                config.failed();
                return;
            };
            changes.push(DisplayConfig {
                id: DisplayId(id),
                size,
                scale,
                rotation,
                refresh: h.refresh,
                position: position.map(Into::into),
            });
        }
        if !test && !changes.is_empty() {
            management
                .pending
                .push((config.clone(), draft.serial, changes));
        } else if !changes.is_empty() && state.configure_displays(None, &changes).is_err() {
            config.failed();
        } else {
            config.succeeded();
        }
    }
}

impl Dispatch<Settings, Config> for State {
    fn request(
        state: &mut Self,
        _: &Client,
        child: &Settings,
        request: settings::Request,
        config: &Config,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use settings::{Error, Request};
        let mut draft = config.data::<Mutex<Draft>>().unwrap().lock().unwrap();
        if draft.used {
            config.post_error(
                config::Error::AlreadyUsed,
                "configuration already submitted",
            );
            return;
        }

        let Some(h) = draft
            .heads
            .iter_mut()
            .find(|h| h.child.as_ref() == Some(&child.id()))
        else {
            return;
        };
        let repeated = match request {
            Request::SetMode { mode } => {
                let Some(p) = state
                    .output_management
                    .bindings
                    .iter()
                    .flat_map(|b| &b.heads)
                    .find(|p| p.head == h.head && p.mode == mode)
                else {
                    h.unsupported = true;
                    return;
                };
                let size = p.output.current_mode().unwrap().size;
                h.size.replace([size.w, size.h]).is_some()
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                h.refresh = (refresh != 0).then_some(refresh);
                h.size.replace([width, height]).is_some()
            }
            Request::SetPosition { x, y } => h.position.replace((x, y)).is_some(),
            Request::SetTransform { transform } => {
                let rotation = match transform {
                    WEnum::Value(Transform::Normal) => 0,
                    WEnum::Value(Transform::_90) => 90,
                    WEnum::Value(Transform::_180) => 180,
                    WEnum::Value(Transform::_270) => 270,
                    _ => {
                        h.unsupported = true;
                        return;
                    }
                };
                h.rotation.replace(rotation).is_some()
            }
            Request::SetScale { scale } => {
                h.unsupported |= !(1.0..=3.0).contains(&scale) || (scale * 4.0).fract() != 0.0;
                h.scale.replace((scale * 100.0) as u16).is_some()
            }
            _ => {
                h.unsupported = true;
                false
            }
        };
        if repeated {
            child.post_error(Error::AlreadySet, "property already set");
        }
    }
}

impl Dispatch<Head, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Head,
        _: head::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<OutputMode, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &OutputMode,
        _: mode::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
