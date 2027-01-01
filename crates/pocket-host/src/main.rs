mod glyphs;
mod gpu;
mod icons;
mod ime;
mod motion;
mod previews;
mod scroll;
mod shell;

pub mod profile {
    include!("../pocket_profile.rs");
}

use std::{
    collections::HashMap,
    env, io,
    os::{
        fd::AsFd,
        unix::net::{UnixDatagram, UnixStream},
    },
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use pocket_drivers::{CancelledContact, Contact, Pointer};
use pocket_render::damage::DamagePlan;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm, delegate_touch,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop, Interest, Mode, PostAction, channel,
            generic::Generic,
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardData, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerData, PointerEvent, PointerEventKind, PointerHandler},
        touch::{TouchData, TouchHandler},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard,
        wl_output::{Transform, WlOutput},
        wl_pointer::{AxisSource, WlPointer},
        wl_seat::WlSeat,
        wl_shm::Format,
        wl_surface::WlSurface,
        wl_touch::WlTouch,
    },
};

use shell::Shell;
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{Event, WpFractionalScaleV1},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_hold_v1::{Event as HoldEvent, ZwpPointerGestureHoldV1},
    zwp_pointer_gesture_pinch_v1::{Event as PinchEvent, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};
use winnerboard_input::{Phase, Sample, Tablet, TabletHandler, delegate_tablet};

use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::{self, WpPresentation},
    wp_presentation_feedback::{self, WpPresentationFeedback},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Presentation {
    protocol: Option<WpPresentation>,
    monotonic: bool,
    pending: u8,
    requested: u64,
    completed: u64,
    last: Option<(Duration, Duration)>,
}

impl Presentation {
    fn animation_time(&self) -> Instant {
        let now = Instant::now();
        let Some((presented, refresh)) = self.last else {
            return now;
        };
        let clock = Duration::from_micros(pangocairo::glib::monotonic_time() as u64);
        let Some(age) = clock.checked_sub(presented) else {
            return now;
        };
        if age >= refresh * 3 {
            return now;
        }
        // Sample the next refresh without delaying the commit.
        now + refresh - Duration::from_nanos((age.as_nanos() % refresh.as_nanos()) as u64)
    }
}

struct Host {
    presentation: Presentation,
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    keyboard: Option<WlKeyboard>,
    focus: Option<Modifiers>,
    ime: ime::Ime,
    integer_scale: i32,
    fractional_scale: Option<u32>,
    pointer: Option<WlPointer>,
    gestures: Option<ZwpPointerGesturesV1>,
    pointer_pinch: Option<ZwpPointerGesturePinchV1>,
    pointer_hold: Option<ZwpPointerGestureHoldV1>,
    pointer_position: [f64; 2],
    pinch_center: Option<[f64; 2]>,
    touch: Option<WlTouch>,
    tablet: Tablet,
    pen_focus: Option<WlSeat>,
    pen_contact: bool,
    hold: Option<(Instant, f64, f64)>,
    fingers: HashMap<i32, (f64, f64)>,
    destination: [u32; 2],
    shm: Shm,
    pool: SlotPool,
    front: Option<Buffer>,
    back: Option<(Buffer, DamagePlan)>,
    layer: LayerSurface,
    viewport: WpViewport,
    input_scale: Option<[f64; 2]>,
    shell: Shell,
    gpu: Option<gpu::Gpu>,
    loading_icons: bool,
    previews: previews::Previews,
    size: Option<[u32; 2]>,
    dirty: bool,
    pending: bool,
    frame_request: Option<u32>,
    closed: bool,
    error: Option<Box<dyn std::error::Error>>,
}

