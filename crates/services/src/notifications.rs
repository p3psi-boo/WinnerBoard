use std::{
    collections::HashMap,
    os::unix::net::UnixDatagram,
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::Notice;
use winnerboard_session::Event;
use zbus::{blocking::connection::Builder, fdo, object_server::SignalEmitter, zvariant::Value};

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

#[zbus::interface(name = "org.freedesktop.Notifications", spawn = false)]
impl Server {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["body", "actions"]
    }

    #[zbus(out_args("name", "vendor", "version", "spec_version"))]
    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        (
            "WinnerBoard",
            "WinnerBoard",
            env!("CARGO_PKG_VERSION"),
            "1.2",
        )
    }

    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: Vec<&str>,
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> fdo::Result<u32> {
        let _ = app_icon;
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
            app: app_name.chars().take(64).collect(),
            summary: summary.chars().take(160).collect(),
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
        notice.id = replaces_id;
        for [key, label] in actions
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
        for ch in body.chars().take(512) {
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
            tag: tag.filter(|_| notice.app == app_name),
            notice,
            resident: matches!(hints.get("resident"), Some(Value::Bool(true))),
            deadline: None,
        };
        let (reply, result) = mpsc::sync_channel(1);
        self.0
            .send(Command::Notify(active, expire_timeout, reply))
            .map_err(|_| fdo::Error::Failed("Service stopped".into()))?;
        result
            .recv()
            .map_err(|_| fdo::Error::Failed("Service stopped".into()))
    }

    fn close_notification(&self, id: u32) -> fdo::Result<()> {
        self.0
            .send(Command::Close(id, 3))
            .map_err(|_| fdo::Error::Failed("Service stopped".into()))
    }

    #[zbus(signal)]
    async fn action_invoked(
        emitter: &SignalEmitter<'_>,
        id: u32,
        action_key: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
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
