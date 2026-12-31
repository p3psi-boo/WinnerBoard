use crate::Pixels;
use ironrdp_egfx::pdu::Avc420Region;
use ironrdp_server::{DesktopSize, PixelFormat};
use rustix::fs::{Access, access};
use std::{
    ffi::{CString, c_char, c_int, c_void},
    fs, io,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
    path::Path,
    thread,
    time::Duration,
};
use tokio::{
    sync::{Semaphore, mpsc, oneshot},
    time::{Instant, timeout_at},
};

pub(crate) const MAX_FPS: u32 = 60;
pub(crate) const MAX_KBPS: u32 = 16_000;

#[derive(Clone, Debug)]
pub(crate) enum Backend {
    Nvenc(String),
    Vaapi(String),
    Software,
}

fn accessible(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.file_type().is_char_device())
        && access(path, Access::READ_OK | Access::WRITE_OK).is_ok()
}

fn devices(dir: &str, prefix: &str) -> impl Iterator<Item = String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(move |entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?.strip_prefix(prefix)?;
            (!name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) && accessible(&path))
                .then(|| path.display().to_string())
        })
}

pub(crate) fn backends(mode: winnerboard_core::RdpEncoder) -> Vec<Backend> {
    use winnerboard_core::RdpEncoder;
    let mut choices = Vec::new();
    match mode {
        RdpEncoder::Nvenc(Some(id)) => choices.push(Backend::Nvenc(id.to_string())),
        RdpEncoder::Vaapi(Some(path)) => {
            if accessible(Path::new(&path)) {
                choices.push(Backend::Vaapi(path));
            }
        }
        RdpEncoder::Auto | RdpEncoder::Nvenc(None) | RdpEncoder::Vaapi(None) => {
            if !matches!(mode, RdpEncoder::Vaapi(_))
                && accessible(Path::new("/dev/nvidiactl"))
                && devices("/dev", "nvidia").next().is_some()
            {
                // CUDA ordinals need not match the kernel device minors.
                choices.push(Backend::Nvenc("any".into()));
            }
            if !matches!(mode, RdpEncoder::Nvenc(_)) {
                let mut nodes: Vec<_> = devices("/dev/dri", "renderD").collect();
                nodes.sort_unstable();
                choices.extend(nodes.into_iter().map(Backend::Vaapi));
            }
        }
        RdpEncoder::Software => {}
    }
    choices.push(Backend::Software);
    choices
}

unsafe extern "C" {
    fn wb_avc_open(
        name: *const c_char,
        device: *const c_char,
        width: c_int,
        height: c_int,
        kbps: c_int,
        fps: c_int,
    ) -> *mut c_void;
    fn wb_avc_encode(
        codec: *mut c_void,
        bgr: *const u8,
        stride: c_int,
        kbps: c_int,
        x: c_int,
        y: c_int,
        width: c_int,
        height: c_int,
        output: *mut *const u8,
    ) -> c_int;
    fn wb_avc_encode_dma(
        codec: *mut c_void,
        fd: c_int,
        bytes: u32,
        stride: u32,
        kbps: c_int,
        output: *mut *const u8,
    ) -> c_int;
    fn wb_avc_close(codec: *mut c_void);
}

pub(crate) struct Packet {
    pub(crate) data: Vec<u8>,
    pub(crate) region: Avc420Region,
}

struct Request {
    pixels: Pixels,
    region: Avc420Region,
    kbps: u32,
    reply: oneshot::Sender<io::Result<Vec<u8>>>,
}

pub(crate) struct Encoder {
    worker: Option<(DesktopSize, mpsc::Sender<Request>)>,
    choices: std::vec::IntoIter<Backend>,
}

