mod audio;
mod capture;
mod clipboard;
mod dmabuf;
mod ei;
mod encoder;
mod graphics;
mod input;
mod pipewire;
mod portal;

use std::env;
use std::fs::File;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixDatagram;
use std::sync::{Arc, Mutex, atomic::Ordering};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::future::BoxFuture;
use graphics::{Pipeline, Signals, Status};
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_egfx::pdu::Avc420Region;
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, Credentials, DesktopSize, DisplayContext, DisplayUpdate,
    PixelFormat, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, ServerError, ServerErrorExt,
    ServerEvent, ServerResult, autodetect::AutoDetectHandles,
};
use tokio::sync::{oneshot, watch};
use tokio::time::{Duration, Instant, sleep_until, timeout, timeout_at};
use tokio_rustls::rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use winnerboard_core::{RemoteInput, rdp_desktop_size};
use x509_cert::{Certificate, der::Decode};

// libswscale may read a SIMD vector past the last BGRX pixel.
const INPUT_PADDING: usize = 64;

fn bgrx(width: u16, height: u16, data: Bytes) -> BitmapUpdate {
    BitmapUpdate {
        x: 0,
        y: 0,
        width: width.try_into().unwrap(),
        height: height.try_into().unwrap(),
        format: PixelFormat::BgrX32,
        stride: (usize::from(width) * 4).try_into().unwrap(),
        data,
    }
}

#[derive(Clone)]
struct DesktopFrame {
    pixels: Pixels,
    monitors: Vec<[u16; 2]>,
    damage: Option<(u64, ExclusiveRectangle)>,
}

#[derive(Clone)]
enum Pixels {
    Bitmap(BitmapUpdate),
    Dma(Arc<dmabuf::Frame>),
}

impl Pixels {
    fn size(&self) -> DesktopSize {
        match self {
            Self::Bitmap(bitmap) => desktop_size(bitmap),
            Self::Dma(frame) => frame.size,
        }
    }

    fn bitmap(&self) -> Option<&BitmapUpdate> {
        match self {
            Self::Bitmap(bitmap) => Some(bitmap),
            Self::Dma(_) => None,
        }
    }
}

fn desktop_size(frame: &BitmapUpdate) -> DesktopSize {
    DesktopSize {
        width: frame.width.get(),
        height: frame.height.get(),
    }
}

struct MonitorSetup {
    count: u32,
    accepted: Mutex<Option<Vec<Monitor>>>,
}

fn monitor_layout(dimensions: &[[u16; 2]]) -> Vec<Monitor> {
    let mut left = 0;
    let mut monitors = Vec::with_capacity(dimensions.len());
    for &[width, height] in dimensions {
        monitors.push(Monitor {
            left,
            top: 0,
            right: left + i32::from(width) - 1,
            bottom: i32::from(height) - 1,
            flags: if left == 0 {
                MonitorFlags::PRIMARY
            } else {
                MonitorFlags::empty()
            },
        });
        left += i32::from(width);
    }
    monitors
}

#[derive(Clone)]
struct Display {
    backends: Vec<encoder::Backend>,
    signals: Arc<Signals>,
    input: Option<input::Handler>,
    portal: bool,
    multiple: Option<Arc<MonitorSetup>>,
    frames: watch::Receiver<Option<DesktopFrame>>,
    negotiated: Arc<Mutex<Option<DesktopSize>>>,
}

impl ConnectionHandler for Display {
    fn on_connection_info(&mut self, info: &ironrdp_server::ConnectionInfo) {
        let Some(layout) = &self.multiple else { return };
        let frames = self.frames.borrow();
        let Some(frame) = frames.as_ref() else { return };
        let mut monitors = info.client_monitors.clone();
        monitors.sort_by_key(|monitor| monitor.left);
        // Without GCC monitor data only a single tiled desktop can be advertised.
        *layout.accepted.lock().unwrap() = (info.client_desktop_size == frame.pixels.size()
            && (monitors.is_empty() || monitors == monitor_layout(&frame.monitors)))
        .then_some(monitors);
    }

