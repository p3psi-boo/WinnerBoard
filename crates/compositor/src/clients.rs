use std::{
    env, io,
    mem::MaybeUninit,
    os::{
        fd::OwnedFd,
        unix::{
            ffi::OsStrExt,
            net::{UnixDatagram, UnixStream},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
};

use smithay::reexports::{
    calloop::{EventLoop, Interest, Mode, PostAction, RegistrationToken, generic::Generic},
    rustix::{
        fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
        io::Errno,
        process::{Pid, PidfdFlags, pidfd_open},
    },
};
use winnerboard_core::delta::{self, HostAction, write_json};
use winnerboard_core::{
    Command as ShellCommand, MAX_SHELL_COMMAND_SIZE, MAX_SNAPSHOT_SIZE, PROTOCOL_VERSION, Page,
    Snapshot,
};

use crate::{Client, Result, State};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    #[default]
    Application,
    Shell,
    Keyboard,
    InputMethod,
    Workspace,
    Clipboard,
    OutputManager,
    PowerManager,
    Capture,
    CaptureOutput(winnerboard_core::DisplayId),
    Rdp(winnerboard_core::DisplayId),
    Locker,
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("Stopping client: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("Waiting for client: {error}");
        }
    }
}

impl State {
    pub fn start_rdp(
        &mut self,
        events: &EventLoop<State>,
        output: winnerboard_core::DisplayId,
        grants: Option<String>,
        audio: Option<std::ffi::OsString>,
        clipboard: bool,
        avc: Option<winnerboard_core::RdpEncoder>,
    ) -> Result<()> {
        if output != self.wm.scope.display && self.extra.output(output).is_none() {
            return Err("Unknown RDP output".into());
        }
        let mut command = Command::new(env::current_exe()?.with_file_name("winnerboard-rdp"));
        if let Some(encoder) = avc {
            use winnerboard_core::RdpEncoder;
            command.arg("--avc");
            let (mode, device) = match encoder {
                RdpEncoder::Auto => ("auto", None),
                RdpEncoder::Software => ("software", None),
                RdpEncoder::Nvenc(id) => ("nvenc", id.map(|id| id.to_string())),
                RdpEncoder::Vaapi(path) => ("vaapi", path),
            };
            command.args(["--encoder", mode]);
            if let Some(device) = device {
                command.arg("--encode-device").arg(device);
            }
        }
        command
            .env("WINNERBOARD_RDP_OUTPUT", format!("WB-{}", output.0))
            .env_remove("WINNERBOARD_RDP_MONITORS")
            .env_remove("WINNERBOARD_RDP_SESSION")
            .env_remove("WINNERBOARD_RDP_AUDIO")
            .env_remove("WINNERBOARD_RDP_CLIPBOARD")
            .env_remove("WINNERBOARD_RDP_INPUT");
        if self.extra.login_monitors > 0 {
            let (names, sizes): (Vec<_>, Vec<_>) = std::iter::once(&self.output)
                .chain(self.extra.outputs().map(|(head, _)| head))
                .map(|o| {
                    let size = o.current_mode().unwrap().size;
                    (o.name(), [size.w, size.h])
                })
                .unzip();
            command
                .env("WINNERBOARD_RDP_OUTPUT", names.join(","))
                .env("WINNERBOARD_RDP_MONITORS", serde_json::to_string(&sizes)?);
        }
        if let Some(monitor) = audio {
            command.env("WINNERBOARD_RDP_AUDIO", monitor);
        }
        if clipboard || grants.is_some() {
            let (socket, client) = UnixDatagram::pair()?;
            socket.set_nonblocking(true)?;
            if let Some(grants) = grants {
                if self.desktop.rdp_session {
                    command.env("WINNERBOARD_RDP_SESSION", "1");
                }
                self.remote = Some(crate::remote::Remote::new(self, output, &grants, &socket)?);
                command.env("WINNERBOARD_RDP_INPUT", grants);
            }
            if clipboard {
                self.clipboard.attach(socket.try_clone()?);
                command.env("WINNERBOARD_RDP_CLIPBOARD", "1");
            }
            command.stdout(Stdio::from(OwnedFd::from(client)));
            let mut packet = vec![
                0;
                if clipboard {
                    6 * winnerboard_core::MAX_CLIPBOARD_BYTES + 32
                } else {
                    257
                }
            ];
            events.handle().insert_source(
                Generic::new(socket, Interest::READ, Mode::Level),
                move |_, socket, state| {
                    match socket.recv(&mut packet) {
                        Ok(n) if n < packet.len() => {
                            if n <= 256
                                && let Ok(event) = serde_json::from_slice(&packet[..n])
                            {
                                state.remote_event(event);
                                return Ok(PostAction::Continue);
                            }
                            if clipboard && let Ok(event) = serde_json::from_slice(&packet[..n]) {
                                state.clipboard_event(event);
                                return Ok(PostAction::Continue);
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            return Ok(PostAction::Continue);
                        }
                        _ => {}
                    }
                    state.stop_remote();
                    Ok(PostAction::Remove)
                },
            )?;
        }
        self.launch(command, Role::Rdp(output), events)?;
        Ok(())
    }

    pub fn launch(
        &mut self,
        mut command: Command,
        role: Role,
        events: &EventLoop<State>,
    ) -> Result<RegistrationToken> {
        let (server, socket) = UnixStream::pair()?;
        let client = self.handle.insert_client(
            server,
            Arc::new(Client {
                role,
                ..Client::default()
            }),
        )?;
        if role == Role::Shell {
            // The host takes stdin directly. EGL probing must not consume that connection.
            command.env_remove("WAYLAND_SOCKET");
        } else {
            command.env("WAYLAND_SOCKET", "0");
        }
        let mut child = Process(command.stdin(Stdio::from(OwnedFd::from(socket))).spawn()?);
        let pidfd = pidfd_open(Pid::from_child(&child.0), PidfdFlags::empty())?;
        if role == Role::Clipboard {
            self.attach_clipboard_client(client);
        }
        Ok(events.handle().insert_source(
            Generic::new(pidfd, Interest::READ, Mode::Level),
            move |_, _, state| {
                let status = child.0.wait()?;
                if role == Role::Shell {
                    state.shell_exited = true;
                    eprintln!("Shell exited: {status}");
                } else if role == Role::Locker {
                    state.locker_running = false;
                } else if role == Role::Clipboard {
                    state.disconnect_clipboard_client();
                } else if matches!(role, Role::Rdp(_)) {
                    state.stop_remote();
                } else if !status.success() {
                    eprintln!("Wayland client exited: {status}");
                }
                Ok(PostAction::Remove)
            },
        )?)
    }
}

pub struct Shell {
    pub bundle: PathBuf,
    pub process: RegistrationToken,
    pub commands: RegistrationToken,
    channel: UnixDatagram,
    previous: Option<Snapshot>,
    pending: bool,
    full: Vec<u8>,
    delta: Vec<u8>,
}

impl Shell {
    pub fn watch(path: &Path, events: &EventLoop<State>) -> Result<()> {
        let name = path
            .file_name()
            .ok_or("Missing shell bundle name")?
            .to_owned();
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
        inotify::add_watch(
            &fd,
            directory,
            WatchFlags::CLOSE_WRITE | WatchFlags::MOVED_TO,
        )?;
        events.handle().insert_source(
            Generic::new(fd, Interest::READ, Mode::Level),
            move |_, fd, state| {
                let mut buffer = [MaybeUninit::uninit(); 4096];
                let mut reader = inotify::Reader::new(fd, &mut buffer);
                loop {
                    let event = match reader.next() {
                        Ok(event) => event,
                        Err(Errno::AGAIN | Errno::INTR) => break,
                        Err(error) => {
                            eprintln!("Shell bundle watch: {error}");
                            return Ok(PostAction::Remove);
                        }
                    };
                    if event.events().contains(ReadFlags::IGNORED) {
                        return Ok(PostAction::Remove);
                    }
                    if !event.events().contains(ReadFlags::ISDIR)
                        && event
                            .file_name()
                            .is_some_and(|file| file.to_bytes() == name.as_bytes())
                    {
                        state.reload_shell = true;
                        state.wm.changed = true;
                    }
                    if reader.is_buffer_empty() {
                        break;
                    }
                }
                Ok(PostAction::Continue)
            },
        )?;
        Ok(())
    }

