use std::{
    collections::HashMap,
    os::unix::net::UnixDatagram,
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::Notice;
use winnerboard_session::Event;
use zbus::{
    Connection, Message, ObjectServer,
    blocking::connection::Builder,
    fdo,
    message::Header,
    names::{InterfaceName, MemberName},
    object_server::{DispatchResult2, Interface, SignalEmitter},
    zvariant::{OwnedValue, Type, Value},
};

const LIMIT: usize = 12;
const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

struct Active {
    notice: Notice,
    tag: Option<String>,
    resident: bool,
    deadline: Option<Instant>,
}

enum Command {
    Notify(Active, i32, SyncSender<u32>),
    Invoke(u32, String),
    Close(u32, u32),
    Stop,
}

pub struct Notifications(SyncSender<Command>);

impl Notifications {
    pub fn invoke(&self, id: u32, key: String) {
        let _ = self.0.send(Command::Invoke(id, key));
    }

    pub fn dismiss(&self, id: u32) {
        let _ = self.0.send(Command::Close(id, 2));
    }
}

impl Drop for Notifications {
    fn drop(&mut self) {
        let _ = self.0.send(Command::Stop);
    }
}

struct Server(SyncSender<Command>);

#[derive(serde::Deserialize, Type)]
struct Notify<'a> {
    app_name: &'a str,
    replaces_id: u32,
    _app_icon: &'a str,
    summary: &'a str,
    body: &'a str,
    actions: Vec<&'a str>,
    hints: HashMap<&'a str, Value<'a>>,
    expire_timeout: i32,
}

// #[zbus::interface] would advertise a single struct instead of Notify's eight arguments.
#[zbus::export::async_trait::async_trait]
impl Interface for Server {
    fn name() -> InterfaceName<'static> {
        InterfaceName::from_static_str_unchecked(NAME)
    }

    fn spawn_tasks_for_methods(&self) -> bool {
        false
    }

    fn call<'a>(
        &'a self,
        _: &'a ObjectServer,
        connection: &'a Connection,
        message: &'a Message,
        name: MemberName<'a>,
    ) -> DispatchResult2<'a> {
        match name.as_str() {
            "GetCapabilities" => DispatchResult2::new_async(connection, message, async {
                Ok::<_, fdo::Error>(vec!["body", "actions"])
            }),
            "GetServerInformation" => DispatchResult2::new_async(connection, message, async {
                Ok::<_, fdo::Error>((
                    "WinnerBoard",
                    "WinnerBoard",
                    env!("CARGO_PKG_VERSION"),
                    "1.2",
                ))
            }),
            "Notify" => DispatchResult2::new_async(connection, message, async move {
                self.notify(message.body().deserialize()?)
            }),
            "CloseNotification" => DispatchResult2::new_async(connection, message, async move {
                self.0
                    .send(Command::Close(message.body().deserialize()?, 3))
                    .map_err(|_| fdo::Error::Failed("Service stopped".into()))
            }),
            _ => DispatchResult2::NotFound,
        }
    }

    fn call_mut<'a>(
        &'a mut self,
        _: &'a ObjectServer,
        _: &'a Connection,
        _: &'a Message,
        _: MemberName<'a>,
    ) -> DispatchResult2<'a> {
        DispatchResult2::NotFound
    }

    async fn get(
        &self,
        _: &str,
        _: &ObjectServer,
        _: &Connection,
        _: Option<&Header<'_>>,
        _: &SignalEmitter<'_>,
    ) -> Option<fdo::Result<OwnedValue>> {
        None
    }

    async fn get_all(
        &self,
        _: &ObjectServer,
        _: &Connection,
        _: Option<&Header<'_>>,
        _: &SignalEmitter<'_>,
    ) -> fdo::Result<HashMap<String, OwnedValue>> {
        Ok(HashMap::new())
    }

    async fn set_mut(
        &mut self,
        _: &str,
        _: &Value<'_>,
        _: &ObjectServer,
        _: &Connection,
        _: Option<&Header<'_>>,
        _: &SignalEmitter<'_>,
    ) -> Option<fdo::Result<()>> {
        None
    }

    fn introspect_to_writer(&self, writer: &mut dyn std::fmt::Write, level: usize) {
        writeln!(
            writer,
            r#"{:level$}<interface name="{NAME}">
    <method name="GetCapabilities">
      <arg type="as" direction="out"/>
    </method>
    <method name="GetServerInformation">
      <arg name="name" type="s" direction="out"/>
      <arg name="vendor" type="s" direction="out"/>
      <arg name="version" type="s" direction="out"/>
      <arg name="spec_version" type="s" direction="out"/>
    </method>
    <method name="Notify">
      <arg name="app_name" type="s" direction="in"/>
      <arg name="replaces_id" type="u" direction="in"/>
      <arg name="app_icon" type="s" direction="in"/>
      <arg name="summary" type="s" direction="in"/>
      <arg name="body" type="s" direction="in"/>
      <arg name="actions" type="as" direction="in"/>
      <arg name="hints" type="a{{sv}}" direction="in"/>
      <arg name="expire_timeout" type="i" direction="in"/>
      <arg type="u" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg name="id" type="u" direction="in"/>
    </method>
    <signal name="ActionInvoked">
      <arg name="id" type="u"/>
      <arg name="action_key" type="s"/>
    </signal>
    <signal name="NotificationClosed">
      <arg name="id" type="u"/>
      <arg name="reason" type="u"/>
    </signal>
  </interface>"#,
            ""
        )
        .unwrap();
    }
}

