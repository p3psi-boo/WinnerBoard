mod annotation;
mod document;
mod paint;

use annotation::Annotation;
use document::Document;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_touch, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{BTN_LEFT, PointerData, PointerEvent, PointerEventKind, PointerHandler},
        touch::{TouchData, TouchHandler},
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{
        Shm, ShmHandler,
        slot::{Buffer, SlotPool},
    },
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{
        wl_keyboard::WlKeyboard,
        wl_output::{Transform, WlOutput},
        wl_pointer::WlPointer,
        wl_seat::WlSeat,
        wl_shm::Format,
        wl_surface::WlSurface,
        wl_touch::WlTouch,
    },
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1::{Event as PinchEvent, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};
use winnerboard_input::{Phase, Sample, Source, Tablet, TabletHandler, delegate_tablet};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct App {
    document: Document,
    gpu: Option<paint::Gpu>,
    tablet: Tablet,
    registry: RegistryState,
    seats: SeatState,
    gestures: Option<ZwpPointerGesturesV1>,
    pinch: Option<Pinch>,
    touch_view: Option<TouchView>,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    front: Option<Buffer>,
    back: Option<(Buffer, [i32; 4])>,
    window: Window,
    width: i32,
    height: i32,
    configured: bool,
    dirty: bool,
    pending: bool,
    exit: bool,
    inputs: std::collections::HashMap<u32, SeatInput>,
    active: Option<(WlSeat, Source)>,
}

struct TouchView {
    owner: WlSeat,
    scale: f64,
    offset: [f64; 2],
}

struct Pinch {
    owner: ZwpPointerGesturePinchV1,
    anchor: [f64; 2],
    center: [f64; 2],
    scale: f64,
    offset: [f64; 2],
}

#[derive(Default)]
struct SeatInput {
    keyboard: Option<WlKeyboard>,
    focused: bool,
    pointer: Option<WlPointer>,
    position: Option<[f64; 2]>,
    gesture: Option<ZwpPointerGesturePinchV1>,
    touch: Option<WlTouch>,
    ctrl: bool,
    fingers: Vec<(i32, [f64; 2])>,
    toolbar_tap: Option<f64>,
}

impl SeatInput {
    fn for_touch<'a, 'b>(
        inputs: &'a mut std::collections::HashMap<u32, Self>,
        touch: &'b WlTouch,
    ) -> Option<(&'b WlSeat, &'a mut Self)> {
        let seat = touch.data::<TouchData>()?.seat();
        let input = inputs.get_mut(&seat.id().protocol_id())?;
        (input.touch.as_ref() == Some(touch)).then_some((seat, input))
    }
}

fn main() -> Result<()> {
    let mut pen_only = false;
    let mut args = std::env::args().skip(1);
    let mut dimensions = None;
    let mut select = false;
    let mut save = false;
    const USAGE: &str =
        "usage: winnerboard-ink [--annotate WIDTH HEIGHT [--select] [--save]] [--pen-only]";
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pen-only" => pen_only = true,
            "--annotate" if dimensions.is_none() => {
                dimensions = Some((
                    args.next().ok_or(USAGE)?.parse()?,
                    args.next().ok_or(USAGE)?.parse()?,
                ))
            }
            "--select" if dimensions.is_some() => select = true,
            "--save" if dimensions.is_some() => save = true,
            _ => return Err(USAGE.into()),
        }
    }
    let annotation = if let Some((w, h)) = dimensions {
        let frame = Annotation::receive(w, h, select, save)?;
        if save && !select {
            return frame.save_png(&frame.image);
        }
        Some(frame)
    } else {
        None
    };
    let document = Document::load(pen_only, annotation)?;
    let conn = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh)?;
    let shell = XdgShell::bind(&globals, &qh)?;
    let shm = Shm::bind(&globals, &qh)?;
    let window = shell.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    window.set_title(if dimensions.is_some() {
        "Screenshot"
    } else {
        "Quick note"
    });
    window.set_app_id("dev.winnerboard.Ink");
    if save {
        window.set_fullscreen(None);
    }
    window.commit();
    let seats = SeatState::new(&globals, &qh);
    let mut tablet = Tablet::new(&globals, &qh);
    for seat in seats.seats() {
        tablet.attach(&seat, &qh);
    }
    let mut app = App {
        gpu: if dimensions.is_none() {
            paint::Gpu::new()
        } else {
            None
        },
        document,
        tablet,
        seats,
        gestures: globals.bind(&qh, 1..=1, ()).ok(),
        pinch: None,
        touch_view: None,
        window,
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        pool: SlotPool::new(960 * 640 * 4, &shm)?,
        front: None,
        back: None,
        shm,
        width: 960,
        height: 640,
        configured: false,
        dirty: false,
        pending: false,
        exit: false,
        inputs: Default::default(),
        active: None,
    };
    let result = (|| -> Result<()> {
        loop {
            queue.blocking_dispatch(&mut app)?;
            if app.exit {
                return Ok(());
            }
            if let Some(a) = &app.document.annotation
                && a.save_only
                && !a.selecting
            {
                return a.export(&app.document);
            }
            if app.configured && app.dirty && !app.pending {
                app.draw(&qh)?;
            }
        }
    })();
    if app.active.is_some() {
        app.document.finish();
    }
    app.document.save_note()?;
    result
}

