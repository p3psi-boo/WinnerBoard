use std::collections::HashMap;

use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::GlobalList, protocol::wl_shm::Format,
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as Sources,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Manager, Options},
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};
use winnerboard_core::PREVIEW_SIZE;

use super::Host;

pub struct Previews {
    sources: Option<Sources>,
    manager: Option<Manager>,
    handles: HashMap<Handle, Toplevel>,
    // None records a failed attempt until the identifier leaves the visible set.
    attempts: HashMap<String, Option<Capture>>,
}

#[derive(Default)]
struct Toplevel {
    id: String,
    ready: bool,
}

struct Capture {
    session: Session,
    size: Option<[u32; 2]>,
    xrgb: bool,
    pending: Option<(Frame, SlotPool, Buffer)>,
    pixels: Option<Vec<u8>>,
}

impl Capture {
    fn submit(&mut self, shm: &Shm, qh: &QueueHandle<Host>, id: &str) -> Option<()> {
        if self.size != Some(PREVIEW_SIZE)
            || !self.xrgb
            || self.pending.is_some()
            || self.pixels.is_some()
        {
            return None;
        }
        let [width, height] = PREVIEW_SIZE.map(|n| n as i32);
        let mut pool = SlotPool::new((width * height * 4) as usize, shm).ok()?;
        let (buffer, _) = pool
            .create_buffer(width, height, width * 4, Format::Xrgb8888)
            .ok()?;
        let frame = self.session.create_frame(qh, id.to_owned());
        frame.attach_buffer(buffer.wl_buffer());
        frame.damage_buffer(0, 0, width, height);
        frame.capture();
        self.pending = Some((frame, pool, buffer));
        Some(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some((frame, _, _)) = &self.pending {
            frame.destroy();
        }
        self.session.destroy();
    }
}

impl Previews {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<Host>) -> Self {
        let _ = globals.bind::<List, _, _>(qh, 1..=1, ());
        Self {
            sources: globals.bind(qh, 1..=1, ()).ok(),
            manager: globals.bind(qh, 1..=1, ()).ok(),
            handles: HashMap::new(),
            attempts: HashMap::new(),
        }
    }

    pub fn sync(&mut self, ids: &[String], qh: &QueueHandle<Host>) {
        self.attempts.retain(|id, _| ids.contains(id));
        let (Some(sources), Some(manager)) = (&self.sources, &self.manager) else {
            return;
        };
        for (handle, Toplevel { id, ready }) in &self.handles {
            if !ready || id.is_empty() || !ids.contains(id) || self.attempts.contains_key(id) {
                continue;
            }
            let source = sources.create_source(handle, qh, ());
            let session = manager.create_session(&source, Options::empty(), qh, id.clone());
            source.destroy();
            self.attempts.insert(
                id.clone(),
                Some(Capture {
                    session,
                    size: None,
                    xrgb: false,
                    pending: None,
                    pixels: None,
                }),
            );
        }
    }

    pub fn pixels(&self, id: &str) -> Option<&[u8]> {
        self.attempts.get(id)?.as_ref()?.pixels.as_deref()
    }
}

impl Dispatch<List, ()> for Host {
    event_created_child!(Host, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);

    fn event(
        host: &mut Self,
        list: &List,
        event: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            list::Event::Toplevel { toplevel } => {
                host.previews.handles.insert(toplevel, Toplevel::default());
            }
            list::Event::Finished => {
                host.previews.attempts.clear();
                for (handle, _) in host.previews.handles.drain() {
                    handle.destroy();
                }
                list.destroy();
                host.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<Handle, ()> for Host {
    fn event(
        host: &mut Self,
        handle: &Handle,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let previews = &mut host.previews;
        match event {
            handle::Event::Identifier { identifier } => {
                if let Some(window) = previews.handles.get_mut(handle) {
                    window.id = identifier;
                }
            }
            handle::Event::Done => {
                if let Some(window) = previews.handles.get_mut(handle)
                    && !window.ready
                {
                    window.ready = true;
                    host.dirty = true;
                }
            }
            handle::Event::Closed => {
                if let Some(window) = previews.handles.remove(handle) {
                    previews.attempts.remove(&window.id);
                    handle.destroy();
                    host.dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<Session, String> for Host {
    fn event(
        host: &mut Self,
        session: &Session,
        event: session::Event,
        id: &String,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(attempt) = host.previews.attempts.get_mut(id) else {
            return;
        };
        let Some(capture) = attempt.as_mut().filter(|c| c.session == *session) else {
            return;
        };
        match event {
            session::Event::BufferSize { width, height } => capture.size = Some([width, height]),
            session::Event::ShmFormat {
                format: WEnum::Value(Format::Xrgb8888),
            } => capture.xrgb = true,
            session::Event::Done if capture.submit(&host.shm, qh, id).is_some() => {}
            session::Event::Stopped | session::Event::Done => {
                *attempt = None;
                host.dirty = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<Frame, String> for Host {
    fn event(
        host: &mut Self,
        frame: &Frame,
        event: frame::Event,
        id: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(attempt) = host.previews.attempts.get_mut(id) else {
            return;
        };
        let Some(capture) = attempt.as_mut() else {
            return;
        };
        let Some((pending, pool, buffer)) = &mut capture.pending else {
            return;
        };
        if pending != frame {
            return;
        }
        match event {
            frame::Event::Ready => {
                capture.pixels = buffer.canvas(pool).map(|bytes| bytes.to_vec());
                frame.destroy();
                capture.pending = None;
            }
            frame::Event::Failed { .. } => *attempt = None,
            _ => return,
        }
        host.dirty = true;
    }
}

delegate_noop!(Host: ignore Sources);
delegate_noop!(Host: ignore Manager);
delegate_noop!(Host: ignore Source);