    fn on_disconnected(
        &mut self,
        _: SocketAddr,
        _: std::time::Duration,
        _: Option<&ironrdp_server::ServerError>,
    ) -> ironrdp_server::PostConnectionAction {
        if let Some(input) = &self.input {
            input.disconnect();
        }
        if self.portal {
            ironrdp_server::PostConnectionAction::Stop
        } else {
            ironrdp_server::PostConnectionAction::Continue
        }
    }

    fn on_accept(&mut self, _: SocketAddr) -> bool {
        if let Some(layout) = &self.multiple {
            *layout.accepted.lock().unwrap() = None;
        }
        *self.signals.layout.lock().unwrap() = None;
        self.signals.frame_ack.store(0, Ordering::Release);
        *self.negotiated.lock().unwrap() = None;
        true
    }
}

#[async_trait]
impl RdpServerDisplay for Display {
    async fn offers_display_control(&mut self) -> bool {
        !self.portal
            && self
                .input
                .as_ref()
                .is_some_and(input::Handler::allows_resize)
    }

    async fn monitor_count(&mut self) -> u32 {
        self.multiple.as_ref().map_or(1, |setup| setup.count)
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        let Some(input) = &self.input else { return };
        if self.portal || !input.allows_resize() {
            return;
        }
        if let Some(setup) = &self.multiple {
            if layout.monitors().len() != setup.count as usize
                || setup
                    .accepted
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_none_or(Vec::is_empty)
            {
                return;
            }
            let mut left = 0;
            let mut dimensions = Vec::with_capacity(setup.count as usize);
            for monitor in layout.monitors() {
                if monitor.is_primary() != (left == 0) || monitor.position() != Some((left, 0)) {
                    return;
                }
                let (width, height) = monitor.dimensions();
                dimensions.push([width as u16, height as u16]);
                left += width as i32;
            }
            if rdp_desktop_size(&dimensions).is_some() {
                *self.signals.layout.lock().unwrap() = Some(dimensions);
                self.signals.redraw.notify_one();
            }
            return;
        }
        let [monitor] = layout.monitors() else {
            return;
        };
        if !monitor.is_primary() || monitor.position() != Some((0, 0)) {
            return;
        }
        // IronRDP validates both dimensions (200..=8192) and requires even width.
        let (width, height) = monitor.dimensions();
        if width * height <= 3840 * 2400 {
            input.display_control(RemoteInput::Resize { width, height });
        }
    }

    async fn size(&mut self) -> DesktopSize {
        // Keep the advertised size stable throughout activation.
        *self.negotiated.lock().unwrap().get_or_insert_with(|| {
            self.frames
                .borrow()
                .as_ref()
                .expect("capture started")
                .pixels
                .size()
        })
    }

    fn request_redraw(&mut self, _: ironrdp_pdu::geometry::InclusiveRectangle) {
        self.signals.redraw.notify_one();
    }

    async fn updates(
        &mut self,
        context: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let size = self.size().await;
        let current = self
            .frames
            .borrow()
            .as_ref()
            .expect("capture started")
            .clone();
        let monitors = if let Some(layout) = &self.multiple {
            layout
                .accepted
                .lock()
                .unwrap()
                .clone()
                .filter(|accepted| {
                    size == current.pixels.size()
                        && (accepted.is_empty() || *accepted == monitor_layout(&current.monitors))
                })
                .ok_or_else(|| {
                    ServerError::reason("monitor layout", "unauthorized monitor layout")
                })?
        } else {
            Vec::new()
        };
        if let Some(input) = &self.input {
            input.connect();
        }
        let mut frames = self.frames.clone();
        frames.mark_changed();
        Ok(Box::new(Updates {
            network: context.autodetect,
            pipeline: Pipeline::new(context.gfx_handle, size, monitors),
            monitors: current.monitors,
            input: self.input.clone(),
            resize: None,
            confirm: None,
            encoder: (!self.backends.is_empty())
                .then(|| encoder::Encoder::new(self.backends.clone())),
            signals: self.signals.clone(),
            measure_at: Instant::now(),
            frames,
            negotiated: self.negotiated.clone(),
            delivered: None,
            sequence: 0,
            pending: None,
            next_frame: Instant::now(),
            wire_free: Instant::now(),
            target_kbps: 0,
        }))
    }
}