impl Encoder {
    pub(crate) fn new(choices: Vec<Backend>) -> Self {
        Self {
            worker: None,
            choices: choices.into_iter(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.worker = None;
    }

    pub(crate) async fn encode(
        &mut self,
        frame: &Pixels,
        kbps: u32,
        mut region: Avc420Region,
    ) -> io::Result<Packet> {
        let size = frame.size();
        if let Pixels::Dma(slot) = frame {
            let choices = self.choices.as_mut_slice();
            let index = choices
                .iter()
                .position(
                    |backend| matches!(backend, Backend::Vaapi(path) if path == slot.device()),
                )
                .ok_or(io::ErrorKind::Unsupported)?;
            if index != 0 {
                choices[..=index].rotate_right(1);
                self.worker = None;
            }
        }
        if let Pixels::Bitmap(frame) = frame
            && (!matches!(frame.format, PixelFormat::BgrX32)
                || region.right > size.width
                || region.bottom > size.height
                || region.right.saturating_sub(region.left) < 16
                || region.bottom.saturating_sub(region.top) < 16
                || (region.left | region.top) & 1 != 0
                || frame.stride.get() != usize::from(size.width) * 4
                || frame.data.len() > 128 * 1024 * 1024 + crate::INPUT_PADDING
                || frame
                    .stride
                    .get()
                    .checked_mul(usize::from(size.height))
                    .and_then(|len| len.checked_add(crate::INPUT_PADDING))
                    != Some(frame.data.len()))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid AVC420 bitmap",
            ));
        }
        let hardware_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let backend = &self.choices.as_slice()[0];
            let previous = self.worker.take().filter(|(key, _)| *key == size);
            let first = previous.is_none();
            let deadline = if matches!(backend, Backend::Software) {
                Instant::now() + Duration::from_secs(2)
            } else {
                hardware_deadline
            };
            let result = timeout_at(deadline, async {
                let sender = match previous {
                    Some((_, sender)) => sender,
                    None => {
                        region = Avc420Region::full_frame(size.width, size.height, 22);
                        start(backend, size, kbps).await?
                    }
                };
                let (reply, rx) = oneshot::channel();
                sender
                    .send(Request {
                        pixels: frame.clone(),
                        region: region.clone(),
                        kbps,
                        reply,
                    })
                    .await
                    .map_err(|_| io::ErrorKind::BrokenPipe)?;
                let data = rx.await.map_err(|_| io::ErrorKind::BrokenPipe)??;
                if first {
                    let mut types = data
                        .windows(4)
                        .filter(|nal| nal[..3] == [0, 0, 1])
                        .map(|nal| nal[3] & 31);
                    if ![7, 8, 5].into_iter().all(|n| types.any(|kind| kind == n)) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "missing AVC headers or IDR",
                        ));
                    }
                }
                Ok((sender, data))
            })
            .await
            .map_err(io::Error::from)
            .and_then(|result| result);
            match result {
                Ok((sender, data)) => {
                    if first {
                        eprintln!("RDP AVC: using {backend:?}");
                    }
                    self.worker = Some((size, sender));
                    return Ok(Packet { data, region });
                }
                Err(e) => {
                    eprintln!("RDP AVC: {backend:?} failed ({e})");
                    if matches!(backend, Backend::Software) {
                        return Err(e);
                    }
                    if Instant::now() >= hardware_deadline {
                        while self.choices.len() > 1 {
                            self.choices.next();
                        }
                    } else if !matches!(frame, Pixels::Dma(_)) {
                        self.choices.next();
                    }
                    if matches!(frame, Pixels::Dma(_)) {
                        return Err(e);
                    }
                }
            }
        }
    }
}

async fn start(
    backend: &Backend,
    size: DesktopSize,
    kbps: u32,
) -> io::Result<mpsc::Sender<Request>> {
    // A driver call can outlive the response timeout, even across reconnects.
    static HARDWARE: Semaphore = Semaphore::const_new(1);
    static SOFTWARE: Semaphore = Semaphore::const_new(1);
    let (name, device, limit, kbps) = match backend {
        Backend::Nvenc(id) => (c"h264_nvenc", id.as_str(), &HARDWARE, kbps),
        Backend::Vaapi(path) => (c"h264_vaapi", path.as_str(), &HARDWARE, MAX_KBPS),
        Backend::Software => (c"libx264", "", &SOFTWARE, kbps),
    };
    let device = CString::new(device)?;
    let permit = limit.acquire().await.map_err(io::Error::other)?;
    let (sender, mut rx) = mpsc::channel::<Request>(1);
    thread::Builder::new()
        .name("rdp-avc".into())
        .spawn(move || {
            let _permit = permit;
            let codec = unsafe {
                wb_avc_open(
                    name.as_ptr(),
                    device.as_ptr(),
                    size.width.into(),
                    size.height.into(),
                    kbps as i32,
                    MAX_FPS as i32,
                )
            };
            if codec.is_null() {
                if let Some(request) = rx.blocking_recv() {
                    let _ = request
                        .reply
                        .send(Err(io::Error::other("encoder initialization failed")));
                }
                return;
            }
            while let Some(request) = rx.blocking_recv() {
                let region = request.region;
                let mut output = std::ptr::null();
                let len = unsafe {
                    match &request.pixels {
                        Pixels::Bitmap(frame) => wb_avc_encode(
                            codec,
                            frame.data.as_ptr(),
                            i32::from(size.width) * 4,
                            request.kbps as i32,
                            region.left.into(),
                            region.top.into(),
                            (region.right - region.left).into(),
                            (region.bottom - region.top).into(),
                            &mut output,
                        ),
                        Pixels::Dma(frame) => wb_avc_encode_dma(
                            codec,
                            frame.file.as_raw_fd(),
                            frame.bytes,
                            frame.stride,
                            request.kbps as i32,
                            &mut output,
                        ),
                    }
                };
                if !(1..=16 * 1024 * 1024).contains(&len) || output.is_null() {
                    if let Pixels::Dma(slot) = &request.pixels {
                        slot.disable();
                    }
                    let _ = request
                        .reply
                        .send(Err(io::Error::other(format!("invalid AVC output: {len}"))));
                    break;
                }
                let data = unsafe { std::slice::from_raw_parts(output, len as usize) }.to_vec();
                if request.reply.send(Ok(data)).is_err() {
                    break;
                }
            }
            unsafe { wb_avc_close(codec) }
        })?;
    Ok(sender)
}