fn validate(path: &Path) -> Result<()> {
    use winnerboard_core::{
        Display, DisplayId, DisplayKind, PROTOCOL_VERSION, Scope, Seat, SeatId, Session, SessionId,
        Snapshot, Workspace, WorkspaceId,
    };

    let mut shell = Shell::load(path)?;
    let size = shell.profile.logical_viewports[0];
    let scope = Scope {
        session: SessionId(1),
        display: DisplayId(1),
        seat: SeatId(1),
    };
    let snapshot = Snapshot {
        version: PROTOCOL_VERSION,
        sequence: 1,
        reload: false,
        scope,
        session: Session {
            id: scope.session,
            displays: vec![Display {
                id: scope.display,
                kind: DisplayKind::Virtual,
                size: size.map(|v| v as i32),
                logical: size.map(|v| v as i32),
                position: [0, 0],
                usable: [0, 0, size[0] as i32, size[1] as i32],
                workspace: WorkspaceId(1),
                scale: 100,
                rotation: 0,
                refresh: 60000,
            }],
            seats: vec![Seat {
                id: scope.seat,
                display: scope.display,
                focus: None,
            }],
            workspaces: vec![Workspace {
                id: WorkspaceId(1),
                name: "1".into(),
                layout: None,
                windows: vec![],
            }],
        },
        desktop: Default::default(),
    };
    shell.preview(size, &serde_json::to_vec(&snapshot)?, snapshot, 0)
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let path = args.next().ok_or("expected a Shell bundle")?;
    if path == "--validate" {
        let bundle = args.next().ok_or("expected --validate BUNDLE.pkb")?;
        if args.next().is_some() {
            return Err("expected --validate BUNDLE.pkb".into());
        }
        return validate(Path::new(&bundle));
    }
    let reload = match (args.next(), args.next(), args.next()) {
        (None, None, None) => path.clone(),
        (Some(flag), Some(bundle), None) if flag == "--reload-from" => bundle,
        _ => return Err("expected BUNDLE.pkb [--reload-from BUNDLE.pkb]".into()),
    };
    let connection =
        Connection::from_socket(UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?))?;
    let channel = UnixDatagram::from(io::stdout().as_fd().try_clone_to_owned()?);
    let mut events = EventLoop::<Host>::try_new()?;
    let (globals, queue) = registry_queue_init(&connection)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let layer = LayerShell::bind(&globals, &qh)?.create_layer_surface(
        &qh,
        compositor.create_surface(&qh),
        Layer::Background,
        Some("winnerboard"),
        None,
    );
    layer.set_keyboard_interactivity(KeyboardInteractivity::OnDemand);
    layer.set_anchor(Anchor::all());
    layer.set_exclusive_zone(-1);
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ())?;
    let viewport = viewporter.get_viewport(layer.wl_surface(), &qh, ());
    if let Ok(manager) = globals.bind::<WpFractionalScaleManagerV1, _, _>(&qh, 1..=1, ()) {
        manager.get_fractional_scale(layer.wl_surface(), &qh, ());
        manager.destroy();
    }
    layer.commit();
    let seats = SeatState::new(&globals, &qh);
    let mut tablet = Tablet::new(&globals, &qh);
    for seat in seats.seats() {
        tablet.attach(&seat, &qh);
    }
    let mut host = Host {
        presentation: Presentation {
            protocol: globals.bind(&qh, 1..=1, ()).ok(),
            ..Default::default()
        },
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats,
        tablet,
        pen_focus: None,
        pen_contact: false,
        hold: None,
        keyboard: None,
        focus: None,
        ime: ime::Ime::new(&globals, &qh),
        integer_scale: 1,
        fractional_scale: None,
        pointer: None,
        gestures: globals.bind(&qh, 1..=3, ()).ok(),
        pointer_pinch: None,
        pointer_hold: None,
        pointer_position: [0.0; 2],
        pinch_center: None,
        touch: None,
        fingers: HashMap::new(),
        destination: [0; 2],
        pool: SlotPool::new(4096, &shm)?,
        front: None,
        back: None,
        shm,
        layer,
        viewport,
        input_scale: None,
        shell: Shell::load(Path::new(&path))?,
        gpu: gpu::Gpu::new(),
        loading_icons: false,
        previews: previews::Previews::new(&globals, &qh),
        size: None,
        dirty: false,
        pending: false,
        frame_request: None,
        closed: false,
        error: None,
    };
    let (loaded, ready) = channel::sync_channel(1);
    events.handle().insert_source(ready, |event, _, host| {
        if let channel::Event::Msg(images) = event {
            host.loading_icons = false;
            match host.shell.install_icons(images) {
                Ok(changed) => host.dirty |= changed,
                Err(error) => host.error = Some(error),
            }
        }
    })?;
    WaylandSource::new(connection, queue).insert(events.handle())?;
    events
        .handle()
        .insert_source(Timer::from_deadline(host.tick_clock()), |_, _, host| {
            TimeoutAction::ToInstant(host.tick_clock())
        })?;
    let mut packet = vec![0; winnerboard_core::MAX_SNAPSHOT_SIZE + 1];
    events.handle().insert_source(
        Generic::new(channel, Interest::READ, Mode::Level),
        move |_, socket, host| {
            let len = socket.recv(&mut packet)?;
            let (snapshot, size_bytes, index) = host.shell.decode(&mut packet, len)?;
            let full = &packet[..size_bytes];
            let receipt = winnerboard_core::Command {
                version: snapshot.version,
                scope: snapshot.scope,
                action: winnerboard_core::delta::HostAction::Applied {
                    applied: snapshot.sequence,
                },
            };
            let replacement = if snapshot.reload && host.shell.page().is_some() {
                Shell::load(Path::new(&reload))
                    .and_then(|mut next| {
                        next.activate(host.size, full, snapshot.clone(), index, socket)?;
                        Ok(next)
                    })
                    .inspect_err(|error| eprintln!("Keeping running Shell: {error}"))
                    .ok()
            } else {
                None
            };
            if let Some(next) = replacement {
                // Never run outgoing guest callbacks after granting the new Shell its channel.
                host.ime.disable();
                host.hold = None;
                host.pinch_center = None;
                host.pen_contact = false;
                host.fingers.clear();
                host.frame_request = None;
                if let Some(gpu) = &mut host.gpu {
                    gpu.clear_resources();
                }
                host.shell = next;
                host.tick_clock();
                host.dirty = true;
            } else {
                let update = if let Some(page) = host.shell.page() {
                    if page != snapshot.desktop.page {
                        host.cancel_touch();
                        host.cancel_pointer();
                    }
                    host.shell.update(full, snapshot, index)
                } else {
                    host.shell
                        .activate(host.size, full, snapshot, index, socket)
                        .map(|()| true)
                };
                match update {
                    Ok(changed) => host.dirty |= changed,
                    Err(error) => {
                        host.error = Some(error);
                        return Ok(PostAction::Remove);
                    }
                }
            }
            socket.send(&serde_json::to_vec(&receipt)?)?;
            Ok(PostAction::Continue)
        },
    )?;
    while !host.closed {
        events.dispatch(
            host.hold
                .map(|(at, _, _)| at.saturating_duration_since(Instant::now())),
            &mut host,
        )?;
        if let Some((_, x, y)) = host.hold.take_if(|(at, _, _)| Instant::now() >= *at) {
            host.context_menu(x, y, "touch");
        }
        host.sync_ime();
        if let Some(error) = host.error.take() {
            return Err(error);
        }
        if !host.loading_icons
            && let Some(names) = host.shell.request_icons()
        {
            let loaded = loaded.clone();
            host.loading_icons = std::thread::Builder::new()
                .name("app-icons".into())
                .spawn(move || {
                    let images = names
                        .into_iter()
                        .filter_map(|name| icons::load(&name).map(|pixels| (name, pixels)))
                        .collect();
                    let _ = loaded.send(images);
                })
                .is_ok();
        }
        if let Some([width, height]) = host.size
            && host.dirty
            && !host.pending
            && !host.closed
        {
            // PocketJS touch words cap logical axes at 1024; rasterize independently.
            let output_scale = host
                .fractional_scale
                .map_or(host.integer_scale as f64, |s| s as f64 / 120.0);
            let density = ((host.destination[0] as f64 / width as f64)
                .max(host.destination[1] as f64 / height as f64)
                * output_scale)
                .ceil()
                .clamp(1.0, pocket_raster::MAX_RENDER_SCALE as f64)
                as u32;
            host.input_scale = Some([
                width as f64 / host.destination[0] as f64,
                height as f64 / host.destination[1] as f64,
            ]);
            let (width, height) = ((width * density) as i32, (height * density) as i32);
            let stride = width * 4;
            let (buffer, pixels, repair) = if let Some((buffer, last)) = host.back.take()
                && buffer.stride() == stride
                && buffer.height() == height
                && let Some(pixels) = buffer.canvas(&mut host.pool)
            {
                (buffer, pixels, Some(last))
            } else {
                let (buffer, pixels) =
                    host.pool
                        .create_buffer(width, height, stride, Format::Xrgb8888)?;
                (buffer, pixels, None)
            };
            let pixels = &mut pixels[..(stride * height) as usize];
            let (animating, mut damage) = host.shell.draw(
                pixels,
                density,
                host.presentation.animation_time(),
                repair,
                &mut host.gpu,
            )?;
            host.dirty = animating;
            damage.add_region(host.shell.draw_previews(
                &mut host.previews,
                &qh,
                pixels,
                [width as u32, height as u32],
                density,
            )?);
            let surface = host.layer.wl_surface();
            host.frame_request = host.shell.frame_request();
            if damage.is_empty() {
                host.back = Some((buffer, damage));
                if !animating && host.frame_request.is_none() {
                    continue;
                }
            } else {
                let scale = density as i32;
                for rect in damage.regions() {
                    surface.damage_buffer(
                        rect.x0 * scale,
                        rect.y0 * scale,
                        (rect.x1 - rect.x0) * scale,
                        (rect.y1 - rect.y0) * scale,
                    );
                }
                buffer.attach_to(surface)?;
                host.back = host.front.replace(buffer).map(|prev| (prev, damage));
            }
            surface.frame(&qh, surface.clone());
            host.pending = true;
            let timing = &mut host.presentation;
            if let Some(protocol) = &timing.protocol
                && timing.pending < 3
                && !damage.is_empty()
            {
                timing.requested += 1;
                protocol.feedback(surface, &qh, timing.requested);
                timing.pending += 1;
            }
            host.layer.commit();
        }
    }
    Ok(())
}

