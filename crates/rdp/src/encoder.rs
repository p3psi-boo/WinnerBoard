use ironrdp_server::{BitmapUpdate, PixelFormat};
use std::{env, io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};

#[derive(Default)]
pub(crate) struct Encoder {
    process: Option<((u16, u16, u32), Child)>,
    software: bool,
}

impl Encoder {
    pub(crate) async fn encode(&mut self, frame: &BitmapUpdate, kbps: u32) -> io::Result<Vec<u8>> {
        let width = frame.width.get();
        let height = frame.height.get();
        if !matches!(frame.format, PixelFormat::BgrX32)
            || frame.stride.get() != usize::from(width) * 4
            || frame.data.len() > 128 * 1024 * 1024
            || frame.stride.get().checked_mul(usize::from(height)) != Some(frame.data.len())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid AVC420 bitmap",
            ));
        }

        let config = (width, height, kbps);
        loop {
            // Cancellation must discard the process, including any partial packet.
            let previous = self.process.take().filter(|(key, _)| *key == config);
            let first = previous.is_none();
            let result = timeout(Duration::from_secs(2), async {
                let mut child = match previous {
                    Some((_, child)) => child,
                    None => spawn(width, height, kbps, self.software)?,
                };
                let packet = submit(&mut child, &frame.data, first).await?;
                Ok::<_, io::Error>((child, packet))
            })
            .await
            .map_err(io::Error::from)
            .and_then(|result| result);
            match result {
                Ok((child, packet)) => {
                    self.process = Some((config, child));
                    return Ok(packet);
                }
                Err(e) if self.software => return Err(e),
                Err(_) => self.software = true,
            }
        }
    }
}

fn spawn(width: u16, height: u16, kbps: u32, software: bool) -> io::Result<Child> {
    let mut cmd = Command::new("ffmpeg");
    cmd.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .args(["-nostdin", "-loglevel", "quiet"]);
    if !software {
        if let Some(path) = env::var_os("LIBVA_DRIVERS_PATH") {
            cmd.env("LIBVA_DRIVERS_PATH", path);
        }
        cmd.args(["-vaapi_device", "/dev/dri/renderD128"]);
    }
    cmd.args(["-f", "rawvideo", "-pixel_format", "bgr0", "-video_size"])
        .arg(format!("{width}x{height}"))
        .args([
            "-framerate",
            "30",
            "-probesize",
            "32",
            "-analyzeduration",
            "1",
            "-i",
            "pipe:0",
        ]);
    if software {
        cmd.args([
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
        ]);
    } else {
        cmd.args([
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2,format=nv12,hwupload",
            "-c:v",
            "h264_vaapi",
            "-async_depth",
            "1",
        ]);
    }
    cmd.args(["-bf", "0", "-g", "60", "-b:v"])
        .arg(format!("{kbps}k"))
        .args([
            "-stats_mux_pre",
            "pipe:2",
            "-stats_mux_pre_fmt",
            "{size}",
            "-flush_packets",
            "1",
            "-f",
            "h264",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn submit(child: &mut Child, data: &[u8], first: bool) -> io::Result<Vec<u8>> {
    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(data)
        .await?;
    let stats = child.stderr.as_mut().expect("piped stderr");
    let mut size = 0;
    loop {
        match stats.read_u8().await? {
            b'\n' if size > 0 => break,
            digit @ b'0'..=b'9' if size > 0 || digit != b'0' => {
                size = size * 10 + usize::from(digit - b'0');
                if size <= 16 * 1024 * 1024 {
                    continue;
                }
            }
            _ => {}
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid FFmpeg packet size",
        ));
    }

    let mut packet = vec![0; size];
    child
        .stdout
        .as_mut()
        .expect("piped stdout")
        .read_exact(&mut packet)
        .await?;
    if first {
        let mut types = packet
            .windows(4)
            .filter(|nal| nal[..3] == [0, 0, 1])
            .map(|nal| nal[3] & 31);
        if ![7, 8, 5]
            .into_iter()
            .all(|expected| types.any(|kind| kind == expected))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing AVC headers or IDR",
            ));
        }
    }
    Ok(packet)
}