impl App {
    fn draw(&mut self, qh: &QueueHandle<Self>) -> Result<()> {
        let (w, h) = (self.width, self.height);
        let (image, damage) = paint::draw(&mut self.document, &mut self.gpu, w, h)?;
        self.dirty = false;
        if damage[2] <= 0 || damage[3] <= 0 {
            return Ok(());
        }
        let data = image.data()?;
        let buffer = if let Some((buffer, repair)) = self.back.take()
            && buffer.stride() == w * 4
            && buffer.height() == h
            && let Some(pixels) = buffer.canvas(&mut self.pool)
        {
            for [x, y, width, height] in [repair, damage] {
                for row in y..y + height {
                    let start = (row * w + x) as usize * 4;
                    let range = start..start + width as usize * 4;
                    pixels[range.clone()].copy_from_slice(&data[range]);
                }
            }
            buffer
        } else {
            let (buffer, pixels) = self.pool.create_buffer(w, h, w * 4, Format::Argb8888)?;
            pixels[..data.len()].copy_from_slice(&data);
            buffer
        };
        let surface = self.window.wl_surface();
        buffer.attach_to(surface)?;
        self.back = self
            .front
            .replace(buffer)
            .filter(|old| old.stride() == w * 4 && old.height() == h)
            .map(|old| (old, damage));
        surface.damage(damage[0], damage[1], damage[2], damage[3]);
        surface.frame(qh, surface.clone());
        self.window.commit();
        self.pending = true;
        Ok(())
    }

    fn can_navigate(&self, seat: &WlSeat) -> bool {
        self.active.is_none()
            && self.pinch.is_none()
            && !self.document.selecting()
            && !self.tablet.near(seat)
            && self.inputs.values().all(|input| input.fingers.is_empty())
    }

    fn cancel_pinch(&mut self) {
        if let Some(pinch) = self.pinch.take() {
            self.document.scale = pinch.scale;
            self.document.offset = pinch.offset;
            self.document.base = None;
            self.dirty = true;
        }
    }