impl Host {
    fn tick_clock(&mut self) -> Instant {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs(60 - now.as_secs() % 60)
            - Duration::from_nanos(now.subsec_nanos().into());
        self.dirty |= self.shell.clock(now.as_millis() as f64);
        deadline
    }

    fn cancel_pointer(&mut self) {
        self.pinch_center = None;
        self.shell.scroll.borrow_mut().cancel_finger();
        if self.fingers.is_empty() && !self.pen_contact {
            self.shell.cancel_gesture();
            self.dirty = true;
        }
        self.cancel_button();
    }

    fn cancel_button(&mut self) {
        if let Some(pointer) = self.shell.input.pointer.take() {
            if pointer.buttons != 0 {
                // InputEncoder reserves this source ID for the primary button.
                self.shell.input.cancelled.push(CancelledContact {
                    surface: pointer.surface,
                    id: u32::MAX,
                });
            }
            self.input();
        }
    }

    fn pinch(&mut self, start: bool) {
        let mut points = self.fingers.values().copied();
        if let (Some((x, y)), Some((u, v)), None) = (points.next(), points.next(), points.next()) {
            self.dirty |=
                self.shell
                    .pinch([(x + u) / 2., (y + v) / 2.], (x - u).hypot(y - v), start);
        }
    }

    fn cancel_touch(&mut self) {
        self.pen_contact = false;
        self.shell.cancel_gesture();
        self.shell.scroll.borrow_mut().stop();
        self.dirty = true;
        self.cancel_contact();
    }

