use crate::{INPUT_PADDING, Pixels, bgrx, dmabuf};
use bytes::Bytes;
use ironrdp_pdu::geometry::{ExclusiveRectangle, Rectangle};
use memmap2::Mmap;
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, memfd_create};
use std::{
    env,
    error::Error,
    fs::File,
    io,
    os::{fd::AsFd, unix::net::UnixStream},
    sync::Arc,
};
use tokio::sync::watch;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_output::{self, WlOutput},
        wl_registry,
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::ext::{
    image_capture_source::v1::client::{
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
        ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Outputs,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{
            self as frame, ExtImageCopyCaptureFrameV1 as CaptureFrame, FailureReason,
        },
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Manager, Options},
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};

#[derive(Default)]
pub(crate) struct Capture {
    outputs: Vec<(WlOutput, String, bool)>,
    screens: Vec<Screen>,
    resizable: bool,
    resized: bool,
    restart: bool,
}

struct ReadyPixels(Arc<Mmap>);

impl AsRef<[u8]> for ReadyPixels {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

enum Storage {
    Shm(Arc<Mmap>),
    Dma(Arc<dmabuf::Frame>),
}

struct Slot {
    buffer: WlBuffer,
    storage: Storage,
    repair: Option<ExclusiveRectangle>,
}

impl Slot {
    fn free(&mut self) -> bool {
        match &mut self.storage {
            Storage::Shm(map) => Arc::get_mut(map).is_some(),
            Storage::Dma(frame) => Arc::get_mut(frame).is_some(),
        }
    }
}

struct Screen {
    session: Session,
    authorized: Option<[u16; 2]>,
    pending_size: Option<(u32, u32)>,
    size: Option<(u32, u32)>,
    buffers: Vec<Slot>,
    damage: Option<ExclusiveRectangle>,
    frame: Option<CaptureFrame>,
    pixels: Bytes,
    xrgb: bool,
    node: Option<u64>,
    linear: bool,
    configured: bool,
    ready: bool,
    rejected: bool,
    stopped: bool,
    failed: bool,
}

impl Screen {
    fn new(session: Session, authorized: Option<[u16; 2]>) -> Self {
        Self {
            session,
            authorized,
            pending_size: None,
            size: None,
            buffers: Vec::new(),
            damage: None,
            frame: None,
            pixels: Bytes::new(),
            xrgb: false,
            node: None,
            linear: false,
            configured: false,
            ready: false,
            rejected: false,
            stopped: false,
            failed: false,
        }
    }

    fn clear_buffers(&mut self) {
        for slot in self.buffers.drain(..) {
            slot.buffer.destroy();
        }
    }

