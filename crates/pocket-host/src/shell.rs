use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read},
    os::unix::net::UnixDatagram,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use pocket_drivers::{DamageRect, InputFrameBuilder};
use pocket_guest_rquickjs::RquickjsGuest;
use pocket_render::damage::{DamagePlan, DamagePolicy, DamageTarget, DamageTracker};
use pocket_runtime::{
    Guest, GuestEnvironment, GuestFrame, OpContext, RuntimeError, input::InputEncoder,
    pocket_package::source::LoadedPackage,
};
use pocketjs_core::{Ui, spec};
use rquickjs::{
    CatchResultExt, Ctx, Function, Null,
    function::{Args, Opt},
    qjs,
};
use rustix::fs::{Mode, OFlags, open};
use winnerboard_core::{
    Action, Command, MAX_APP_ICONS, MAX_SHELL_COMMAND_SIZE, PROTOCOL_VERSION, Page, Snapshot,
    components::Component, delta,
};
use winnerboard_input::{Phase, Sample};

use crate::{Result, glyphs::Glyphs, motion::Tracks, profile, scroll::Scroll};

const TASK_LIMIT: Duration = Duration::from_millis(500);

unsafe extern "C" fn interrupt(
    _: *mut qjs::JSRuntime,
    data: *mut std::ffi::c_void,
) -> std::ffi::c_int {
    // Shell drops the single-threaded guest before releasing this cell.
    let start = unsafe { &*data.cast::<Cell<Instant>>() };
    (start.get().elapsed() >= TASK_LIMIT).into()
}

enum Gesture {
    Pending(f64, f64),
    Drag,
    Zoom(f64),
}

#[derive(Default)]
struct Commands {
    channel: OnceCell<UnixDatagram>,
    panel: Cell<Option<String>>,
    shelf: Cell<Option<String>>,
    overview: Cell<Option<(Command, bool)>>,
}

pub struct Shell {
    gesture: Option<Gesture>,
    pub profile: pocket_runtime::Profile,
    guest: RquickjsGuest,
    task_start: Rc<Cell<Instant>>,
    commands: Rc<Commands>,
    ops: OpContext,
    pub damage: DamageTracker,
    preview_bounds: DamageRect,
    glyphs: Glyphs,
    font: &'static str,
    icon_handles: BTreeMap<String, i32>,
    icons_changed: bool,
    encoder: InputEncoder,
    snapshot: Option<Snapshot>,
    tracks: Rc<RefCell<Tracks>>,
    published_offset: f64,
    pub scroll: Rc<RefCell<Scroll>>,
    last_frame: Instant,
    pub input: InputFrameBuilder,
}

fn runtime_error(error: RuntimeError) -> io::Error {
    io::Error::other(format!("PocketJS: {error:?}"))
}