    fn begin_contact(&mut self, id: i32, time: u32, x: f64, y: f64) -> bool {
        if self.shell.scroll.borrow_mut().down(id, time, x, y) {
            self.dirty = true;
            return false;
        }
        self.shell.press(x, y);
        self.shell.input.contacts.push(Contact {
            surface: 0,
            id: id as u32,
            x: x as f32,
            y: y as f32,
            cancelled: false,
        });
        self.input();
        true
    }

    fn move_contact(&mut self, id: i32, time: u32, x: f64, y: f64) {
        if self.shell.start_drag(x, y, true) {
            self.cancel_contact();
        }
        if self.shell.dragging() {
            self.shell.drag(x, y);
            self.dirty = true;
            return;
        }
        if self.shell.scroll.borrow_mut().motion(id, time, x, y) {
            if !self.shell.input.contacts.is_empty() {
                self.shell.cancel_gesture();
            }
            self.cancel_contact();
            self.dirty = true;
            return;
        }
        if let Some(contact) = self
            .shell
            .input
            .contacts
            .iter_mut()
            .find(|c| c.id == id as u32)
        {
            contact.x = x as f32;
            contact.y = y as f32;
            self.input();
        }
    }

    fn end_contact(&mut self, id: i32, time: u32, x: f64, y: f64) {
        self.shell.release(x, y);
        self.shell
            .scroll
            .borrow_mut()
            .up(id, time, self.shell.reduce_motion());
        self.dirty = true;
        if self
            .shell
            .input
            .contacts
            .first()
            .is_some_and(|c| c.id == id as u32)
        {
            self.shell.input.contacts.clear();
            self.input();
        }
    }

    fn cancel_contact(&mut self) {
        self.hold = None;
        if let Some(contact) = self.shell.input.contacts.pop() {
            self.shell.input.cancelled.push(CancelledContact {
                surface: contact.surface,
                id: contact.id,
            });
            self.input();
        }
    }

    fn context_menu(&mut self, x: f64, y: f64, source: &str) {
        match self.shell.context_menu(x, y, source) {
            Ok(true) => self.cancel_touch(),
            Ok(false) => {}
            Err(error) => self.error = Some(error),
        }
    }

    fn input(&mut self) {
        if let Err(error) = self.shell.dispatch_input() {
            self.error = Some(error);
        }
        self.dirty = true;
    }
}