    fn destroy(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.clear_buffers();
        self.session.destroy();
    }
}

fn shm_slot(
    shm: &WlShm,
    qh: &QueueHandle<Capture>,
    width: u32,
    height: u32,
    full: ExclusiveRectangle,
) -> Result<Slot, Box<dyn Error>> {
    let stride = width * 4;
    let len = stride * height;
    let file = File::from(memfd_create(
        "winnerboard-rdp",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    file.set_len(u64::from(len) + INPUT_PADDING as u64)?;
    fcntl_add_seals(&file, SealFlags::SHRINK)?;
    // SAFETY: the sealed memfd cannot shrink. Only the private WinnerBoard
    // compositor writes it, between capture and ready. We expose slices
    // only after ready and never resubmit a slot while readers hold it.
    let map = unsafe { Mmap::map(&file)? };
    let pool = shm.create_pool(file.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        stride as i32,
        Format::Xrgb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(Slot {
        buffer,
        storage: Storage::Shm(Arc::new(map)),
        repair: Some(full),
    })
}

pub fn run(
    tx: watch::Sender<Option<crate::DesktopFrame>>,
    mut monitors: Vec<[u16; 2]>,
    resizable: bool,
    mut vaapi: Vec<String>,
) -> Result<(), Box<dyn Error>> {
    if env::var_os("WAYLAND_SOCKET").as_deref() != Some("0".as_ref()) {
        return Err("expected WinnerBoard --capture-client".into());
    }
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    if !socket.peer_addr()?.is_unnamed() || !socket.local_addr()?.is_unnamed() {
        return Err("expected a private WinnerBoard socket pair".into());
    }
    let connection = Connection::from_socket(socket)?;
    let (globals, mut queue) = registry_queue_init::<Capture>(&connection)?;
    let qh = queue.handle();
    let outputs: Outputs = globals.bind(&qh, 1..=1, ())?;
    let manager: Manager = globals.bind(&qh, 1..=1, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
    let requested = match env::var("WINNERBOARD_RDP_OUTPUT") {
        Ok(name) => name,
        Err(env::VarError::NotPresent) if monitors.is_empty() => "WB-1".into(),
        Err(error) => return Err(error.into()),
    };
    let mut state = Capture::default();
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" && global.version >= 4 {
            let output =
                globals
                    .registry()
                    .bind::<WlOutput, _, _>(global.name, 4, &qh, global.name);
            state.outputs.push((output, String::new(), false));
        }
    }
    queue.roundtrip(&mut state)?;
    let multi = !monitors.is_empty();
    state.resizable = multi && resizable;
    let names = if multi {
        requested.split(',').collect::<Vec<_>>()
    } else {
        vec![requested.as_str()]
    };
    if multi
        && (names.len() != monitors.len()
            || names
                .iter()
                .enumerate()
                .any(|(i, name)| *name != format!("WB-{}", i + 1)))
    {
        return Err("invalid WinnerBoard monitor outputs".into());
    }
    let mut selected = Vec::new();
    for name in names {
        let mut matches = state
            .outputs
            .iter()
            .filter(|(_, candidate, _)| candidate == name && !name.is_empty());
        let Some((output, _, true)) = matches.next() else {
            return Err(format!("unsupported or missing WinnerBoard output: {name}").into());
        };
        if matches.next().is_some() {
            return Err(format!("ambiguous WinnerBoard output: {name}").into());
        }
        selected.push(output);
    }
    let mut fallback_source = None;
    for (index, output) in selected.into_iter().enumerate() {
        let source = outputs.create_source(output, &qh, ());
        let session = manager.create_session(&source, Options::empty(), &qh, index);
        if !multi && !vaapi.is_empty() {
            fallback_source = Some(source);
        } else {
            source.destroy();
        }
        state
            .screens
            .push(Screen::new(session, monitors.get(index).copied()));
    }
    for (output, _, _) in state.outputs.drain(..) {
        output.release();
    }
    outputs.destroy();

    let mut sequence = 0u64;
    let mut dma = None;
    loop {
        queue.blocking_dispatch(&mut state)?;
        // One compositor transaction can span several Wayland reads.
        if state.resized {
            queue.roundtrip(&mut state)?;
            state.resized = false;
            for (screen, monitor) in state.screens.iter().zip(&mut monitors) {
                let (w, h) = screen.size.ok_or("missing WinnerBoard output size")?;
                *monitor = [w.try_into()?, h.try_into()?];
            }
        }
        let layout = if multi {
            Some(
                winnerboard_core::rdp_desktop_size(&monitors)
                    .ok_or("invalid WinnerBoard monitor layout")?,
            )
        } else {
            None
        };
        let mut changed: Option<ExclusiveRectangle> = None;
        for (index, screen) in state.screens.iter_mut().enumerate() {
            if screen.failed || (multi && screen.stopped) {
                return Err(format!(
                    "WinnerBoard capture failed or stopped on output {}",
                    index + 1
                )
                .into());
            }
            if screen.stopped {
                screen.destroy();
                connection.flush()?;
                return Ok(());
            }
            if state.restart
                && let Some(source) = fallback_source.take()
            {
                // A new session guarantees the next SHM frame covers the entire desktop.
                state.restart = false;
                dma = None;
                screen.destroy();
                *screen = Screen::new(
                    manager.create_session(&source, Options::empty(), &qh, index),
                    None,
                );
                source.destroy();
                continue;
            }
            if screen.ready {
                screen.ready = false;
                if let Some(frame) = screen.frame.take() {
                    frame.destroy();
                }
            } else if screen.frame.is_some() || !screen.configured {
                continue;
            }
            let Some((width @ 320..=4096, height @ 240..=4096)) = screen.size else {
                return Err("invalid WinnerBoard output size".into());
            };
            let full = ExclusiveRectangle {
                left: 0,
                top: 0,
                right: width as u16,
                bottom: height as u16,
            };
            if screen.configured {
                screen.configured = false;
                screen.clear_buffers();
                if !multi
                    && !vaapi.is_empty()
                    && screen.linear
                    && let Some(node) = screen.node
                {
                    dma = dmabuf::Pool::new(&connection, &globals, &qh, &vaapi, node);
                }
                vaapi.clear();
            } else if !screen.rejected {
                let mut damage = screen.damage.take().unwrap_or_else(|| full.clone());
                let (latest, older) = screen.buffers.split_last_mut().unwrap();
                if let Storage::Shm(map) = &latest.storage {
                    screen.pixels = Bytes::from_owner(ReadyPixels(map.clone()));
                    for slot in older.iter_mut() {
                        slot.repair = Some(
                            slot.repair
                                .as_ref()
                                .map_or_else(|| damage.clone(), |r| r.union(&damage)),
                        );
                    }
                }
                if multi {
                    let x = monitors[..index].iter().map(|m| m[0]).sum::<u16>();
                    damage.left += x;
                    damage.right += x;
                    changed = Some(changed.map_or_else(|| damage.clone(), |r| r.union(&damage)));
                } else {
                    sequence = sequence.wrapping_add(1);
                    tx.send_modify(|current| {
                        // Release the superseded watch value before checking for pinned slots.
                        *current = None;
                        let pixels = match &latest.storage {
                            Storage::Dma(slot) => Pixels::Dma(slot.clone()),
                            Storage::Shm(_) => {
                                let mut pixels = std::mem::take(&mut screen.pixels);
                                if older.len() == 2 && !older.iter_mut().any(Slot::free) {
                                    pixels = Bytes::copy_from_slice(&pixels);
                                }
                                Pixels::Bitmap(bgrx(width as u16, height as u16, pixels))
                            }
                        };
                        *current = Some(crate::DesktopFrame {
                            pixels,
                            monitors: Vec::new(),
                            damage: Some((sequence, damage)),
                        });
                    });
                }
            }
            if let Some(pool) = &dma
                && (screen.rejected
                    || screen.node != Some(pool.node)
                    || !screen.linear
                    || screen.buffers.last().is_some_and(
                        |slot| matches!(&slot.storage, Storage::Dma(frame) if !frame.enabled()),
                    ))
            {
                dma = None;
                screen.clear_buffers();
            }
            if let Some(free) = screen.buffers.iter_mut().position(Slot::free) {
                let last = screen.buffers.len() - 1;
                screen.buffers.swap(free, last);
            } else if screen.buffers.len() < 3
                && let Some((buffer, slot)) =
                    dma.as_mut().and_then(|pool| pool.allocate(width, height))
            {
                screen.buffers.push(Slot {
                    buffer,
                    storage: Storage::Dma(slot),
                    repair: Some(full),
                });
            } else {
                if dma.take().is_some() {
                    screen.clear_buffers();
                }
                screen
                    .buffers
                    .push(shm_slot(&shm, &qh, width, height, full)?);
            }
            screen.rejected = false;
            screen.damage = None;
            let frame = screen.session.create_frame(&qh, (index, (width, height)));
            let slot = screen.buffers.last_mut().unwrap();
            frame.attach_buffer(&slot.buffer);
            if let Some(rect) = slot.repair.take() {
                frame.damage_buffer(
                    rect.left.into(),
                    rect.top.into(),
                    rect.width().into(),
                    rect.height().into(),
                );
            }
            frame.capture();
            screen.frame = Some(frame);
        }
        let (Some(damage), Some([width, height])) = (changed, layout) else {
            continue;
        };
        if state.screens.iter().any(|screen| screen.pixels.is_empty()) {
            continue;
        }
        let stride = usize::from(width) * 4;
        let mut pixels = vec![0; stride * usize::from(height) + INPUT_PADDING];
        let mut x = 0;
        for (screen, [w, _]) in state.screens.iter().zip(&monitors) {
            let bytes = usize::from(*w) * 4;
            for (dst, src) in pixels
                .chunks_exact_mut(stride)
                .zip(screen.pixels.chunks_exact(bytes))
            {
                dst[x..x + bytes].copy_from_slice(src);
            }
            x += bytes;
        }
        sequence = sequence.wrapping_add(1);
        tx.send_replace(Some(crate::DesktopFrame {
            damage: Some((sequence, damage)),
            monitors: monitors.clone(),
            pixels: Pixels::Bitmap(bgrx(width, height, pixels.into())),
        }));
    }
}

impl Dispatch<WlCallback, ()> for Capture {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.restart = true;
    }
}

impl Dispatch<WlOutput, u32> for Capture {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, name, supported)) = state.outputs.iter_mut().find(|(o, _, _)| o == output)
        else {
            return;
        };
        match event {
            wl_output::Event::Geometry { make, model, .. } => {
                *supported = make == "WinnerBoard"
                    && matches!(model.as_str(), "Virtual" | "Nested" | "Physical");
            }
            wl_output::Event::Name { name: value } => *name = value,
            _ => {}
        }
    }
}

