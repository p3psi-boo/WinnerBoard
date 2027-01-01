mod history;

use crate::{Role, State};
use smithay::{
    delegate_ext_data_control,
    reexports::{
        calloop::{EventLoop, LoopHandle, RegistrationToken},
        rustix::{
            event::{PollFd, PollFlags, poll},
            fs::{OFlags, fcntl_getfl, fcntl_setfl},
            io::{read, write},
            net::{SendFlags, send},
            pipe::{PipeFlags, pipe_with},
        },
        wayland_server::{Client, DisplayHandle, backend::DisconnectReason},
    },
    wayland::selection::{
        data_device::{
            clear_data_device_selection, current_data_device_selection_userdata,
            request_data_device_client_selection, set_data_device_selection,
        },
        ext_data_control::{DataControlHandler, DataControlState},
    },
};
use std::{
    os::{fd::OwnedFd, unix::net::UnixDatagram},
    sync::{Arc, Weak},
    thread,
    time::{Duration, Instant},
};
use winnerboard_core::{MAX_CLIPBOARD_BYTES, Page, RemoteClipboard};

const TRANSFER_TIMEOUT: Duration = Duration::from_secs(3);
const TEXT: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "text/plain; charset=utf-8",
    "UTF8_STRING",
    "text/plain",
];

pub(crate) struct DataControl {
    manager: DataControlState,
    client: Option<Client>,
}

impl DataControl {
    pub(crate) fn new(handle: &DisplayHandle) -> Self {
        Self {
            manager: DataControlState::new::<State, _>(handle, None, |client| {
                client
                    .get_data::<crate::Client>()
                    .is_some_and(|data| data.role == Role::Clipboard)
            }),
            client: None,
        }
    }
}

impl DataControlHandler for State {
    fn data_control_state(&self) -> &DataControlState {
        &self.data_control.manager
    }
}

delegate_ext_data_control!(State);

enum Origin {
    Remote,
    Notification,
    History(u32),
}

pub struct Clipboard {
    events: LoopHandle<'static, State>,
    socket: Option<UnixDatagram>,
    sending: Option<Arc<UnixDatagram>>,
    receiving: Option<Instant>,
    selection: Option<(Origin, Arc<str>)>,
    transfers: Arc<()>,
    history: Vec<(u32, String)>,
    last_id: u32,
    reader: Option<RegistrationToken>,
    timer: Option<RegistrationToken>,
}

impl Clipboard {
    pub fn new(events: &mut EventLoop<'static, State>) -> Self {
        Self {
            events: events.handle(),
            socket: None,
            sending: None,
            receiving: None,
            selection: None,
            transfers: Arc::new(()),
            history: Vec::new(),
            last_id: 0,
            reader: None,
            timer: None,
        }
    }

    pub fn attach(&mut self, socket: UnixDatagram) {
        self.socket = Some(socket);
    }

    pub fn selection_changed(&mut self) {
        self.cancel_history_read();
        self.sending = None;
        self.selection = None;
        // Drain an outstanding reply without overwriting a newer local copy.
        if let Some(deadline) = &mut self.receiving {
            *deadline = Instant::now();
        }
    }

    fn spawn_transfer(&self, task: impl FnOnce() + Send + 'static) {
        if Arc::strong_count(&self.transfers) > 8 {
            return;
        }
        let slot = self.transfers.clone();
        let _ = thread::Builder::new().spawn(move || {
            let _slot = slot;
            task();
        });
    }
}

fn valid(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES && !text.contains('\0')
}

fn transfer(fd: &OwnedFd, flags: PollFlags, mut step: impl FnMut() -> bool) {
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if poll(
            &mut [PollFd::new(fd, flags)],
            Some(&remaining.try_into().unwrap()),
        ) != Ok(1)
            || !step()
        {
            break;
        }
    }
}

impl State {
    pub(crate) fn attach_clipboard_client(&mut self, client: Client) {
        self.disconnect_clipboard_client();
        self.data_control.client = Some(client);
        self.desktop.clipboard_service = true;
        self.wm.changed = true;
    }

    pub(crate) fn disconnect_clipboard_client(&mut self) {
        if let Some(client) = self.data_control.client.take() {
            self.desktop.clipboard_service = false;
            self.wm.changed = true;
            self.handle
                .backend_handle()
                .kill_client(client.id(), DisconnectReason::ConnectionClosed);
        }
    }

    fn clipboard_active(&self) -> bool {
        self.capture.active() && !self.lock.active() && !self.lock_requested
    }

    pub fn copy_notification(&mut self, id: u32) {
        if self.desktop.page != Page::Notifications
            || self.lock.active()
            || self.lock_requested
            || self.locker_running
            || self.consent.is_some()
        {
            return;
        }
        let Some(notice) = self
            .desktop
            .notifications
            .iter()
            .find(|notice| notice.id == id)
        else {
            return;
        };
        let text = notice.text();
        if valid(text) {
            self.set_clipboard_selection(Origin::Notification, text.into());
        }
    }

