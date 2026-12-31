use std::collections::HashSet;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixDatagram;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail, ensure};
use ironrdp_server::{
    CsReadyPdu, DismissHoveringTouchContactPdu, KeyboardEvent, MouseButton, MouseEvent,
    PenContactFlags, PenEventPdu, PenFlags, RdpInputProtocolVersion, RdpServerInputHandler,
    RdpeiHandler, RdpeiServer, RdpeiServerFactory, ScReadyFeatures, ServerEvent, ServerEventSender,
    TouchContactFlags, TouchEventPdu,
};
use rustix::net::{AddressFamily, SocketType, sockopt};
use rustix::process::{geteuid, getppid};
use winnerboard_core::{DisplayId, RemoteInput, Scope, SeatId, SessionId};
use winnerboard_rdp::{Capability, Connection, Event, Input, Mode};

#[derive(Clone)]
pub struct Handler(Arc<Mutex<State>>);

type Receiver = Box<dyn FnMut(Scope, Event) + Send>;

struct State {
    socket: Arc<UnixDatagram>,
    capabilities: Vec<Capability>,
    resize: bool,
    connection: Option<Connection<Receiver>>,
    session: u32,
    position: (u32, u32),
}

fn send(socket: &UnixDatagram, event: RemoteInput) {
    let bytes = serde_json::to_vec(&event).expect("serialize remote input");
    if socket.send(&bytes).is_err() {
        std::process::exit(1);
    }
}

pub fn parent_socket() -> Result<UnixDatagram> {
    let fd = io::stdout().as_fd().try_clone_to_owned()?;
    ensure!(
        sockopt::socket_domain(&fd)? == AddressFamily::UNIX
            && sockopt::socket_type(&fd)? == SocketType::DGRAM,
        "expected Unix datagram socket"
    );
    let peer = sockopt::socket_peercred(&fd)?;
    let socket = UnixDatagram::from(fd);
    ensure!(
        Some(peer.pid) == getppid()
            && peer.uid == geteuid()
            && socket.local_addr()?.is_unnamed()
            && socket.peer_addr()?.is_unnamed(),
        "expected private parent socket pair"
    );
    socket.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
    Ok(socket)
}

impl Handler {
    pub fn new(value: &str, socket: UnixDatagram) -> Result<Self> {
        let mut capabilities = Vec::new();
        let mut resize = false;
        for name in value.split(',') {
            capabilities.push(match name {
                "resize" => {
                    resize = true;
                    continue;
                }
                "keyboard" => Capability::Keyboard,
                "pointer" => Capability::Pointer,
                "touch" => Capability::Touch,
                "pen" => Capability::Pen,
                _ => bail!("invalid WINNERBOARD_RDP_INPUT"),
            });
        }
        Ok(Self(Arc::new(Mutex::new(State {
            socket: Arc::new(socket),
            capabilities,
            resize,
            connection: None,
            session: 0,
            position: (0, 0),
        }))))
    }

    pub fn allows_resize(&self) -> bool {
        self.0.lock().unwrap().resize
    }

    pub fn resize(&self, width: u32, height: u32) {
        let state = self.0.lock().unwrap();
        if state.resize && state.connection.is_some() {
            send(&state.socket, RemoteInput::Resize { width, height });
        }
    }

    pub fn rdpei_factory(&self) -> Option<Box<dyn RdpeiServerFactory>> {
        if self
            .0
            .lock()
            .unwrap()
            .capabilities
            .iter()
            .any(|cap| matches!(cap, Capability::Pen | Capability::Touch))
        {
            Some(Box::new(self.clone()))
        } else {
            None
        }
    }

    pub fn connect(&self) {
        let mut state = self.0.lock().unwrap();
        if state.connection.is_some() {
            return;
        }
        state.session += 1;
        state.position = (0, 0);
        let socket = state.socket.clone();
        let mut connection = Connection::new(
            Mode::Share,
            Scope {
                session: SessionId(state.session),
                display: DisplayId(1),
                seat: SeatId(1),
            },
            Box::new(move |_, event| {
                let pressed = matches!(event, Event::Press(_));
                let (Event::Press(input) | Event::Release(input)) = event;
                send(
                    &socket,
                    match input {
                        Input::Key(code) => RemoteInput::Key { code, pressed },
                        Input::Button(code) => RemoteInput::Button { code, pressed },
                        _ => return,
                    },
                );
            }) as Receiver,
        );
        connection.authorize(Capability::ScreenCast);
        for &capability in &state.capabilities {
            connection.authorize(capability);
        }
        send(&state.socket, RemoteInput::Connected(state.session));
        state.connection = Some(connection);
    }

