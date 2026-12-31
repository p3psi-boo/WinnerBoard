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
    size: Option<(u32, u32)>,
    xrgb: bool,
    configured: bool,
    ready: bool,
    stopped: bool,
    failed: bool,
}

pub fn run(tx: watch::Sender<Option<BitmapUpdate>>) -> Result<(), Box<dyn Error>> {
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
        Err(env::VarError::NotPresent) => "WB-1".into(),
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
    let (output, _, _) = state
        .outputs
        .iter()
        .find(|(_, name, supported)| *supported && *name == requested && !name.is_empty())
        .ok_or_else(|| format!("unsupported or missing WinnerBoard output: {requested}"))?;
    let source = outputs.create_source(output, &qh, ());
    let session = manager.create_session(&source, Options::empty(), &qh, ());
    source.destroy();
    for (output, _, _) in state.outputs.drain(..) {
        output.release();
    }
    outputs.destroy();
    manager.destroy();

    while !state.stopped {
        while !state.configured && !state.stopped {
            queue.blocking_dispatch(&mut state)?;
        }
        if state.stopped {
            break;
        }
        let Some((width @ 320..=4096, height @ 240..=4096)) = state.size.take() else {
            return Err("invalid WinnerBoard output size".into());
        };
        if !state.xrgb {
            return Err("capture requires Xrgb8888".into());
        }
        state.xrgb = false;
        state.configured = false;
        let stride = width * 4;
        let len = stride * height;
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

        while !state.configured && !state.stopped {
            let frame = session.create_frame(&qh, ());
            frame.attach_buffer(&buffer);
            frame.damage_buffer(0, 0, width as i32, height as i32);
            frame.capture();
            state.ready = false;
            while !state.ready && !state.stopped && !state.failed {
                queue.blocking_dispatch(&mut state)?;
            }
            frame.destroy();
            if state.failed {
                return Err("WinnerBoard frame capture failed".into());
            }
            if !state.stopped && !state.configured {
                let mut pixels = vec![0; len as usize];
                file.read_exact_at(&mut pixels, 0)?;
                tx.send_replace(Some(BitmapUpdate {
                    x: 0,
                    y: 0,
                    width: (width as u16).try_into()?,
                    height: (height as u16).try_into()?,
                    stride: (stride as usize).try_into()?,
                    format: PixelFormat::BgrX32,
                    data: pixels.into(),
                }));
            }
        }
        buffer.destroy();
    }
    session.destroy();
    connection.flush()?;
    Ok(())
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

impl Dispatch<Session, ()> for Capture {
    fn event(
        state: &mut Self,
        _: &Session,
        event: session::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            session::Event::BufferSize { width, height } => state.size = Some((width, height)),
            session::Event::ShmFormat {
                format: WEnum::Value(Format::Xrgb8888),
            } => state.xrgb = true,
            session::Event::Done => state.configured = true,
            session::Event::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<CaptureFrame, ()> for Capture {
    fn event(
        state: &mut Self,
        _: &CaptureFrame,
        event: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            frame::Event::Ready => state.ready = true,
            frame::Event::Failed {
                reason: WEnum::Value(FailureReason::BufferConstraints),
            } if state.configured => state.ready = true,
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