enum Transfer {
    Bitmap(BitmapUpdate),
    Video(Option<encoder::Packet>),
}

struct Prepared {
    frame: Pixels,
    transfer: Option<Transfer>,
    encoder: Option<encoder::Encoder>,
}

struct Updates {
    signals: Arc<Signals>,
    network: AutoDetectHandles,
    measure_at: Instant,
    pipeline: Pipeline,
    monitors: Vec<[u16; 2]>,
    input: Option<input::Handler>,
    resize: Option<(Vec<[u16; 2]>, Instant)>,
    confirm: Option<(u32, Instant)>,
    encoder: Option<encoder::Encoder>,
    frames: watch::Receiver<Option<DesktopFrame>>,
    negotiated: Arc<Mutex<Option<DesktopSize>>>,
    delivered: Option<BitmapUpdate>,
    sequence: u64,
    pending: Option<BoxFuture<'static, Prepared>>,
    next_frame: Instant,
    wire_free: Instant,
    target_kbps: u32,
}

fn changed_region(
    previous: &BitmapUpdate,
    frame: &BitmapUpdate,
    damage: Option<ExclusiveRectangle>,
) -> Option<BitmapUpdate> {
    const TILE: usize = 64;
    let width = usize::from(frame.width.get());
    let height = usize::from(frame.height.get());
    let (x0, y0, x1, y1) = damage.map_or((0, 0, width, height), |r| {
        (
            usize::from(r.left),
            usize::from(r.top),
            usize::from(r.right),
            usize::from(r.bottom),
        )
    });
    let (mut left, mut right) = (x1 - x0, 0);
    let (mut top, mut bottom) = (height, 0);
    let rows = frame.data.chunks(frame.stride.get());
    let old_rows = previous.data.chunks(previous.stride.get());
    for (y, (row, old)) in rows.zip(old_rows).enumerate().take(y1).skip(y0) {
        let row = &row[x0 * 4..x1 * 4];
        let old = &old[x0 * 4..x1 * 4];
        if row == old {
            continue;
        }
        top = top.min(y);
        bottom = y + 1;
        let row = row.as_chunks::<4>().0;
        let old = old.as_chunks::<4>().0;
        if row[..left] != old[..left] {
            left = row.iter().zip(old).position(|(a, b)| a != b).unwrap();
        }
        if row[right..] != old[right..] {
            right = row.iter().zip(old).rposition(|(a, b)| a != b).unwrap() + 1;
        }
    }
    if bottom == 0 {
        return None;
    }
    left = (left + x0).min(width.saturating_sub(16));
    top = top.min(height.saturating_sub(16));
    left -= left % TILE;
    top -= top % TILE;
    right = (right + x0).next_multiple_of(TILE).min(width);
    bottom = bottom.next_multiple_of(TILE).min(height);
    frame.sub(
        left as u16,
        top as u16,
        NonZeroU16::new((right - left) as u16).unwrap(),
        NonZeroU16::new((bottom - top) as u16).unwrap(),
    )
}