impl Server {
    fn notify(&self, request: Notify<'_>) -> fdo::Result<u32> {
        let hints = request.hints;
        let tag = [
            "x-dunst-stack-tag",
            "x-canonical-private-synchronous",
            "synchronous",
            "x-winnerboard-task-tag",
            "task-tag",
        ]
        .iter()
        .find_map(|name| match hints.get(name) {
            Some(Value::Str(tag)) if !tag.is_empty() && tag.len() <= 256 => Some(tag.to_string()),
            _ => None,
        });
        let mut notice = Notice {
            // Budget for the widest ID before the worker assigns or reuses one.
            id: u32::MAX,
            app: request.app_name.chars().take(64).collect(),
            summary: request.summary.chars().take(160).collect(),
            body: String::new(),
            urgency: match hints.get("urgency") {
                Some(Value::U8(level @ 0..=2)) => *level,
                _ => 1,
            },
            progress: match hints.get("value") {
                Some(Value::U8(value)) => Some((*value).min(100)),
                Some(Value::I32(value)) => Some((*value).clamp(0, 100) as u8),
                Some(Value::U32(value)) => Some((*value).min(100) as u8),
                _ => None,
            },
            actions: Vec::new(),
        };
        // Each replacement must fit its own slot, even with all other slots full.
        const SLOT: usize =
            (winnerboard_core::MAX_SNAPSHOT_SIZE / 2 - br#"{"Notifications":[]}"#.len()) / LIMIT;
        let mut remaining = SLOT
            .checked_sub(
                serde_json::to_vec(&notice)
                    .map_err(|_| fdo::Error::Failed("Invalid notice".into()))?
                    .len()
                    + 1,
            ) // Array separator.
            .ok_or_else(|| fdo::Error::Failed("Notice exceeds snapshot budget".into()))?;
        notice.id = request.replaces_id;
        for [key, label] in request
            .actions
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|[key, _]| !key.is_empty() && key.len() <= 128)
            .take(4)
        {
            let action = ((*key).to_owned(), label.chars().take(64).collect());
            let size = serde_json::to_vec(&action)
                .map_err(|_| fdo::Error::Failed("Invalid action".into()))?
                .len()
                + 1;
            if size <= remaining {
                remaining -= size;
                notice.actions.push(action);
            }
        }
        for ch in request.body.chars().take(512) {
            let size = match ch {
                '"' | '\\' => 2,
                '\x08' | '\t' | '\n' | '\x0c' | '\r' => 2,
                '\0'..='\x1f' => 6,
                _ => ch.len_utf8(),
            };
            if size > remaining {
                break;
            }
            remaining -= size;
            notice.body.push(ch);
        }
        let active = Active {
            tag: tag.filter(|_| notice.app == request.app_name),
            notice,
            resident: matches!(hints.get("resident"), Some(Value::Bool(true))),
            deadline: None,
        };
        let (reply, result) = mpsc::sync_channel(1);
        self.0
            .send(Command::Notify(active, request.expire_timeout, reply))
            .map_err(|_| fdo::Error::Failed("Service stopped".into()))?;
        result
            .recv()
            .map_err(|_| fdo::Error::Failed("Service stopped".into()))
    }
}