    fn owns(&self, seat: &WlSeat, source: Source) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(owner, kind)| owner == seat && *kind == source)
    }

    fn cancel_stroke(&mut self, seat: &WlSeat, source: Source) {
        if self.owns(seat, source) {
            self.document.cancel();
            self.active = None;
            self.dirty = true;
        }
    }

    fn cancel_touch(&mut self, seat: &WlSeat) {
        if let Some(input) = self.inputs.get_mut(&seat.id().protocol_id()) {
            input.fingers.clear();
            input.toolbar_tap = None;
        }
        if let Some(view) = &self.touch_view
            && &view.owner == seat
        {
            self.document.scale = view.scale;
            self.document.offset = view.offset;
            self.touch_view = None;
            self.document.base = None;
            self.dirty = true;
        }
        self.cancel_stroke(seat, Source::Touch);
    }

    fn keyboard_input(&mut self, keyboard: &WlKeyboard) -> Option<&mut SeatInput> {
        self.inputs
            .values_mut()
            .find(|input| input.keyboard.as_ref() == Some(keyboard))
    }

    fn finish_stroke(&mut self) {
        self.document.finish();
        self.active = None;
        if self.document.save_only() && self.document.selecting() {
            self.exit = true;
        }
    }

    fn input(&mut self, seat: &WlSeat, phase: Phase, sample: Sample, eraser: bool) {
        if matches!(phase, Phase::Down)
            && self.touch_view.as_ref().is_some_and(|view| {
                &view.owner != seat || sample.source != Source::Pen || sample.y < 48.
            })
        {
            return;
        }
        if matches!(phase, Phase::Down) && sample.source != Source::Mouse {
            self.cancel_pinch();
        }
        match phase {
            Phase::Hover | Phase::Leave | Phase::Button { .. } => return,
            Phase::Down if self.active.is_some() => return,
            Phase::Down if self.pinch.is_some() && sample.source == Source::Mouse => return,
            Phase::Down if sample.y < 48.0 && !self.document.save_only() => {
                self.document.button(sample.x, self.width)
            }
            Phase::Down => {
                if !self.document.selecting()
                    && self.document.pen_only
                    && sample.source != Source::Pen
                {
                    return;
                }
                self.active = Some((seat.clone(), sample.source));
                self.document.begin(sample, eraser || self.document.eraser);
            }
            _ if !self.owns(seat, sample.source) => return,
            Phase::Move => self.document.extend(sample),
            Phase::Up => {
                self.document.extend(sample);
                self.finish_stroke();
            }
            Phase::Cancel => {
                self.document.cancel();
                self.active = None;
            }
        }
        self.dirty = true;
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.exit = true;
    }
    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        if let Some(w) = configure.new_size.0 {
            self.width = w.get() as i32;
        }
        if let Some(h) = configure.new_size.1 {
            self.height = h.get() as i32;
        }
        self.document.resize([self.width, self.height]);
        self.configured = true;
        self.dirty = true;
    }
}

impl CompositorHandler for App {
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
        self.pending = false;
    }
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: i32,
    ) {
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

wayland_client::delegate_noop!(App: ignore ZwpPointerGesturesV1);

impl Dispatch<ZwpPointerGesturePinchV1, WlSeat> for App {
    fn event(
        app: &mut Self,
        gesture: &ZwpPointerGesturePinchV1,
        event: PinchEvent,
        seat: &WlSeat,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(input) = app.inputs.get(&seat.id().protocol_id()) else {
            return;
        };
        if input.gesture.as_ref() != Some(gesture) {
            return;
        }
        let can_begin = app.can_navigate(seat);
        let owned = app.pinch.as_mut().filter(|p| &p.owner == gesture);
        match (event, owned) {
            (
                PinchEvent::Begin {
                    surface,
                    fingers: 2,
                    ..
                },
                None,
            ) if &surface == app.window.wl_surface() && can_begin => {
                if let Some(anchor) = input.position
                    && anchor[1] >= 48.
                {
                    app.pinch = Some(Pinch {
                        owner: gesture.clone(),
                        anchor,
                        center: anchor,
                        scale: app.document.scale,
                        offset: app.document.offset,
                    });
                }
            }
            (PinchEvent::Update { dx, dy, scale, .. }, Some(pinch)) if scale > 0. => {
                pinch.center[0] += dx;
                pinch.center[1] += dy;
                app.document.scale = pinch.scale;
                app.document.offset = pinch.offset;
                app.document.transform(pinch.anchor, pinch.center, scale);
                app.dirty = true;
            }
            (PinchEvent::End { cancelled: 0, .. }, Some(_)) => app.pinch = None,
            (PinchEvent::End { .. }, Some(_)) => app.cancel_pinch(),
            _ => {}
        }
    }
}

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        pointer: &WlPointer,
        events: &[PointerEvent],
    ) {
        let Some(seat) = pointer.data::<PointerData>().map(PointerData::seat) else {
            return;
        };
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            let Some(input) = self.inputs.get_mut(&seat.id().protocol_id()) else {
                return;
            };
            if input.pointer.as_ref() != Some(pointer) {
                return;
            }
            let (x, y) = event.position;
            input.position =
                (!matches!(event.kind, PointerEventKind::Leave { .. })).then_some([x, y]);
            let (phase, time) = match event.kind {
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => {
                    let delta = [horizontal.absolute, vertical.absolute];
                    if y >= 48. && delta != [0.; 2] && self.can_navigate(seat) {
                        self.document.transform(delta, [0.; 2], 1.);
                        self.dirty = true;
                    }
                    continue;
                }
                PointerEventKind::Press {
                    button: BTN_LEFT,
                    time,
                    ..
                } => (Phase::Down, time),
                PointerEventKind::Motion { time } => (Phase::Move, time),
                PointerEventKind::Release {
                    button: BTN_LEFT,
                    time,
                    ..
                } => (Phase::Up, time),
                PointerEventKind::Leave { .. } => (Phase::Cancel, 0),
                _ => continue,
            };
            self.input(
                seat,
                phase,
                Sample {
                    x,
                    y,
                    time,
                    source: Source::Mouse,
                    ..Default::default()
                },
                false,
            );
        }
    }
}