impl Updates {
    fn pace(&mut self, video: bool) -> u32 {
        let now = Instant::now();
        if now >= self.measure_at {
            let _ = self
                .signals
                .sender
                .get()
                .unwrap()
                .send(ServerEvent::AutoDetectRttRequest);
            self.measure_at = now + Duration::from_secs(2);
        }
        let bandwidth = self.network.bandwidth.load(Ordering::Relaxed).max(1);
        let rtt = self.network.rtt.load(Ordering::Relaxed);
        let (ack, mut queued) = self.pipeline.feedback(bandwidth.min(20_000));
        // Frame ACKs reflect delivery and decoding. A probe can be two seconds old.
        let latency = if rtt == u32::MAX || self.signals.frame_ack.load(Ordering::Acquire) != 0 {
            ack
        } else {
            queued =
                queued.max(rtt.saturating_sub(self.network.baseline_rtt.load(Ordering::Relaxed)));
            rtt
        };
        let (fps, kbps) = if bandwidth < 1500 || latency >= 250 || queued >= 120 {
            (10, 1000)
        } else if bandwidth < 4500 || latency >= 100 || queued >= 65 {
            (20, 3000)
        } else if !video || bandwidth < 10_000 || latency >= 50 || queued >= 25 {
            (30, 8000)
        } else {
            (encoder::MAX_FPS, encoder::MAX_KBPS)
        };
        let period = Duration::from_secs(1) / fps;
        self.next_frame = self.next_frame.max(now - period / 4) + period;
        self.target_kbps = kbps.min((bandwidth - bandwidth / 5).max(64));
        self.target_kbps * encoder::MAX_FPS / fps
    }
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        loop {
            // Do not route coordinates against the new layout until the client
            // has decoded the first full frame following ResetGraphics.
            if let Some((id, deadline)) = self.confirm {
                while self.signals.frame_ack.load(Ordering::Acquire) != u64::from(id) + 1 {
                    if timeout_at(deadline, self.signals.acknowledged.notified())
                        .await
                        .is_err()
                    {
                        return Ok(None);
                    }
                }
                if let Some(input) = &self.input {
                    input.display_control(RemoteInput::LayoutReady);
                }
                self.confirm = None;
            }
            // IronRDP cancels this future for input. Keep exactly one comparison or encode alive.
            if let Some(pending) = &mut self.pending {
                let Prepared {
                    frame,
                    transfer,
                    encoder,
                } = pending.await;
                self.pending = None;
                self.encoder = encoder;
                let Some(transfer) = transfer else {
                    self.delivered = frame.bitmap().cloned();
                    continue;
                };
                let size = frame.size();
                match transfer {
                    Transfer::Bitmap(mut region) => {
                        if self.pipeline.status() != Status::Bitmap {
                            self.signals.redraw.notify_one();
                            continue;
                        }
                        self.delivered = frame.bitmap().cloned();
                        region.data.truncate(
                            usize::from(region.height.get() - 1) * region.stride.get()
                                + usize::from(region.width.get()) * 4,
                        );
                        return Ok(Some(DisplayUpdate::Bitmap(region)));
                    }
                    Transfer::Video(packet) => {
                        let Some(id) = self.pipeline.send(
                            &frame,
                            packet.as_ref(),
                            self.signals.sender.get().unwrap(),
                        ) else {
                            return Ok(None);
                        };
                        if let Some(packet) = packet {
                            let now = Instant::now();
                            let cost = Duration::from_micros(
                                packet.data.len() as u64 * 8000 / u64::from(self.target_kbps),
                            );
                            self.wire_free = (self.wire_free.max(now) + cost)
                                .min(now + Duration::from_millis(250));
                            self.next_frame = self
                                .next_frame
                                .max(self.wire_free - Duration::from_millis(50));
                        }
                        if self.resize.take().is_some() {
                            self.confirm = Some((id, Instant::now() + Duration::from_secs(5)));
                        }
                        self.delivered = frame.bitmap().cloned();
                        let mut negotiated = self.negotiated.lock().unwrap();
                        if self.confirm.is_some() || *negotiated != Some(size) {
                            *negotiated = Some(size);
                            return Ok(Some(DisplayUpdate::GraphicsResize(size)));
                        }
                    }
                }
            }

            if self.next_frame > Instant::now() {
                sleep_until(self.next_frame).await;
            }
            self.pipeline.wait_for_capacity(&self.signals).await;
            if self.resize.is_none()
                && !self.monitors.is_empty()
                && self.signals.frame_ack.load(Ordering::Acquire) != 0
                && self.pipeline.status() == Status::Ready
                && let Some(input) = &self.input
                && let Some(target) = self.signals.layout.lock().unwrap().take()
                && target != self.monitors
            {
                input.display_control(RemoteInput::MonitorLayout(target.clone()));
                self.resize = Some((target, Instant::now() + Duration::from_secs(5)));
            }
            let captured = if let Some((target, deadline)) = &self.resize {
                let ready = self.frames.wait_for(|frame| {
                    frame
                        .as_ref()
                        .is_some_and(|frame| &frame.monitors == target)
                });
                match timeout_at(*deadline, ready).await {
                    Ok(Ok(frame)) => frame.clone(),
                    _ => return Ok(None),
                }
            } else {
                tokio::select! {
                    biased;
                    _ = self.signals.redraw.notified() => {
                        self.delivered = None;
                        self.sequence = 0;
                    }
                    result = self.frames.changed() => if result.is_err() { return Ok(None); },
                }
                self.frames.borrow_and_update().clone()
            };
            let Some(DesktopFrame {
                pixels,
                monitors,
                damage,
            }) = captured
            else {
                return Ok(None);
            };
            let size = pixels.size();
            let video = self.pipeline.status() == Status::Ready;
            if self.monitors != monitors {
                if !video || self.resize.is_none() {
                    return Ok(None);
                }
                self.pipeline.set_monitors(monitor_layout(&monitors));
                self.monitors = monitors;
                self.delivered = None;
                if let Some(encoder) = &mut self.encoder {
                    encoder.reset();
                }
            }
            if !video {
                let mut negotiated = self.negotiated.lock().unwrap();
                if *negotiated != Some(size) {
                    *negotiated = Some(size);
                    self.delivered = None;
                    self.frames.mark_changed();
                    return Ok(Some(DisplayUpdate::Resize(size)));
                }
            }
            let kbps = self.pace(video && self.encoder.is_some());
            let damage = damage.and_then(|(sequence, rect)| {
                let consecutive = self.sequence.wrapping_add(1) == sequence;
                self.sequence = sequence;
                consecutive.then_some(rect)
            });
            let previous = self
                .delivered
                .take()
                .filter(|old| desktop_size(old) == size);
            let mut encoder = self.encoder.take();
            self.pending = Some(Box::pin(async move {
                let frame = match pixels {
                    Pixels::Bitmap(bitmap) => bitmap,
                    Pixels::Dma(ref slot) => {
                        if !slot.enabled() {
                            return Prepared {
                                frame: pixels,
                                transfer: None,
                                encoder,
                            };
                        }
                        if video && let Some(codec) = encoder.as_mut() {
                            let region = damage.as_ref().map_or_else(
                                || Avc420Region::full_frame(size.width, size.height, 22),
                                |r| {
                                    Avc420Region::new(
                                        r.left & !15,
                                        r.top & !15,
                                        r.right.next_multiple_of(16).min(size.width),
                                        r.bottom.next_multiple_of(16).min(size.height),
                                        22,
                                        100,
                                    )
                                },
                            );
                            let packet = codec.encode(&pixels, kbps, region).await.ok();
                            if packet.is_none() {
                                slot.disable();
                            }
                            return Prepared {
                                frame: pixels,
                                transfer: packet.map(|packet| Transfer::Video(Some(packet))),
                                encoder,
                            };
                        }
                        let read = slot.clone();
                        let download = tokio::task::spawn_blocking(move || read.download());
                        match timeout(Duration::from_secs(2), download).await {
                            Ok(Ok(Ok(bitmap))) => bitmap,
                            failure => {
                                eprintln!("RDP DMA-BUF readback failed: {failure:?}");
                                slot.disable();
                                return Prepared {
                                    frame: pixels,
                                    transfer: None,
                                    encoder,
                                };
                            }
                        }
                    }
                };
                let region = if let Some(previous) = previous {
                    let current = frame.clone();
                    tokio::task::spawn_blocking(move || changed_region(&previous, &current, damage))
                        .await
                        .unwrap_or_else(|error| {
                            eprintln!("RDP frame comparison failed: {error}");
                            Some(frame.clone())
                        })
                } else {
                    Some(frame.clone())
                };
                let frame = Pixels::Bitmap(frame);
                let transfer = match region {
                    None => None,
                    Some(region) if video => {
                        let packet = if let Some(codec) = encoder.as_mut() {
                            codec
                                .encode(
                                    &frame,
                                    kbps,
                                    Avc420Region::new(
                                        region.x,
                                        region.y,
                                        region.x + region.width.get(),
                                        region.y + region.height.get(),
                                        22,
                                        100,
                                    ),
                                )
                                .await
                                .ok()
                        } else {
                            None
                        };
                        if packet.is_none() {
                            encoder = None;
                        }
                        Some(Transfer::Video(packet))
                    }
                    Some(region) => Some(Transfer::Bitmap(region)),
                };
                Prepared {
                    frame,
                    transfer,
                    encoder,
                }
            }));
        }
    }
}