pub fn start(channel: UnixDatagram) -> Option<Notifications> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok()?;
    let (tx, rx) = mpsc::sync_channel(32);
    let connection = Builder::address(address.as_str())
        .ok()?
        .serve_at(PATH, Server(tx.clone()))
        .ok()?
        .replace_existing_names(false)
        .name(NAME)
        .ok()?
        .build()
        .ok()?;
    thread::Builder::new()
        .name("notifications".into())
        .spawn(move || {
            let mut active: Vec<Active> = Vec::new();
            let mut next_id = 1u32;
            loop {
                let command = match active
                    .iter()
                    .filter_map(|n| n.deadline.map(|at| (at, n.notice.id)))
                    .min()
                {
                    Some((at, id)) if at <= Instant::now() => Command::Close(id, 1),
                    Some((at, id)) => {
                        match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(command) => command,
                            Err(mpsc::RecvTimeoutError::Timeout) => Command::Close(id, 1),
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    None => match rx.recv() {
                        Ok(command) => command,
                        Err(_) => break,
                    },
                };
                let closed = match command {
                    Command::Stop => break,
                    Command::Close(id, reason) => {
                        let Some(index) = active.iter().position(|n| n.notice.id == id) else {
                            continue;
                        };
                        active.remove(index);
                        Some((id, reason))
                    }
                    Command::Invoke(id, key) => {
                        let Some(index) = active.iter().position(|n| {
                            n.notice.id == id && n.notice.actions.iter().any(|(k, _)| k == &key)
                        }) else {
                            continue;
                        };
                        let _ = connection.emit_signal(
                            None::<&str>,
                            PATH,
                            NAME,
                            "ActionInvoked",
                            &(id, key),
                        );
                        if active[index].resident {
                            continue;
                        }
                        active.remove(index);
                        Some((id, 2u32))
                    }
                    Command::Notify(mut incoming, timeout, reply) => {
                        let notice = &mut incoming.notice;
                        if let Some(index) = active.iter().position(|n| {
                            if notice.id != 0 {
                                n.notice.id == notice.id
                            } else {
                                incoming.tag.is_some()
                                    && incoming.tag == n.tag
                                    && notice.app == n.notice.app
                            }
                        }) {
                            notice.id = active.remove(index).notice.id;
                        } else {
                            while active.iter().any(|n| n.notice.id == next_id) {
                                next_id = next_id.wrapping_add(1).max(1);
                            }
                            notice.id = next_id;
                            next_id = next_id.wrapping_add(1).max(1);
                        }
                        incoming.deadline = match timeout {
                            0 => None,
                            ..0 => Some(Instant::now() + Duration::from_secs(5)),
                            ms => Some(Instant::now() + Duration::from_millis(ms as u64)),
                        };
                        let _ = reply.send(notice.id);
                        let index = active.partition_point(|n| n.notice.urgency > notice.urgency);
                        active.insert(index, incoming);
                        if active.len() > LIMIT {
                            active.pop().map(|n| (n.notice.id, 4u32))
                        } else {
                            None
                        }
                    }
                };
                if let Some(signal) = closed {
                    let _ = connection.emit_signal(
                        None::<&str>,
                        PATH,
                        NAME,
                        "NotificationClosed",
                        &signal,
                    );
                }
                let notices = active.iter().map(|n| n.notice.clone()).collect();
                if let Ok(bytes) = serde_json::to_vec(&Event::Notifications(notices)) {
                    let _ = channel.send(&bytes);
                }
            }
        })
        .ok()?;
    Some(Notifications(tx))
}
