use std::{
    collections::VecDeque,
    env, fs,
    io::{self, Read, Write},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    time::{Duration, Instant},
};

use smithay::{
    reexports::{
        calloop::{
            EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        rustix::{net::sockopt::socket_peercred, process::geteuid},
    },
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
};
use winnerboard_core::{
    Action, AgentInfo, Command, MAX_SNAPSHOT_SIZE, PROTOCOL_VERSION, Page,
    agent::{
        AgentAction, AgentDesk, AgentEncoder, AgentEvent, AgentPermission, AgentState, AgentStatus,
        AgentWindow,
    },
};

use crate::{Result, State, wm::Placement};

const INTERVAL: Duration = Duration::from_millis(33);

pub struct Agent {
    path: PathBuf,
    identity: (u64, u64),
    handle: LoopHandle<'static, State>,
    listener: Option<RegistrationToken>,
    next_accept: Instant,
    permissions: Vec<AgentPermission>,
    last_id: u32,
    peer: Option<Peer>,
}

impl Agent {
    fn schedule(&mut self) -> Result<()> {
        let peer = self.peer.as_mut().unwrap();
        if peer.timer.is_some() {
            return Ok(());
        }
        let id = self.last_id;
        peer.timer = Some(self.handle.insert_source(
            Timer::from_deadline(peer.next),
            move |_, _, state| {
                if state
                    .desktop
                    .agent
                    .as_ref()
                    .is_some_and(|info| info.id == id && info.allowed)
                    && state.dispatch_agent().is_err()
                {
                    state.disconnect_agent();
                }
                TimeoutAction::Drop
            },
        )?);
        Ok(())
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Ok(meta) = self.path.symlink_metadata()
            && (meta.dev(), meta.ino()) == self.identity
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct Peer {
    stream: UnixStream,
    readable: RegistrationToken,
    timer: Option<RegistrationToken>,
    next: Instant,
    input: Vec<u8>,
    output: Vec<u8>,
    deadline: Instant,
    encoder: AgentEncoder,
    events: VecDeque<AgentEvent>,
    last_prompt: u32,
    dirty: bool,
}

impl Peer {
    fn quiet(&mut self) -> bool {
        matches!(self.stream.read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }

    fn receive(&mut self) -> Result<Option<Command<AgentAction>>> {
        if !self.input.contains(&b'\n') {
            let mut bytes = [0; 4096];
            let limit = bytes.len().min(MAX_SNAPSHOT_SIZE - self.input.len());
            match self.stream.read(&mut bytes[..limit]) {
                Ok(0) => return Err("Agent closed".into()),
                Ok(n) => self.input.extend_from_slice(&bytes[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        let Some(end) = self.input.iter().position(|&b| b == b'\n') else {
            if self.input.len() == MAX_SNAPSHOT_SIZE {
                return Err("Agent command too long".into());
            }
            return Ok(None);
        };
        let command = serde_json::from_slice(&self.input[..end])?;
        self.input.drain(..=end);
        Ok(Some(command))
    }

    fn flush(&mut self) -> Result<()> {
        if self.output.is_empty() {
            return Ok(());
        }
        if Instant::now() >= self.deadline {
            return Err("Agent stalled".into());
        }
        match self.stream.write(&self.output) {
            Ok(0) => return Err("Agent closed".into()),
            Ok(n) => {
                self.output.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

pub fn parse(name: String, permissions: &str) -> Result<(String, Vec<AgentPermission>)> {
    if name.is_empty()
        || matches!(name.as_str(), "." | "..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err("Invalid agent socket name".into());
    }
    let mut grants = Vec::new();
    for grant in permissions.split(',') {
        let grant = grant
            .parse::<AgentPermission>()
            .map_err(|_| "Invalid agent permission")?;
        if grants.contains(&grant) {
            return Err("Invalid agent permission".into());
        }
        grants.push(grant);
    }
    Ok((name, grants))
}

impl State {
    pub fn listen_agent(
        &mut self,
        events: &EventLoop<'static, State>,
        name: &str,
        permissions: &[AgentPermission],
    ) -> Result<()> {
        let dir = PathBuf::from(env::var_os("XDG_RUNTIME_DIR").ok_or("Missing XDG_RUNTIME_DIR")?);
        let meta = dir.symlink_metadata()?;
        if !dir.is_absolute()
            || !meta.is_dir()
            || meta.uid() != geteuid().as_raw()
            || meta.mode() & 0o777 != 0o700
        {
            return Err("Agent requires a private runtime directory".into());
        }
        let path = dir.join(name);
        let listener = UnixListener::bind(&path)?;
        let meta = path.symlink_metadata()?;
        let mut agent = Agent {
            path,
            handle: events.handle(),
            listener: None,
            next_accept: Instant::now(),
            identity: (meta.dev(), meta.ino()),
            permissions: permissions.to_vec(),
            last_id: 0,
            peer: None,
        };
        fs::set_permissions(&agent.path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        agent.listener = Some(agent.handle.insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, state| {
                let Some(agent) = &mut state.agent else {
                    return Ok(PostAction::Remove);
                };
                let now = Instant::now();
                if now < agent.next_accept {
                    agent
                        .handle
                        .insert_source(Timer::from_deadline(agent.next_accept), |_, _, state| {
                            if let Some(agent) = &state.agent
                                && let Some(token) = &agent.listener
                                && agent.handle.enable(token).is_err()
                            {
                                state.disconnect_agent();
                                state.agent = None;
                            }
                            TimeoutAction::Drop
                        })
                        .map_err(|err| io::Error::other(err.error))?;
                    return Ok(PostAction::Disable);
                }
                agent.next_accept = now + INTERVAL;
                if let Ok((stream, _)) = listener.accept()
                    && state.running
                    && !state.lock.active()
                    && !state.lock_requested
                    && agent.peer.is_none()
                    && state.connect_agent(stream).is_err()
                {
                    state.disconnect_agent();
                }
                Ok(PostAction::Continue)
            },
        )?);
        self.agent = Some(agent);
        Ok(())
    }

    pub fn accept_agent(&mut self, id: u32) {
        if self.lock.active() || self.lock_requested || !self.running {
            return;
        }
        if let Some(info) = &mut self.desktop.agent
            && info.id == id
            && !info.allowed
            && let Some(agent) = &mut self.agent
            && let Some(peer) = &mut agent.peer
        {
            if Instant::now() >= peer.deadline || !peer.quiet() {
                self.disconnect_agent();
                return;
            }
            info.allowed = true;
            if let Some(timer) = peer.timer.take() {
                agent.handle.remove(timer);
            }
            self.publish_agent();
            self.wm.changed = true;
        }
    }

    pub fn revoke_agent(&mut self, id: u32) {
        if self
            .desktop
            .agent
            .as_ref()
            .is_some_and(|info| info.id == id)
        {
            self.disconnect_agent();
        }
    }

    pub fn disconnect_agent(&mut self) {
        if let Some(agent) = &mut self.agent
            && let Some(peer) = agent.peer.take()
        {
            agent.handle.remove(peer.readable);
            if let Some(timer) = peer.timer {
                agent.handle.remove(timer);
            }
            self.desktop.agent = None;
            self.desktop.agent_tasks.clear();
            self.desktop.agent_prompt = None;
            self.desktop.agent_commands.clear();
            if self.consent.as_ref().is_some_and(|dialog| {
                matches!(
                    dialog.action,
                    Action::AcceptAgent(_)
                        | Action::AnswerAgent { .. }
                        | Action::ShareNotification { .. }
                )
            }) {
                self.decide(false);
            }
            self.wm.changed = true;
        }
    }

    pub fn invoke_agent_command(&mut self, connection: u32, id: String) {
        if self.running
            && !self.lock.active()
            && !self.lock_requested
            && self.desktop.page == Page::Launcher
            && let Some(info) = &self.desktop.agent
            && info.id == connection
            && info.allowed
            && info.permissions.contains(&AgentPermission::Commands)
            && self
                .desktop
                .agent_commands
                .iter()
                .any(|command| command.0 == id)
        {
            self.queue_agent_event(AgentEvent::Invoke(id));
        }
    }

    pub fn answer_agent(&mut self, connection: u32, id: u32, approved: bool) {
        if self.running
            && !self.lock.active()
            && !self.lock_requested
            && let Some(info) = &self.desktop.agent
            && info.id == connection
            && info.allowed
            && info.permissions.contains(&AgentPermission::Tasks)
            && self
                .desktop
                .agent_prompt
                .as_ref()
                .is_some_and(|prompt| prompt.id == id)
        {
            self.desktop.agent_prompt = None;
            self.wm.changed = true;
            self.queue_agent_event(AgentEvent::Decision { id, approved });
        }
    }

    pub(crate) fn agent_selection(&self, connection: u32, id: u32) -> Option<&str> {
        if self.desktop.page != Page::Notifications
            || !self.running
            || self.lock.active()
            || self.lock_requested
            || self.locker_running
        {
            return None;
        }
        self.desktop.agent.as_ref().filter(|agent| {
            agent.id == connection
                && agent.allowed
                && agent.permissions.contains(&AgentPermission::Selection)
        })?;
        let text = self
            .desktop
            .notifications
            .iter()
            .find(|n| n.id == id)?
            .text();
        (!text.trim().is_empty()
            && text.len() <= 4096
            && !text.chars().any(|c| {
                (c.is_control() && c != '\n')
                    || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            }))
        .then_some(text)
    }

    pub(crate) fn queue_agent_event(&mut self, event: AgentEvent) {
        if let Some(agent) = &mut self.agent
            && let Some(peer) = &mut agent.peer
        {
            if peer.events.len() >= 16 {
                self.disconnect_agent();
                return;
            }
            peer.events.push_back(event);
            if agent.schedule().is_err() {
                self.disconnect_agent();
            }
        }
    }

    pub fn publish_agent(&mut self) {
        if self.desktop.agent.as_ref().is_some_and(|info| info.allowed)
            && let Some(agent) = &mut self.agent
            && let Some(peer) = &mut agent.peer
        {
            peer.dirty = true;
            if agent.schedule().is_err() {
                self.disconnect_agent();
            }
        }
    }

    fn connect_agent(&mut self, stream: UnixStream) -> Result<()> {
        let agent = self.agent.as_mut().unwrap();
        stream.set_nonblocking(true)?;
        let cred = socket_peercred(&stream)?;
        if cred.uid != geteuid() {
            return Ok(());
        }
        agent.last_id = agent.last_id.checked_add(1).ok_or("Agent IDs exhausted")?;
        let id = agent.last_id;
        let pid = cred.pid.as_raw_pid().try_into()?;
        let readable = agent.handle.insert_source(
            Generic::new(stream.try_clone()?, Interest::READ, Mode::OneShot),
            move |_, _, state| {
                if let Some(info) = &state.desktop.agent
                    && info.id == id
                    && (!info.allowed || state.agent.as_mut().unwrap().schedule().is_err())
                {
                    state.disconnect_agent();
                }
                Ok(PostAction::Continue)
            },
        )?;
        agent.peer = Some(Peer {
            readable,
            timer: None,
            next: Instant::now(),
            stream,
            input: Vec::new(),
            output: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(60),
            encoder: AgentEncoder::default(),
            events: VecDeque::new(),
            last_prompt: 0,
            dirty: false,
        });
        self.desktop.agent = Some(AgentInfo {
            id,
            pid,
            allowed: false,
            permissions: agent.permissions.clone(),
        });
        self.wm.changed = true;
        let peer = agent.peer.as_mut().unwrap();
        peer.timer = Some(agent.handle.insert_source(
            Timer::from_deadline(peer.deadline),
            move |_, _, state| {
                if state
                    .desktop
                    .agent
                    .as_ref()
                    .is_some_and(|info| info.id == id && !info.allowed)
                {
                    state.disconnect_agent();
                }
                TimeoutAction::Drop
            },
        )?);
        Ok(())
    }

    fn dispatch_agent(&mut self) -> Result<()> {
        self.poll_agent()?;
        let agent = self.agent.as_mut().unwrap();
        let Some(peer) = &agent.peer else {
            return Ok(());
        };
        if !peer.output.is_empty()
            || peer.dirty
            || !peer.events.is_empty()
            || peer.input.contains(&b'\n')
        {
            agent.schedule()?;
        } else {
            agent.handle.update(&peer.readable)?;
        }
        Ok(())
    }

    fn poll_agent(&mut self) -> Result<()> {
        if !self.running || self.lock.active() || self.lock_requested {
            return Err("Agent blocked".into());
        }
        let agent = self.agent.as_mut().unwrap();
        let peer = agent.peer.as_mut().unwrap();
        peer.timer = None;
        peer.next = Instant::now() + INTERVAL;
        let info = self.desktop.agent.as_ref().unwrap();
        let allowed = |grant| info.permissions.contains(&grant);
        let ready = peer.output.is_empty();
        if ready && peer.dirty {
            peer.dirty = false;
            let mut fields = AgentState::default();
            if allowed(AgentPermission::Status) {
                fields.status = Some(AgentStatus {
                    battery: self.desktop.battery,
                    charging: self.desktop.charging,
                    connection: self.desktop.connection.clone(),
                });
            }
            if allowed(AgentPermission::Desks) {
                fields.desks = Some(
                    self.wm
                        .desks
                        .iter()
                        .map(|(id, name)| AgentDesk {
                            id: *id,
                            name: name.clone(),
                            active: *id == self.wm.active_id(),
                        })
                        .collect(),
                );
            }
            if allowed(AgentPermission::Windows) {
                let mut windows = Vec::new();
                for index in 0..self.wm.desks.len() {
                    for window in self.wm.windows(index) {
                        if windows.len() >= 1024 {
                            return Err("Too many agent windows".into());
                        }
                        let id = window.user_data().get::<Placement>().unwrap().id;
                        let title =
                            with_states(window.toplevel().unwrap().wl_surface(), |states| {
                                states
                                    .data_map
                                    .get::<XdgToplevelSurfaceData>()
                                    .unwrap()
                                    .lock()
                                    .unwrap()
                                    .title
                                    .as_deref()
                                    .unwrap_or_default()
                                    .chars()
                                    .take(80)
                                    .collect::<String>()
                            });
                        windows.push(AgentWindow { id, title });
                    }
                }
                // Stacking and workspace order are not part of the windows grant.
                windows.sort_unstable_by_key(|window| window.id.0);
                fields.windows = Some(windows);
            }
            peer.encoder
                .update(self.wm.scope, &info.permissions, fields, &mut peer.output)?;
        }
        if ready && let Some(event) = peer.events.pop_front() {
            peer.encoder
                .event(self.wm.scope, &event, &mut peer.output)?;
        }
        if ready && !peer.output.is_empty() {
            peer.deadline = Instant::now() + Duration::from_secs(2);
        }
        peer.flush()?;
        if !peer.output.is_empty() {
            return Ok(());
        }
        let Some(command) = peer.receive()? else {
            return Ok(());
        };
        if command.version != PROTOCOL_VERSION || command.scope != self.wm.scope {
            return Err("Invalid agent scope".into());
        }
        match command.action {
            AgentAction::ActivateWorkspace(id) if allowed(AgentPermission::Desks) => {
                self.activate_workspace(id)
            }
            AgentAction::FocusWindow(id) if allowed(AgentPermission::Windows) => {
                self.focus_window(id)
            }
            AgentAction::CreateDisplay {
                workspace,
                size: [w, h],
            } if allowed(AgentPermission::Display) => {
                self.extend((w, h).into(), Some(workspace), None)?;
            }
            AgentAction::AgentCommands(mut commands)
                if allowed(AgentPermission::Commands) && commands.len() <= 12 =>
            {
                for index in 0..commands.len() {
                    let (previous, rest) = commands.split_at_mut(index);
                    let (id, title) = &mut rest[0];
                    if !(1..=64).contains(&id.len())
                        || !id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                        || previous.iter().any(|command| command.0 == *id)
                        || title.contains(char::is_control)
                        || title.len() > 96
                        || title.trim().is_empty()
                    {
                        return Err("Invalid agent command registration".into());
                    }
                    *title = title.trim().to_owned();
                }
                self.desktop.agent_commands = commands;
                self.wm.changed = true;
            }
            AgentAction::AgentPrompt(prompt)
                if allowed(AgentPermission::Tasks)
                    && self.desktop.agent_prompt.is_none()
                    && prompt.id > peer.last_prompt
                    && !prompt.prompt.trim().is_empty()
                    && prompt.prompt.len() <= 192
                    && !prompt.prompt.contains(char::is_control) =>
            {
                peer.last_prompt = prompt.id;
                self.desktop.agent_prompt = Some(prompt);
                self.wm.changed = true;
            }
            AgentAction::AgentTask {
                name,
                status,
                progress,
            } if allowed(AgentPermission::Tasks)
                && !name.trim().is_empty()
                && name.len() <= 64
                && !name.contains(char::is_control)
                && !status.trim().is_empty()
                && status.len() <= 128
                && !status.contains(char::is_control)
                && progress.is_none_or(|p| p <= 100) =>
            {
                let tasks = &mut self.desktop.agent_tasks;
                if let Some(task) = tasks.iter_mut().find(|task| task.0 == name) {
                    *task = (name, status, progress);
                } else if tasks.len() < 16 {
                    tasks.push((name, status, progress));
                } else {
                    return Err("Too many agent tasks".into());
                }
                self.wm.changed = true;
            }
            _ => return Err("Invalid agent command".into()),
        }
        Ok(())
    }
}