fn private_file(name: &str) -> Result<File> {
    let file = File::open(env::var_os(name).context(name.to_owned())?).context(name.to_owned())?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.mode() & 0o077 == 0,
        "{name} must be a private regular file"
    );
    Ok(file)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut portal = false;
    let mut avc = false;
    let mut encoder = None;
    let mut device = None;
    let mut virtual_output = false;
    let mut portal_grants = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" => {
                println!(
                    "winnerboard-rdp --portal [--avc [--encoder auto|nvenc|vaapi|software] [--encode-device <ordinal|/dev/dri/renderD<number>>]] [--virtual] [--input keyboard,pointer,touch]"
                );
                return Ok(());
            }
            "--portal" => portal = true,
            "--avc" => avc = true,
            "--encoder" => {
                ensure!(encoder.is_none(), "duplicate --encoder");
                encoder = Some(args.next().context("missing encoder")?);
            }
            "--encode-device" => {
                ensure!(device.is_none(), "duplicate --encode-device");
                device = Some(args.next().context("missing encode device")?);
            }
            "--virtual" => virtual_output = true,
            "--input" => {
                let grants = args.next().context("missing input permissions")?;
                ensure!(
                    grants
                        .split(',')
                        .all(|grant| matches!(grant, "keyboard" | "pointer" | "touch")),
                    "unsupported portal input permission"
                );
                portal_grants = Some(grants);
            }
            _ => anyhow::bail!("unexpected argument"),
        }
    }
    let backends = winnerboard_core::RdpEncoder::parse(avc, encoder, device)
        .map_err(anyhow::Error::msg)?
        .map(encoder::backends)
        .unwrap_or_default();
    ensure!(
        portal || (!virtual_output && portal_grants.is_none()),
        "expected --portal"
    );
    ensure!(
        !portal || env::var_os("WAYLAND_SOCKET").is_none(),
        "portal requires a separate session"
    );
    let mut login = String::new();
    private_file("WINNERBOARD_RDP_CREDENTIALS")?.read_to_string(&mut login)?;
    let mut lines = login.lines();
    let username = lines.next().unwrap_or_default();
    let password = lines.next().unwrap_or_default();
    ensure!(
        !username.trim().is_empty()
            && !password.trim().is_empty()
            && lines.next().is_none()
            && !login.contains('\0'),
        "expected username and password on separate lines"
    );
    let port = env::var("WINNERBOARD_RDP_PORT")
        .context("WINNERBOARD_RDP_PORT")?
        .parse::<NonZeroU16>()?;
    let certs = CertificateDer::pem_file_iter(
        env::var_os("WINNERBOARD_RDP_CERT").context("WINNERBOARD_RDP_CERT")?,
    )?
    .collect::<Result<Vec<_>, _>>()?;
    let public_key = Certificate::from_der(certs.first().context("missing certificate")?)?
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .context("invalid certificate public key")?
        .to_vec();
    let key = PrivateKeyDer::from_pem_reader(private_file("WINNERBOARD_RDP_KEY")?)?;
    let tls = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;

    let mut input = None;
    let mut clipboard = None;
    let mut audio = None;
    let mut portal_input = None;
    let mut login_control = None;
    if portal {
        if let Some(grants) = portal_grants {
            let (sender, receiver) = UnixDatagram::pair()?;
            sender.set_nonblocking(true)?;
            input = Some(input::Handler::new(&grants, sender)?);
            portal_input = Some((grants, receiver));
        }
    } else {
        let grants = env::var_os("WINNERBOARD_RDP_INPUT");
        let share_clipboard =
            env::var_os("WINNERBOARD_RDP_CLIPBOARD").as_deref() == Some("1".as_ref());
        if share_clipboard || grants.is_some() {
            let socket = input::parent_socket()?;
            if let Some(grants) = grants {
                input = Some(input::Handler::new(
                    grants.to_str().context("invalid input grants")?,
                    socket.try_clone()?,
                )?);
            }
            if env::var_os("WINNERBOARD_RDP_SESSION").as_deref() == Some("1".as_ref()) {
                ensure!(
                    !share_clipboard,
                    "login and clipboard channels are exclusive"
                );
                login_control = Some((
                    input.clone().context("login requires input")?,
                    socket.try_clone()?,
                ));
            }
            if share_clipboard {
                clipboard = Some(clipboard::factory(socket)?);
            }
        }
        audio = env::var("WINNERBOARD_RDP_AUDIO")
            .ok()
            .map(audio::factory)
            .transpose()?;
    }
    let mut monitors = Vec::new();
    let resizable = input.as_ref().is_some_and(input::Handler::allows_resize);
    let multiple = if let Some(raw) = env::var_os("WINNERBOARD_RDP_MONITORS") {
        ensure!(
            !portal && login_control.is_some() && (!resizable || avc),
            "multiple monitors require dedicated login and AVC for resizing"
        );
        monitors = serde_json::from_str(raw.to_str().context("invalid monitor list")?)?;
        rdp_desktop_size(&monitors).context("invalid monitor layout")?;
        Some(Arc::new(MonitorSetup {
            count: monitors.len() as u32,
            accepted: Mutex::default(),
        }))
    } else {
        None
    };
    let rdpei = input.as_ref().and_then(input::Handler::rdpei_factory);
    let (tx, mut frames) = watch::channel(None);
    let vaapi = backends
        .iter()
        .filter_map(|backend| match backend {
            encoder::Backend::Vaapi(device) => Some(device.clone()),
            _ => None,
        })
        .collect();
    let source = async move {
        if portal {
            return portal::run(virtual_output, portal_input, tx).await;
        }
        let (done, stopped) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = done.send(
                capture::run(tx, monitors, resizable, vaapi)
                    .map_err(|error| anyhow::Error::msg(error.to_string())),
            );
        });
        stopped.await?
    };
    tokio::pin!(source);
    tokio::select! {
        biased;
        result = &mut source => return result,
        result = frames.changed() => if result.is_err() {
            source.await?;
            anyhow::bail!("capture ended before the first frame");
        },
    }
    let signals = Arc::new(Signals::default());
    let display = Display {
        backends,
        signals: signals.clone(),
        input: input.clone(),
        portal,
        multiple,
        frames: frames.clone(),
        negotiated: Arc::default(),
    };
    let builder = RdpServer::builder()
        .with_addr((Ipv4Addr::LOCALHOST, port.get()))
        .with_hybrid(Arc::new(tls), public_key);
    let mut server = match input {
        Some(handler) => builder.with_input_handler(handler),
        None => builder.with_no_input(),
    }
    .with_display_handler(display.clone())
    .with_honor_client_monitor_layout(display.multiple.is_some())
    .with_gfx_factory(avc.then(|| {
        Box::new(graphics::Factory(signals.clone())) as Box<dyn ironrdp_server::GfxServerFactory>
    }))
    .with_egfx_core_frame_ack_limit(avc)
    .with_rdpei_factory(rdpei)
    .with_cliprdr_factory(clipboard)
    .with_sound_factory(audio)
    .with_connection_handler(Some(Box::new(display)))
    .build();
    server.set_credentials(Some(Credentials {
        username: username.to_owned(),
        password: password.to_owned(),
        domain: None,
    }));
    server.enable_autodetect();
    let sender = server.event_sender().clone();
    signals.sender.set(sender.clone()).unwrap();
    let commands = async move {
        if let Some((input, socket)) = login_control {
            input.session_commands(socket, sender).await
        } else {
            std::future::pending().await
        }
    };
    tokio::select! {
        biased;
        result = source => result,
        result = commands => result,
        result = server.run() => result.map_err(Into::into),
    }
}
