use gbm::{BufferObjectFlags, Device, Format, Modifier};
use ironrdp_server::{BitmapUpdate, DesktopSize};
use memmap2::{Mmap, MmapOptions};
use rustix::{
    io::{Errno, retry_on_intr},
    ioctl::{Setter, ioctl, opcode},
};
use std::{
    fs::File,
    io,
    os::{
        fd::AsFd,
        unix::fs::{FileTypeExt, MetadataExt},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, delegate_noop, event_created_child,
    globals::GlobalList, protocol::wl_buffer::WlBuffer,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self as params, ZwpLinuxBufferParamsV1 as Params},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1 as Dmabuf,
};

pub(crate) struct Frame {
    pub(crate) size: DesktopSize,
    pub(crate) file: File,
    pub(crate) bytes: u32,
    pub(crate) stride: u32,
    map: Mmap,
    shared: Arc<Shared>,
}

pub(crate) struct Pool {
    pub(crate) node: u64,
    device: Device<File>,
    manager: Dmabuf,
    queue: EventQueue<Allocation>,
    shared: Arc<Shared>,
}

struct Shared {
    path: String,
    disabled: AtomicBool,
    connection: Connection,
    capture: QueueHandle<crate::capture::Capture>,
    downloads: mpsc::Sender<Download>,
}

struct Download {
    frame: Arc<Frame>,
    reply: oneshot::Sender<io::Result<BitmapUpdate>>,
}

struct PendingRead<'a>(Option<&'a Frame>);

impl Drop for PendingRead<'_> {
    fn drop(&mut self) {
        if let Some(frame) = self.0 {
            frame.disable();
        }
    }
}

struct Allocation(Option<WlBuffer>);

const READ: u64 = 1;
const WRITE: u64 = 2;
const END: u64 = 4;

fn sync(file: &File, flags: u64) -> io::Result<()> {
    // DMA_BUF_IOCTL_SYNC takes a single __u64 flag word.
    let submit = || {
        retry_on_intr(|| unsafe {
            ioctl(
                file,
                Setter::<{ opcode::write::<u64>(b'b', 0) }, _>::new(flags),
            )
        })
    };
    match submit() {
        Err(Errno::AGAIN) => submit(),
        result => result,
    }
    .map_err(Into::into)
}

impl Frame {
    pub(crate) fn device(&self) -> &str {
        &self.shared.path
    }

    pub(crate) fn enabled(&self) -> bool {
        !self.shared.disabled.load(Ordering::Acquire)
    }

    pub(crate) fn disable(&self) {
        if !self.shared.disabled.swap(true, Ordering::AcqRel) {
            // Wake blocking_dispatch even when a static desktop has no more damage.
            self.shared
                .connection
                .display()
                .sync(&self.shared.capture, ());
            if let Err(error) = self.shared.connection.flush() {
                eprintln!("RDP DMA-BUF fallback: {error}");
            }
        }
    }

    pub(crate) async fn download(self: &Arc<Self>) -> io::Result<BitmapUpdate> {
        let mut pending = PendingRead(Some(self));
        let (reply, result) = oneshot::channel();
        self.shared
            .downloads
            .try_send(Download {
                frame: self.clone(),
                reply,
            })
            .map_err(io::Error::other)?;
        let bitmap = timeout(Duration::from_secs(2), result)
            .await?
            .map_err(io::Error::other)??;
        pending.0 = None;
        Ok(bitmap)
    }

    fn read_pixels(&self) -> io::Result<BitmapUpdate> {
        let row = usize::from(self.size.width) * 4;
        let mut data = vec![0; row * usize::from(self.size.height) + crate::INPUT_PADDING];
        sync(&self.file, READ)?;
        for (dst, src) in data
            .chunks_exact_mut(row)
            .zip(self.map.chunks_exact(self.stride as usize))
        {
            dst.copy_from_slice(&src[..row]);
        }
        sync(&self.file, READ | END)?;
        Ok(crate::bgrx(self.size.width, self.size.height, data.into()))
    }
}

