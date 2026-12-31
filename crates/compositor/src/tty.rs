mod dumb;
use crate::display::{Canvas, Graphics};
use dumb::Dumb;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};
use winnerboard_graphics::Renderer;

use crate::{Result, State};
use smithay::{
    backend::{
        allocator::{
            Fourcc,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmEvent, DrmEventTime, DrmNode, DrmSurface,
            GbmBufferedSurface, NodeType,
        },
        egl::{EGLContext, EGLDisplay},
        renderer::{
            Bind, ExportMem,
            damage::OutputDamageTracker,
            element::RenderElementStates,
            gles::{GlesRenderbuffer, GlesRenderer},
        },
        session::{Event, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    output::{Mode, Output},
    reexports::{
        calloop::EventLoop,
        drm::control::{Device, connector},
        rustix::{
            fs::OFlags,
            time::{ClockId, clock_gettime},
        },
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
    },
    utils::Rectangle,
};
use winnerboard_core::DisplayId;

fn render_node(fd: &DrmDeviceFd) -> Option<DrmNode> {
    DrmNode::from_file(fd)
        .ok()?
        .node_with_type(NodeType::Render)?
        .ok()
}

fn monotonic_now() -> Duration {
    let now = clock_gettime(ClockId::Monotonic);
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

fn flip_time(time: DrmEventTime) -> (Duration, bool) {
    match time {
        DrmEventTime::Monotonic(time) => (time, true),
        DrmEventTime::Realtime(time) => {
            let elapsed = SystemTime::now().duration_since(time).unwrap_or_default();
            (monotonic_now().saturating_sub(elapsed), false)
        }
    }
}

struct SubmittedFrame {
    primary: bool,
    lock: Option<ExtSessionLockV1>,
    consent: Option<Instant>,
}

type Native = GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, SubmittedFrame>;

enum Surface {
    Native(Box<Native>, Option<Box<Dumb>>),
    Dumb(Box<DrmSurface>, Box<Dumb>),
}

impl Surface {
    fn drm(&self) -> &DrmSurface {
        match self {
            Self::Native(surface, _) => surface.surface(),
            Self::Dumb(surface, _) => surface,
        }
    }

    fn submitted(&mut self) -> Result<Option<SubmittedFrame>> {
        match self {
            Self::Native(surface, None) => Ok(surface.frame_submitted()?),
            Self::Native(_, Some(buffers)) | Self::Dumb(_, buffers) => Ok(buffers.submitted()),
        }
    }

    fn reset_age(&mut self) {
        if let Self::Native(surface, None) = self {
            surface.reset_buffer_ages();
        }
    }
}

const FLIP_TIMEOUT: Duration = Duration::from_secs(3);

struct Scanout {
    connector: connector::Handle,
    surface: Surface,
    extra: Option<(DisplayId, OutputDamageTracker)>,
    shown_lock: Option<ExtSessionLockV1>,
    active_since: Duration,
    powered: Option<bool>,
    flip_deadline: Option<Instant>,
    deferred: bool,
    failures: u8,
}

impl Scanout {
    // Only release in-flight buffers after the CRTC has been disabled.
    fn reset(&mut self) -> Result<()> {
        match &mut self.surface {
            Surface::Dumb(_, buffers) | Surface::Native(_, Some(buffers)) => buffers.reset(),
            Surface::Native(surface, None) if self.flip_deadline.is_some() => {
                surface.frame_submitted()?;
            }
            Surface::Native(_, None) => {}
        }
        self.flip_deadline = None;
        self.failures = 0;
        self.powered = None;
        self.active_since = monotonic_now();
        self.deferred = false;
        self.shown_lock = None;
        self.surface.reset_age();
        Ok(())
    }
}

struct Gpu {
    outputs: Vec<Scanout>,
    drm: DrmDevice,
    native: Option<(GbmDevice<DrmDeviceFd>, EGLDisplay)>,
    paused: bool,
    rescan: bool,
}

impl Gpu {
    fn scan(
        &mut self,
        mut state: Option<&mut State>,
        graphics: &Graphics,
        canvases: &mut HashMap<connector::Handle, Canvas>,
    ) -> Result<()> {
        let resources = self.drm.resource_handles()?;
        let connected = resources
            .connectors()
            .iter()
            .filter_map(|&handle| {
                self.drm
                    .get_connector(handle, true)
                    .ok()
                    .filter(|info| info.state() == connector::State::Connected)
            })
            .collect::<Vec<_>>();
        if let Some(state) = state.as_deref_mut() {
            self.outputs.retain(|output| {
                if connected.iter().any(|info| {
                    info.handle() == output.connector
                        && info.modes().contains(&output.surface.drm().pending_mode())
                }) {
                    return true;
                }
                let screen = match &output.extra {
                    Some((id, _)) => state.extra.output(*id),
                    None => Some(&state.output),
                };
                let canvas = canvases.remove(&output.connector);
                if let Some(screen) = screen {
                    clear_scene(canvas.as_ref(), screen);
                }
                if let Some((id, _)) = &output.extra {
                    if let Some(screen) = state.extra.output(*id).cloned() {
                        state.power.remove(&screen);
                        state.discard_output(&screen);
                    }
                    state.detach_physical(*id);
                } else {
                    state.power.remove(&state.output);
                    state.discard_output(&state.output.clone());
                    // Retire primary streams before another connector inherits this output.
                    state.capture.resize((0, 0).into());
                }
                false
            });
            if let Some(primary) = self.outputs.first_mut()
                && let Some((id, _)) = primary.extra.take()
            {
                if let Some(screen) = state.extra.output(id).cloned() {
                    clear_scene(canvases.get(&primary.connector), &screen);
                    state.power.remove(&screen);
                    state.discard_output(&screen);
                }
                state.detach_physical(id);
                primary.powered = None;
                primary.shown_lock = None;
                primary.surface.reset_age();
                state.resize_physical(primary.surface.drm().pending_mode().into());
            }
        }
        'outputs: for info in &connected {
            let handle = info.handle();
            if self.outputs.iter().any(|output| output.connector == handle) {
                continue;
            }
            // Try all native modes first, then let this connector fall back independently.
            for native in self.native.iter().map(Some).chain([None]) {
                for &encoder in info.encoders() {
                    let Ok(encoder) = self.drm.get_encoder(encoder) else {
                        continue;
                    };
                    for crtc in resources.filter_crtcs(encoder.possible_crtcs()) {
                        if self
                            .outputs
                            .iter()
                            .any(|output| output.surface.drm().crtc() == crtc)
                        {
                            continue;
                        }
                        for &mode in info.modes() {
                            let Ok(surface) = self.drm.create_surface(crtc, mode, &[handle]) else {
                                continue;
                            };

                            let mode: Mode = mode.into();
                            let (surface, canvas) = if let Some((gbm, display)) = native {
                                let allocator = GbmAllocator::new(
                                    gbm.clone(),
                                    GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                                );
                                let Ok(surface) = GbmBufferedSurface::new(
                                    surface,
                                    allocator,
                                    &[Fourcc::Xrgb8888, Fourcc::Argb8888],
                                    display.dmabuf_render_formats().iter().copied(),
                                ) else {
                                    continue;
                                };
                                (Surface::Native(Box::new(surface), None), None)
                            } else {
                                let size = mode.size;
                                let Ok(buffers) = Dumb::new(&surface, size) else {
                                    continue;
                                };
                                let Ok(canvas) = Canvas::new(graphics, size) else {
                                    continue;
                                };
                                (
                                    Surface::Dumb(Box::new(surface), Box::new(buffers)),
                                    Some(canvas),
                                )
                            };
                            let extra = if let Some(state) = state.as_deref_mut() {
                                if self.outputs.is_empty() {
                                    state.resize_physical(mode);
                                    None
                                } else {
                                    let Some(id) = state.attach_physical(mode, info.to_string())
                                    else {
                                        continue 'outputs;
                                    };
                                    Some((
                                        id,
                                        OutputDamageTracker::from_output(
                                            state
                                                .extra
                                                .output(id)
                                                .ok_or("Missing physical output")?,
                                        ),
                                    ))
                                }
                            } else {
                                None
                            };
                            if let Some(canvas) = canvas {
                                canvases.insert(handle, canvas);
                            }
                            self.outputs.push(Scanout {
                                connector: handle,
                                surface,
                                extra,
                                active_since: monotonic_now(),
                                powered: None,
                                flip_deadline: None,
                                deferred: false,
                                failures: 0,
                                shown_lock: None,
                            });
                            if state.is_none() {
                                return Ok(());
                            }
                            continue 'outputs;
                        }
                    }
                }
            }
        }
        if let Some(state) = state {
            let mut outputs = HashMap::new();
            for scanout in &self.outputs {
                let Some(info) = connected
                    .iter()
                    .find(|info| info.handle() == scanout.connector)
                else {
                    continue;
                };
                let output = match &scanout.extra {
                    Some((id, _)) => state.extra.output(*id).ok_or("Missing physical output")?,
                    None => &state.output,
                };
                outputs.insert(info.to_string(), output.clone());
                outputs.insert(output.name(), output.clone());
            }
            if state
                .tablet
                .outputs
                .iter()
                .any(|(name, output)| outputs.get(name) != Some(output))
            {
                state.cancel_touches();
                state.cancel_tablet();
            }
            state.tablet.outputs = outputs;
        }
        self.rescan = false;
        Ok(())
    }

    fn confirm_lock(&self, state: &mut State) {
        if state.lock.pending()
            && !self.rescan
            && !self.paused
            && !self.outputs.is_empty()
            && self
                .outputs
                .iter()
                .all(|output| output.powered == Some(true) && output.shown_lock == state.lock.owner)
        {
            state.lock.presented();
        }
    }
}

fn clear_scene(canvas: Option<&Canvas>, output: &Output) {
    match canvas {
        Some(canvas) => canvas.clear(output),
        None => crate::display::clear_scene::<GlesRenderer>(output),
    }
}

pub struct Tty {
    renderer: Option<GlesRenderer>,
    canvases: HashMap<connector::Handle, Canvas>,
    gpu: Rc<RefCell<Gpu>>,
}

impl Tty {
    pub(crate) fn gles(&mut self) -> Option<&mut GlesRenderer> {
        self.renderer.as_mut()
    }

    pub(crate) fn canvas(&self) -> Option<&Canvas> {
        self.canvases
            .get(&self.gpu.borrow().outputs.first()?.connector)
    }

    pub(crate) fn drm_fd(&self) -> DrmDeviceFd {
        self.gpu.borrow().drm.device_fd().clone()
    }

    pub(crate) fn flip_deadline(&self) -> Option<Instant> {
        let gpu = self.gpu.borrow();
        if gpu.paused {
            return None;
        }
        gpu.outputs.iter().filter_map(|o| o.flip_deadline).min()
    }

    pub(crate) fn recover_flips(&self, state: &mut State) -> Result<()> {
        let now = Instant::now();
        let expired = |output: &Scanout| output.flip_deadline.is_some_and(|time| time <= now);
        let gpu = &mut *self.gpu.borrow_mut();
        if gpu.paused || !gpu.outputs.iter().any(expired) {
            return Ok(());
        }
        // Legacy clear only sets DPMS; it does not release the scanned framebuffer.
        let legacy = !gpu.drm.is_atomic();
        if legacy && let Err(error) = gpu.drm.reset_state() {
            eprintln!("Resetting stalled DRM device: {error}");
            for output in gpu.outputs.iter_mut().filter(|o| expired(o)) {
                output.flip_deadline = Some(Instant::now() + FLIP_TIMEOUT);
            }
            return Ok(());
        }
        for output in &mut gpu.outputs {
            if !legacy {
                if !expired(output) {
                    continue;
                }
                if let Err(error) = output.surface.drm().clear() {
                    eprintln!("Resetting stalled DRM output: {error}");
                    output.flip_deadline = Some(Instant::now() + FLIP_TIMEOUT);
                    continue;
                }
            }
            output.reset()?;
            let screen = match &output.extra {
                Some((id, _)) => state.extra.output(*id).cloned(),
                None => {
                    state.consent_ready = false;
                    Some(state.output.clone())
                }
            };
            if let Some(screen) = screen {
                eprintln!("DRM flip timed out; redrawing {}", screen.name());
                state.discard_flip(&screen);
            }
            state.redraw = true;
        }
        Ok(())
    }

    pub fn init(
        events: &EventLoop<State>,
        graphics: &Graphics,
        drm_device: Option<&std::path::Path>,
    ) -> Result<(Self, Mode)> {
        let (mut session, notifier) = LibSeatSession::new()?;
        let udev = UdevBackend::new(session.seat())?;
        let path = if let Some(path) = drm_device {
            let path = path.canonicalize()?;
            udev.device_list()
                .find(|(_, card)| *card == path)
                .ok_or("DRM device is not a card on this seat")?
                .1
                .to_owned()
        } else {
            primary_gpu(session.seat())?.ok_or("No primary GPU on this seat")?
        };
        let fd = session.open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK)?;
        let (drm, source) = DrmDevice::new(DrmDeviceFd::new(fd.into()), true)?;
        let mut gpu = Gpu {
            drm,
            native: None,
            outputs: Vec::new(),
            paused: !session.is_active(),
            rescan: true,
        };
        let mut canvases = HashMap::new();
        let mut renderer = None;
        let same_gpu = graphics.options.gpu.as_ref().is_none_or(|path| {
            DrmNode::from_path(path)
                .is_ok_and(|node| render_node(gpu.drm.device_fd()) == Some(node))
        });
        if graphics.options.renderer == Renderer::Vulkan {
            gpu.scan(None, graphics, &mut canvases)?;
        }
        if gpu.outputs.is_empty() && same_gpu && graphics.options.renderer != Renderer::Software {
            let native = (|| -> Result<Option<GlesRenderer>> {
                let gbm = GbmDevice::new(gpu.drm.device_fd().clone())?;
                // This backend owns the only EGL display for this GBM device.
                let display = unsafe { EGLDisplay::new(gbm.clone())? };
                let mut renderer = unsafe { GlesRenderer::new(EGLContext::new(&display)?)? };
                if graphics.options.renderer == Renderer::Auto
                    && !crate::display::gles_device(&mut renderer).1
                {
                    // Keep software GBM as a last resort for cards without dumb scanout.
                    gpu.scan(None, graphics, &mut canvases)?;
                    if !gpu.outputs.is_empty() {
                        return Ok(None);
                    }
                }
                gpu.native = Some((gbm, display));
                gpu.scan(None, graphics, &mut canvases)?;
                if gpu.outputs.is_empty() {
                    return Err("No connected DRM output supports GBM scanout".into());
                }
                Ok(Some(renderer))
            })();
            match native {
                Ok(gles) => renderer = gles,
                Err(error) => {
                    eprintln!("Native DRM rendering: {error}; trying offscreen rendering");
                    gpu.native = None;
                }
            }
        }
        if gpu.outputs.is_empty() && graphics.options.renderer != Renderer::Vulkan {
            gpu.scan(None, graphics, &mut canvases)?;
        }
        let mode = gpu
            .outputs
            .first()
            .ok_or("No connected DRM output")?
            .surface
            .drm()
            .pending_mode()
            .into();
        let mut input = crate::devices::attach(session.clone(), events)?;
        let gpu = Rc::new(RefCell::new(gpu));
        let device = gpu.clone();
        events
            .handle()
            .insert_source(udev, move |event, _, state| {
                let mut gpu = device.borrow_mut();
                match event {
                    UdevEvent::Changed { device_id } if device_id == gpu.drm.device_id() => {
                        gpu.rescan = true;
                        state.redraw = true;
                    }
                    UdevEvent::Removed { device_id } if device_id == gpu.drm.device_id() => {
                        state.discard_presentation();
                        state.running = false;
                    }
                    _ => {}
                }
            })?;
        let device = gpu.clone();
        events
            .handle()
            .insert_source(source, move |event, metadata, state| {
                let mut gpu = device.borrow_mut();
                match event {
                    DrmEvent::VBlank(crtc) if !gpu.paused => {
                        let Some(output) = gpu
                            .outputs
                            .iter_mut()
                            .find(|o| o.surface.drm().crtc() == crtc)
                        else {
                            return;
                        };
                        // DRM identifies flips only by CRTC, which can be reused after a reset.
                        let flip = metadata.map(|event| (flip_time(event.time), event.sequence));
                        if flip.is_some_and(|((time, _), _)| time < output.active_since) {
                            return;
                        }
                        match output.surface.submitted() {
                            Ok(Some(frame)) => {
                                output.flip_deadline = None;
                                if frame.primary != output.extra.is_none() {
                                    // This flip belonged to a secondary output before promotion.
                                    output.deferred = false;
                                    state.primary_pending = true;
                                    state.redraw = true;
                                    return;
                                }
                                output.shown_lock = frame.lock;
                                if output.extra.is_none()
                                    && !state.lock.active()
                                    && let Some(consent) = &state.consent
                                    && frame.consent == Some(consent.deadline)
                                {
                                    state.consent_ready = true;
                                }
                                if std::mem::take(&mut output.deferred) {
                                    if let Some((id, _)) = &output.extra {
                                        if let Some(desk) = state.extra.desk(*id) {
                                            state.extra.request_desk_frame(desk);
                                        }
                                    } else {
                                        state.primary_pending = true;
                                    }
                                }
                                let screen = match &output.extra {
                                    Some((id, _)) => state.extra.output(*id),
                                    None => Some(&state.output),
                                }
                                .cloned();
                                if let Some(screen) = screen {
                                    if output.powered != Some(true) {
                                        output.powered = Some(true);
                                        state.power.applied(&screen, true);
                                        state.redraw = true;
                                    }
                                    if let Some(((time, hardware), sequence)) = flip
                                        && output.shown_lock == state.lock.owner
                                    {
                                        state.presentation_shown(
                                            &screen,
                                            time,
                                            sequence.into(),
                                            hardware,
                                        );
                                    } else {
                                        state.discard_flip(&screen);
                                    }
                                }
                                gpu.confirm_lock(state);
                            }
                            Ok(None) => {}
                            Err(error) => {
                                eprintln!("Completing DRM page flip: {error}");
                                state.discard_presentation();
                                state.running = false;
                            }
                        }
                    }
                    DrmEvent::VBlank(_) => {}
                    DrmEvent::Error(error) => {
                        eprintln!("Reading DRM events: {error}");
                        state.discard_presentation();
                        state.running = false;
                    }
                }
            })?;
        let device = gpu.clone();
        events
            .handle()
            .insert_source(notifier, move |event, _, state| {
                let mut gpu = device.borrow_mut();
                match event {
                    Event::PauseSession => {
                        gpu.paused = true;
                        state.discard_presentation();
                        input.suspend();
                        state.cancel_input();
                        gpu.drm.pause();
                    }
                    Event::ActivateSession if gpu.paused => {
                        if let Err(error) = gpu.drm.activate(true) {
                            eprintln!("Activating DRM output: {error}");
                            state.running = false;
                        } else if input.resume().is_err() {
                            eprintln!("Resuming libinput failed");
                            state.running = false;
                        } else {
                            for output in &mut gpu.outputs {
                                if let Err(error) = output.reset() {
                                    eprintln!("Resetting DRM page flip: {error}");
                                    state.running = false;
                                    return;
                                }
                            }
                            state.consent_ready = false;
                            gpu.rescan = true;
                            gpu.paused = false;
                            state.redraw = true;
                        }
                    }
                    Event::ActivateSession => {}
                }
            })?;
        Ok((
            Self {
                renderer,
                gpu,
                canvases,
            },
            mode,
        ))
    }

    pub fn draw(
        &mut self,
        state: &mut State,
        damage: &mut OutputDamageTracker,
        primary_due: bool,
    ) -> Result<()> {
        let gpu = &mut *self.gpu.borrow_mut();
        if gpu.paused {
            for output in &gpu.outputs {
                let screen = match output.extra.as_ref() {
                    Some((id, _)) => state.extra.output(*id),
                    None => Some(&state.output),
                };
                if let Some(screen) = screen {
                    clear_scene(self.canvases.get(&output.connector), screen);
                }
            }
            state.discard_presentation();
            return Ok(());
        }
        if gpu.rescan {
            let graphics = state.graphics.clone();
            gpu.scan(Some(state), &graphics, &mut self.canvases)?;
            state.scale_changed();
        }
        if gpu.outputs.is_empty() {
            crate::display::clear_scene::<GlesRenderer>(&state.output);
            state.discard_output(&state.output.clone());
        }
        if state.lock.active()
            || state.lock_requested
            || state.locker_running
            || state.consent.is_some()
        {
            state.power.wake();
        }
        for index in 0..gpu.outputs.len() {
            let output = &mut gpu.outputs[index];
            if !output
                .extra
                .as_ref()
                .map_or(primary_due, |(id, _)| state.extra.scheduled(*id))
            {
                continue;
            }
            if output.flip_deadline.is_some() {
                output.deferred = true;
                continue;
            }
            let primary = output.extra.is_none();
            let screen = match &output.extra {
                Some((id, _)) => state.extra.output(*id).ok_or("Missing physical output")?,
                None => &state.output,
            };
            if !state.power.requested(screen) {
                clear_scene(self.canvases.get(&output.connector), screen);
                if output.powered != Some(false) {
                    if let Err(error) = output.surface.drm().clear() {
                        eprintln!("Disabling DRM output: {error}");
                        state.power.failed(screen);
                        state.redraw = true;
                        continue;
                    }
                    output.powered = Some(false);
                    output.shown_lock = None;
                    state.power.applied(screen, false);
                }
                state.discard_output(&screen.clone());
                continue;
            }
            if output.powered == Some(false) {
                // Smithay re-enables a cleared surface on the next commit or page flip.
                output.active_since = monotonic_now();
                output.surface.reset_age();
            }
            let screen = screen.clone();
            let reset = output.powered != Some(true) || output.shown_lock != state.lock.owner;
            let (desk, tracker) = match &mut output.extra {
                Some((id, tracker)) => (
                    Some(state.extra.desk(*id).ok_or("Missing physical workspace")?),
                    tracker,
                ),
                None => (None, &mut *damage),
            };
            if reset {
                *tracker = OutputDamageTracker::from_output(&screen);
            }
            let frame = SubmittedFrame {
                primary,
                lock: state.lock.owner.clone(),
                consent: if primary && !state.lock.active() {
                    state.consent.as_ref().map(|c| c.deadline)
                } else {
                    None
                },
            };
            let result = (|| -> Result<(RenderElementStates, bool)> {
                let (surface, buffers): (&DrmSurface, &mut Dumb) = match &mut output.surface {
                    Surface::Dumb(surface, buffers) => (surface, buffers),
                    Surface::Native(native, Some(buffers)) => (native.surface(), buffers),
                    Surface::Native(surface, None) => {
                        let renderer = self.renderer.as_mut().ok_or("Missing DRM renderer")?;
                        let (mut buffer, age) = surface.next_buffer()?;
                        let mut framebuffer = renderer.bind(&mut buffer)?;
                        let age = if reset { 0 } else { age.into() };
                        let transform = screen.current_transform();
                        let size = screen.current_mode().unwrap().size;
                        let result = if let Some(desk) = desk {
                            crate::display::render_desk(
                                state,
                                desk,
                                &screen,
                                renderer,
                                &mut framebuffer,
                                age,
                                tracker,
                            )?
                        } else {
                            crate::display::render(
                                state,
                                renderer,
                                &mut framebuffer,
                                age,
                                tracker,
                                None,
                            )?
                        };
                        let damaged = result.damage.is_some();

                        let copy = if output.powered != Some(true) {
                            None
                        } else if primary {
                            state.copy_output(
                                renderer,
                                &framebuffer,
                                result.damage.map(Vec::as_slice),
                            )
                        } else if !state.lock.active()
                            && state
                                .capture
                                .wants_frame_for(&screen, result.damage.map(Vec::as_slice))
                        {
                            Some(renderer.copy_framebuffer(
                                &framebuffer,
                                Rectangle::from_size((size.w, size.h).into()),
                                Fourcc::Xrgb8888,
                            ))
                        } else {
                            None
                        };
                        drop(framebuffer);
                        if let Some(rectangles) = result.damage {
                            // Smithay tracks damage in rotated output space; GBM clips use mode coordinates.
                            let bounds = transform.transform_size(size);
                            surface.queue_buffer(
                                Some(result.sync),
                                Some(
                                    rectangles
                                        .iter()
                                        .map(|r| transform.invert().transform_rect_in(*r, &bounds))
                                        .collect(),
                                ),
                                frame,
                            )?;
                        }
                        if let Some(mapping) = copy {
                            if !primary {
                                let pixels = mapping
                                    .as_ref()
                                    .ok()
                                    .and_then(|m| renderer.map_texture(m).ok());
                                state.capture.present_for(&screen, size, pixels, false);
                            } else {
                                state.send_copy(renderer, mapping);
                            }
                        }
                        if primary && output.powered == Some(true) {
                            state.send_previews::<_, GlesRenderbuffer>(
                                renderer,
                                smithay::utils::Transform::Flipped180,
                            );
                        }
                        return Ok((result.states, damaged));
                    }
                };
                let canvas = self
                    .canvases
                    .get_mut(&output.connector)
                    .ok_or("Missing DRM canvas")?;
                let (states, damaged) =
                    canvas.draw(state, &screen, desk, tracker, output.powered == Some(true))?;
                if damaged {
                    buffers.queue(surface, canvas, frame)?;
                }
                Ok((states, damaged))
            })();
            let (states, damaged) = match result {
                Ok(result) => result,
                Err(error) => {
                    let connector = output.connector;
                    state.discard_output(&screen);
                    if gpu
                        .drm
                        .get_connector(connector, true)
                        .is_ok_and(|info| info.state() != connector::State::Connected)
                    {
                        gpu.rescan = true;
                        state.redraw = true;
                        return Ok(());
                    }
                    *tracker = OutputDamageTracker::from_output(&screen);
                    output.surface.reset_age();
                    output.failures = output.failures.saturating_add(1);
                    if output.failures <= 2 {
                        eprintln!("Retrying DRM output {}: {error}", screen.name());
                        state.redraw = true;
                        continue;
                    }
                    if output.failures == 3
                        && let Surface::Native(native, fallback @ None) = &mut output.surface
                    {
                        // Keep the CRTC and its current framebuffer until a replacement has flipped.
                        let size = screen.current_mode().unwrap().size;
                        match Dumb::new(native.surface(), size)
                            .and_then(|buffers| Ok((buffers, Canvas::software(size)?)))
                        {
                            Ok((buffers, canvas)) => {
                                eprintln!(
                                    "DRM output {}: {error}; switching to Pixman",
                                    screen.name()
                                );
                                crate::display::clear_scene::<GlesRenderer>(&screen);
                                self.canvases.insert(connector, canvas);
                                *fallback = Some(Box::new(buffers));
                                output.failures = 0;
                                output.powered = None;
                                output.shown_lock = None;
                                output.active_since = monotonic_now();
                                state.redraw = true;
                                continue;
                            }
                            Err(error) => {
                                eprintln!(
                                    "DRM output {}: no software scanout: {error}",
                                    screen.name()
                                );
                            }
                        }
                    }
                    if let Some(canvas @ Canvas::Gpu(_)) = self.canvases.get_mut(&connector) {
                        eprintln!(
                            "DRM framebuffer {}: {error}; switching to Pixman",
                            screen.name()
                        );
                        canvas.clear(&screen);
                        *canvas = Canvas::software(screen.current_mode().unwrap().size)?;
                        output.failures = 0;
                        state.redraw = true;
                        continue;
                    }
                    if output.failures == 3 {
                        eprintln!("DRM output {}: {error}", screen.name());
                        state.power.failed(&screen);
                    }
                    continue;
                }
            };
            output.failures = 0;
            if damaged {
                output.flip_deadline = Some(Instant::now() + FLIP_TIMEOUT);
                state.presentation_submitted(&screen, &states);
            } else {
                state.discard_feedback(&screen);
            }
            if !primary && !state.lock.active() {
                state.extensions.physical_frames.push((screen, states));
            }
        }
        gpu.confirm_lock(state);
        Ok(())
    }
}