    fn set_clipboard_selection(&mut self, origin: Origin, text: Arc<str>) {
        self.clipboard.selection_changed();
        set_data_device_selection(
            &self.handle,
            &self.seat,
            TEXT.map(String::from).into(),
            Arc::downgrade(&text),
        );
        self.clipboard.selection = Some((origin, text));
    }

    pub fn close_clipboard(&mut self) {
        if self.consent.as_ref().is_some_and(|dialog| {
            matches!(
                dialog.action,
                winnerboard_core::Action::SendClipboard
                    | winnerboard_core::Action::ReceiveClipboard
            )
        }) {
            self.decide(false);
        }
        self.clipboard.socket = None;
        self.clipboard.sending = None;
        self.clipboard.receiving = None;
        if std::mem::take(&mut self.desktop.clipboard_available) {
            self.wm.changed = true;
        }
        if matches!(self.clipboard.selection, Some((Origin::Remote, _))) {
            self.clear_clipboard_selection();
        }
    }

    pub fn clear_clipboard_selection(&mut self) {
        self.clipboard.selection_changed();
        if current_data_device_selection_userdata(&self.seat).is_some() {
            clear_data_device_selection(&self.handle, &self.seat);
        }
    }

    pub fn clipboard_event(&mut self, event: RemoteClipboard) {
        match event {
            RemoteClipboard::Closed => self.close_clipboard(),
            RemoteClipboard::Ready if self.clipboard.socket.is_some() && !self.lock.active() => {
                self.desktop.clipboard_available = true;
                self.wm.changed = true;
            }
            RemoteClipboard::Failed => self.clipboard.receiving = None,
            RemoteClipboard::Received(text)
                if self
                    .clipboard
                    .receiving
                    .take()
                    .is_some_and(|end| Instant::now() < end)
                    && self.clipboard_active()
                    && valid(&text) =>
            {
                self.set_clipboard_selection(Origin::Remote, text.into());
            }
            _ => {}
        }
    }

    pub fn receive_clipboard(&mut self) {
        if self.desktop.clipboard_available
            && self.clipboard_active()
            && self
                .clipboard
                .receiving
                .is_none_or(|deadline| Instant::now() >= deadline)
            && let Some(socket) = &self.clipboard.socket
            && let Ok(request) = serde_json::to_vec(&RemoteClipboard::Request)
            && send(socket, &request, SendFlags::DONTWAIT).is_ok()
        {
            self.clipboard.receiving = Some(Instant::now() + Duration::from_secs(10));
        }
    }

    pub fn send_clipboard(&mut self) {
        if !self.desktop.clipboard_available || !self.clipboard_active() {
            return;
        }
        self.clipboard.sending = None;
        let Some(socket) = self
            .clipboard
            .socket
            .as_ref()
            .and_then(|s| s.try_clone().ok())
        else {
            return;
        };
        for mime in TEXT {
            let Ok((reader, writer)) = pipe_with(PipeFlags::CLOEXEC) else {
                return;
            };
            if request_data_device_client_selection(&self.seat, mime.into(), writer).is_err() {
                continue;
            }
            let socket = Arc::new(socket);
            let pending = Arc::downgrade(&socket);
            self.clipboard.sending = Some(socket);
            self.clipboard.spawn_transfer(move || {
                let mut buf = [0; MAX_CLIPBOARD_BYTES + 1];
                let mut used = 0;
                transfer(&reader, PollFlags::IN, || {
                    if pending.strong_count() == 0 {
                        return false;
                    }
                    let Ok(n) = read(&reader, &mut buf[used..]) else {
                        return false;
                    };
                    used += n;
                    if n != 0 {
                        return used <= MAX_CLIPBOARD_BYTES;
                    }
                    if let Ok(text) = str::from_utf8(&buf[..used])
                        && valid(text)
                        && let Ok(packet) = serde_json::to_vec(&RemoteClipboard::Offer(text.into()))
                        && let Some(socket) = pending.upgrade()
                    {
                        let _ = send(socket.as_ref(), &packet, SendFlags::DONTWAIT);
                    }
                    false
                });
            });
            break;
        }
    }

    pub fn paste_clipboard(&self, mime: &str, fd: OwnedFd, selection: Weak<str>) {
        if self.lock.active() || self.lock_requested || self.locker_running || !TEXT.contains(&mime)
        {
            return;
        }
        let Some((origin, current)) = &self.clipboard.selection else {
            return;
        };
        if !Weak::ptr_eq(&selection, &Arc::downgrade(current))
            || matches!(origin, Origin::Remote) && !self.capture.active()
            || matches!(origin, Origin::History(_)) && !self.history_active()
        {
            return;
        }
        self.clipboard.spawn_transfer(move || {
            let Ok(flags) = fcntl_getfl(&fd) else { return };
            if fcntl_setfl(&fd, flags | OFlags::NONBLOCK).is_err() {
                return;
            }
            let mut offset = 0;
            transfer(&fd, PollFlags::OUT, || {
                let Some(text) = selection.upgrade() else {
                    return false;
                };
                let Ok(n) = write(&fd, &text.as_bytes()[offset..]) else {
                    return false;
                };
                offset += n;
                n != 0 && offset < text.len()
            });
        });
    }
}
