use std::{
    collections::{BTreeSet, VecDeque},
    env, io,
    os::{fd::OwnedFd, unix::net::UnixDatagram},
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use smithay::{
    desktop::layer_map_for_output,
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        rustix::process::{Pid, PidfdFlags, pidfd_open},
        wayland_server::{Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Physical, Rectangle, SERIAL_COUNTER, Size},
};
use winnerboard_core::{
    Action, App, AppPage, DeviceMode, MAX_APP_ICONS, MAX_SNAPSHOT_SIZE, Page, ServiceAccess,
    Session,
    components::{
        Accent, Component, ComponentInput, Theme, WidgetEffect, WidgetLocation, WidgetPress,
    },
};
use winnerboard_session::{Event, Recovery, Request, persistence};

use crate::{Result, State};

const APPS_PER_PAGE: usize = 48;

pub(crate) struct Service {
    pending: Arc<Mutex<VecDeque<Request>>>,
    wake: mpsc::SyncSender<()>,
}

impl Service {
    pub(crate) fn try_send(&self, request: Request) -> io::Result<()> {
        let mut pending = self.pending.lock().unwrap();
        // Revocation and component policy changes must precede queued actions.
        match request {
            Request::Revoke(access) => {
                pending.retain(|r| !matches!(r, Request::Revoke(a) if *a == access));
                pending.push_front(request);
            }
            Request::RunWidgets(run) => {
                let mut paused = false;
                pending.retain(|r| {
                    paused |= matches!(r, Request::RunWidgets(false));
                    !matches!(r, Request::RunWidgets(_))
                        && (run || !matches!(r, Request::PressWidget(_)))
                });
                let at = pending
                    .iter()
                    .take_while(|r| {
                        matches!(r, Request::Revoke(_) | Request::DisabledComponents(_))
                    })
                    .count();
                pending.insert(at, request);
                if run && paused {
                    pending.insert(at, Request::RunWidgets(false));
                }
            }
            Request::DisabledComponents(ref ids) => {
                // Keep one stop barrier and the latest policy, even under backpressure.
                let mut retired = BTreeSet::new();
                pending.retain(|r| match r {
                    Request::DisabledComponents(old) => {
                        retired.extend(old.difference(ids).cloned());
                        false
                    }
                    Request::PressWidget(p) => !ids.contains(&p.id),
                    _ => true,
                });
                if !retired.is_empty() {
                    retired.extend(ids.iter().cloned());
                }
                pending.push_front(request);
                if !retired.is_empty() {
                    pending.push_front(Request::DisabledComponents(retired));
                }
            }
            _ if pending.len() >= 32 => return Err(io::ErrorKind::WouldBlock.into()),
            _ => pending.push_back(request),
        }
        drop(pending);
        match self.wake.try_send(()) {
            Ok(()) | Err(mpsc::TrySendError::Full(())) => Ok(()),
            Err(mpsc::TrySendError::Disconnected(())) => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ServiceStart {
    FirstRun,
    Login,
    Reconnect,
}

fn shell_app(app: &App) -> App {
    App {
        id: app.id.clone(),
        name: app.name.clone(),
        icon: app.icon.clone(),
        keywords: String::new(),
        startup_class: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Appearance {
    pub accent: Option<[u8; 3]>,
    pub dark: bool,
    pub large_text: bool,
    pub contrast: bool,
    pub font: &'static str,
    pub radius: Option<u8>,
}

pub(crate) struct Annotation {
    select: bool,
    workspace: winnerboard_core::WorkspaceId,
    deadline: Instant,
    id: u32,
    ready: bool,
}

impl State {
    pub(crate) fn annotation_ready(&mut self, id: u32) {
        if !self.lock.active()
            && !self.recovery_requested
            && self.consent.is_none()
            && let Some(request) = &mut self.annotation
            && request.id == id
            && !request.ready
        {
            request.ready = true;
            self.redraw = true;
        }
    }

    pub fn wants_annotation(&self) -> bool {
        self.annotation.as_ref().is_some_and(|request| {
            self.desktop.can_annotate
                && !self.lock.active()
                && !self.lock_requested
                && !self.locker_running
                && matches!(self.desktop.page, Page::Desktop | Page::Home)
                && self.wm.active_id() == request.workspace
                && Instant::now() < request.deadline
                && request.ready
        })
    }

    pub fn deliver_annotation(&mut self, frame: Option<(Size<i32, Physical>, Vec<u8>)>) {
        let Some(request) = self.annotation.take() else {
            return;
        };
        let start = || -> io::Result<()> {
            use std::io::Write;
            let (size, pixels) = frame.ok_or(io::ErrorKind::InvalidData)?;
            let mut command = Command::new(env::current_exe()?.with_file_name("winnerboard-ink"));
            self.graphics.options.configure(&mut command);
            command
                .arg("--annotate")
                .arg(size.w.to_string())
                .arg(size.h.to_string())
                .env("WAYLAND_DISPLAY", &self.socket_name)
                .env_remove("WAYLAND_SOCKET")
                .stdin(Stdio::piped());
            if request.select {
                command.arg("--select");
            }
            if self.desktop.settings.pen_only {
                command.arg("--pen-only");
            }
            let mut child = command.spawn()?;
            thread::spawn(move || {
                if let Some(mut stdin) = child.stdin.take()
                    && let Err(error) = stdin.write_all(&pixels)
                {
                    eprintln!("Sending Ink capture: {error}");
                }
                drop(pixels);
                let _ = child.wait();
            });
            Ok(())
        };
        if let Err(error) = start() {
            eprintln!("Starting annotation: {error}");
            self.desktop.message = Some("Could not capture display".into());
            self.wm.changed = true;
        }
    }

    pub(crate) fn supported_components(&self) -> impl Iterator<Item = &Component> {
        self.desktop.components.iter().filter(move |component| {
            self.desktop.settings.use_components
                && !self
                    .desktop
                    .settings
                    .disabled_components
                    .contains(&component.id)
                && component.inputs.iter().any(|kind| match kind {
                    ComponentInput::Pointer => self.seat.get_pointer().is_some(),
                    ComponentInput::Keyboard => self.seat.get_keyboard().is_some(),
                    ComponentInput::Touch => self.seat.get_touch().is_some(),
                    #[cfg(feature = "tty")]
                    ComponentInput::Pen => self.tablet.pen_devices > 0,
                    #[cfg(not(feature = "tty"))]
                    ComponentInput::Pen => false,
                })
        })
    }

    fn components(&self, width: i32) -> impl Iterator<Item = &Component> {
        self.supported_components()
            .filter(move |component| component.widths().contains(&width))
    }

    pub fn apply_layout_policy(&mut self) {
        let size = self.usable_area().size;
        let compact = match self.desktop.settings.device_mode {
            DeviceMode::Auto if self.desktop.tablet_mode && size.w < 960 => Some(true),
            DeviceMode::Auto | DeviceMode::Paper => None,
            DeviceMode::Compact => Some(true),
            DeviceMode::Desktop => Some(false),
        };
        self.desktop.can_pin_hub =
            compact != Some(true) && size.w >= 960 && size.h >= 480 && size.w >= size.h;
        let previous = self.desktop.hub_width;
        self.desktop.hub_width = if self.desktop.settings.pin_hub
            && self.desktop.can_pin_hub
            && self.shell_surface().is_some()
        {
            (size.w.max(1024) * 360 + 1023) / 1024
        } else {
            0
        };
        self.apply_policy(compact, self.desktop.hub_width);
        if previous != self.desktop.hub_width {
            self.redraw = true;
            if self.desktop.page == Page::Desktop {
                if previous == 0 && self.desktop.can_search_files {
                    self.request(Request::SearchDocuments(String::new()));
                } else if self.desktop.hub_width == 0 {
                    self.desktop.documents.clear();
                }
            }
        }
    }

    pub(crate) fn theme(&self, width: i32) -> Option<&Theme> {
        self.components(width).find_map(Component::theme)
    }

    pub fn reduce_motion(&self) -> bool {
        self.reduce_motion_at(self.usable_area().size.w)
    }

    pub(crate) fn reduce_motion_at(&self, width: i32) -> bool {
        self.desktop.settings.reduce_motion
            || self.desktop.constrained
            || self.desktop.system.power_saver == Some(true)
            || self.desktop.settings.device_mode == DeviceMode::Paper
            || self
                .components(width)
                .filter_map(Component::theme)
                .any(|t| t.reduce_motion)
    }

    pub(crate) fn appearance(&self, width: i32) -> Appearance {
        let settings = &self.desktop.settings;
        let paper = settings.device_mode == DeviceMode::Paper;
        let theme = self.theme(width);
        Appearance {
            accent: theme.and_then(|t| match t.accent {
                Accent::Rgb(rgb) => Some(rgb),
                Accent::Amber => Some([217, 119, 6]),
                Accent::Indigo => Some([79, 70, 229]),
                Accent::Teal => None,
            }),
            dark: !paper && theme.map_or(settings.dark, |t| t.dark),
            large_text: settings.large_text || theme.is_some_and(|t| t.large_text),
            contrast: paper
                || settings.high_contrast
                || self
                    .components(width)
                    .filter_map(Component::theme)
                    .any(|t| t.high_contrast),
            font: theme.map_or("Sans", |t| t.font_family.name()),
            radius: theme.and_then(|t| t.corner_radius),
        }
    }

    pub fn shell_desktop(&self, session: &Session) -> winnerboard_core::Desktop {
        let mut desktop = self.desktop.clone();
        if desktop.app_page.is_some() {
            for id in session
                .workspaces
                .iter()
                .flat_map(|workspace| &workspace.windows)
                .filter_map(|window| window.desktop_id.as_deref())
            {
                if desktop.apps.len() >= MAX_APP_ICONS {
                    break;
                }
                if !desktop.apps.iter().any(|app| app.id == id)
                    && let Some(app) = self.catalog.iter().find(|app| app.id == id)
                    && app.icon.is_some()
                {
                    desktop.apps.push(shell_app(app));
                }
            }
        }
        if self.home || self.wm.front_fullscreen() {
            desktop.hub_width = 0;
        }
        desktop.annotation_request = self
            .annotation
            .as_ref()
            .filter(|request| !request.ready && Instant::now() < request.deadline)
            .map(|request| request.id);
        let width = self.usable_area().size.w;
        desktop.components = self.components(width).cloned().collect();
        let settings = &mut desktop.settings;
        let appearance = self.appearance(width);
        settings.high_contrast = appearance.contrast;
        settings.dark = appearance.dark;
        settings.large_text = appearance.large_text;
        settings.reduce_motion = self.reduce_motion();
        desktop
    }

    pub(crate) fn restore_desktop(&mut self) -> ServiceStart {
        let mut start = ServiceStart::FirstRun;
        match persistence::load_config() {
            Ok(Some(config)) => {
                self.desktop.settings = config.settings;
                self.wm.restore_desks(config.desks, config.layouts);
                self.extra.saved = config.outputs;
                self.pointer_profiles = config.pointer_profiles;
                #[cfg(feature = "tty")]
                self.apply_input_settings();
                self.activate_workspace(config.workspace);
                start = ServiceStart::Login;
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("Reading desktop configuration: {error}");
                self.desktop.message = Some("Could not load desktop configuration".into());
            }
        }
        match persistence::UserData::load() {
            Ok(data) => {
                self.desktop.settings.note = data.note;
                self.desktop.settings.tasks = data.tasks;
            }
            Err(error) => {
                eprintln!("Reading notes and tasks: {error}");
                self.desktop.message = Some("Could not load notes and tasks".into());
            }
        }
        if self.desktop.settings.restore_session {
            match persistence::load_recovery(&self.wm.desks) {
                Ok(saved) => {
                    self.wm.restore_columns(saved.columns);
                    self.sessions.load(saved.sessions);
                    if self.desktop.can_launch {
                        self.restore_windows = saved.windows;
                    }
                }
                Err(error) => eprintln!("Reading session: {error}"),
            }
        }
        start
    }

    pub(crate) fn start_services(
        &mut self,
        events: &EventLoop<State>,
        start: ServiceStart,
    ) -> Result<()> {
        let (channel, peer) = UnixDatagram::pair()?;
        channel.set_nonblocking(true)?;
        let mut command = Command::new("dbus-run-session");
        self.graphics.options.configure(&mut command);
        if let Some(config) = option_env!("WINNERBOARD_DBUS_CONFIG") {
            command.arg(format!("--config-file={config}"));
        }
        command
            .arg("--")
            .arg(env::current_exe()?.with_file_name("winnerboard-services"));
        if self.desktop.can_launch {
            command.arg("--allow-launch");
        }
        if self.desktop.can_network {
            command.arg("--allow-network");
        }
        if let Some(path) = &self.contacts {
            command.arg("--contacts").arg(path);
        }
        if self.desktop.can_control_system {
            command.arg("--allow-system");
        }
        if self.desktop.can_search_files {
            command.arg("--allow-documents");
        }
        if let Some(path) = &self.hub_config {
            command.arg("--hub-config").arg(path);
        }
        if let Some(path) = &self.component_dir {
            command.arg("--components").arg(path);
        }
        if let Some(x11) = &self.x11 {
            command
                .env("DISPLAY", x11.display())
                .env("XAUTHORITY", x11.authority());
        } else {
            command.env_remove("DISPLAY").env_remove("XAUTHORITY");
        }
        let mut child = command
            .env("WAYLAND_DISPLAY", &self.socket_name)
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "WinnerBoard")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(OwnedFd::from(peer)))
            .spawn()?;
        let mut stream = child.stdin.take().unwrap();
        let (wake, receive) = mpsc::sync_channel(1);
        let pending = Arc::<Mutex<VecDeque<Request>>>::default();
        let requests = pending.clone();
        thread::Builder::new()
            .name("desktop-requests".into())
            .spawn(move || {
                for () in receive {
                    loop {
                        let Some(request) = requests.lock().unwrap().pop_front() else {
                            break;
                        };
                        if let Err(error) = serde_json::to_writer(&mut stream, &request) {
                            eprintln!("Desktop service channel: {error}");
                            return;
                        }
                    }
                }
            })?;
        let mut bytes = vec![0u8; MAX_SNAPSHOT_SIZE + 1];
        let mut catalog = Vec::new();
        let source = events.handle().insert_source(
            Generic::new(channel, Interest::READ, Mode::Level),
            move |_, socket, state| {
                match socket.recv(&mut bytes) {
                    Ok(len) if len < bytes.len() => {
                        if let Ok(event) = serde_json::from_slice::<Event>(&bytes[..len]) {
                            state.service_event(event, start, &mut catalog);
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        eprintln!("Desktop service: {error}");
                        return Ok(PostAction::Remove);
                    }
                }
                Ok(PostAction::Continue)
            },
        )?;
        let handle = events.handle().downgrade();
        events.handle().insert_source(
            Generic::new(
                pidfd_open(Pid::from_child(&child), PidfdFlags::empty())?,
                Interest::READ,
                Mode::Level,
            ),
            move |_, _, state| {
                eprintln!("Desktop service exited: {}", child.wait()?);
                if let Some(handle) = handle.upgrade() {
                    handle.remove(source);
                }
                state.service = None;
                state.desktop.apps.clear();
                state.desktop.app_page = None;
                state.desktop.documents.clear();
                state.desktop.contacts.clear();
                state.desktop.hub = Default::default();
                state.desktop.query.clear();
                state.desktop.notifications.clear();
                state.desktop.components.clear();
                if state.consent.as_ref().is_some_and(|dialog| {
                    matches!(
                        dialog.action,
                        Action::ShareNotification { .. } | Action::PressWidget(_)
                    )
                }) {
                    state.decide(false);
                }
                state.paint_menu();
                state.redraw = true;
                state.desktop.system = Default::default();
                state.desktop.notifications_available = false;
                state.desktop.connection = None;
                state.desktop.battery = None;
                state.desktop.charging = false;
                state.desktop.temperature = None;
                state.desktop.constrained = false;
                state.metrics.power(None, None, false);
                state.desktop.volume = None;
                state.desktop.muted = false;
                state.desktop.brightness = None;
                state.desktop.message = Some("Desktop service stopped".into());
                state.wm.changed = true;
                Ok(PostAction::Remove)
            },
        )?;
        self.service = Some(Service { pending, wake });
        if self.component_dir.is_some() && !self.desktop.settings.disabled_components.is_empty() {
            self.request(Request::DisabledComponents(
                self.desktop.settings.disabled_components.clone(),
            ));
        }
        self.sync_widget_activity();
        Ok(())
    }

    pub(crate) fn sync_widget_activity(&mut self) {
        if self.component_dir.is_some() {
            self.request(Request::RunWidgets(
                self.desktop.settings.use_components && !self.lock.active(),
            ));
        }
    }

    pub fn save_session(&self) {
        if self.desktop.settings.restore_session
            && let Some(writer) = &self.writer
        {
            writer.submit_recovery(Recovery {
                columns: self.wm.saved_columns(),
                sessions: self
                    .sessions
                    .snapshot()
                    .into_iter()
                    .filter(|(_, _, window)| {
                        self.wm.desks.iter().any(|(id, _)| *id == window.workspace)
                    })
                    .collect(),
                windows: self.saved_windows(),
            });
        }
    }

    fn browse_apps(&mut self, query: String, index: usize) {
        let lower = query.to_lowercase();
        let terms: Vec<_> = lower.split_whitespace().collect();
        let matches: Vec<_> = self
            .catalog
            .iter()
            .filter(|app| terms.iter().all(|term| app.keywords.contains(term)))
            .collect();
        let pages = matches.len().div_ceil(APPS_PER_PAGE).max(1);
        let index = index.min(pages - 1);
        let mut shown: Vec<_> = matches
            .into_iter()
            .skip(index * APPS_PER_PAGE)
            .take(APPS_PER_PAGE)
            .collect();
        self.desktop.app_page = Some(AppPage {
            query,
            index,
            pages,
            count: shown.len(),
        });
        let settings = &self.desktop.settings;
        for id in std::iter::once("winnerboard-ink").chain(
            settings
                .pinned
                .iter()
                .chain(&settings.recent)
                .map(String::as_str),
        ) {
            if !shown.iter().any(|app| app.id == id)
                && let Some(app) = self.catalog.iter().find(|app| app.id == id)
            {
                shown.push(app);
            }
        }
        self.desktop.apps = shown.into_iter().map(shell_app).collect();
        self.wm.changed = true;
    }

    fn service_event(&mut self, event: Event, start: ServiceStart, catalog: &mut Vec<App>) {
        match event {
            Event::AppBatch(apps) => {
                if self.desktop.can_launch {
                    catalog.extend(apps);
                }
                return;
            }
            Event::Ready {
                apps,
                notifications,
            } => {
                let paged = !catalog.is_empty() || apps.len() > APPS_PER_PAGE;
                if self.desktop.can_launch {
                    catalog.extend(apps);
                    self.catalog = std::mem::take(catalog);
                }
                let apps = &self.catalog;
                if matches!(start, ServiceStart::Reconnect)
                    && matches!(
                        self.desktop.message.as_deref(),
                        Some("Desktop service stopped" | "Desktop service unavailable")
                    )
                {
                    self.desktop.message = None;
                }
                if matches!(start, ServiceStart::FirstRun) && self.desktop.can_launch {
                    let terminal = apps
                        .iter()
                        .find(|app| app.id == "dev.zellij.Zellij.desktop")
                        .or_else(|| {
                            apps.iter().find(|app| {
                                matches!(
                                    app.id.as_str(),
                                    "weston-terminal"
                                        | "weston-terminal.desktop"
                                        | "org.freedesktop.weston.wayland-terminal.desktop"
                                )
                            })
                        });
                    self.desktop.settings.pinned = terminal
                        .into_iter()
                        .chain(apps.iter().filter(|app| {
                            matches!(
                                app.id.as_str(),
                                "firefox.desktop"
                                    | "chromium.desktop"
                                    | "org.gnome.Nautilus.desktop"
                                    | "org.kde.dolphin.desktop"
                            )
                        }))
                        .take(3)
                        .map(|app| app.id.clone())
                        .collect();
                }
                if matches!(start, ServiceStart::Login)
                    && self.desktop.can_launch
                    && self.desktop.apps.is_empty()
                    && let Some(service) = &self.service
                {
                    self.restore_windows
                        .retain(|window| apps.iter().any(|app| app.id == window.app));
                    self.restore_windows.truncate(12);
                    self.restore_windows.retain(|window| {
                        service
                            .try_send(Request::Launch {
                                id: window.app.clone(),
                                pen_only: self.desktop.settings.pen_only,
                            })
                            .is_ok()
                    });
                }
                if paged && self.desktop.can_launch {
                    for app in &mut self.catalog {
                        app.keywords =
                            format!("{} {} {}", app.name, app.id, app.keywords).to_lowercase();
                    }
                    self.browse_apps(String::new(), 0);
                } else {
                    self.desktop.apps.clone_from(&self.catalog);
                }
                self.desktop.notifications_available = notifications;
            }
            Event::Status {
                battery,
                charging,
                temperature,
                constrained,
                connection,
            } => {
                self.desktop.battery = battery;
                self.desktop.charging = charging;
                self.desktop.temperature = temperature;
                self.desktop.constrained = constrained;
                self.metrics.power(battery, temperature, constrained);
                self.desktop.connection = connection;
            }
            Event::Documents { query, items } => {
                if !self.desktop.can_search_files
                    || !(self.hub_visible() || self.desktop.page == Page::Launcher)
                    || query != self.desktop.query
                {
                    return;
                }
                self.desktop.documents = items;
            }
            Event::Contacts { query, items } => {
                if !self.desktop.can_search_contacts
                    || self.desktop.page != Page::Launcher
                    || query != self.desktop.query
                {
                    return;
                }
                self.desktop.contacts = items;
            }
            Event::System(status) => self.desktop.system = status,
            Event::Hub(mut data) => {
                if !self.desktop.hub_available {
                    return;
                }
                if !self.desktop.can_network {
                    data.devices.clear();
                }
                self.desktop.hub = data;
            }
            Event::Components(components) => {
                self.desktop.components = components;
                if let Some(dialog) = &self.consent
                    && let Action::PressWidget(press) = &dialog.action
                    && self.widget_effect(press).is_none()
                {
                    self.decide(false);
                }
                self.paint_menu();
                self.redraw = true;
            }
            Event::Notifications(notices) => {
                self.desktop.notifications = notices;
                if let Some(dialog) = &self.consent
                    && let Action::ShareNotification { connection, id } = dialog.action
                    && self.agent_selection(connection, id) != dialog.selection.as_deref()
                {
                    self.decide(false);
                }
            }
            Event::Controls {
                volume,
                muted,
                brightness,
            } => {
                self.desktop.volume = volume;
                self.desktop.muted = muted;
                self.desktop.brightness = brightness;
            }
            Event::Launched(id) => {
                if !self.desktop.can_launch {
                    return;
                }
                let recent = &mut self.desktop.settings.recent;
                recent.retain(|other| *other != id);
                recent.insert(0, id);
                recent.truncate(6);
                if self.desktop.app_page.is_some() && self.desktop.page != Page::Launcher {
                    self.browse_apps(String::new(), 0);
                }
            }
            Event::Error(message) => self.desktop.message = Some(message),
        }
        self.wm.changed = true;
    }

    fn hub_visible(&self) -> bool {
        self.desktop.page == Page::Hub
            || (self.desktop.page == Page::Desktop
                && self.desktop.hub_width > 0
                && !self.wm.front_fullscreen())
    }

    pub(crate) fn widget_effect(&self, press: &WidgetPress) -> Option<WidgetEffect> {
        let (location, effect) = self
            .components(self.usable_area().size.w)
            .find_map(|component| component.button(press))?;
        let visible = match location {
            WidgetLocation::Home => {
                self.desktop.page == Page::Home
                    || (self.desktop.page == Page::Desktop && !self.wm.front_fullscreen())
            }
            WidgetLocation::Shelf => !self.wm.front_fullscreen() || self.home,
            WidgetLocation::Hub => self.hub_visible(),
            WidgetLocation::Notifications => self.desktop.page == Page::Notifications,
        };
        let granted = match effect {
            WidgetEffect::Update => true,
            WidgetEffect::Fetch => self.desktop.can_network,
            WidgetEffect::Mute | WidgetEffect::Unmute => self.desktop.can_control_system,
        };
        (visible && granted && !self.lock_requested && !self.locker_running).then_some(effect)
    }

    pub fn windows_visible(&self) -> bool {
        !self.lock.active()
            && (self.desktop.page == Page::Desktop
                || (self.desktop.page == Page::Hub
                    && !self.home
                    && self.desktop.hub_width > 0
                    && !self.wm.front_fullscreen()))
    }

    pub fn activate_pin(&mut self, index: usize) {
        let Some(id) = self.desktop.settings.pinned.get(index) else {
            return;
        };
        let session = self.session();
        let window = session
            .workspaces
            .iter()
            .filter(|workspace| workspace.id == self.wm.active_id())
            .chain(&session.workspaces)
            .flat_map(|workspace| &workspace.windows)
            .find(|window| window.desktop_id.as_ref() == Some(id));
        if let Some(window) = window {
            self.focus_window(window.id);
        } else {
            self.command(Action::Launch(id.clone()));
        }
    }

    fn request(&mut self, request: Request) {
        if !self
            .service
            .as_ref()
            .is_some_and(|service| service.try_send(request).is_ok())
        {
            self.desktop.message = Some("Desktop service unavailable".into());
            self.wm.changed = true;
        }
    }

    fn control(&mut self, request: Request) {
        if matches!(self.desktop.page, Page::Controls | Page::Settings)
            && self.desktop.can_control_system
        {
            self.request(request);
        }
    }

    fn revoke_access(&mut self, access: ServiceAccess) {
        if !matches!(access, ServiceAccess::Previews | ServiceAccess::Annotations) {
            self.request(Request::Revoke(access));
        }
        match access {
            ServiceAccess::Launch => {
                self.desktop.can_launch = false;
                self.desktop.can_annotate = false;
                self.catalog.clear();
                self.desktop.apps.clear();
                self.desktop.app_page = None;
                self.restore_windows.clear();
                self.annotation = None;
            }
            ServiceAccess::Documents => {
                self.desktop.can_search_files = false;
                self.desktop.documents.clear();
            }
            ServiceAccess::Contacts => {
                self.contacts = None;
                self.desktop.can_search_contacts = false;
                self.desktop.contacts.clear();
            }
            ServiceAccess::System => {
                self.desktop.can_control_system = false;
                self.suspend_pending = false;
            }
            ServiceAccess::Network => {
                self.desktop.can_network = false;
                self.desktop.hub.devices.clear();
            }
            ServiceAccess::Hub => {
                self.hub_config = None;
                self.desktop.hub_available = false;
                if self.component_dir.is_none() {
                    self.desktop.can_network = false;
                }
                self.desktop.hub = Default::default();
            }
            ServiceAccess::Annotations => {
                self.desktop.can_annotate = false;
                self.annotation = None;
            }
            ServiceAccess::Previews => {
                self.desktop.previews = false;
                self.capture.stop_previews();
            }
        }
        self.wm.changed = true;
    }

    pub fn dismiss_page(&mut self) {
        self.show_page(if self.home && self.desktop.page != Page::Home {
            Page::Home
        } else {
            Page::Desktop
        });
    }

    pub fn open_pen_tools(&mut self) {
        if self.desktop.page == Page::Pen {
            self.dismiss_page();
        } else if self
            .desktop
            .apps
            .iter()
            .any(|app| app.id == "winnerboard-ink")
        {
            self.show_page(Page::Pen);
        }
    }

    fn shell_surface(&self) -> Option<WlSurface> {
        layer_map_for_output(&self.output)
            .layers()
            .filter(|layer| layer.layer() == smithay::wayland::shell::wlr_layer::Layer::Background)
            .map(|layer| layer.wl_surface().clone())
            .find(Resource::is_alive)
    }

    pub fn show_page(&mut self, page: Page) {
        if self.lock.active() || self.desktop.page == page {
            return;
        }
        let shell = self.shell_surface();
        if page != Page::Desktop && shell.is_none() {
            return;
        }
        self.decide(false);
        self.change_scene(page);
        self.cancel_touches();
        self.wm.reset_slide();
        if self.desktop.page == Page::Overview {
            self.capture.stop_previews();
        }
        if self.desktop.page == Page::Launcher && self.desktop.app_page.is_some() {
            self.browse_apps(String::new(), 0);
        }
        self.panel_clip = None;
        self.annotation = None;
        if !page.takes_focus() {
            self.home = page == Page::Home;
        }
        self.desktop.page = page;
        self.desktop.message = None;
        self.desktop.contacts.clear();
        if page == Page::Hub && self.desktop.hub_available {
            self.request(Request::RefreshHub);
        }
        if (self.hub_visible() || page == Page::Launcher) && self.desktop.can_search_files {
            self.command(Action::Search(String::new()));
        } else {
            self.desktop.documents.clear();
            self.desktop.query.clear();
        }
        if matches!(page, Page::Controls | Page::Settings) {
            self.request(Request::RefreshControls);
            self.request(Request::RefreshSystem);
        }
        if page == Page::Desktop {
            let top = self.wm.space().elements().next_back().cloned();
            self.focus(top);
        } else if page == Page::Home || self.seat.get_keyboard().unwrap().current_focus() != shell {
            self.focus(None);
            if page.takes_focus() {
                self.seat.get_keyboard().unwrap().set_focus(
                    self,
                    shell,
                    SERIAL_COUNTER.next_serial(),
                );
            }
        }
        self.redraw = true;
        self.wm.changed = true;
    }

    pub(crate) fn recover_shell(&mut self) {
        if self.desktop.rdp_session
            || self.lock.active()
            || self.lock_requested
            || self.locker_running
        {
            return;
        }
        self.decide(false);
        self.cancel_input();
        self.annotation = None;
        self.disconnect_agent();
        self.capture.stop();
        self.stop_remote();
        self.recovery_requested = true;
    }

    pub(crate) fn request_consent(&mut self, action: Action) {
        if self.desktop.rdp_session
            || self.lock.active()
            || self.lock_requested
            || self.locker_running
            || self.consent.is_some()
        {
            return;
        }
        let Ok(dialog) = crate::consent::Consent::new(self, action) else {
            self.desktop.message = Some("Unable to display a confirmation".into());
            self.wm.changed = true;
            return;
        };
        self.cancel_input();
        self.seat
            .get_keyboard()
            .unwrap()
            .set_focus(self, None, SERIAL_COUNTER.next_serial());
        self.consent = Some(dialog);
        self.consent_ready = false;
        self.power.wake();
        self.redraw = true;
    }

    pub(crate) fn decide(&mut self, allow: bool) {
        let Some(dialog) = self.consent.take() else {
            return;
        };
        let ready = std::mem::take(&mut self.consent_ready);
        #[cfg(feature = "tty")]
        {
            self.consent_pen = false;
        }
        self.redraw = true;
        if self.lock.active() || self.lock_requested || self.locker_running {
            return;
        }
        let approved = allow
            && ready
            && Instant::now() < dialog.deadline
            && (matches!(dialog.action, Action::EndSession) || self.shell_surface().is_some());
        self.seat.get_keyboard().unwrap().set_focus(
            self,
            dialog.focus.filter(Resource::is_alive),
            SERIAL_COUNTER.next_serial(),
        );
        if let Action::AnswerAgent { connection, id, .. } = dialog.action {
            self.answer_agent(
                connection,
                id,
                approved && self.desktop.page == Page::Notifications,
            );
            return;
        }
        if !approved {
            if let Action::AcceptAgent(id) = dialog.action {
                self.revoke_agent(id);
            }
            return;
        }
        match dialog.action {
            Action::EndSession => self.running = false,
            Action::RecoverShell => self.recover_shell(),
            Action::AcceptAgent(id) if self.desktop.page == Page::Settings => self.accept_agent(id),
            Action::ShareNotification { connection, id } => {
                if let Some(text) = dialog.selection
                    && self.agent_selection(connection, id) == Some(text.as_str())
                {
                    self.queue_agent_event(winnerboard_core::agent::AgentEvent::Selection(text));
                }
            }
            Action::SendClipboard => self.send_clipboard(),
            Action::ReceiveClipboard => self.receive_clipboard(),
            Action::PressWidget(press) if self.widget_effect(&press).is_some() => {
                self.request(Request::PressWidget(press))
            }
            Action::Annotate { select }
                if self.desktop.page == Page::Pen && self.desktop.can_annotate =>
            {
                self.dismiss_page();
                self.annotation = Some(Annotation {
                    id: SERIAL_COUNTER.next_serial().into(),
                    select,
                    ready: false,
                    workspace: self.wm.active_id(),
                    deadline: Instant::now() + Duration::from_secs(2),
                });
            }
            _ => {}
        }
    }

    pub fn command(&mut self, action: Action) {
        if self.lock.active()
            || self.recovery_requested
            || (self.consent.is_some()
                && !matches!(
                    action,
                    Action::Lock | Action::StopSharing | Action::RevokeAgent(_)
                ))
        {
            return;
        }
        match action {
            Action::Annotate { .. }
                if self.desktop.page == Page::Pen && self.desktop.can_annotate =>
            {
                self.request_consent(action)
            }
            Action::AcceptAgent(_) if self.desktop.page == Page::Settings => {
                self.request_consent(action)
            }
            Action::RevokeAgent(id) => self.revoke_agent(id),
            Action::ShareNotification { .. } if self.desktop.page == Page::Notifications => {
                self.request_consent(action)
            }
            Action::AnswerAgent {
                connection,
                id,
                approved,
            } if self.desktop.page == Page::Notifications => {
                if approved {
                    self.request_consent(action);
                } else {
                    self.answer_agent(connection, id, false);
                }
            }
            Action::PressWidget(press) => match self.widget_effect(&press) {
                Some(WidgetEffect::Update) => self.request(Request::PressWidget(press)),
                Some(_) => self.request_consent(Action::PressWidget(press)),
                None => {}
            },
            Action::RevokeAccess(access) if self.desktop.page == Page::Settings => {
                self.revoke_access(access)
            }
            Action::InvokeAgent { connection, id } => self.invoke_agent_command(connection, id),
            Action::ShowPage(Page::Desktop) => self.dismiss_page(),
            Action::ShowPage(page) => self.show_page(page),
            Action::ShelfWindow(id) => self.shelf_window(id),
            Action::ToggleMaximize(id) => self.toggle_maximize(id),
            Action::ExitFullscreen(id) => {
                if let Some((_, window)) = self.wm.locate(id)
                    && self.wm.is_fullscreen(&window)
                {
                    self.toggle_fullscreen(id);
                    self.focus_window(id);
                }
            }
            Action::Lock
                if self.desktop.can_lock && self.locker.is_some() && !self.locker_running =>
            {
                self.lock_requested = true
            }
            Action::Suspend
                if self.desktop.can_control_system
                    && self.desktop.system.suspend
                    && matches!(self.desktop.page, Page::Controls | Page::Settings)
                    && self.desktop.can_lock
                    && self.locker.is_some()
                    && !self.locker_running =>
            {
                self.suspend_pending = true;
                self.lock_requested = true;
            }
            Action::SetWifi(value) if self.desktop.system.wifi.is_some() => {
                self.control(Request::SetWifi(value))
            }
            Action::SetBluetooth(value) if self.desktop.system.bluetooth.is_some() => {
                self.control(Request::SetBluetooth(value))
            }
            Action::SetPowerSaver(value) if self.desktop.system.power_saver.is_some() => {
                self.control(Request::SetPowerSaver(value))
            }
            Action::SetVolume(value) if self.desktop.volume.is_some() && value <= 100 => {
                self.control(Request::SetVolume(value))
            }
            Action::SetMuted(muted) if self.desktop.volume.is_some() => {
                self.control(Request::SetMuted(muted))
            }
            Action::SetBrightness(value)
                if self.desktop.brightness.is_some() && (1..=100).contains(&value) =>
            {
                self.control(Request::SetBrightness(value))
            }
            Action::PanelBounds {
                page,
                rect: [x, y, w, h],
                radius,
            } => {
                let size = self.usable_area().size;
                if !self.home
                    && page == self.desktop.page
                    && page.is_panel()
                    && (1..=size.w).contains(&w)
                    && (1..=size.h).contains(&h)
                    && (0..=size.w - w).contains(&x)
                    && (0..=size.h - h).contains(&y)
                    && (0..=96.min(w.min(h) / 2)).contains(&radius)
                {
                    let panel = Rectangle::new((x, y).into(), (w, h).into());
                    let mut clip = Rectangle::from_size(size).subtract_rect(panel);
                    // Leave the app visible through each rounded corner, not a square of wallpaper.
                    for row in 0..radius {
                        let dy = f64::from(radius - row) - 0.5;
                        let inset =
                            radius - (f64::from(radius * radius) - dy * dy).sqrt().round() as i32;
                        if inset == 0 {
                            break;
                        }
                        for left in [x, x + w - inset] {
                            for top in [y + row, y + h - row - 1] {
                                clip.push(Rectangle::new((left, top).into(), (inset, 1).into()));
                            }
                        }
                    }
                    if self.panel_clip.as_ref() != Some(&clip) {
                        self.panel_clip = Some(clip);
                        self.redraw = true;
                    }
                }
            }
            Action::StopSharing if self.desktop.rdp_session => {
                if let Some(remote) = &self.remote
                    && let Err(error) = remote.disconnect()
                {
                    self.desktop.message = Some(format!("Disconnect failed: {error}"));
                    self.wm.changed = true;
                }
            }
            Action::StopSharing => {
                self.capture.stop();
                self.stop_remote();
            }
            Action::EndSession | Action::RecoverShell if self.desktop.page == Page::Settings => {
                self.request_consent(action)
            }
            Action::RevokeClipboardService if self.desktop.page == Page::Settings => {
                self.disconnect_clipboard_client();
            }
            Action::SendClipboard | Action::ReceiveClipboard
                if self.desktop.clipboard_available
                    && matches!(self.desktop.page, Page::Controls | Page::Settings) =>
            {
                self.request_consent(action)
            }
            Action::CreateDesk(name) => self.create_desk(name),
            Action::RenameDesk { id, name } => self.rename_desk(id, name),
            Action::ReorderDesk { id, index } => self.reorder_desk(id, index),
            Action::RemoveDesk(id) => self.remove_desk(id),
            Action::UndoLayout => self.undo_layout(),
            Action::CreateDisplay { .. }
            | Action::RemoveDisplay(_)
            | Action::SetDisplay(_)
            | Action::ConfigureDisplays(_)
            | Action::AssignDisplay { .. } => self.display_action(action),
            Action::ActivateWorkspace(id) => self.activate_workspace(id),
            Action::FocusWindow(id) => self.focus_window(id),
            Action::CloseWindow(id) => self.close_window(id),
            Action::MoveWindow { window, workspace } => self.move_window(window, workspace),
            Action::SetLayout { workspace, layout } => self.set_layout(workspace, layout),
            Action::MotionTargets { page, rects } => self.motion_targets(page, rects),
            Action::Launch(ref id) | Action::LaunchFrom { app: ref id, .. }
                if self.desktop.can_launch && self.desktop.apps.iter().any(|app| &app.id == id) =>
            {
                if let Action::LaunchFrom { rect, .. } = action
                    && let Some(rect) = self.motion_rect(rect)
                {
                    self.transitions.launch(id.clone(), rect);
                }
                self.request(Request::Launch {
                    id: id.clone(),
                    pen_only: self.desktop.settings.pen_only,
                })
            }
            Action::RefreshHub if self.desktop.hub_available && self.hub_visible() => {
                self.request(Request::RefreshHub)
            }
            Action::ToggleDevice(index)
                if self.hub_visible()
                    && self.desktop.can_network
                    && self
                        .desktop
                        .hub
                        .devices
                        .get(index)
                        .is_some_and(|device| device.2) =>
            {
                self.request(Request::ToggleDevice(index))
            }
            Action::BrowseApps { query, index }
                if self.desktop.page == Page::Launcher
                    && self.desktop.app_page.is_some()
                    && query.chars().count() <= 100 =>
            {
                self.browse_apps(query, index);
            }
            Action::Search(query)
                if (matches!(self.desktop.page, Page::Hub | Page::Launcher)
                    || (query.is_empty() && self.hub_visible()))
                    && query.len() <= 1024 =>
            {
                self.desktop.query = query.clone();
                self.desktop.documents.clear();
                self.desktop.contacts.clear();
                self.wm.changed = true;
                if self.desktop.can_search_contacts
                    && self.desktop.page == Page::Launcher
                    && !query.trim().is_empty()
                {
                    self.request(Request::SearchContacts(query.clone()));
                }
                if self.desktop.can_search_files {
                    self.request(Request::SearchDocuments(query));
                }
            }
            Action::Compose(id)
                if self.desktop.can_launch
                    && self.desktop.can_search_contacts
                    && self.desktop.page == Page::Launcher
                    && self.desktop.contacts.iter().any(|contact| contact.id == id) =>
            {
                self.request(Request::Compose(id))
            }
            Action::OpenDocument(id)
                if self.desktop.can_search_files
                    && self.desktop.documents.iter().any(|doc| doc.id == id) =>
            {
                self.request(Request::OpenDocument(id))
            }
            Action::Dismiss(id) => self.request(Request::Dismiss(id)),
            Action::CopyNotification(id) => self.copy_notification(id),
            Action::NotificationAction { id, key }
                if self.desktop.notifications.iter().any(|notice| {
                    notice.id == id && notice.actions.iter().any(|(action, _)| action == &key)
                }) =>
            {
                self.request(Request::NotificationAction { id, key })
            }
            preference => {
                let settings = &mut self.desktop.settings;
                let edits_data = matches!(
                    preference,
                    Action::AddTask(_)
                        | Action::ToggleTask(_)
                        | Action::RemoveTask(_)
                        | Action::SaveNote(_)
                );
                match preference {
                    Action::ReorderPin { id, index } => {
                        let Some(old) = settings.pinned.iter().position(|pin| pin == &id) else {
                            return;
                        };
                        settings.pinned.remove(old);
                        settings.pinned.insert(index.min(settings.pinned.len()), id);
                    }
                    Action::SetPinned { id, pinned } => {
                        if !self.desktop.apps.iter().any(|app| app.id == id) {
                            return;
                        }
                        settings.pinned.retain(|other| other != &id);
                        if pinned && settings.pinned.len() < 8 {
                            settings.pinned.push(id);
                        }
                    }
                    Action::SetVertical(enabled) => settings.vertical = enabled,
                    Action::SetDeviceMode(mode) => {
                        settings.device_mode = mode;
                        self.redraw = true;
                    }
                    Action::UseComponents(enabled) => {
                        settings.use_components = enabled;
                        self.sync_widget_activity();
                        self.redraw = true;
                    }
                    Action::SetComponent { id, enabled } if self.component_dir.is_some() => {
                        let disabled = &mut settings.disabled_components;
                        if enabled {
                            if !disabled.remove(&id) {
                                return;
                            }
                        } else if disabled.len()
                            >= winnerboard_core::components::MAX_DISABLED_COMPONENTS
                            || !self.desktop.components.iter().any(|c| c.id == id)
                            || !disabled.insert(id)
                        {
                            return;
                        }
                        let ids = disabled.clone();
                        self.request(Request::DisabledComponents(ids));
                        self.paint_menu();
                        self.redraw = true;
                    }
                    Action::ReduceMotion(enabled) => settings.reduce_motion = enabled,
                    Action::HighContrast(enabled) => {
                        settings.high_contrast = enabled;
                        self.redraw = true;
                    }
                    Action::SetGrid(grid @ (0 | 2..=4)) => settings.grid = grid,
                    Action::Dark(value) => {
                        settings.dark = value;
                        self.redraw = true;
                    }
                    Action::LargeText(value) => {
                        settings.large_text = value;
                        self.redraw = true;
                    }
                    Action::AutoLockMinutes(minutes @ 0..=120)
                        if minutes == 0 || self.desktop.can_lock =>
                    {
                        settings.auto_lock_minutes = minutes
                    }
                    Action::PenOnly(value) => settings.pen_only = value,
                    Action::Gestures(bindings) if bindings.valid() => settings.gestures = bindings,
                    Action::WorkspaceSwipe(value) => settings.workspace_swipe = value,
                    Action::PinHub(value) => settings.pin_hub = value,
                    Action::EdgeWidth(value @ 8..=32) => settings.edge_width = value,
                    Action::OverviewDelay(value @ 150..=750) => settings.overview_delay = value,
                    Action::FullscreenGestures(value) => settings.fullscreen_gestures = value,
                    Action::ResetGestures => {
                        let defaults = winnerboard_core::Settings::default();
                        settings.gestures = defaults.gestures;
                        settings.workspace_swipe = defaults.workspace_swipe;
                        settings.edge_width = defaults.edge_width;
                        settings.overview_delay = defaults.overview_delay;
                        settings.fullscreen_gestures = defaults.fullscreen_gestures;
                    }
                    Action::AddTask(task)
                        if settings.tasks.len() < 32
                            && task.len() <= 160
                            && !task.trim().is_empty() =>
                    {
                        settings.tasks.push((task, false))
                    }
                    Action::ToggleTask(index) if index < settings.tasks.len() => {
                        settings.tasks[index].1 = !settings.tasks[index].1
                    }
                    Action::RemoveTask(index) if index < settings.tasks.len() => {
                        settings.tasks.remove(index);
                    }
                    Action::SetWidget { widget, index } => {
                        settings.widgets.retain(|other| *other != widget);
                        if let Some(index) = index {
                            settings
                                .widgets
                                .insert(index.min(settings.widgets.len()), widget);
                        }
                    }
                    Action::WideWidget { widget, wide } => {
                        settings.wide_widgets.retain(|other| *other != widget);
                        if wide {
                            settings.wide_widgets.push(widget);
                        }
                    }
                    Action::SaveNote(note) if note.len() <= 768 => settings.note = note,
                    input => {
                        match input {
                            Action::ScrollSpeed(speed @ 25..=300) => settings.scroll_speed = speed,
                            Action::MouseScrollSpeed(speed @ 25..=300) => {
                                settings.mouse_scroll_speed = speed
                            }
                            #[cfg(feature = "tty")]
                            Action::SetPointer { id, options } => {
                                if !self.set_pointer(id, options) {
                                    return;
                                }
                            }
                            Action::TouchpadSpeed(speed @ -100..=100) => {
                                settings.touchpad_speed = speed
                            }
                            Action::MouseSpeed(speed @ -100..=100) => settings.mouse_speed = speed,
                            Action::NaturalScroll(value) => settings.natural_scroll = value,
                            Action::MouseNaturalScroll(value) => {
                                settings.mouse_natural_scroll = value
                            }
                            Action::Tap(value) => settings.tap = value,
                            Action::DisableWhileTyping(value) => {
                                settings.disable_while_typing = value
                            }
                            Action::ThreeFingerDrag(value) => settings.three_finger_drag = value,
                            _ => return,
                        }
                        #[cfg(feature = "tty")]
                        self.apply_input_settings();
                    }
                }
                if edits_data && let Some(writer) = &self.writer {
                    writer.submit_data(&self.desktop.settings);
                }
                self.wm.changed = true;
            }
        }
    }
}
