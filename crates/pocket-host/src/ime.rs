use wayland_client::{
    Connection, Dispatch, QueueHandle, globals::GlobalList, protocol::wl_seat::WlSeat,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{Event, ZwpTextInputV3},
};
use winnerboard_core::Page;

use crate::Host;

#[derive(PartialEq)]
pub struct Field {
    page: Page,
    id: String,
    text: String,
    rect: [i32; 4],
}

impl Field {
    pub fn parse(page: Page, json: &str, [sx, sy]: [f64; 2]) -> Option<Self> {
        let (id, mut text, x, y, w, h) =
            serde_json::from_str::<(String, String, f64, f64, f64, f64)>(json).ok()?;
        if id.is_empty() || text.contains('\0') || w <= 0.0 || h <= 0.0 {
            return None;
        }
        // The protocol limits surrounding text to 4000 UTF-8 bytes.
        let start = text.ceil_char_boundary(text.len().saturating_sub(4000));
        text.drain(..start);
        Some(Self {
            page,
            id,
            text,
            rect: [x * sx, y * sy, w * sx, h * sy].map(|v| v.round() as i32),
        })
    }
}

#[derive(Default)]
struct Pending {
    preedit: String,
    commit: String,
    before: u32,
    after: u32,
}

#[derive(Default)]
pub struct Ime {
    manager: Option<ZwpTextInputManagerV3>,
    input: Option<ZwpTextInputV3>,
    entered: bool,
    active: Option<Field>,
    serial: u32,
    enabled_at: u32,
    pending: Pending,
}

impl Ime {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<Host>) -> Self {
        Self {
            manager: globals.bind(qh, 1..=1, ()).ok(),
            ..Self::default()
        }
    }

    pub fn attach(&mut self, seat: &WlSeat, qh: &QueueHandle<Host>) {
        if let Some(manager) = &self.manager {
            self.input = Some(manager.get_text_input(seat, qh, ()));
        }
    }

    pub fn detach(&mut self) {
        if let Some(input) = self.input.take() {
            input.destroy();
        }
        self.entered = false;
        self.serial = 0;
    }

    pub fn disable(&mut self) -> bool {
        self.pending = Pending::default();
        if self.active.take().is_none() {
            return false;
        }
        if self.entered
            && let Some(input) = &self.input
        {
            input.disable();
            input.commit();
            self.serial = self.serial.wrapping_add(1);
        }
        true
    }
}

impl Host {
    pub fn reset_ime(&mut self) {
        if !self.ime.disable() {
            return;
        }
        if let Err(error) = self.shell.ime("", "", 0, 0) {
            self.error = Some(error);
        }
        self.dirty = true;
    }

    pub fn sync_ime(&mut self) {
        if !self.ime.entered || self.focus.is_none() {
            self.reset_ime();
            return;
        }
        let Some([width, height]) = self.size else {
            return;
        };
        let [sx, sy] = [
            self.destination[0] as f64 / width as f64,
            self.destination[1] as f64 / height as f64,
        ];
        let field = match self.shell.ime_focus([sx, sy]) {
            Ok(Some(field)) => field,
            Ok(None) => return self.reset_ime(),
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        if self
            .ime
            .active
            .as_ref()
            .is_some_and(|old| old.page != field.page || old.id != field.id)
        {
            self.reset_ime();
        }
        if self.ime.active.as_ref() == Some(&field) {
            return;
        }
        let Some(input) = &self.ime.input else { return };
        self.ime.serial = self.ime.serial.wrapping_add(1);
        if self.ime.active.is_none() {
            input.enable();
            self.ime.enabled_at = self.ime.serial;
        }
        let cursor = field.text.len() as i32;
        input.set_surrounding_text(field.text.clone(), cursor, cursor);
        let [x, y, w, h] = field.rect;
        input.set_cursor_rectangle(x, y, w.max(1), h.max(1));
        input.commit();
        self.ime.active = Some(field);
    }
}

wayland_client::delegate_noop!(Host: ignore ZwpTextInputManagerV3);

impl Dispatch<ZwpTextInputV3, ()> for Host {
    fn event(
        host: &mut Self,
        input: &ZwpTextInputV3,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use smithay_client_toolkit::shell::WaylandSurface;
        if host.ime.input.as_ref() != Some(input) {
            return;
        }
        match event {
            Event::Enter { surface } => host.ime.entered = &surface == host.layer.wl_surface(),
            Event::Leave { .. } => {
                host.ime.entered = false;
                host.reset_ime();
            }
            _ if host.ime.active.is_none() => {}
            Event::PreeditString { text, .. } => {
                host.ime.pending.preedit = text.unwrap_or_default()
            }
            Event::CommitString { text } => host.ime.pending.commit = text.unwrap_or_default(),
            Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                host.ime.pending.before = before_length;
                host.ime.pending.after = after_length;
            }
            Event::Done { serial } => {
                host.sync_ime();
                let frame = std::mem::take(&mut host.ime.pending);
                // Smithay uses zero for a concurrent surrounding-text update.
                // Text-input-v3 still requires applying the edit in that case.
                if host.ime.active.is_none()
                    || (serial != 0
                        && serial.wrapping_sub(host.ime.enabled_at)
                            > host.ime.serial.wrapping_sub(host.ime.enabled_at))
                {
                    return;
                }
                if let Err(error) =
                    host.shell
                        .ime(&frame.preedit, &frame.commit, frame.before, frame.after)
                {
                    host.error = Some(error);
                }
                host.dirty = true;
            }
            _ => {}
        }
    }
}