    pub fn launch(
        bundle: PathBuf,
        watched: Option<&Path>,
        state: &mut State,
        events: &EventLoop<State>,
    ) -> Result<Self> {
        let (channel, commands) = UnixDatagram::pair()?;
        channel.set_nonblocking(true)?;
        commands.set_nonblocking(true)?;
        let mut command =
            Command::new(env::current_exe()?.with_file_name("winnerboard-pocket-host"));
        state.graphics.options.configure(&mut command);
        command.arg(&bundle);
        if let Some(path) = watched.filter(|path| *path != bundle) {
            command.arg("--reload-from").arg(path);
        }
        command.stdout(Stdio::from(OwnedFd::from(commands)));
        let input = Generic::new(channel.try_clone()?, Interest::READ, Mode::Level);
        let process = state.launch(command, Role::Shell, events)?;
        let commands = events
            .handle()
            .insert_source(input, |_, socket, state| {
                let mut bytes = [0; MAX_SHELL_COMMAND_SIZE + 1];
                match socket.recv(&mut bytes) {
                    Ok(n) if n < bytes.len() => {
                        if let Ok(command) =
                            serde_json::from_slice::<ShellCommand<HostAction>>(&bytes[..n])
                            && command.version == PROTOCOL_VERSION
                            && command.scope == state.wm.scope
                        {
                            match command.action {
                                HostAction::Applied { applied } => {
                                    if state.shell_in_flight == Some(applied) {
                                        state.shell_in_flight = None;
                                    }
                                }
                                HostAction::Frame { id } => state.frame_ready(id),
                                HostAction::Request(action) => state.command(action),
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => {
                        eprintln!("Shell command channel: {error}");
                        state.shell_exited = true;
                        return Ok(PostAction::Remove);
                    }
                }
                Ok(PostAction::Continue)
            })
            .inspect_err(|_| events.handle().remove(process))?;
        state.shell_exited = false;
        state.shell_in_flight = None;
        state.wm.changed = true;
        Ok(Self {
            bundle,
            process,
            commands,
            channel,
            previous: None,
            pending: true,
            full: vec![0; MAX_SNAPSHOT_SIZE],
            delta: vec![0; MAX_SNAPSHOT_SIZE],
        })
    }

    pub fn publish(&mut self, state: &mut State, changed: bool) -> Result<bool> {
        // Coalesce state while the host is busy, never input or commands.
        self.pending |= changed;
        if !self.pending || state.shell_in_flight.is_some() || state.lock.active() {
            return Ok(true);
        }
        self.pending = false;
        let session = state.session();
        let desktop = state.shell_desktop(&session);
        if desktop.page == Page::Overview
            && desktop.switcher.is_none()
            && desktop.snap_suggestion.is_none()
            && state.panel_clip.take().is_some()
        {
            state.redraw = true;
        }
        let mut snapshot = delta::snapshot(
            self.previous.as_ref(),
            state.reload_shell,
            state.wm.scope,
            session,
            desktop,
        )?;
        state.toplevels.sync(&mut snapshot.session);
        if !snapshot.reload
            && self.previous.as_ref().is_some_and(|old| {
                old.scope == snapshot.scope
                    && old.session == snapshot.session
                    && old.desktop == snapshot.desktop
            })
        {
            return Ok(true);
        }

        let Some(packet) = delta::encode(
            self.previous.as_ref(),
            &mut snapshot,
            &mut self.full,
            &mut self.delta,
            trim_snapshot,
        )?
        else {
            eprintln!("Shell snapshot exceeds the channel limit");
            return Ok(true);
        };
        match self.channel.send(packet) {
            Ok(_) => {
                if !snapshot.desktop.clipboard_history.is_empty() {
                    state.private_frame = Some(smithay::utils::SERIAL_COUNTER.next_serial().into());
                }
                state.shell_in_flight = Some(snapshot.sequence);
                self.previous = Some(snapshot);
                state.reload_shell = false;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => state.wm.changed = true,
            Err(error) => {
                eprintln!("Shell state channel: {error}");
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn trim_snapshot(snapshot: &mut Snapshot, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    if snapshot.desktop.page == Page::Launcher {
        for notice in &mut snapshot.desktop.notifications {
            notice.body.clear();
            notice.actions.clear();
        }
        snapshot.desktop.hub = Default::default();
        if let Some(size) = write_json(snapshot, buffer)? {
            return Ok(Some(size));
        }
    }
    for app in &mut snapshot.desktop.apps {
        app.keywords.clear();
        app.startup_class = None;
    }
    if let Some(size) = write_json(snapshot, buffer)? {
        return Ok(Some(size));
    }

    let apps = std::mem::take(&mut snapshot.desktop.apps);
    let pinned = &snapshot.desktop.settings.pinned;
    let page_len = if snapshot.desktop.page == Page::Launcher {
        snapshot
            .desktop
            .app_page
            .as_ref()
            .map_or(apps.len(), |p| p.count)
    } else {
        0
    };
    snapshot.desktop.apps = apps
        .iter()
        .take(page_len)
        .chain(
            apps.iter()
                .skip(page_len)
                .filter(|app| pinned.contains(&app.id)),
        )
        .cloned()
        .collect();
    if let Some(size) = write_json(snapshot, buffer)? {
        let mut remaining = buffer.len() - size;
        let pinned = &snapshot.desktop.settings.pinned;
        snapshot.desktop.apps.clear();
        for (index, app) in apps.into_iter().enumerate() {
            if index >= page_len && !pinned.contains(&app.id) {
                if remaining == 0 {
                    continue;
                }
                // Reserve a comma and measure only entries that fit the remaining budget.
                let Some(size) = write_json(&app, &mut buffer[..remaining - 1])? else {
                    continue;
                };
                remaining -= size + 1;
            }
            snapshot.desktop.apps.push(app);
        }
        return write_json(snapshot, buffer);
    }

    snapshot.desktop.notifications.clear();
    snapshot.desktop.documents.clear();
    snapshot.desktop.contacts.clear();
    snapshot.desktop.hub = Default::default();
    snapshot.desktop.message = None;
    snapshot.desktop.settings.recent.clear();
    snapshot.desktop.settings.note.clear();
    for app in &mut snapshot.desktop.apps {
        app.icon = None;
    }
    let active = snapshot
        .session
        .displays
        .first()
        .map(|display| display.workspace);
    let focused = |id| {
        snapshot
            .session
            .seats
            .iter()
            .any(|seat| seat.focus == Some(id))
    };
    loop {
        if let Some(size) = write_json(snapshot, buffer)? {
            return Ok(Some(size));
        }
        let Some(space) = snapshot
            .session
            .workspaces
            .iter_mut()
            .filter(|space| space.windows.iter().any(|window| !focused(window.id)))
            .max_by_key(|space| (Some(space.id) != active, space.windows.len()))
        else {
            return Ok(None);
        };
        let mut keep = space
            .windows
            .iter()
            .filter(|window| !focused(window.id))
            .count()
            / 2;
        space.windows.retain(|window| {
            if focused(window.id) {
                return true;
            }
            if keep == 0 {
                return false;
            }
            keep -= 1;
            true
        });
    }
}