    pub async fn session_commands(
        self,
        socket: UnixDatagram,
        events: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    ) -> Result<()> {
        socket.set_nonblocking(true)?;
        let socket = tokio::net::UnixDatagram::from_std(socket)?;
        let mut packet = [0; 5];
        loop {
            ensure!(
                socket.recv(&mut packet).await? == 4,
                "invalid login command"
            );
            let state = self.0.lock().unwrap();
            if state.connection.is_some() && packet[..4] == state.session.to_le_bytes() {
                events
                    .send(ServerEvent::Quit("Disconnect".into()))
                    .map_err(|_| anyhow::anyhow!("RDP session ended"))?;
            }
        }
    }

    pub fn disconnect(&self) {
        self.0.lock().unwrap().disconnect();
    }
}

impl State {
    fn disconnect(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.disconnect();
            send(&self.socket, RemoteInput::Disconnected);
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl ServerEventSender for Handler {
    fn set_sender(&mut self, _: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {}
}

impl RdpeiServerFactory for Handler {
    fn build_server(&self) -> RdpeiServer {
        let state = self.0.lock().unwrap();
        let pen = state.capabilities.contains(&Capability::Pen);
        let version = if pen {
            RdpInputProtocolVersion::V300
        } else {
            RdpInputProtocolVersion::V101
        };
        let server = RdpeiServer::new(Box::new(Channel {
            handler: self.clone(),
            session: state.session + u32::from(state.connection.is_none()),
            version,
            ready: None,
            touches: HashSet::new(),
            pens: HashSet::new(),
        }))
        .with_protocol_version(version);
        if pen {
            server.with_supported_features(ScReadyFeatures::MULTIPEN_INJECTION_SUPPORTED)
        } else {
            server
        }
    }
}

struct Channel {
    handler: Handler,
    session: u32,
    version: RdpInputProtocolVersion,
    ready: Option<RdpInputProtocolVersion>,
    touches: HashSet<u8>,
    pens: HashSet<u8>,
}

impl State {
    fn permits(&self, session: u32, capability: Capability) -> bool {
        self.session == session
            && self
                .connection
                .as_ref()
                .is_some_and(|connection| connection.permits(capability))
    }
}

impl RdpeiHandler for Channel {
    fn cs_ready(&mut self, pdu: CsReadyPdu) {
        self.ready = (pdu.protocol_version <= self.version).then_some(pdu.protocol_version);
    }

    fn dismiss_hovering(&mut self, _: DismissHoveringTouchContactPdu) {}

    fn touch(&mut self, pdu: TouchEventPdu) {
        use TouchContactFlags as Flags;
        let state = self.handler.0.lock().unwrap();
        if self.ready.is_none() || !state.permits(self.session, Capability::Touch) {
            return;
        }
        for frame in pdu.frames {
            if frame
                .contacts
                .iter()
                .any(|c| c.contact_flags.is_legal() && c.contact_flags.contains(Flags::CANCELED))
            {
                self.touches.clear();
                send(&state.socket, RemoteInput::TouchCancel);
                continue;
            }
            let mut changed = false;
            for contact in frame.contacts {
                let flags = contact.contact_flags;
                let id = contact.contact_id;
                if !flags.is_legal() || !flags.intersects(Flags::INCONTACT | Flags::UP) {
                    continue;
                }
                let down = flags.contains(Flags::INCONTACT);
                let (Ok(x), Ok(y)) = (u32::try_from(contact.x), u32::try_from(contact.y)) else {
                    if self.touches.contains(&id) {
                        self.touches.clear();
                        send(&state.socket, RemoteInput::TouchCancel);
                        changed = false;
                        break;
                    }
                    continue;
                };
                if flags.contains(Flags::DOWN) {
                    self.touches.insert(id);
                } else if !self.touches.contains(&id) {
                    continue;
                } else if !down {
                    self.touches.remove(&id);
                }
                send(
                    &state.socket,
                    RemoteInput::Touch {
                        id: id.into(),
                        x,
                        y,
                        down,
                    },
                );
                changed = true;
            }
            if changed {
                send(&state.socket, RemoteInput::TouchFrame);
            }
        }
    }

    fn pen(&mut self, pdu: PenEventPdu) {
        use PenContactFlags as Flags;
        let state = self.handler.0.lock().unwrap();
        if !self
            .ready
            .is_some_and(RdpInputProtocolVersion::supports_pen)
            || !state.permits(self.session, Capability::Pen)
        {
            return;
        }
        for frame in pdu.frames {
            for contact in frame.contacts {
                let flags = contact.contact_flags;
                if !flags.is_legal() {
                    continue;
                }
                let id = contact.device_id;
                if flags.contains(Flags::CANCELED)
                    || !flags.intersects(Flags::INRANGE | Flags::UP)
                    || contact.x < 0
                    || contact.y < 0
                {
                    self.pens.remove(&id);
                    send(&state.socket, RemoteInput::PenOut(id));
                    continue;
                }
                if flags.contains(Flags::INRANGE) {
                    self.pens.insert(id);
                }
                let fields = contact.fields;
                let buttons = fields.pen_flags.unwrap_or_else(PenFlags::empty);
                send(
                    &state.socket,
                    RemoteInput::Pen {
                        id,
                        x: contact.x as u32,
                        y: contact.y as u32,
                        down: flags.contains(Flags::INCONTACT),
                        pressure: fields
                            .pressure
                            .filter(|&p| p <= 1024)
                            .map(|p| ((p * u32::from(u16::MAX) + 512) / 1024) as u16),
                        tilt: fields
                            .tilt_x
                            .zip(fields.tilt_y)
                            .filter(|(x, y)| (-90..=90).contains(x) && (-90..=90).contains(y))
                            .map(|(x, y)| [x, y]),
                        rotation: fields.rotation.filter(|&r| r < 360),
                        eraser: buttons.intersects(PenFlags::ERASER_PRESSED | PenFlags::INVERTED),
                        barrel: buttons.contains(PenFlags::BARREL_PRESSED),
                    },
                );
                if !flags.contains(Flags::INRANGE) {
                    self.pens.remove(&id);
                    send(&state.socket, RemoteInput::PenOut(id));
                }
            }
        }
    }

    fn close(&mut self) {
        self.ready = None;
        let state = self.handler.0.lock().unwrap();
        if !self.touches.is_empty() && state.permits(self.session, Capability::Touch) {
            send(&state.socket, RemoteInput::TouchCancel);
        }
        self.touches.clear();
        for id in self.pens.drain() {
            if state.permits(self.session, Capability::Pen) {
                send(&state.socket, RemoteInput::PenOut(id));
            }
        }
    }
}

impl RdpServerInputHandler for Handler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let pressed = matches!(event, KeyboardEvent::Pressed { .. });
        let (KeyboardEvent::Pressed {
            code,
            extended,
            extended1: false,
        }
        | KeyboardEvent::Released {
            code,
            extended,
            extended1: false,
        }) = event
        else {
            return;
        };
        // Set 1 shares the basic evdev range, but E0 keys use a separate map.
        let key = Input::Key(match (extended, code) {
            (false, 1..=83 | 86..=88) => code.into(),
            (true, 0x1c) => 96,
            (true, 0x1d) => 97,
            (true, 0x35) => 98,
            (true, 0x37) => 99,
            (true, 0x38) => 100,
            (true, 0x47..=0x49) => u32::from(code) + 31,
            (true, 0x4b) => 105,
            (true, 0x4d) => 106,
            (true, 0x4f..=0x53) => u32::from(code) + 28,
            (true, 0x5b..=0x5d) => u32::from(code) + 34,
            _ => return,
        });
        if let Some(connection) = &mut self.0.lock().unwrap().connection {
            connection.dispatch(if pressed {
                Event::Press(key)
            } else {
                Event::Release(key)
            });
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        use MouseEvent::*;
        let mut state = self.0.lock().unwrap();
        let State {
            socket,
            connection,
            position,
            ..
        } = &mut *state;
        let Some(connection) = connection else { return };
        if !connection.permits(Capability::Pointer) {
            return;
        }
        match event {
            Move { x, y } | Button { x, y, .. } => *position = (x.into(), y.into()),
            RelMove { x, y } | ButtonRel { x, y, .. } => {
                position.0 = position.0.saturating_add_signed(x);
                position.1 = position.1.saturating_add_signed(y);
            }
            HorizontalScroll { value } => {
                return send(
                    socket,
                    RemoteInput::Scroll {
                        x: value.into(),
                        y: 0,
                    },
                );
            }
            VerticalScroll { value } => {
                return send(
                    socket,
                    RemoteInput::Scroll {
                        x: 0,
                        y: -i32::from(value),
                    },
                );
            }
            Scroll { x, y } => {
                return send(
                    socket,
                    RemoteInput::Scroll {
                        x,
                        y: y.saturating_neg(),
                    },
                );
            }
            _ => return,
        }
        send(
            socket,
            RemoteInput::Motion {
                x: position.0,
                y: position.1,
            },
        );
        let (Button {
            button, pressed, ..
        }
        | ButtonRel {
            button, pressed, ..
        }) = event
        else {
            return;
        };
        let code = match button {
            MouseButton::Left => 272,
            MouseButton::Right => 273,
            MouseButton::Middle => 274,
            MouseButton::X1 => 275,
            MouseButton::X2 => 276,
            _ => return,
        };
        let button = Input::Button(code);
        connection.dispatch(if pressed {
            Event::Press(button)
        } else {
            Event::Release(button)
        });
    }
}