impl Shell {
    pub fn load(path: &Path) -> Result<Self> {
        let profile = profile::profile().ok_or("missing host profile")?;
        let file = File::from(open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        let limit = profile::PACKAGE_BYTES.unwrap_or(64 << 20) as u64;
        if !meta.is_file() || meta.len() > limit {
            return Err("Expected a regular Shell bundle within the package budget".into());
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != meta.len() {
            return Err("Shell bundle changed while loading".into());
        }
        let package = LoadedPackage::from_bytes(
            bytes.into_boxed_slice(),
            &profile.host_facts(profile::HOST_ABI, profile::PROFILE_HASH),
        )
        .map_err(|error| format!("Shell package rejected: {error:?}"))?;
        let mut ui = Ui::new();
        ui.set_viewport(
            profile.logical_viewports[0][0] as f32,
            profile.logical_viewports[0][1] as f32,
        );
        ui.set_tick_rate(package.timing.tick_hz);
        let ops = OpContext::from_ui(ui);
        let assets = ops.install_assets(package.pak()).map_err(runtime_error)?;
        let mut guest = RquickjsGuest::default();
        guest
            .initialize(
                ops.clone(),
                &GuestEnvironment {
                    host: &profile.id,
                    host_abi: profile::HOST_ABI,
                    tick_hz: package.timing.tick_hz,
                    sim_hz: package.timing.cadence_hz,
                    viewport: profile.logical_viewports[0],
                    auxiliary_viewport: None,
                    auxiliary_root: -1,
                    raster_density: profile.density,
                    heap_limit: 32 * 1024 * 1024,
                    pak: package.pak(),
                    worker_javascript: &[],
                    assets: Some(&assets),
                },
            )
            .map_err(runtime_error)?;
        let mut shell = Self {
            profile,
            guest,
            task_start: Rc::new(Cell::new(Instant::now())),
            commands: Rc::default(),
            ops,
            damage: DamageTracker::new(),
            preview_bounds: DamageRect::empty(),
            glyphs: Glyphs::new(package.pak()),
            font: "Sans",
            icon_handles: BTreeMap::new(),
            icons_changed: false,
            encoder: InputEncoder::new(),
            snapshot: None,
            gesture: None,
            tracks: Rc::default(),
            published_offset: 0.0,
            scroll: Rc::default(),
            last_frame: Instant::now(),
            input: InputFrameBuilder::new(),
        };
        let scroll = shell.scroll.clone();
        let tracks = shell.tracks.clone();
        let full_width = f64::from(shell.profile.dynamic_viewport.unwrap()[1][0]);
        let commands = shell.commands.clone();
        shell.with_context(|ctx| {
            // PocketJS exposes only Ctx. Its runtime is locked throughout this call.
            unsafe {
                let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
                qjs::JS_SetMaxStackSize(runtime, 512 * 1024);
                qjs::JS_SetInterruptHandler(
                    runtime,
                    Some(interrupt),
                    Rc::as_ptr(&shell.task_start).cast_mut().cast(),
                );
            }
            ctx.globals().set(
                "__winnerboardMotion",
                Function::new(
                    ctx.clone(),
                    move |node: i32, key: String, from: f64, to: f64, direct: bool| {
                        tracks.borrow_mut().set(node, &key, from, to, direct);
                    },
                )?,
            )?;
            ctx.globals().set(
                "__winnerboardList",
                Function::new(
                    ctx.clone(),
                    move |top: f64,
                          height: f64,
                          max: f64,
                          target: f64,
                          left: Opt<f64>,
                          width: Opt<f64>| {
                        let (left, width) = match (left.0, width.0) {
                            (None, None) => (0.0, full_width),
                            (Some(left), Some(width)) => (left, width),
                            _ => (0.0, 0.0),
                        };
                        scroll
                            .borrow_mut()
                            .configure(top, height, max, target, left, width);
                    },
                )?,
            )?;
            ctx.globals().set(
                "__winnerboardCommand",
                Function::new(
                    ctx.clone(),
                    move |message: String| -> rquickjs::Result<()> {
                        if message.len() > MAX_SHELL_COMMAND_SIZE {
                            return Ok(());
                        }
                        let Ok(command) = serde_json::from_str::<Command>(&message) else {
                            return Ok(());
                        };
                        if let Some(channel) = commands.channel.get() {
                            if matches!(
                                command.action,
                                Action::FocusWindow(_)
                                    | Action::PairWindow(_)
                                    | Action::ShelfWindow(_)
                                    | Action::ShowPage(_)
                            ) && let Some((targets, true)) = commands.overview.take()
                            {
                                channel.send(
                                    &serde_json::to_vec(&targets).map_err(io::Error::other)?,
                                )?;
                            }
                            channel.send(message.as_bytes())?;
                        } else if matches!(command.action, Action::PanelBounds { .. }) {
                            // Layout is state. Never replay user actions from a preview.
                            commands.panel.set(Some(message));
                        } else if matches!(
                            command.action,
                            Action::MotionTargets {
                                page: Page::Desktop,
                                ..
                            }
                        ) {
                            commands.shelf.set(Some(message));
                        }
                        Ok(())
                    },
                )?,
            )
        })?;
        shell.task_start.set(Instant::now());
        shell
            .guest
            .evaluate(package.javascript())
            .map_err(|error| {
                format!(
                    "Shell startup: {error:?}: {}",
                    shell.guest.last_error().unwrap_or_default()
                )
            })?;
        Ok(shell)
    }

    pub fn activate(
        &mut self,
        size: Option<[u32; 2]>,
        packet: &[u8],
        snapshot: Snapshot,
        index: usize,
        socket: &UnixDatagram,
    ) -> Result<()> {
        self.preview(
            size.unwrap_or(self.profile.logical_viewports[0]),
            packet,
            snapshot,
            index,
        )?;
        let channel = socket.try_clone()?;
        if let Some(panel) = self.commands.panel.take() {
            channel.send(panel.as_bytes())?;
        }
        if let Some(shelf) = self.commands.shelf.take() {
            channel.send(shelf.as_bytes())?;
        }
        self.commands
            .channel
            .set(channel)
            .expect("Shell already active");
        Ok(())
    }

    pub fn preview(
        &mut self,
        size: [u32; 2],
        packet: &[u8],
        snapshot: Snapshot,
        index: usize,
    ) -> Result<()> {
        self.resize(size)?;
        if !self.update(packet, snapshot, index)? {
            return Err("Rejected preview snapshot".into());
        }
        self.draw(
            &mut vec![0; (size[0] * size[1] * 4) as usize],
            1,
            Instant::now(),
            None,
            &mut None,
        )?;
        self.damage.invalidate();
        Ok(())
    }

    fn with_context(
        &self,
        call: impl for<'js> FnOnce(Ctx<'js>) -> rquickjs::Result<()>,
    ) -> Result<()> {
        self.task_start.set(Instant::now());
        self.guest
            .with(|ctx| {
                call(ctx.clone())
                    .catch(&ctx)
                    .map_err(|error| error.to_string())
            })
            .ok_or("Shell is not running")??;
        Ok(())
    }

    pub fn decode(&self, packet: &mut [u8], len: usize) -> io::Result<(Snapshot, usize, usize)> {
        delta::decode(self.snapshot.as_ref(), packet, len)
    }

    pub fn update(&mut self, packet: &[u8], snapshot: Snapshot, index: usize) -> Result<bool> {
        let scope = snapshot.scope;
        if let Some(old) = &mut self.snapshot
            && old.scope == scope
            && old.session == snapshot.session
            && old.desktop == snapshot.desktop
        {
            old.sequence = snapshot.sequence;
            return Ok(false);
        }
        if snapshot.desktop.settings.reduce_motion && self.scroll.borrow().animating() {
            self.scroll.borrow_mut().stop();
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|old| old.desktop.page != snapshot.desktop.page || old.scope != scope)
        {
            self.cancel_gesture();
            self.commands.overview.take();
            *self.scroll.borrow_mut() = Scroll::default();
        }
        if self
            .snapshot
            .as_ref()
            .is_none_or(|old| old.scope != scope || old.desktop.apps != snapshot.desktop.apps)
        {
            self.icons_changed = true;
            if !self.icon_handles.is_empty() {
                let same_scope = self.snapshot.as_ref().is_some_and(|old| old.scope == scope);
                let names: BTreeSet<_> = Self::icon_names(&snapshot).collect();
                {
                    let ui = &mut self.ops.core_mut().map_err(runtime_error)?.ui;
                    self.icon_handles.retain(|name, handle| {
                        if same_scope && names.contains(name.as_str()) {
                            return true;
                        }
                        ui.free_texture(*handle);
                        false
                    });
                }
                self.publish_icons(&snapshot)?;
            }
        }
        self.with_context(|ctx| {
            let update: Function = ctx.globals().get("__winnerboardUpdate")?;
            update.call::<_, ()>((ctx.json_parse(packet)?,))?;
            if let Some(position) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardPosition")?
            {
                position.call::<_, ()>((index,))?;
            }
            Ok(())
        })?;
        self.snapshot = Some(snapshot);
        Ok(true)
    }

    fn icon_names(snapshot: &Snapshot) -> impl Iterator<Item = &str> {
        snapshot
            .desktop
            .apps
            .iter()
            .filter_map(|app| app.icon.as_deref())
            .take(MAX_APP_ICONS)
    }

    pub fn request_icons(&mut self) -> Option<BTreeSet<String>> {
        if !std::mem::take(&mut self.icons_changed) {
            return None;
        }
        let names = Self::icon_names(self.snapshot.as_ref()?)
            .filter(|name| !self.icon_handles.contains_key(*name))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        (!names.is_empty()).then_some(names)
    }

    pub fn install_icons(&mut self, images: BTreeMap<String, Vec<u8>>) -> Result<bool> {
        // A pending batch belongs to the previous UI if the app list changed or the shell reloaded.
        if self.icons_changed || images.is_empty() {
            return Ok(false);
        }
        let Some(snapshot) = &self.snapshot else {
            return Ok(false);
        };
        {
            let ui = &mut self.ops.core_mut().map_err(runtime_error)?.ui;
            for (name, pixels) in images {
                let handle = ui.upload_texture_flags(
                    &pixels,
                    128,
                    128,
                    spec::tex_format::RGBA8,
                    spec::img::FLAG_LINEAR,
                );
                if handle >= 0 {
                    self.icon_handles.insert(name, handle);
                }
            }
        }
        self.publish_icons(snapshot)?;
        Ok(!self.icon_handles.is_empty())
    }

    fn publish_icons(&self, snapshot: &Snapshot) -> Result<()> {
        let entries: Vec<_> = snapshot
            .desktop
            .apps
            .iter()
            .filter_map(|app| Some((app.id.as_str(), *self.icon_handles.get(app.icon.as_ref()?)?)))
            .collect();
        let data = serde_json::to_vec(&entries)?;
        self.with_context(|ctx| {
            if let Some(update) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardAppIcons")?
            {
                update.call::<_, ()>((ctx.json_parse(data)?,))?;
            }
            Ok(())
        })
    }

    pub fn frame_request(&self) -> Option<u32> {
        self.snapshot.as_ref()?.desktop.frame_request
    }

    pub fn frame_ready(&self, id: u32) -> crate::Result<()> {
        if let Some(snapshot) = &self.snapshot
            && snapshot.desktop.frame_request == Some(id)
            && let Some(channel) = self.commands.channel.get()
        {
            channel.send(&serde_json::to_vec(&Command {
                version: PROTOCOL_VERSION,
                scope: snapshot.scope,
                action: delta::HostAction::Frame { id },
            })?)?;
        }
        Ok(())
    }

    pub fn page(&self) -> Option<Page> {
        Some(self.snapshot.as_ref()?.desktop.page)
    }

    pub fn context_menu(&self, x: f64, y: f64, source: &str) -> Result<bool> {
        if self.snapshot.is_none() {
            return Ok(false);
        }
        let mut handled = false;
        self.with_context(|ctx| {
            if let Some(handler) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardContext")?
            {
                handled = handler.call((x, y, source))?;
            }
            Ok(())
        })?;
        Ok(handled)
    }

    pub fn pen(&self, phase: Phase, sample: Sample, eraser: bool) -> Result<bool> {
        if self.snapshot.is_none() {
            return Ok(false);
        }
        let mut handled = false;
        self.with_context(|ctx| {
            let Some(handler) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardPen")?
            else {
                return Ok(());
            };
            let mut args = Args::new(ctx, 12);
            args.push_arg(match phase {
                Phase::Down => "down",
                Phase::Move => "move",
                Phase::Up => "up",
                Phase::Cancel => "cancel",
                Phase::Hover => "hover",
                Phase::Leave => "leave",
                Phase::Button { .. } => "button",
            })?;
            args.push_arg(sample.x)?;
            args.push_arg(sample.y)?;
            args.push_arg(sample.time)?;
            for axis in [
                sample.pressure,
                sample.tilt.map(|tilt| tilt[0]),
                sample.tilt.map(|tilt| tilt[1]),
                sample.rotation,
                sample.distance,
            ] {
                match axis {
                    Some(value) => args.push_arg(value)?,
                    None => args.push_arg(Null)?,
                }
            }
            args.push_arg(eraser)?;
            if let Phase::Button { button, pressed } = phase {
                args.push_arg(button)?;
                args.push_arg(pressed)?;
            } else {
                args.push_arg(Null)?;
                args.push_arg(Null)?;
            }
            handled = handler.call_arg(args)?;
            Ok(())
        })?;
        Ok(handled)
    }

    fn gesture(&self, kind: &str, x: f64, y: f64, value: f64) -> bool {
        let mut accepted = false;
        if let Err(error) = self.with_context(|ctx| {
            if let Some(handler) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardGesture")?
            {
                accepted = handler.call((kind, x, y, value))?;
            }
            Ok(())
        }) {
            eprintln!("Shell gesture handler failed: {error}");
        }
        accepted
    }

    fn overview(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.desktop.page == Page::Overview)
    }