impl LayerShellHandler for Host {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.closed = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &LayerSurface,
        config: LayerSurfaceConfigure,
        _: u32,
    ) {
        let profile = &self.shell.profile;
        let [min, max] = profile.dynamic_viewport.unwrap();
        let (w, h) = config.new_size;
        let width = if w == 0 {
            profile.logical_viewports[0][0]
        } else {
            w
        };
        let height = if h == 0 {
            profile.logical_viewports[0][1]
        } else {
            h
        };
        if self.destination == [width, height] {
            return;
        }
        self.cancel_pointer();
        self.cancel_touch();
        self.destination = [width, height];
        let scale = (max[0] as f64 / width as f64)
            .min(max[1] as f64 / height as f64)
            .min(1.0);
        let size = [
            ((width as f64 * scale).round() as u32).max(min[0]),
            ((height as f64 * scale).round() as u32).max(min[1]),
        ];
        self.viewport.set_destination(width as i32, height as i32);
        self.shell.damage.invalidate();
        self.input_scale = None;
        self.dirty = true;
        if self.size != Some(size) {
            if let Err(error) = self.shell.resize(size) {
                self.error = Some(error);
            }
            self.size = Some(size);
        }
    }
}

impl CompositorHandler for Host {
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
        self.pending = false;
        if let Some(id) = self.frame_request.take()
            && let Err(error) = self.shell.frame_ready(id)
        {
            self.error = Some(error);
        }
    }

    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        scale: i32,
    ) {
        self.integer_scale = scale;
        self.dirty |= self.fractional_scale.is_none();
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: Transform,
    ) {
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl SeatHandler for Host {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.tablet.attach(&seat, qh);
    }
    fn remove_seat(&mut self, conn: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        if let Some((sample, eraser)) = self.tablet.detach(&seat) {
            self.pen(&seat, Phase::Cancel, sample, eraser);
        }
        if self.pen_focus.as_ref() == Some(&seat) {
            self.pen_focus = None;
        }
        self.remove_capability(conn, qh, seat.clone(), Capability::Keyboard);
        self.remove_capability(conn, qh, seat.clone(), Capability::Pointer);
        self.remove_capability(conn, qh, seat, Capability::Touch);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        cap: Capability,
    ) {
        match cap {
            Capability::Keyboard if self.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => {
                        self.ime.attach(&seat, qh);
                        self.keyboard = Some(keyboard);
                    }
                    Err(error) => self.error = Some(error.into()),
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                match self.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => {
                        if let Some(manager) = &self.gestures {
                            self.pointer_pinch = Some(manager.get_pinch_gesture(&pointer, qh, ()));
                            if manager.version() >= 3 {
                                self.pointer_hold =
                                    Some(manager.get_hold_gesture(&pointer, qh, ()));
                            }
                        }
                        self.pointer = Some(pointer);
                    }
                    Err(error) => self.error = Some(error.into()),
                }
            }
            Capability::Touch if self.touch.is_none() => match self.seats.get_touch(qh, &seat) {
                Ok(touch) => self.touch = Some(touch),
                Err(error) => self.error = Some(error.into()),
            },
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        cap: Capability,
    ) {
        match cap {
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboard.take_if(|k| {
                    k.data::<KeyboardData<Self>>()
                        .is_some_and(|d| d.seat() == &seat)
                }) {
                    self.reset_ime();
                    self.ime.detach();
                    self.focus = None;
                    self.cancel_touch();
                    self.cancel_pointer();
                    if keyboard.version() >= 3 {
                        keyboard.release();
                    }
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self
                    .pointer
                    .take_if(|p| p.data::<PointerData>().is_some_and(|d| d.seat() == &seat))
                {
                    self.cancel_pointer();
                    if let Some(pinch) = self.pointer_pinch.take() {
                        pinch.destroy();
                    }
                    if let Some(hold) = self.pointer_hold.take() {
                        hold.destroy();
                    }
                    if pointer.version() >= 3 {
                        pointer.release();
                    }
                }
            }
            Capability::Touch => {
                if let Some(touch) = &self.touch
                    && touch.data::<TouchData>().is_some_and(|d| d.seat() == &seat)
                {
                    let touch = touch.clone();
                    self.cancel(conn, qh, &touch);
                    self.touch = None;
                    if touch.version() >= 3 {
                        touch.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl KeyboardHandler for Host {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        if self.keyboard.as_ref() == Some(keyboard) {
            self.focus = (surface == self.layer.wl_surface()).then(Modifiers::default);
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: &WlSurface,
        _: u32,
    ) {
        if self.keyboard.as_ref() == Some(keyboard) {
            self.reset_ime();
            self.focus = None;
            self.cancel_touch();
            self.cancel_pointer();
        }
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: u32,
    ) {
        if self.keyboard.as_ref() == Some(keyboard) && self.focus.is_some() {
            self.focus = Some(modifiers);
        }
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        let Some(modifiers) = self.focus else { return };
        if self.keyboard.as_ref() != Some(keyboard)
            || modifiers.ctrl
            || modifiers.alt
            || modifiers.logo
        {
            return;
        }
        let key = match event.keysym {
            Keysym::Return | Keysym::KP_Enter if !modifiers.shift => "Enter",
            Keysym::BackSpace if !modifiers.shift => "Backspace",
            Keysym::Delete | Keysym::KP_Delete if !modifiers.shift => "Delete",
            Keysym::Tab | Keysym::KP_Tab if !modifiers.shift => "Tab",
            Keysym::ISO_Left_Tab | Keysym::Tab | Keysym::KP_Tab if modifiers.shift => "Backtab",
            Keysym::Left | Keysym::KP_Left if !modifiers.shift => "ArrowLeft",
            Keysym::Right | Keysym::KP_Right if !modifiers.shift => "ArrowRight",
            Keysym::Up | Keysym::KP_Up if !modifiers.shift => "ArrowUp",
            Keysym::Down | Keysym::KP_Down if !modifiers.shift => "ArrowDown",
            Keysym::Page_Up | Keysym::KP_Page_Up if !modifiers.shift => "PageUp",
            Keysym::Page_Down | Keysym::KP_Page_Down if !modifiers.shift => "PageDown",
            _ => {
                let Some(text) = event.utf8.as_deref() else {
                    return;
                };
                if text.is_empty() || text.chars().any(char::is_control) {
                    return;
                }
                text
            }
        };
        match self.shell.key(key) {
            Ok(changed) => self.dirty |= changed,
            Err(error) => self.error = Some(error),
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }
}

wayland_client::delegate_noop!(Host: ignore ZwpPointerGesturesV1);

impl wayland_client::Dispatch<ZwpPointerGestureHoldV1, ()> for Host {
    fn event(
        host: &mut Self,
        gesture: &ZwpPointerGestureHoldV1,
        event: HoldEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let HoldEvent::Begin { surface, .. } = event
            && host.pointer_hold.as_ref() == Some(gesture)
            && &surface == host.layer.wl_surface()
            && host.fingers.is_empty()
            && !host.pen_contact
            && host.shell.scroll.borrow().animating()
        {
            host.shell.scroll.borrow_mut().stop();
            host.dirty = true;
        }
    }
}

impl wayland_client::Dispatch<ZwpPointerGesturePinchV1, ()> for Host {
    fn event(
        host: &mut Self,
        gesture: &ZwpPointerGesturePinchV1,
        event: PinchEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some([sx, sy]) = host.input_scale else {
            return;
        };
        if host.pointer_pinch.as_ref() != Some(gesture) {
            return;
        }
        match event {
            PinchEvent::Begin {
                surface,
                fingers: 2,
                ..
            } if &surface == host.layer.wl_surface()
                && host.shell.page() == Some(winnerboard_core::Page::Overview)
                && host.fingers.is_empty()
                && !host.pen_contact
                && !host.shell.dragging()
                && host.shell.input.pointer.is_none_or(|p| p.buttons == 0) =>
            {
                host.shell.scroll.borrow_mut().stop();
                host.pinch_center = Some(host.pointer_position);
                host.dirty |= host.shell.pinch(host.pointer_position, 1., true);
            }
            PinchEvent::Update { dx, dy, scale, .. } if scale > 0. => {
                if let Some(center) = &mut host.pinch_center {
                    center[0] += dx * sx;
                    center[1] += dy * sy;
                    host.dirty |= host.shell.pinch(*center, scale, false);
                }
            }
            PinchEvent::End { cancelled, .. } => {
                if let Some([x, y]) = host.pinch_center.take() {
                    if cancelled == 0 {
                        host.shell.release(x, y);
                    } else {
                        host.shell.cancel_gesture();
                    }
                    host.dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl PointerHandler for Host {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(scale) = self.input_scale else {
            return;
        };
        if self.pointer.as_ref() != Some(pointer) || self.pen_contact {
            return;
        }
        for event in events {
            if &event.surface != self.layer.wl_surface() {
                continue;
            }
            let x = event.position.0 * scale[0];
            let y = event.position.1 * scale[1];
            self.pointer_position = [x, y];
            if self.pinch_center.is_some()
                && matches!(
                    event.kind,
                    PointerEventKind::Press { .. } | PointerEventKind::Axis { .. }
                )
            {
                self.cancel_pointer();
            }
            let dragging = self.fingers.is_empty() && self.shell.dragging();
            let mut buttons = self.shell.input.pointer.map_or(0, |p| p.buttons);
            match event.kind {
                PointerEventKind::Leave { .. } => {
                    self.cancel_pointer();
                    continue;
                }
                PointerEventKind::Press { button: 0x111, .. }
                    if buttons == 0 && self.fingers.is_empty() && !dragging =>
                {
                    self.context_menu(x, y, "pointer");
                    continue;
                }
                PointerEventKind::Press { button: 0x110, .. }
                    if buttons == 0 && self.fingers.is_empty() =>
                {
                    self.shell.scroll.borrow_mut().stop();
                    self.shell.press(x, y);
                    buttons = 1
                }
                PointerEventKind::Release { button: 0x110, .. } if buttons == 1 || dragging => {
                    self.shell.release(x, y);
                    self.dirty = true;
                    if dragging {
                        continue;
                    }
                    buttons = 0;
                }
                PointerEventKind::Motion { .. } if buttons == 1 || dragging => {
                    if self.shell.start_drag(x, y, false) {
                        self.cancel_button();
                    }
                    if self.shell.dragging() {
                        self.shell.drag(x, y);
                        self.dirty = true;
                        continue;
                    }
                }
                PointerEventKind::Axis {
                    time,
                    horizontal,
                    vertical,
                    source,
                } => {
                    if self.fingers.is_empty()
                        && buttons == 0
                        && !dragging
                        && (source == Some(AxisSource::Finger) || vertical.stop)
                        && self.shell.scroll.borrow_mut().finger(
                            [x, y],
                            time,
                            vertical.absolute * scale[1],
                            vertical.stop,
                            self.shell.reduce_motion(),
                        )
                    {
                        self.dirty = true;
                        continue;
                    }
                    if horizontal.absolute == 0.0 && vertical.absolute == 0.0 {
                        continue;
                    }
                    if self.fingers.is_empty()
                        && self
                            .shell
                            .scroll
                            .borrow_mut()
                            .wheel(x, y, vertical.absolute * scale[1])
                    {
                        if buttons != 0 || dragging {
                            self.cancel_pointer();
                        }
                        self.dirty = true;
                        continue;
                    }
                    self.shell.input.scroll = [
                        (horizontal.absolute * scale[0]) as f32,
                        (vertical.absolute * scale[1]) as f32,
                    ];
                }
                _ => continue,
            }
            self.shell.input.pointer = Some(Pointer {
                surface: 0,
                x: x as f32,
                y: y as f32,
                buttons,
            });
            self.input();
        }
    }
}

delegate_tablet!(Host);

impl TabletHandler for Host {
    fn tablet(&mut self) -> &mut Tablet {
        &mut self.tablet
    }

    fn pen_enter(&mut self, seat: &WlSeat, surface: &WlSurface) {
        if surface == self.layer.wl_surface() {
            self.pinch_center = None;
            self.fingers.clear();
            self.cancel_touch();
            self.pen_focus = Some(seat.clone());
        }
    }

    fn pen(&mut self, seat: &WlSeat, phase: Phase, mut sample: Sample, eraser: bool) {
        if self.pen_focus.as_ref() != Some(seat) {
            return;
        }
        if phase == Phase::Leave {
            self.pen_focus = None;
        }
        let phase = if phase == Phase::Up && !self.tablet.near(seat) {
            Phase::Cancel
        } else {
            phase
        };
        let Some([sx, sy]) = self.input_scale else {
            return;
        };
        sample.x *= sx;
        sample.y *= sy;
        match self.shell.pen(phase, sample, eraser) {
            Ok(true) => {
                if self.pen_contact {
                    self.cancel_touch();
                }
                self.dirty = true;
                return;
            }
            Err(error) => {
                self.error = Some(error);
                return;
            }
            Ok(false) => {}
        }
        // A pen over this surface owns the single UI contact until it leaves.
        let Sample { x, y, time, .. } = sample;
        match phase {
            Phase::Down => {
                self.cancel_pointer();
                self.pen_contact = true;
                self.begin_contact(0, time, x, y);
            }
            Phase::Move if self.pen_contact => self.move_contact(0, time, x, y),
            Phase::Up if self.pen_contact => {
                self.pen_contact = false;
                self.end_contact(0, time, x, y);
            }
            Phase::Leave | Phase::Cancel if self.pen_contact => self.cancel_touch(),
            Phase::Button {
                button: 0x14b,
                pressed: true,
            } if !self.pen_contact => {
                self.context_menu(x, y, "pen");
            }
            _ => {}
        }
    }
}

impl TouchHandler for Host {
    fn down(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        time: u32,
        surface: WlSurface,
        id: i32,
        (x, y): (f64, f64),
    ) {
        if self.touch.as_ref() != Some(touch)
            || &surface != self.layer.wl_surface()
            || self.pen_focus.is_some()
            || self.fingers.contains_key(&id)
        {
            return;
        }
        let Some([sx, sy]) = self.input_scale else {
            return;
        };
        let (x, y) = (x * sx, y * sy);
        if self.fingers.is_empty()
            && (self.pinch_center.is_some()
                || self.shell.dragging()
                || self.shell.input.pointer.is_some_and(|p| p.buttons != 0))
        {
            self.cancel_pointer();
        }
        self.fingers.insert(id, (x, y));
        // Shell buttons accept only a single contact. Never replay a remaining finger.
        if self.fingers.len() > 1 {
            self.cancel_touch();
            self.pinch(true);
        } else if id as u32 != u32::MAX && self.begin_contact(id, time, x, y) {
            self.hold = Some((Instant::now() + Duration::from_millis(480), x, y));
        }
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        time: u32,
        id: i32,
        (x, y): (f64, f64),
    ) {
        if self.touch.as_ref() == Some(touch)
            && let Some(scale) = self.input_scale
            && let Some(point) = self.fingers.get_mut(&id)
        {
            let (x, y) = (x * scale[0], y * scale[1]);
            *point = (x, y);
            if self.fingers.len() > 1 {
                self.pinch(false);
                return;
            }
            if self
                .hold
                .is_some_and(|(_, left, top)| (x - left).hypot(y - top) >= 5.)
            {
                self.hold = None;
            }
            self.move_contact(id, time, x, y);
        }
    }

    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        time: u32,
        id: i32,
    ) {
        if self.touch.as_ref() == Some(touch)
            && let Some((x, y)) = self.fingers.remove(&id)
        {
            self.hold = None;
            self.end_contact(id, time, x, y);
        }
    }

    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, touch: &WlTouch) {
        if self.touch.as_ref() == Some(touch) && !self.pen_contact {
            self.fingers.clear();
            self.cancel_touch();
        }
    }

    fn shape(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlTouch,
        _: i32,
        _: f64,
        _: f64,
    ) {
    }
    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlTouch, _: i32, _: f64) {}
}

impl OutputHandler for Host {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl ShmHandler for Host {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Host {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(Host);
delegate_output!(Host);
delegate_compositor!(Host);
delegate_shm!(Host);
delegate_layer!(Host);
delegate_seat!(Host);
delegate_touch!(Host);
delegate_keyboard!(Host);
delegate_pointer!(Host);
wayland_client::delegate_noop!(Host: ignore WpViewporter);
wayland_client::delegate_noop!(Host: ignore WpViewport);

wayland_client::delegate_noop!(Host: ignore WpFractionalScaleManagerV1);

impl wayland_client::Dispatch<WpFractionalScaleV1, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WpFractionalScaleV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Event::PreferredScale { scale } = event {
            host.fractional_scale = Some(scale);
            host.dirty = true;
        }
    }
}

impl wayland_client::Dispatch<WpPresentation, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // On Linux GLib uses CLOCK_MONOTONIC (1), not the wl_callback epoch.
        if let wp_presentation::Event::ClockId { clk_id } = event {
            host.presentation.monotonic = cfg!(target_os = "linux") && clk_id == 1;
        }
    }
}

impl wayland_client::Dispatch<WpPresentationFeedback, u64> for Host {
    fn event(
        host: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        &request: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_presentation_feedback::Event::{Discarded, Presented};
        let timing = &mut host.presentation;
        let sample = match event {
            Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } if timing.monotonic
                && tv_nsec < 1_000_000_000
                && (1_000_000..=50_000_000).contains(&refresh) =>
            {
                Some((
                    Duration::new((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo), tv_nsec),
                    Duration::from_nanos(refresh.into()),
                ))
            }
            Presented { .. } | Discarded => None,
            _ => return,
        };
        timing.pending -= 1;
        if request > timing.completed {
            timing.completed = request;
            timing.last = sample;
        }
    }
}
