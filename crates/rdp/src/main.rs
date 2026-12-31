mod audio;
mod capture;
mod clipboard;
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
use futures_util::future::BoxFuture;
use graphics::{Pipeline, Signals, Status};
use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, Credentials, DesktopSize, DisplayContext, DisplayUpdate,
    RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, ServerError, ServerErrorExt, ServerEvent,
    ServerResult, autodetect::AutoDetectHandles,
};
use tokio::sync::{oneshot, watch};
use tokio::time::{Duration, Instant, sleep_until, timeout_at};
use tokio_rustls::rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use winnerboard_core::{RemoteInput, rdp_desktop_size};
use x509_cert::{Certificate, der::Decode};

#[derive(Clone)]
struct DesktopFrame {
    bitmap: BitmapUpdate,
    monitors: Vec<[u16; 2]>,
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
        *layout.accepted.lock().unwrap() = (info.client_desktop_size
            == desktop_size(&frame.bitmap)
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
            desktop_size(
                &self
                    .frames
                    .borrow()
                    .as_ref()
                    .expect("capture started")
                    .bitmap,
            )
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
                    size == desktop_size(&current.bitmap)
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
            encoder: Some(encoder::Encoder::default()),
            signals: self.signals.clone(),
            measure_at: Instant::now(),
            frames,
            negotiated: self.negotiated.clone(),
            delivered: None,
            pending: None,
            next_frame: Instant::now(),
        }))
    }
}

enum Transfer {
    Bitmap(BitmapUpdate),
    Video(Option<Vec<u8>>),
}

struct Prepared {
    frame: BitmapUpdate,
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
    pending: Option<BoxFuture<'static, ServerResult<Prepared>>>,
    next_frame: Instant,
}

fn changed_region(previous: &BitmapUpdate, frame: &BitmapUpdate) -> Option<BitmapUpdate> {
    // IronRDP diffs and RemoteFX tiles start at the update origin, not the desktop origin.
    const TILE: usize = 64;
    let width = usize::from(frame.width.get());
    let height = usize::from(frame.height.get());
    let (mut left, mut right) = (width, 0);
    let (mut top, mut bottom) = (height, 0);
    let rows = frame.data.chunks(frame.stride.get());
    let old_rows = previous.data.chunks(previous.stride.get());
    for (y, (row, old)) in rows.zip(old_rows).enumerate() {
        if row == old {
            continue;
        }
        top = top.min(y);
        bottom = y + 1;
        // Both capture paths publish packed BgrX32. Only expand the existing bounds.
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
    left -= left % TILE;
    top -= top % TILE;
    right = right.next_multiple_of(TILE).min(width);
    bottom = bottom.next_multiple_of(TILE).min(height);
    frame.sub(
        left as u16,
        top as u16,
        NonZeroU16::new((right - left) as u16).unwrap(),
        NonZeroU16::new((bottom - top) as u16).unwrap(),
    )
}

impl Updates {
    fn pace(&mut self) -> u32 {
        let now = Instant::now();
        // Advance IronRDP's per-connection measurements only when the desktop changes.
        if now >= self.measure_at {
            let _ = self
                .signals
                .sender
                .get()
                .unwrap()
                .send(ServerEvent::AutoDetectRttRequest);
            self.measure_at = now + Duration::from_secs(2);
        }
        let bandwidth = self.network.bandwidth.load(Ordering::Relaxed);
        let rtt = self.network.rtt.load(Ordering::Relaxed);
        let (fps, kbps) = if bandwidth < 1500 || (250..u32::MAX).contains(&rtt) {
            (10, 1000)
        } else if bandwidth < 4500 || (100..u32::MAX).contains(&rtt) {
            (20, 3000)
        } else {
            (30, 8000)
        };
        self.next_frame = now + Duration::from_nanos(1_000_000_000_u64.div_ceil(fps));
        kbps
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
                let result = pending.await;
                self.pending = None;
                let Prepared {
                    frame,
                    transfer,
                    encoder,
                } = result?;
                self.encoder = encoder;
                let Some(transfer) = transfer else {
                    self.delivered = Some(frame);
                    continue;
                };
                let size = desktop_size(&frame);
                match transfer {
                    Transfer::Bitmap(region) => {
                        if self.pipeline.status() != Status::Bitmap {
                            self.signals.redraw.notify_one();
                            continue;
                        }
                        self.delivered = Some(frame);
                        return Ok(Some(DisplayUpdate::Bitmap(region)));
                    }
                    Transfer::Video(packet) => {
                        let Some(id) = self.pipeline.send(
                            &frame,
                            packet.as_deref(),
                            self.signals.sender.get().unwrap(),
                        ) else {
                            return Ok(None);
                        };
                        if self.resize.take().is_some() {
                            self.confirm = Some((id, Instant::now() + Duration::from_secs(5)));
                        }
                        self.delivered = Some(frame);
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
                    _ = self.signals.redraw.notified() => self.delivered = None,
                    result = self.frames.changed() => if result.is_err() { return Ok(None); },
                }
                self.frames.borrow_and_update().clone()
            };
            let Some(DesktopFrame {
                bitmap: frame,
                monitors,
            }) = captured
            else {
                return Ok(None);
            };
            let size = desktop_size(&frame);
            let video = self.pipeline.status() == Status::Ready;
            if self.monitors != monitors {
                if !video || self.resize.is_none() {
                    return Ok(None);
                }
                self.pipeline.set_monitors(monitor_layout(&monitors));
                self.monitors = monitors;
                self.delivered = None;
                self.encoder = Some(encoder::Encoder::default());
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
            let kbps = self.pace();
            let previous = self
                .delivered
                .take()
                .filter(|old| desktop_size(old) == size);
            let mut encoder = self.encoder.take();
            self.pending = Some(Box::pin(async move {
                let (frame, region) = if let Some(previous) = previous {
                    tokio::task::spawn_blocking(move || {
                        let region = if video {
                            (frame.data != previous.data).then(|| frame.clone())
                        } else {
                            changed_region(&previous, &frame)
                        };
                        (frame, region)
                    })
                    .await
                    .map_err(|e| ServerError::custom("frame comparison", e))?
                } else {
                    (frame.clone(), Some(frame))
                };
                let transfer = match region {
                    None => None,
                    Some(_) if video => {
                        let packet = if let Some(codec) = encoder.as_mut() {
                            codec.encode(&frame, kbps).await.ok()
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
                Ok(Prepared {
                    frame,
                    transfer,
                    encoder,
                })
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
    let mut virtual_output = false;
    let mut portal_grants = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" => {
                println!(
                    "winnerboard-rdp --portal [--avc] [--virtual] [--input keyboard,pointer,touch]"
                );
                return Ok(());
            }
            "--portal" => portal = true,
            "--avc" => avc = true,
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
    let source = async move {
        if portal {
            return portal::run(virtual_output, portal_input, tx).await;
        }
        let (done, stopped) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = done.send(
                capture::run(tx, monitors, resizable)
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
