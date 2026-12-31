use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant, SystemTime},
};

use crate::{Result, State};
use smithay::{
    backend::{
        allocator::{
            Fourcc,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{DrmDevice, DrmDeviceFd, DrmEvent, DrmEventTime, GbmBufferedSurface},
        egl::{EGLContext, EGLDisplay},
        renderer::{
            Bind, ExportMem,
            damage::OutputDamageTracker,
            gles::{GlesRenderbuffer, GlesRenderer},
        },
        session::{Event, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    output::Mode,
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
    lock: Option<ExtSessionLockV1>,
    consent: Option<Instant>,
}

struct Scanout {
    connector: connector::Handle,
    surface: GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, SubmittedFrame>,
    extra: Option<(DisplayId, OutputDamageTracker)>,
    shown_lock: Option<ExtSessionLockV1>,
    active_since: Duration,
    powered: Option<bool>,
    pending: bool,
    deferred: bool,
}

struct Gpu {
    outputs: Vec<Scanout>,
    drm: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
    display: EGLDisplay,
    paused: bool,
    rescan: bool,
}

impl Gpu {
    fn scan(&mut self, mut state: Option<&mut State>) -> Result<()> {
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
                        && info.modes().contains(&output.surface.pending_mode())
                }) {
                    return true;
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
                    state.power.remove(&screen);
                    state.discard_output(&screen);
                }
                state.detach_physical(id);
                primary.powered = None;
                primary.shown_lock = None;
                primary.surface.reset_buffer_ages();
                state.resize_physical(primary.surface.pending_mode().into());
            }
        }
        'outputs: for info in &connected {
            let handle = info.handle();
            if self.outputs.iter().any(|output| output.connector == handle) {
                continue;
            }
            for &encoder in info.encoders() {
                let Ok(encoder) = self.drm.get_encoder(encoder) else {
                    continue;
                };
                for crtc in resources.filter_crtcs(encoder.possible_crtcs()) {
                    if self
                        .outputs
                        .iter()
                        .any(|output| output.surface.crtc() == crtc)
                    {
                        continue;
                    }
                    for &mode in info.modes() {
                        let Ok(surface) = self.drm.create_surface(crtc, mode, &[handle]) else {
                            continue;
                        };
                        let allocator = GbmAllocator::new(
                            self.gbm.clone(),
                            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                        );
                        let Ok(surface) = GbmBufferedSurface::new(
                            surface,
                            allocator,
                            &[Fourcc::Xrgb8888, Fourcc::Argb8888],
                            self.display.dmabuf_render_formats().iter().copied(),
                        ) else {
                            continue;
                        };
                        let mode: Mode = mode.into();
                        let extra = if let Some(state) = state.as_deref_mut() {
                            if self.outputs.is_empty() {
                                state.resize_physical(mode);
                                None
                            } else {
                                let Some(id) = state.attach_physical(mode, info.to_string()) else {
                                    continue 'outputs;
                                };
                                Some((
                                    id,
                                    OutputDamageTracker::from_output(
                                        state.extra.output(id).ok_or("Missing physical output")?,
                                    ),
                                ))
                            }
                        } else {
                            None
                        };
                        self.outputs.push(Scanout {
                            connector: handle,
                            surface,
                            extra,
                            active_since: monotonic_now(),
                            powered: None,
                            pending: false,
                            deferred: false,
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
        if let Some(state) = state {
            let mut outputs = std::collections::HashMap::new();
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

pub struct Tty {
    renderer: GlesRenderer,
    gpu: Rc<RefCell<Gpu>>,
}

impl Tty {
    pub(crate) fn gles(&mut self) -> &mut GlesRenderer {
        &mut self.renderer
    }

    pub(crate) fn drm_fd(&self) -> DrmDeviceFd {
        self.gpu.borrow().drm.device_fd().clone()
    }

    pub fn init(events: &EventLoop<State>) -> Result<(Self, Mode)> {
        let (mut session, notifier) = LibSeatSession::new()?;
        let udev = UdevBackend::new(session.seat())?;
        let path = primary_gpu(session.seat())?.ok_or("No primary GPU on this seat")?;
        let fd = session.open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK)?;
        let (drm, source) = DrmDevice::new(DrmDeviceFd::new(fd.into()), true)?;
        let gbm = GbmDevice::new(drm.device_fd().clone())?;
        // This backend owns the only EGL display for this GBM device.
        let display = unsafe { EGLDisplay::new(gbm.clone())? };
        let mut gpu = Gpu {
            drm,
            gbm,
            display,
            outputs: Vec::new(),
            paused: !session.is_active(),
            rescan: true,
        };
        gpu.scan(None)?;
        let mode = gpu
            .outputs
            .first()
            .ok_or("No connected DRM output supports GBM scanout")?
            .surface
            .pending_mode()
            .into();
        // The new context stays on the compositor thread.
        let renderer = unsafe { GlesRenderer::new(EGLContext::new(&gpu.display)?)? };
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
                        let Some(output) =
                            gpu.outputs.iter_mut().find(|o| o.surface.crtc() == crtc)
                        else {
                            return;
                        };
                        // DRM identifies flips only by CRTC, which can be reused after a reset.
                        let flip = metadata.map(|event| (flip_time(event.time), event.sequence));
                        if flip.is_some_and(|((time, _), _)| time < output.active_since) {
                            return;
                        }
                        match output.surface.frame_submitted() {
                            Ok(Some(frame)) => {
                                output.pending = false;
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
                            // The modeset reset disabled every CRTC; pre-pause flips cannot be credited.
                            for output in &mut gpu.outputs {
                                if output.pending
                                    && let Err(error) = output.surface.frame_submitted()
                                {
                                    eprintln!("Resetting DRM page flip: {error}");
                                    state.running = false;
                                    return;
                                }
                                output.pending = false;
                                output.powered = None;
                                output.active_since = monotonic_now();
                                output.deferred = false;
                                output.shown_lock = None;
                                output.surface.reset_buffer_ages();
                            }
                            gpu.rescan = true;
                            gpu.paused = false;
                            state.redraw = true;
                        }
                    }
                    Event::ActivateSession => {}
                }
            })?;
        Ok((Self { renderer, gpu }, mode))
    }

    pub fn draw(
        &mut self,
        state: &mut State,
        damage: &mut OutputDamageTracker,
        primary_due: bool,
    ) -> Result<()> {
        let gpu = &mut *self.gpu.borrow_mut();
        if gpu.paused {
            crate::display::clear_scene::<GlesRenderer>(&state.output);
            for (output, id) in state.extra.outputs() {
                if state.extra.physical_desk(id) {
                    crate::display::clear_scene::<GlesRenderer>(output);
                }
            }
            state.discard_presentation();
            return Ok(());
        }
        if gpu.rescan {
            gpu.scan(Some(state))?;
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
        for output in &mut gpu.outputs {
            if !output
                .extra
                .as_ref()
                .map_or(primary_due, |(id, _)| state.extra.scheduled(*id))
            {
                continue;
            }
            if output.pending {
                output.deferred = true;
                continue;
            }
            let primary = output.extra.is_none();
            let screen = match &output.extra {
                Some((id, _)) => state.extra.output(*id).ok_or("Missing physical output")?,
                None => &state.output,
            };
            if !state.power.requested(screen) {
                crate::display::clear_scene::<GlesRenderer>(screen);
                if output.powered != Some(false) {
                    if let Err(error) = output.surface.surface().clear() {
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
                output.surface.reset_buffer_ages();
                *match &mut output.extra {
                    Some((_, tracker)) => tracker,
                    None => &mut *damage,
                } = OutputDamageTracker::from_output(screen);
            }
            let (mut buffer, age) = output.surface.next_buffer()?;
            let mut framebuffer = self.renderer.bind(&mut buffer)?;
            let age = if output.powered != Some(true) || output.shown_lock != state.lock.owner {
                0
            } else {
                age.into()
            };
            let transform = screen.current_transform();
            let size = screen.current_mode().unwrap().size;
            let result = if let Some((id, tracker)) = &mut output.extra {
                let desk = state.extra.desk(*id).ok_or("Missing physical workspace")?;
                crate::display::render_desk(
                    state,
                    desk,
                    screen,
                    &mut self.renderer,
                    &mut framebuffer,
                    age,
                    tracker,
                )?
            } else {
                crate::display::render(
                    state,
                    &mut self.renderer,
                    &mut framebuffer,
                    age,
                    damage,
                    None,
                )?
            };
            let damaged = result.damage.is_some();
            let screen = screen.clone();
            let copy = if output.powered != Some(true) {
                None
            } else if primary {
                state.copy_output(&mut self.renderer, &framebuffer, damaged)
            } else if !state.lock.active() && state.capture.wants_frame_for(&screen, damaged) {
                Some(self.renderer.copy_framebuffer(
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
                if let Err(error) = output.surface.queue_buffer(
                    Some(result.sync),
                    Some(
                        rectangles
                            .iter()
                            .map(|r| transform.invert().transform_rect_in(*r, &bounds))
                            .collect(),
                    ),
                    SubmittedFrame {
                        lock: state.lock.owner.clone(),
                        consent: if primary && !state.lock.active() {
                            state.consent.as_ref().map(|consent| consent.deadline)
                        } else {
                            None
                        },
                    },
                ) {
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
                    if output.powered == Some(false) {
                        eprintln!("Enabling DRM output: {error}");
                        state.power.failed(&screen);
                        continue;
                    }
                    return Err(error.into());
                }
                output.pending = true;
                state.presentation_submitted(&screen, &result.states);
            } else {
                state.discard_feedback(&screen);
            }
            if !primary && !state.lock.active() {
                state
                    .extensions
                    .physical_frames
                    .push((screen.clone(), result.states));
            }
            if let Some(mapping) = copy {
                if !primary {
                    let pixels = mapping
                        .as_ref()
                        .ok()
                        .and_then(|m| self.renderer.map_texture(m).ok());
                    state.capture.present_for(&screen, size, pixels, false);
                } else {
                    state.send_copy(&mut self.renderer, mapping);
                }
            }
            if primary && output.powered == Some(true) {
                state.send_previews::<_, GlesRenderbuffer>(&mut self.renderer);
            }
        }
        gpu.confirm_lock(state);
        Ok(())
    }
}