impl TouchHandler for App {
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
        if &surface != self.window.wl_surface() {
            return;
        }
        let Some((seat, input)) = SeatInput::for_touch(&mut self.inputs, touch) else {
            return;
        };
        input.fingers.push((id, [x, y]));
        if input.fingers.len() > 1 || self.tablet.near(seat) {
            input.toolbar_tap = None;
            let pair = input.fingers.len() == 2 && input.fingers.iter().all(|(_, p)| p[1] >= 48.);
            self.cancel_stroke(seat, Source::Touch);
            if pair
                && !self.document.selecting()
                && (self.active.is_none() || self.owns(seat, Source::Pen))
                && self.touch_view.is_none()
            {
                self.cancel_pinch();
                self.touch_view = Some(TouchView {
                    owner: seat.clone(),
                    scale: self.document.scale,
                    offset: self.document.offset,
                });
            }
        } else if y < 48. && !self.document.save_only() {
            if self.active.is_none() && self.pinch.is_none() && self.touch_view.is_none() {
                input.toolbar_tap = Some(x);
            }
        } else {
            self.input(
                seat,
                Phase::Down,
                Sample {
                    x,
                    y,
                    time,
                    source: Source::Touch,
                    ..Default::default()
                },
                false,
            );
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
        let Some((seat, input)) = SeatInput::for_touch(&mut self.inputs, touch) else {
            return;
        };
        let Some(index) = input.fingers.iter().position(|(key, _)| *key == id) else {
            return;
        };
        let [a, b] = std::mem::replace(&mut input.fingers[index].1, [x, y]);
        if input.fingers.len() == 2
            && self
                .touch_view
                .as_ref()
                .is_some_and(|view| &view.owner == seat)
        {
            let [u, v] = input.fingers[1 - index].1;
            let old = (a - u).hypot(b - v);
            let new = (x - u).hypot(y - v);
            if old > 0. && new > 0. {
                self.document.transform(
                    [(a + u) / 2., (b + v) / 2.],
                    [(x + u) / 2., (y + v) / 2.],
                    new / old,
                );
                self.dirty = true;
            }
        } else if self.tablet.near(seat) {
            self.cancel_stroke(seat, Source::Touch);
        } else if input.fingers.len() == 1 {
            if y >= 48. {
                input.toolbar_tap = None;
            }
            self.input(
                seat,
                Phase::Move,
                Sample {
                    x,
                    y,
                    time,
                    source: Source::Touch,
                    ..Default::default()
                },
                false,
            );
        }
    }
    fn up(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        touch: &WlTouch,
        _: u32,
        _: u32,
        id: i32,
    ) {
        let Some((seat, input)) = SeatInput::for_touch(&mut self.inputs, touch) else {
            return;
        };
        let Some(index) = input.fingers.iter().position(|(key, _)| *key == id) else {
            return;
        };
        input.fingers.swap_remove(index);
        let empty = input.fingers.is_empty();
        if empty
            && self
                .touch_view
                .as_ref()
                .is_some_and(|view| &view.owner == seat)
        {
            self.touch_view = None;
        }
        let tap = input.toolbar_tap.take();
        if self.tablet.near(seat) {
            self.cancel_stroke(seat, Source::Touch);
        } else if let Some(x) = tap
            && self.active.is_none()
            && self.pinch.is_none()
            && self.touch_view.is_none()
        {
            self.document.button(x, self.width);
            self.dirty = true;
        }
        if empty && self.owns(seat, Source::Touch) {
            self.finish_stroke();
            self.dirty = true;
        }
    }
    fn cancel(&mut self, _: &Connection, _: &QueueHandle<Self>, touch: &WlTouch) {
        let Some((seat, _)) = SeatInput::for_touch(&mut self.inputs, touch) else {
            return;
        };
        self.cancel_touch(seat);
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

impl KeyboardHandler for App {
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
        let focused = surface == self.window.wl_surface();
        if let Some(input) = self.keyboard_input(keyboard) {
            input.focused = focused;
            input.ctrl = false;
        }
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        surface: &WlSurface,
        _: u32,
    ) {
        if surface == self.window.wl_surface()
            && let Some(input) = self.keyboard_input(keyboard)
        {
            input.focused = false;
            input.ctrl = false;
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
        let Some(input) = self.keyboard_input(keyboard).filter(|input| input.focused) else {
            return;
        };
        if event.keysym == Keysym::Escape {
            if self.document.save_only() {
                self.exit = true;
            }
            return;
        }
        if !input.ctrl {
            return;
        }
        match event.keysym {
            Keysym::z | Keysym::Z => self.document.undo(),
            Keysym::y | Keysym::Y => self.document.redo(),
            Keysym::s | Keysym::S => self.document.save(),
            _ => return,
        }
        self.dirty = true;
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
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        keyboard: &WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: u32,
    ) {
        if let Some(input) = self.keyboard_input(keyboard) {
            input.ctrl = modifiers.ctrl;
        }
    }
}
delegate_tablet!(App);

impl TabletHandler for App {
    fn tablet(&mut self) -> &mut Tablet {
        &mut self.tablet
    }
    fn pen(&mut self, seat: &WlSeat, phase: Phase, sample: Sample, eraser: bool) {
        self.input(seat, phase, sample, eraser);
    }
    fn pen_enter(&mut self, seat: &WlSeat, _: &WlSurface) {
        if let Some(input) = self.inputs.get_mut(&seat.id().protocol_id()) {
            input.toolbar_tap = None;
        }
        self.cancel_stroke(seat, Source::Touch);
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }
    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        self.tablet.attach(&seat, qh);
    }
    fn remove_seat(&mut self, conn: &Connection, qh: &QueueHandle<Self>, seat: WlSeat) {
        if let Some((sample, eraser)) = self.tablet.detach(&seat) {
            self.input(&seat, Phase::Cancel, sample, eraser);
        }
        self.remove_capability(conn, qh, seat.clone(), Capability::Keyboard);
        self.remove_capability(conn, qh, seat.clone(), Capability::Pointer);
        self.remove_capability(conn, qh, seat.clone(), Capability::Touch);
        self.inputs.remove(&seat.id().protocol_id());
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        cap: Capability,
    ) {
        let input = self.inputs.entry(seat.id().protocol_id()).or_default();
        match cap {
            Capability::Keyboard if input.keyboard.is_none() => {
                match self.seats.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => {
                        input.keyboard = Some(keyboard);
                    }
                    Err(error) => eprintln!("Quick note: {error}"),
                }
            }
            Capability::Pointer if input.pointer.is_none() => {
                match self.seats.get_pointer(qh, &seat) {
                    Ok(pointer) => {
                        input.gesture = self
                            .gestures
                            .as_ref()
                            .map(|manager| manager.get_pinch_gesture(&pointer, qh, seat.clone()));
                        input.pointer = Some(pointer);
                    }
                    Err(error) => eprintln!("Quick note: {error}"),
                }
            }
            Capability::Touch if input.touch.is_none() => match self.seats.get_touch(qh, &seat) {
                Ok(touch) => input.touch = Some(touch),
                Err(error) => eprintln!("Quick note: {error}"),
            },
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: WlSeat,
        cap: Capability,
    ) {
        let Some(input) = self.inputs.get_mut(&seat.id().protocol_id()) else {
            return;
        };
        match cap {
            Capability::Keyboard => {
                input.ctrl = false;
                input.focused = false;
                if let Some(keyboard) = input.keyboard.take()
                    && keyboard.version() >= 3
                {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                input.position = None;
                let gesture = input.gesture.take();
                if let Some(pointer) = input.pointer.take()
                    && pointer.version() >= 3
                {
                    pointer.release();
                }
                if let Some(gesture) = gesture {
                    if self.pinch.as_ref().is_some_and(|p| p.owner == gesture) {
                        self.cancel_pinch();
                    }
                    gesture.destroy();
                }
                self.cancel_stroke(&seat, Source::Mouse);
            }
            Capability::Touch => {
                if let Some(touch) = input.touch.take()
                    && touch.version() >= 3
                {
                    touch.release();
                }
                self.cancel_touch(&seat);
            }
            _ => {}
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);
delegate_output!(App);
delegate_compositor!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_touch!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