    pub fn cancel_gesture(&mut self) {
        self.gesture = None;
        self.gesture("cancel", 0., 0., 0.);
    }

    pub fn press(&mut self, x: f64, y: f64) {
        self.gesture = self
            .gesture("down", x, y, 0.)
            .then_some(Gesture::Pending(x, y));
    }

    pub fn dragging(&self) -> bool {
        matches!(self.gesture, Some(Gesture::Drag))
    }

    pub fn start_drag(&mut self, x: f64, y: f64, touch: bool) -> bool {
        if let Some(Gesture::Pending(left, top)) = self.gesture {
            let dx = x - left;
            let dy = y - top;
            if dx.hypot(dy) > 7.
                && !(touch
                    && matches!(self.page(), Some(Page::Overview | Page::Launcher))
                    && dy.abs() >= dx.abs())
            {
                self.scroll.borrow_mut().stop();
                self.gesture = Some(Gesture::Drag);
                return true;
            }
        }
        false
    }

    pub fn drag(&self, x: f64, y: f64) {
        self.gesture("drag", x, y, 0.);
    }

    pub fn release(&mut self, x: f64, y: f64) {
        match self.gesture.take() {
            Some(Gesture::Drag) => {
                self.gesture("drop", x, y, 0.);
            }
            Some(Gesture::Pending(..)) => self.cancel_gesture(),
            Some(Gesture::Zoom(_)) => {
                self.gesture("zoomEnd", x, y, 1.);
            }
            None => {}
        }
    }