impl Pool {
    pub(crate) fn new(
        connection: &Connection,
        globals: &GlobalList,
        capture: &QueueHandle<crate::capture::Capture>,
        paths: &[String],
        node: u64,
    ) -> Option<Self> {
        let (file, path) = paths.iter().find_map(|path| {
            let file = File::options().read(true).write(true).open(path).ok()?;
            let meta = file.metadata().ok()?;
            (meta.file_type().is_char_device() && meta.rdev() == node).then_some((file, path))
        })?;
        let queue = connection.new_event_queue();
        let device = Device::new(file).ok()?;
        let manager = globals.bind(&queue.handle(), 3..=3, ()).ok()?;
        // The capture pool outlives RDP connections. Its single reader may
        // block inside a driver and must not hold up Tokio shutdown.
        let (downloads, mut requests) = mpsc::channel::<Download>(1);
        thread::Builder::new()
            .name("rdp-readback".into())
            .spawn(move || {
                while let Some(Download { frame, reply }) = requests.blocking_recv() {
                    if frame.enabled() && !reply.is_closed() {
                        let _ = reply.send(frame.read_pixels());
                    }
                }
            })
            .ok()?;
        Some(Self {
            node,
            device,
            manager,
            queue,
            shared: Arc::new(Shared {
                path: path.clone(),
                disabled: AtomicBool::new(false),
                connection: connection.clone(),
                capture: capture.clone(),
                downloads,
            }),
        })
    }

    pub(crate) fn allocate(&mut self, width: u32, height: u32) -> Option<(WlBuffer, Arc<Frame>)> {
        if self.shared.disabled.load(Ordering::Acquire)
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
        {
            return None;
        }
        let bo = self
            .device
            .create_buffer_object::<()>(
                width.next_multiple_of(64),
                height,
                Format::Xrgb8888,
                BufferObjectFlags::LINEAR | BufferObjectFlags::RENDERING,
            )
            .ok()?;
        let stride = bo.stride();
        if bo.modifier() != Modifier::Linear
            || bo.plane_count() != 1
            || bo.offset(0) != 0
            || !stride.is_multiple_of(256)
            || !(width * 4..=65536).contains(&stride)
        {
            return None;
        }
        let file = File::from(bo.fd().ok()?);
        let bytes = u32::try_from(file.metadata().ok()?.len()).ok()?;
        if !(stride * height..=256 * 1024 * 1024).contains(&bytes) {
            return None;
        }
        // Initialize the slot before exporting it. After ready the slot is read-only
        // and cannot be resubmitted while the encoder or a download holds its Arc.
        let mut map = unsafe {
            MmapOptions::new()
                .len((stride * height) as usize)
                .map_mut(&file)
        }
        .ok()?;
        sync(&file, WRITE).ok()?;
        map.fill(0);
        sync(&file, WRITE | END).ok()?;
        let map = map.make_read_only().ok()?;
        let params = self.manager.create_params(&self.queue.handle(), ());
        params.add(file.as_fd(), 0, 0, stride, 0, 0);
        // Asynchronous creation lets the compositor reject import without
        // disconnecting the SHM fallback on the same Wayland connection.
        params.create(
            width as i32,
            height as i32,
            Format::Xrgb8888 as u32,
            params::Flags::empty(),
        );
        let mut allocation = Allocation(None);
        self.queue.roundtrip(&mut allocation).ok()?;
        params.destroy();
        Some((
            allocation.0?,
            Arc::new(Frame {
                size: DesktopSize {
                    width: width as u16,
                    height: height as u16,
                },
                file,
                bytes,
                stride,
                map,
                shared: self.shared.clone(),
            }),
        ))
    }
}

impl Dispatch<Params, ()> for Allocation {
    fn event(
        state: &mut Self,
        _: &Params,
        event: params::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let params::Event::Created { buffer } = event {
            state.0 = Some(buffer);
        }
    }

    event_created_child!(Allocation, Params, [params::EVT_CREATED_OPCODE => (WlBuffer, ())]);
}

delegate_noop!(Allocation: ignore Dmabuf);
delegate_noop!(Allocation: ignore WlBuffer);
