use std::os::unix::net::UnixDatagram;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use rustix::net::{RecvFlags, SendFlags, recv, send};
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc::UnboundedSender, oneshot};
use winnerboard_core::{MAX_CLIPBOARD_BYTES, RemoteClipboard};

const TEXT: ClipboardFormatId = ClipboardFormatId::CF_UNICODETEXT;

pub fn factory(socket: UnixDatagram) -> anyhow::Result<Box<dyn CliprdrServerFactory>> {
    Ok(Box::new(Factory {
        // SAFETY: UnixDatagram owns a stable descriptor until AsyncFd drops it.
        socket: Arc::new(unsafe {
            AsyncFd::register_with_interest(socket, tokio::io::Interest::READABLE)?
        }),
        sender: None,
    }))
}

struct Factory {
    socket: Arc<AsyncFd<UnixDatagram>>,
    sender: Option<UnboundedSender<ServerEvent>>,
}

impl CliprdrServerFactory for Factory {}

impl ServerEventSender for Factory {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.sender = Some(sender);
    }
}

impl CliprdrBackendFactory for Factory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend {
            session: Arc::new(Session {
                socket: self.socket.clone(),
                sender: self.sender.clone().expect("server event sender"),
                state: Mutex::default(),
                closed: AtomicBool::new(false),
            }),
            reader: None,
            response: None,
        })
    }
}

#[derive(Default)]
struct State {
    available: bool,
    requested: bool,
    offer: Option<String>,
    accepted: bool,
}

struct Session {
    socket: Arc<AsyncFd<UnixDatagram>>,
    sender: UnboundedSender<ServerEvent>,
    state: Mutex<State>,
    closed: AtomicBool,
}

impl Session {
    fn notify(&self, event: RemoteClipboard) {
        let bytes = serde_json::to_vec(&event).expect("serialize clipboard event");
        if send(self.socket.get_ref(), &bytes, SendFlags::DONTWAIT).is_err() {
            std::process::exit(1);
        }
    }

    fn dispatch(self: &Arc<Self>, message: ClipboardMessage) -> oneshot::Receiver<()> {
        let (completion, done) = oneshot::channel();
        let session = Arc::downgrade(self);
        let _ = self.sender.send(ServerEvent::ClipboardWithValidity {
            message,
            completion,
            is_current: Box::new(move || {
                session
                    .upgrade()
                    .is_some_and(|s| !s.closed.load(Ordering::Acquire))
            }),
        });
        done
    }

    async fn read(self: Arc<Self>) {
        // Use per-call flags: input shares the same open file description.
        let mut buf = vec![0; 6 * MAX_CLIPBOARD_BYTES + 32];
        let receive = |socket: &UnixDatagram, bytes: &mut [u8]| {
            recv(socket, bytes, RecvFlags::DONTWAIT | RecvFlags::TRUNC)
                .map(|(_, len)| len)
                .map_err(std::io::Error::from)
        };
        loop {
            match receive(self.socket.get_ref(), &mut buf) {
                Ok(_) => tokio::task::yield_now().await,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => return,
            }
        }
        self.notify(RemoteClipboard::Ready);
        while let Ok(len) = self
            .socket
            .async_io(tokio::io::Interest::READABLE, |s| receive(s, &mut buf))
            .await
        {
            let command = buf
                .get(..len)
                .and_then(|data| serde_json::from_slice(data).ok());
            let message = {
                let mut state = self.state.lock().unwrap();
                match command {
                    Some(RemoteClipboard::Request) if state.available && !state.requested => {
                        state.requested = true;
                        ClipboardMessage::SendInitiatePaste(TEXT)
                    }
                    Some(RemoteClipboard::Offer(text))
                        if state.offer.is_none()
                            && !text.is_empty()
                            && text.len() <= MAX_CLIPBOARD_BYTES
                            && !text.contains('\0') =>
                    {
                        state.offer = Some(text);
                        state.accepted = false;
                        ClipboardMessage::SendInitiateCopy(vec![ClipboardFormat {
                            id: TEXT,
                            name: None,
                        }])
                    }
                    _ => {
                        self.notify(RemoteClipboard::Failed);
                        continue;
                    }
                }
            };
            if self.dispatch(message).await.is_err() {
                self.notify(RemoteClipboard::Failed);
                return;
            }
        }
    }
}

struct Backend {
    session: Arc<Session>,
    reader: Option<tokio::task::JoinHandle<()>>,
    response: Option<oneshot::Receiver<()>>,
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipboardBackend")
    }
}

ironrdp_core::impl_as_any!(Backend);

impl Drop for Backend {
    fn drop(&mut self) {
        self.session.closed.store(true, Ordering::Release);
        if let Some(reader) = self.reader.take() {
            reader.abort();
            self.session.notify(RemoteClipboard::Closed);
        }
    }
}

impl CliprdrBackend for Backend {
    fn max_message_size(&self) -> Option<usize> {
        Some(8 + 2 * (MAX_CLIPBOARD_BYTES + 1))
    }

    fn temporary_directory(&self) -> &str {
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        self.reader = Some(tokio::spawn(self.session.clone().read()));
    }

    fn on_remote_copy(&mut self, formats: &[ClipboardFormat]) {
        let mut state = self.session.state.lock().unwrap();
        state.available = formats.iter().any(|format| format.id == TEXT);
        state.offer = None;
    }

    fn on_format_list_response(&mut self, ok: bool) {
        let mut state = self.session.state.lock().unwrap();
        state.accepted = ok;
        if !ok && state.offer.take().is_some() {
            self.session.notify(RemoteClipboard::Failed);
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        if self
            .response
            .as_mut()
            .is_some_and(|done| matches!(done.try_recv(), Err(oneshot::error::TryRecvError::Empty)))
        {
            return;
        }
        let mut state = self.session.state.lock().unwrap();
        let response = if request.format == TEXT
            && state.accepted
            && let Some(text) = state.offer.take()
        {
            FormatDataResponse::new_unicode_string(&text)
        } else {
            FormatDataResponse::new_error()
        };
        self.response = Some(
            self.session
                .dispatch(ClipboardMessage::SendFormatData(response)),
        );
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if !std::mem::take(&mut self.session.state.lock().unwrap().requested) {
            return;
        }
        let text = response
            .data()
            .strip_suffix(&[0, 0])
            .filter(|data| !response.is_error() && data.len() % 2 == 0)
            .and_then(|data| {
                let units = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| u16::from_le_bytes(b))
                    .collect::<Vec<_>>();
                String::from_utf16(&units).ok()
            })
            .filter(|text| {
                !text.is_empty() && text.len() <= MAX_CLIPBOARD_BYTES && !text.contains('\0')
            });
        self.session
            .notify(text.map_or(RemoteClipboard::Failed, RemoteClipboard::Received));
    }

    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}