    pub fn pinch(&mut self, [x, y]: [f64; 2], distance: f64, start: bool) -> bool {
        if start && self.overview() {
            self.gesture = Some(Gesture::Zoom(distance));
        }
        let Some(Gesture::Zoom(initial)) = self.gesture else {
            return false;
        };
        if initial == 0. {
            self.gesture = Some(Gesture::Zoom(distance));
            return false;
        }
        self.gesture("zoom", x, y, distance / initial)
    }

    pub fn clock(&self, unix_ms: f64) -> bool {
        let mut changed = false;
        if self
            .with_context(|ctx| {
                if let Some(handler) = ctx
                    .globals()
                    .get::<_, Option<Function>>("__winnerboardClock")?
                {
                    handler.call::<_, ()>((unix_ms,))?;
                    changed = true;
                }
                Ok(())
            })
            .is_err()
        {
            eprintln!("Shell clock handler failed");
        }
        changed
    }

    pub fn reduce_motion(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|s| s.desktop.settings.reduce_motion)
    }

    pub fn ime_focus(&self, scale: [f64; 2]) -> Result<Option<crate::ime::Field>> {
        let Some(snapshot) = &self.snapshot else {
            return Ok(None);
        };
        let page = snapshot.desktop.page;
        if !page.takes_focus() {
            return Ok(None);
        }
        let mut json = String::new();
        self.with_context(|ctx| {
            if let Some(handler) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardImeFocus")?
            {
                json = handler.call(())?;
            }
            Ok(())
        })?;
        Ok(crate::ime::Field::parse(page, &json, scale))
    }

    pub fn ime(&self, preedit: &str, commit: &str, before: u32, after: u32) -> Result<()> {
        self.with_context(|ctx| {
            let handler: Function = ctx.globals().get("__winnerboardIme")?;
            handler.call((preedit, commit, before, after))
        })
    }

    pub fn key(&self, key: &str) -> Result<bool> {
        if !self.page().is_some_and(Page::takes_focus) {
            return Ok(false);
        }
        if self.scroll.borrow().animating() {
            self.scroll.borrow_mut().stop();
        }
        let mut handled = false;
        self.with_context(|ctx| {
            if let Some(handler) = ctx
                .globals()
                .get::<_, Option<Function>>("__winnerboardKey")?
            {
                handler.call::<_, ()>((key,))?;
                handled = true;
            }
            Ok(())
        })?;
        Ok(handled)
    }

    pub fn resize(&self, size: [u32; 2]) -> Result<()> {
        let [width, height] = size;
        self.ops
            .core_mut()
            .map_err(runtime_error)?
            .set_viewport(width as f32, height as f32);
        self.with_context(|ctx| {
            let resize: Function = ctx.globals().get("__pocketResizeViewport")?;
            resize.call((width, height))
        })
    }

    pub fn dispatch_input(&mut self) -> Result<()> {
        let frame = self.input.frame();
        let input = self
            .encoder
            .encode(&mut self.ops.core_mut().map_err(runtime_error)?.ui, &frame)
            .map_err(runtime_error)?;
        self.task_start.set(Instant::now());
        self.guest
            .frame(&GuestFrame {
                buttons: input.buttons,
                analog: input.analog,
                right_analog: input.right_analog,
                touches: &input.touches,
                hits: &input.hits,
                touch_surfaces: &input.surfaces,
                touch_positions: &input.positions,
                pointer: frame.pointer,
                scroll: frame.scroll,
                axis_deltas: frame.relative,
                motion: frame.motion,
                text: frame.text,
            })
            .map_err(|error| {
                format!(
                    "Shell frame: {error:?}: {}",
                    self.guest.last_error().unwrap_or_default()
                )
            })?;
        self.input.cancelled.clear();
        self.input.scroll = [0.0; 2];
        Ok(())
    }

    pub fn draw_previews(
        &mut self,
        previews: &mut crate::previews::Previews,
        qh: &wayland_client::QueueHandle<crate::Host>,
        pixels: &mut [u8],
        size: [u32; 2],
        density: u32,
    ) -> Result<DamageRect> {
        let mut ids = Vec::new();
        let mut targets = Vec::new();
        let mut anchors = Vec::new();
        let [sw, sh] = winnerboard_core::PREVIEW_SIZE.map(i64::from);
        let [vw, vh] = size.map(i64::from);
        if let Some(snapshot) = &self.snapshot
            && snapshot.desktop.previews
            && snapshot.desktop.page == Page::Overview
            && vw.saturating_mul(vh) <= (pixels.len() / 4) as i64
        {
            let mut json = String::new();
            if self
                .with_context(|ctx| {
                    if let Some(handler) = ctx
                        .globals()
                        .get::<_, Option<Function>>("__winnerboardPreviews")?
                    {
                        json = handler.call(())?;
                    }
                    Ok(())
                })
                .is_ok()
                && json.len() <= 2048
                && let Ok(rects) = serde_json::from_str::<Vec<[i64; 7]>>(&json)
                && rects.len() <= 12
            {
                let display = snapshot
                    .session
                    .displays
                    .iter()
                    .find(|d| d.id == snapshot.scope.display);
                for [id, x, y, width, height, top, bottom] in rects {
                    if !(1..=2 * sw).contains(&width)
                        || !(1..=2 * sh).contains(&height)
                        || !(-width..vw / i64::from(density)).contains(&x)
                        || !(-height..vh / i64::from(density)).contains(&y)
                    {
                        continue;
                    }
                    let [x, y, width, height, top, bottom] = [x, y, width, height, top, bottom]
                        .map(|v| v.saturating_mul(i64::from(density)));
                    let w = width.min((height * sw + sh / 2) / sh);
                    let h = height.min((width * sh + sw / 2) / sw);
                    let x = x + (width - w) / 2;
                    let y = y + (height - h) / 2;
                    let cols = x.max(0)..(x + w).min(vw);
                    let rows = y.max(top).max(0)..(y + h).min(bottom).min(vh);
                    if cols.is_empty() || rows.is_empty() {
                        continue;
                    }
                    if let Some(window) = snapshot
                        .session
                        .workspaces
                        .iter()
                        .flat_map(|workspace| &workspace.windows)
                        .find(|window| i64::from(window.id.0) == id)
                        && !window.identifier.is_empty()
                        && !ids.contains(&window.identifier)
                    {
                        ids.push(window.identifier.clone());
                        if let Some(display) = display {
                            let sx = |v| ((v * i64::from(display.usable[2]) + vw / 2) / vw) as i32;
                            let sy = |v| ((v * i64::from(display.usable[3]) + vh / 2) / vh) as i32;
                            anchors.push((
                                window.id,
                                [
                                    sx(cols.start),
                                    sy(rows.start),
                                    sx(cols.end) - sx(cols.start),
                                    sy(rows.end) - sy(rows.start),
                                ],
                            ));
                        }
                        targets.push((x, y, w, h, cols, rows));
                    }
                }
            }
            // Publish only settled layouts. Activation may consume a pending
            // layout immediately, even during momentum scrolling.
            if let Some(channel) = self.commands.channel.get() {
                let previous = self.commands.overview.take();
                let mut pending = previous.as_ref().is_none_or(|(packet, pending)| {
                    *pending || !matches!(&packet.action, Action::MotionTargets { rects, .. } if *rects == anchors)
                });
                let packet = Command {
                    version: PROTOCOL_VERSION,
                    scope: snapshot.scope,
                    action: Action::MotionTargets {
                        page: Page::Overview,
                        rects: anchors,
                    },
                };
                if pending
                    && (previous.is_none()
                        || (self.gesture.is_none() && self.scroll.borrow().settled()))
                {
                    channel.send(&serde_json::to_vec(&packet)?)?;
                    pending = false;
                }
                self.commands.overview.set(Some((packet, pending)));
            }
        } else {
            self.commands.overview.take();
        }
        previews.sync(&ids, qh);
        self.preview_bounds = DamageRect::empty();
        for (id, (x, y, w, h, cols, rows)) in ids.iter().zip(targets) {
            let Some(source) = previews.pixels(id) else {
                continue;
            };
            if source.len() < (sw * sh * 4) as usize {
                continue;
            }
            let scale = i64::from(density);
            self.preview_bounds = self.preview_bounds.union(DamageRect::new(
                (cols.start / scale) as i32,
                (rows.start / scale) as i32,
                ((cols.end + scale - 1) / scale) as i32,
                ((rows.end + scale - 1) / scale) as i32,
            ));
            for row in rows {
                let sy = (row - y) * sh / h;
                for col in cols.clone() {
                    let sx = (col - x) * sw / w;
                    let src = ((sy * sw + sx) * 4) as usize;
                    let dst = ((row * vw + col) * 4) as usize;
                    pixels[dst..dst + 4].copy_from_slice(&source[src..src + 4]);
                }
            }
        }
        Ok(self.preview_bounds)
    }

    pub fn draw(
        &mut self,
        pixels: &mut [u8],
        density: u32,
        now: Instant,
        repair: Option<DamagePlan>,
        gpu: &mut Option<crate::gpu::Gpu>,
    ) -> Result<(bool, DamagePlan)> {
        let now = now.max(self.last_frame);
        let theme = self
            .snapshot
            .as_ref()
            .and_then(|state| state.desktop.components.iter().find_map(Component::theme));
        let font = theme.map_or("Sans", |t| t.font_family.name());
        let spring = theme.map(|t| t.spring());
        self.last_frame = now;
        let offset = self.scroll.borrow_mut().advance(now, spring);
        if self.published_offset != offset {
            self.with_context(|ctx| {
                if let Some(handler) = ctx
                    .globals()
                    .get::<_, Option<Function>>("__winnerboardOffset")?
                {
                    handler.call::<_, ()>((offset,))?;
                }
                Ok(())
            })?;
            self.published_offset = offset;
        }
        let mut core = self.ops.core_mut().map_err(runtime_error)?;
        let moving = self.tracks.borrow_mut().draw(
            &mut core.ui,
            now,
            spring.unwrap_or_default(),
            self.reduce_motion() || self.commands.channel.get().is_none(),
        );
        let misses = core.glyph_misses();
        core.tick();
        core.draw();
        if self.font != font || core.glyph_misses() != misses {
            match self.glyphs.fill(&mut core.ui, font) {
                Ok(changed) => {
                    self.font = font;
                    if changed {
                        core.draw();
                    }
                }
                Err(error) => eprintln!("Shell font fallback: {error}"),
            }
        }
        let (width, height) =
            pocket_raster::validate_framebuffer(&core.ui, pixels.len() / 4, density);
        let target = DamageTarget::new(width as u32, height as u32, density, 0);
        let words = &core.current_draw_list().words;
        let mut damage = self
            .damage
            .prepare(&core.ui, words, target)
            .map_err(|e| format!("Shell damage: {e:?}"))?;
        // Native thumbnails are drawn after the DrawList and may have moved or disappeared.
        damage.add_region(self.preview_bounds);
        let screen = DamageRect::new(0, 0, width / density as i32, height / density as i32);
        let repaint = if let Some(repair) = repair {
            // The back buffer also missed the last commit. Report only this frame's changes.
            let mut repaint = damage;
            for rect in repair.regions() {
                repaint.add_region(*rect);
            }
            repaint
                .with_policy(DamagePolicy::default())
                .map_err(|e| format!("Shell redraw: {e:?}"))?
        } else {
            DamagePlan::full(screen)
        };
        if let Some(renderer) = gpu {
            if let Err(error) = renderer.draw(&core.ui, words, target, &repaint, pixels) {
                eprintln!("Shell GPU disabled: {error}");
                *gpu = None;
                damage = DamagePlan::full(screen);
                pocket_raster::render_scaled_argb(&core.ui, words, pixels, density);
            }
        } else if repair.is_some() {
            pocket_raster::render_scaled_argb_regions(
                &core.ui,
                words,
                pixels,
                density,
                repaint.regions(),
            );
        } else {
            pocket_raster::render_scaled_argb(&core.ui, words, pixels, density);
        }
        self.damage.commit(&core.ui, words, target);
        Ok((moving || self.scroll.borrow().animating(), damage))
    }
}
