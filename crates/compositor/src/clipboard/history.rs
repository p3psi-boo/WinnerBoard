use super::{Clipboard, Origin, TEXT, TRANSFER_TIMEOUT, valid};
use crate::State;
use smithay::{
    reexports::{
        calloop::{
            Interest, Mode, PostAction, RegistrationToken,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        rustix::{
            fs::{OFlags, fcntl_setfl},
            io::{Errno, read},
            pipe::{PipeFlags, pipe_with},
        },
    },
    wayland::selection::{SelectionSource, data_device::request_data_device_client_selection},
};
use winnerboard_core::{MAX_CLIPBOARD_BYTES, Page};

impl Clipboard {
    pub(super) fn cancel_history_read(&mut self) {
        if let Some(reader) = self.reader.take() {
            self.events.remove(reader);
        }
        if let Some(timer) = self.timer.take() {
            self.events.remove(timer);
        }
    }
}

impl State {
    fn history_available(&self) -> bool {
        !self.lock.active()
            && !self.lock_requested
            && !self.locker_running
            && self.consent.is_none()
            && !self.desktop.rdp_session
            && !self.capture.active()
            && self.remote.as_ref().is_none_or(|r| r.connection.is_none())
    }

    pub(super) fn history_active(&self) -> bool {
        self.desktop.clipboard_history_enabled && self.history_available()
    }

    pub fn set_clipboard_history(&mut self, enabled: bool) {
        if enabled && !self.history_available() {
            return;
        }
        if !enabled {
            self.clear_clip_history();
        }
        self.desktop.clipboard_history_enabled = enabled;
        self.wm.changed = true;
    }

    pub fn clipboard_history(&self) -> Vec<(u32, String)> {
        if self.desktop.page != Page::Clipboard || !self.history_active() {
            return Vec::new();
        }
        self.clipboard
            .history
            .iter()
            .map(|(id, text)| {
                let preview = text
                    .chars()
                    .take(80)
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                (*id, preview)
            })
            .collect()
    }

    pub fn select_clip(&mut self, id: u32) -> bool {
        if self.desktop.page != Page::Clipboard || !self.history_active() {
            return false;
        }
        let Some((_, text)) = self.clipboard.history.iter().find(|(key, _)| *key == id) else {
            return false;
        };
        self.set_clipboard_selection(Origin::History(id), text.as_str().into());
        true
    }

    pub fn remove_clip(&mut self, id: u32) {
        if matches!(self.clipboard.selection, Some((Origin::History(key), _)) if key == id) {
            self.clear_clipboard_selection();
        }
        self.clipboard.history.retain(|(key, _)| *key != id);
        self.wm.changed = true;
    }

    pub fn clear_clip_history(&mut self) {
        self.clipboard.cancel_history_read();
        if matches!(self.clipboard.selection, Some((Origin::History(_), _))) {
            self.clear_clipboard_selection();
        }
        self.clipboard.history.clear();
        self.wm.changed = true;
    }

    pub(crate) fn record_clip(&mut self, mut source: Option<SelectionSource>) {
        if source.is_none() || !self.history_active() {
            return;
        }
        // Smithay installs the new selection only after new_selection returns.
        self.clipboard.timer = self
            .clipboard
            .events
            .insert_source(Timer::immediate(), move |_, _, state| {
                if let Some(source) = source.take()
                    && state.history_active()
                    && let Some(reader) = state.read_clip(source)
                {
                    state.clipboard.reader = Some(reader);
                    return TimeoutAction::ToDuration(TRANSFER_TIMEOUT);
                }
                state.clipboard.timer = None;
                state.clipboard.cancel_history_read();
                TimeoutAction::Drop
            })
            .ok();
    }

    fn read_clip(&self, source: SelectionSource) -> Option<RegistrationToken> {
        let types = source.mime_types();
        if types.iter().any(|mime| {
            let mime = mime.to_ascii_lowercase();
            ["password", "sensitive", "secret", "concealed"]
                .iter()
                .any(|mark| mime.contains(mark))
        }) {
            return None;
        }
        let mime = TEXT
            .into_iter()
            .find(|mime| types.iter().any(|s| s == mime))?;
        let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).ok()?;
        fcntl_setfl(&reader, OFlags::NONBLOCK).ok()?;
        request_data_device_client_selection(&self.seat, mime.into(), writer).ok()?;
        let mut buf = [0; MAX_CLIPBOARD_BYTES + 1];
        let mut used = 0;
        self.clipboard
            .events
            .insert_source(
                Generic::new(reader, Interest::READ, Mode::Level),
                move |_, fd, state| {
                    match read(&**fd, &mut buf[used..]) {
                        Ok(0) => {
                            if state.history_active()
                                && let Ok(text) = str::from_utf8(&buf[..used])
                                && valid(text)
                            {
                                let clipboard = &mut state.clipboard;
                                clipboard.history.retain(|(_, old)| old != text);
                                clipboard.last_id = clipboard.last_id.wrapping_add(1).max(1);
                                clipboard
                                    .history
                                    .insert(0, (clipboard.last_id, text.into()));
                                clipboard.history.truncate(5);
                                state.wm.changed = true;
                            }
                        }
                        Ok(n) if used + n <= MAX_CLIPBOARD_BYTES => {
                            used += n;
                            return Ok(PostAction::Continue);
                        }
                        Err(Errno::AGAIN | Errno::INTR) => return Ok(PostAction::Continue),
                        _ => {}
                    }
                    state.clipboard.reader = None;
                    state.clipboard.cancel_history_read();
                    Ok(PostAction::Remove)
                },
            )
            .ok()
    }
}