impl Dispatch<Session, usize> for Capture {
    fn event(
        state: &mut Self,
        session: &Session,
        event: session::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let screen = &mut state.screens[*index];
        if &screen.session != session {
            return;
        }
        match event {
            session::Event::BufferSize { width, height } => {
                if let Some([w, h]) = screen.authorized
                    && (!state.resizable || screen.size.is_none())
                {
                    screen.failed |= (width, height) != (u32::from(w), u32::from(h));
                }
                screen.pending_size = Some((width, height));
                screen.node = None;
                screen.linear = false;
            }
            session::Event::ShmFormat {
                format: WEnum::Value(Format::Xrgb8888),
            } => screen.xrgb = true,
            session::Event::DmabufDevice { device } => {
                screen.node = device.try_into().ok().map(u64::from_ne_bytes);
            }
            session::Event::DmabufFormat { format, modifiers }
                if format == gbm::Format::Xrgb8888 as u32 =>
            {
                screen.linear |= modifiers.as_chunks::<8>().0.contains(&[0; 8]);
            }
            session::Event::Done => {
                screen.failed |= !screen.xrgb || screen.pending_size.is_none();
                screen.xrgb = false;
                if screen.size != screen.pending_size {
                    state.resized |= state.resizable && screen.size.is_some();
                    screen.pixels = Bytes::new();
                }
                screen.size = screen.pending_size.take();
                screen.configured = true;
            }
            session::Event::Stopped => screen.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<CaptureFrame, (usize, (u32, u32))> for Capture {
    fn event(
        state: &mut Self,
        frame: &CaptureFrame,
        event: frame::Event,
        &(index, size): &(usize, (u32, u32)),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let resizable = state.resizable;
        let state = &mut state.screens[index];
        if state.frame.as_ref() != Some(frame) {
            return;
        }
        match event {
            frame::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                let Some((w, h)) = state.size else { return };
                if x < 0
                    || y < 0
                    || width <= 0
                    || height <= 0
                    || x.saturating_add(width) > w as i32
                    || y.saturating_add(height) > h as i32
                {
                    state.failed = true;
                    return;
                }
                let rect = ExclusiveRectangle {
                    left: x as u16,
                    top: y as u16,
                    right: (x + width) as u16,
                    bottom: (y + height) as u16,
                };
                state.damage = Some(
                    state
                        .damage
                        .take()
                        .map_or_else(|| rect.clone(), |old| old.union(&rect)),
                );
            }
            frame::Event::Ready => {
                // A same-size request accepted after Done has already consumed
                // the compositor's full damage for this configuration.
                if state.configured && state.size == Some(size) {
                    state.configured = false;
                    state.damage = None;
                }
                state.ready = true;
            }
            frame::Event::Failed {
                reason: WEnum::Value(FailureReason::BufferConstraints),
            } if resizable
                || state.configured
                || state
                    .buffers
                    .last()
                    .is_some_and(|s| matches!(s.storage, Storage::Dma(_))) =>
            {
                state.rejected = true;
                state.ready = true;
            }
            frame::Event::Failed {
                reason: WEnum::Value(FailureReason::Stopped),
            } => state.stopped = true,
            frame::Event::Failed { .. } => state.failed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Capture {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            state.outputs.retain(|(output, _, _)| {
                if output.data::<u32>() == Some(&name) {
                    output.release();
                    return false;
                }
                true
            });
        }
    }
}

delegate_noop!(Capture: ignore Outputs);
delegate_noop!(Capture: ignore Manager);
delegate_noop!(Capture: ignore Source);
delegate_noop!(Capture: ignore WlShm);
delegate_noop!(Capture: ignore WlShmPool);
delegate_noop!(Capture: ignore WlBuffer);
