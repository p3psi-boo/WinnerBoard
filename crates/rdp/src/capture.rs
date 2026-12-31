use ironrdp_server::{BitmapUpdate, PixelFormat};
use rustix::fs::{MemfdFlags, memfd_create};
use std::{
    env,
    error::Error,
    fs::File,
    io,
    os::{
        fd::AsFd,
        unix::{fs::FileExt, net::UnixStream},
    },
};
use tokio::sync::watch;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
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
struct Capture {
    outputs: Vec<(WlOutput, String, bool)>,
    screens: Vec<Screen>,
    resizable: bool,
    resized: bool,
}

struct Screen {
    session: Session,
    authorized: Option<[u16; 2]>,
    pending_size: Option<(u32, u32)>,
    size: Option<(u32, u32)>,
    buffer: Option<(WlBuffer, File)>,
    frame: Option<CaptureFrame>,
    pixels: Vec<u8>,
    xrgb: bool,
    configured: bool,
    ready: bool,
    rejected: bool,
    stopped: bool,
    failed: bool,
}

pub fn run(
    tx: watch::Sender<Option<crate::DesktopFrame>>,
    mut monitors: Vec<[u16; 2]>,
    resizable: bool,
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
    for (index, output) in selected.into_iter().enumerate() {
        let source = outputs.create_source(output, &qh, ());
        let session = manager.create_session(&source, Options::empty(), &qh, index);
        source.destroy();
        state.screens.push(Screen {
            session,
            authorized: monitors.get(index).copied(),
            pending_size: None,
            size: None,
            buffer: None,
            frame: None,
            pixels: Vec::new(),
            xrgb: false,
            configured: false,
            ready: false,
            rejected: false,
            stopped: false,
            failed: false,
        });
    }
    for (output, _, _) in state.outputs.drain(..) {
        output.release();
    }
    outputs.destroy();
    manager.destroy();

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
        let mut changed = false;
        for (index, screen) in state.screens.iter_mut().enumerate() {
            if screen.failed || (multi && screen.stopped) {
                return Err(format!(
                    "WinnerBoard capture failed or stopped on output {}",
                    index + 1
                )
                .into());
            }
            if screen.stopped {
                if let Some(frame) = screen.frame.take() {
                    frame.destroy();
                }
                if let Some((buffer, _)) = screen.buffer.take() {
                    buffer.destroy();
                }
                screen.session.destroy();
                connection.flush()?;
                return Ok(());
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
            let stride = width * 4;
            let len = stride * height;
            if screen.configured {
                screen.configured = false;
                if let Some((buffer, _)) = screen.buffer.take() {
                    buffer.destroy();
                }
                let file = File::from(memfd_create("winnerboard-rdp", MemfdFlags::CLOEXEC)?);
                file.set_len(len.into())?;
                let pool = shm.create_pool(file.as_fd(), len as i32, &qh, ());
                let buffer = pool.create_buffer(
                    0,
                    width as i32,
                    height as i32,
                    stride as i32,
                    Format::Xrgb8888,
                    &qh,
                    (),
                );
                pool.destroy();
                screen.buffer = Some((buffer, file));
            } else if !screen.rejected {
                let (_, file) = screen.buffer.as_ref().unwrap();
                screen.pixels.resize(len as usize, 0);
                file.read_exact_at(&mut screen.pixels, 0)?;
                changed = true;
            }
            screen.rejected = false;
            let frame = screen.session.create_frame(&qh, index);
            frame.attach_buffer(&screen.buffer.as_ref().unwrap().0);
            frame.damage_buffer(0, 0, width as i32, height as i32);
            frame.capture();
            screen.frame = Some(frame);
        }
        if !changed || state.screens.iter().any(|screen| screen.pixels.is_empty()) {
            continue;
        }
        let (width, height, pixels) = if let Some([width, height]) = layout {
            let stride = usize::from(width) * 4;
            let mut pixels = vec![0; stride * usize::from(height)];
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
            (width, height, pixels)
        } else {
            let screen = &mut state.screens[0];
            let (width, height) = screen.size.unwrap();
            (
                width as u16,
                height as u16,
                std::mem::take(&mut screen.pixels),
            )
        };
        tx.send_replace(Some(crate::DesktopFrame {
            monitors: monitors.clone(),
            bitmap: BitmapUpdate {
                x: 0,
                y: 0,
                width: width.try_into()?,
                height: height.try_into()?,
                stride: (usize::from(width) * 4).try_into()?,
                format: PixelFormat::BgrX32,
                data: pixels.into(),
            },
        }));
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
        _: &Session,
        event: session::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let screen = &mut state.screens[*index];
        match event {
            session::Event::BufferSize { width, height } => {
                if let Some([w, h]) = screen.authorized
                    && (!state.resizable || screen.size.is_none())
                {
                    screen.failed |= (width, height) != (u32::from(w), u32::from(h));
                }
                screen.pending_size = Some((width, height));
            }
            session::Event::ShmFormat {
                format: WEnum::Value(Format::Xrgb8888),
            } => screen.xrgb = true,
            session::Event::Done => {
                screen.failed |= !screen.xrgb || screen.pending_size.is_none();
                screen.xrgb = false;
                if screen.size != screen.pending_size {
                    state.resized |= state.resizable && screen.size.is_some();
                    screen.pixels.clear();
                    screen.configured = true;
                }
                screen.size = screen.pending_size.take();
                screen.configured |= screen.authorized.is_none();
            }
            session::Event::Stopped => screen.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<CaptureFrame, usize> for Capture {
    fn event(
        state: &mut Self,
        _: &CaptureFrame,
        event: frame::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let resizable = state.resizable;
        let state = &mut state.screens[*index];
        match event {
            frame::Event::Ready => state.ready = true,
            frame::Event::Failed {
                reason: WEnum::Value(FailureReason::BufferConstraints),
            } if resizable || (state.authorized.is_none() && state.configured) => {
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
