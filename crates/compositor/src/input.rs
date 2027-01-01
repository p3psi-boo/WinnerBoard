mod shelf;

use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    time::{Duration, Instant},
};

use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, Event, GestureBeginEvent,
        GestureEndEvent, GesturePinchUpdateEvent, GestureSwipeUpdateEvent, InputBackend,
        InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent, TouchEvent, TouchSlot,
    },
    desktop::{Window, WindowSurfaceType, layer_map_for_output},
    input::{
        keyboard::{FilterResult, Keycode, Keysym},
        pointer::{self, AxisFrame, ButtonEvent, MotionEvent},
        touch,
    },
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            Resource,
            backend::ClientId,
            protocol::{wl_surface::WlSurface, wl_touch::WlTouch},
        },
    },
    utils::{Logical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{compositor::get_parent, shell::wlr_layer::Layer},
};

use winnerboard_core::{DisplayKind, Page, SwipeAction, WindowId};
use winnerboard_motion::Axis as GestureAxis;

use crate::{
    State,
    frame::{Hit, Part},
    interactive::within_slop,
    wm::Placement,
};

const BTN_RIGHT: u32 = 0x111;
const BTN_LEFT: u32 = 0x110;
const SWIPE_SLOP: f64 = 8.0;

#[derive(Default)]
pub struct Input {
    pub(crate) shelf: shelf::Shelf,
    pub(crate) frame_hold: Option<(Instant, Option<WlSurface>)>,
    pub(crate) pointer_active: bool,
    pub(crate) switch_target: Option<WindowId>,
    touch_location: Point<f64, Logical>,
    consent_contacts: HashSet<(String, Option<TouchSlot>)>,
    consent_armed: bool,
    menu_left: bool,
    menu_click: Option<MenuClick>,
    buttons: HashSet<u32>,
    shortcuts: HashSet<Keycode>,
    recent: Vec<WindowId>,
    switcher: Option<WindowSwitcher>,
    touches: HashMap<TouchSlot, Option<ClientId>>,
    sequence: TouchSequence,
    edge_candidate: Option<(Edge, Point<f64, Logical>, Duration)>,
    scrolling: [Option<AxisSource>; 2],
    pinch: Option<Pinch>,
    holding: bool,
    holding_slide: bool,
    swipe: Option<Swipe>,
}

struct WindowSwitcher {
    page: Page,
    focus: Option<WindowId>,
    selected: WindowId,
    logo: bool,
    deadline: Option<Instant>,
}

struct MenuClick {
    surface: WlSurface,
    serial: Serial,
    released: Option<Instant>,
}

impl Input {
    pub(crate) fn take_menu_click(&mut self, surface: &WlSurface, serial: Serial) -> bool {
        self.menu_click
            .take_if(|click| {
                click.serial == serial
                    && &click.surface == surface
                    && click
                        .released
                        .is_some_and(|time| time.elapsed() <= Duration::from_millis(350))
            })
            .is_some()
    }

    pub(crate) fn clear_menu_click(&mut self) {
        self.menu_click = None;
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Strip,
    Workspace,
    Window,
    Recent,
    Overview,
}

struct Pinch {
    device: String,
    launcher_scale: Option<f64>,
}

struct Swipe {
    begin: pointer::GestureSwipeBeginEvent,
    device: String,
    focus: Option<WlSurface>,
    axes: [SwipeAction; 2],
    delta: Point<f64, Logical>,
    owner: SwipeOwner,
}

#[derive(Clone, Copy)]
enum SwipeOwner {
    Pending,
    Application,
    Slide(Target, bool),
}

impl Swipe {
    fn resolve(&self, strip: Option<(bool, i32, usize, usize)>) -> SwipeOwner {
        let x = self.delta.x.abs();
        let y = self.delta.y.abs();
        if x.max(y) < SWIPE_SLOP || x.max(y) <= x.min(y) * 1.5 {
            return SwipeOwner::Pending;
        }
        let vertical = y > x;
        let scrollable = strip.is_some_and(|(axis, _, _, last)| axis == vertical && last > 0);
        let target = match self.axes[usize::from(vertical)] {
            SwipeAction::Windows => Target::Window,
            SwipeAction::Desks => Target::Workspace,
            SwipeAction::Overview => Target::Overview,
            SwipeAction::Strip if scrollable => Target::Strip,
            SwipeAction::Application | SwipeAction::Strip => return SwipeOwner::Application,
            SwipeAction::Auto => match (self.begin.fingers, vertical, strip) {
                (4, true, _) => Target::Overview,
                _ if scrollable => Target::Strip,
                (_, _, Some((axis, ..))) if axis == vertical => Target::Window,
                (3, _, Some(_)) | (3, true, None) => Target::Workspace,
                _ => Target::Window,
            },
        };
        SwipeOwner::Slide(target, vertical)
    }
}

#[derive(Default)]
enum TouchSequence {
    #[default]
    Content,
    Menu,
    Frame,
    Possible {
        frame: Option<Hit>,
        edge: Edge,
        time: Duration,
        start: Point<f64, Logical>,
    },
    Dragging {
        target: Target,
        start: Point<f64, Logical>,
        delta: Point<f64, Logical>,
    },
    Swipe {
        edge: Edge,
        start: Point<f64, Logical>,
        delta: Point<f64, Logical>,
        axis: GestureAxis,
        anchor: Point<f64, Logical>,
        since: Duration,
    },
    Failed,
}

#[derive(Clone, Copy)]
enum Edge {
    Bottom,
    Top(Page),
    Left(Page),
    Right(Page),
}

impl Edge {
    fn movement(self, delta: Point<f64, Logical>) -> (f64, f64) {
        match self {
            Self::Bottom => (-delta.y, delta.x.abs()),
            Self::Top(_) => (delta.y, delta.x.abs()),
            Self::Left(_) => (delta.x, delta.y.abs()),
            Self::Right(_) => (-delta.x, delta.y.abs()),
        }
    }
}

pub(crate) fn commits(distance: f64, speed: f64) -> bool {
    (distance >= 64.0 && speed > -600.0) || (distance >= 32.0 && speed >= 600.0)
}

enum Shortcut {
    RecoverShell,
    EndSession,
    CancelFrame,
    Undo,
    PenTools,
    ConsentKey(Keysym),
    MenuKey(Keysym),
    Page(Page),
    Cycle(bool),
    FinishSwitch(bool),
    Adjacent(i32),
    Pin(usize),
    Split,
    Window(WindowAction),
}

enum WindowAction {
    Move(i32),
    Snap(bool),
    Menu,
    Fullscreen,
    Minimize,
    Maximize,
    Close,
}

impl State {
    pub(crate) fn over_keyboard(&self, point: Point<f64, Logical>) -> bool {
        self.keyboard_area()
            .is_some_and(|area| area.to_f64().contains(point))
    }

    pub(crate) fn fullscreen_handle(&self) -> Option<Rectangle<i32, Logical>> {
        if self.desktop.settings.fullscreen_gestures
            || !self.windows_visible()
            || self.consent.is_some()
            || self.menu.is_some()
            || self.desktop.keyboard_height > 0
            || !self.wm.front_fullscreen()
        {
            return None;
        }
        let area = self.usable_area();
        let width = area.size.w.min(112);
        Some(Rectangle::new(
            self.output.current_location()
                + area.loc
                + Point::from(((area.size.w - width) / 2, area.size.h - 8)),
            (width, 8).into(),
        ))
    }

    fn window_at(&self, point: Point<f64, Logical>) -> Option<(&Window, Point<f64, Logical>)> {
        if self.consent.is_some() || !self.windows_visible() || self.over_keyboard(point) {
            return None;
        }
        let desk = self.local_desk(point)?;
        let local = point - desk.origin.to_f64();
        let (window, origin) = crate::animation::window_under(desk.space, local)?;
        let front = desk.space.elements().next_back()?;
        if self.wm.is_fullscreen(front) {
            if window != front {
                return None;
            }
        } else if !Rectangle::from_size(desk.area).to_f64().contains(local) {
            return None;
        }
        Some((window, desk.origin.to_f64() + origin))
    }

    pub(crate) fn hit(
        &self,
        point: Point<f64, Logical>,
    ) -> Option<(WlSurface, Point<f64, Logical>)> {
        if self.lock.active() {
            if !Rectangle::from_size(self.output_size())
                .to_f64()
                .contains(point)
            {
                return None;
            }
            return self
                .lock
                .surface()
                .map(|surface| (surface, Point::default()));
        }
        if self.consent.is_some() || self.menu.is_some() || self.frame_hit(point).is_some() {
            return None;
        }
        let (surface, offset, origin) = if let Some((window, origin)) = self.window_at(point) {
            let (surface, offset) = window.surface_under(point - origin, WindowSurfaceType::ALL)?;
            (surface, offset, origin)
        } else {
            if !self.usable_area().to_f64().contains(point) {
                return None;
            }
            let target = if self.over_keyboard(point) {
                Layer::Overlay
            } else if self.windows_visible() && self.wm.front_fullscreen() {
                return None;
            } else {
                Layer::Background
            };
            let layers = layer_map_for_output(&self.output);
            let layer = layers.layer_under(target, point)?;
            let origin = layers.layer_geometry(layer)?.loc;
            let (surface, offset) =
                layer.surface_under(point - origin.to_f64(), WindowSurfaceType::ALL)?;
            (surface, offset, origin.to_f64())
        };
        Some((surface, origin + offset.to_f64()))
    }

    pub(crate) fn focus_at(&mut self, location: Point<f64, Logical>) {
        if self.menu.is_none()
            && !self.lock.active()
            && self.frame_hit(location).is_none()
            && let Some((window, _)) = self.window_at(location)
            && (self.desktop.page != Page::Desktop
                || self.seat.get_keyboard().unwrap().current_focus().as_ref()
                    != Some(window.toplevel().unwrap().wl_surface())
                || self.wm.needs_raise(window))
        {
            self.focus(Some(window.clone()));
        }
    }

    fn cancel_client_touches(&mut self, touch: &touch::TouchHandle<State>) {
        self.metrics.touch.end_contact();
        // Smithay 0.7 skips framed slots on cancel. Release its grab, then notify
        // the local seat's resources without advancing TouchTarget's sequence.
        touch.cancel(self);
        let clients: HashSet<_> = self
            .input
            .touches
            .values_mut()
            .filter_map(Option::take)
            .collect();
        for client in clients {
            let mut ids = Vec::new();
            if self
                .handle
                .backend_handle()
                .with_all_objects_for(client, |id| {
                    if id.interface().name == WlTouch::interface().name {
                        ids.push(id);
                    }
                })
                .is_err()
            {
                continue;
            }
            for id in ids {
                if let Ok(resource) = WlTouch::from_id(&self.handle, id)
                    && touch::TouchHandle::from_resource(&resource).as_ref() == Some(touch)
                {
                    resource.cancel();
                }
            }
        }
    }

    pub fn cancel_touches(&mut self) {
        self.input.edge_candidate = None;
        self.cancel_swipe();
        self.input.clear_menu_click();
        self.dismiss_window_menu();
        self.cancel_frame();
        if self.input.touches.is_empty() {
            return;
        }
        match self.input.sequence {
            TouchSequence::Content => self.cancel_client_touches(&self.seat.get_touch().unwrap()),
            TouchSequence::Possible {
                edge: Edge::Bottom, ..
            }
            | TouchSequence::Swipe {
                edge: Edge::Bottom, ..
            }
            | TouchSequence::Dragging { .. } => {
                self.restore_slide();
            }
            TouchSequence::Possible { .. }
            | TouchSequence::Swipe { .. }
            | TouchSequence::Menu
            | TouchSequence::Frame
            | TouchSequence::Failed => {}
        }
        // Drain the remaining contacts without starting another gesture.
        self.input.sequence = TouchSequence::Failed;
    }

    fn stop_scroll(&mut self, time: u32) {
        if let Some(source) = self.input.scrolling.into_iter().flatten().next() {
            let pointer = self.seat.get_pointer().unwrap();
            let mut frame = AxisFrame::new(time).source(source);
            for (axis, active) in [Axis::Horizontal, Axis::Vertical]
                .into_iter()
                .zip(std::mem::take(&mut self.input.scrolling))
            {
                if active.is_some() {
                    frame = frame.stop(axis);
                }
            }
            pointer.axis(self, frame);
            pointer.frame(self);
        }
    }

    fn end_pinch(&mut self, time: u32, cancelled: bool) {
        let Some(pinch) = self.input.pinch.take() else {
            return;
        };
        if let Some(scale) = pinch.launcher_scale {
            if !cancelled && scale <= 0.72 {
                self.show_page(Page::Launcher);
            }
        } else {
            self.seat.get_pointer().unwrap().gesture_pinch_end(
                self,
                &pointer::GesturePinchEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    cancelled,
                },
            );
        }
    }

    pub(crate) fn prepare_menu_input(&mut self) {
        self.input.menu_left = false;
        self.prepare_frame(0);
        self.cancel_touches();
        self.release_pointer(0);
    }

    pub fn cancel_input(&mut self) {
        self.finish_window_switcher(false);
        self.input.shelf = shelf::Shelf::default();
        self.input.consent_contacts.clear();
        self.input.consent_armed = false;
        if self.consent.is_some() {
            self.decide(false);
        }
        self.input.pointer_active = false;
        self.dismiss_window_menu();
        self.prepare_menu_input();
        self.input.touches.clear();
        self.input.sequence = TouchSequence::Content;
        let keyboard = self.seat.get_keyboard().unwrap();
        if keyboard.is_grabbed() {
            keyboard.unset_grab(self);
        }
        let touch = self.seat.get_touch().unwrap();
        if touch.is_grabbed() {
            touch.unset_grab(self);
        }
        for key in keyboard.pressed_keys() {
            keyboard.input::<(), _>(
                self,
                key,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                0,
                |state, _, _| {
                    if state.input.shortcuts.remove(&key) {
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            );
        }
    }

    fn release_pointer(&mut self, time: u32) {
        self.input.clear_menu_click();
        let pointer = self.seat.get_pointer().unwrap();
        for button in std::mem::take(&mut self.input.buttons) {
            pointer.button(
                self,
                &ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button,
                    state: ButtonState::Released,
                },
            );
        }
        let serial = SERIAL_COUNTER.next_serial();
        if pointer.is_grabbed() {
            pointer.unset_grab(self, serial, time);
        }
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: self.clamp_pointer(pointer.current_location()),
                serial,
                time,
            },
        );
        pointer.frame(self);
    }

    fn swipe_axes<B: InputBackend>(
        &self,
        event: &impl GestureBeginEvent<B>,
    ) -> Option<[SwipeAction; 2]> {
        if !self.input.buttons.is_empty() || self.seat.get_pointer().unwrap().is_grabbed() {
            return None;
        }
        let gestures = self.desktop.settings.gestures;
        match event.fingers() {
            3 => {
                #[cfg(feature = "tty")]
                let drag = self.tablet.blocks_three_finger_swipe(&event.device().id());
                #[cfg(not(feature = "tty"))]
                let drag = self.desktop.settings.three_finger_drag;
                (!drag).then_some([gestures.three_horizontal, gestures.three_vertical])
            }
            4 => Some([gestures.four_horizontal, gestures.four_vertical]),
            _ => Some([SwipeAction::Application; 2]),
        }
    }

    fn visible_strip(&self) -> Option<(bool, i32, usize, usize)> {
        if !self.windows_visible() {
            return None;
        }
        self.wm.strip()
    }

    fn drag_slide(
        &mut self,
        delta: f64,
        time: Duration,
        vertical: bool,
        target: Target,
        size: Size<i32, Logical>,
    ) {
        if delta == 0.0 {
            return;
        }
        match target {
            Target::Workspace => self.drag_desk(delta, time, vertical, size),
            Target::Overview => self.drag_overview(delta, time),
            Target::Strip => {
                let Some((axis, step, first, last)) = self.visible_strip() else {
                    self.restore_slide();
                    return;
                };
                if axis != vertical {
                    self.restore_slide();
                    return;
                }
                self.wm.slide.drag_bounded(
                    delta,
                    time,
                    vertical,
                    -((last - first) as f64) * f64::from(step),
                    first as f64 * f64::from(step),
                );
            }
            Target::Window | Target::Recent => self.wm.slide.drag(delta, time, vertical),
        }
        self.redraw = true;
    }

    fn finish_slide(&mut self, target: Target, vertical: bool, now: Duration) {
        let distance = self.wm.slide.position();
        let velocity = self.wm.slide.velocity_at(now);
        match target {
            Target::Workspace => self.finish_desk(now, vertical),
            Target::Overview => self.finish_overview(now),
            Target::Strip => {
                let Some((axis, step, first, last)) = self.visible_strip() else {
                    self.restore_slide();
                    return;
                };
                let step = f64::from(step);
                let next = self.wm.slide.destination(first, last, step, now);
                if axis != vertical
                    || (next != first && !self.scroll_strip(next))
                    || self.reduce_motion()
                {
                    self.restore_slide();
                } else {
                    self.wm.slide.release(
                        now,
                        distance + (next as f64 - first as f64) * step,
                        step,
                    );
                    self.redraw = true;
                }
            }
            Target::Window | Target::Recent => {
                self.restore_slide();
                if !commits(distance.abs(), velocity * distance.signum()) {
                    return;
                }
                if target == Target::Window {
                    self.cycle_window(distance > 0.0);
                } else {
                    let recent = self.wm.space().elements().rev().nth(1).cloned();
                    if let Some(window) = recent {
                        self.show_page(Page::Desktop);
                        self.focus(Some(window));
                    }
                }
            }
        }
    }

    pub(crate) fn restore_slide(&mut self) {
        if self.reduce_motion() {
            self.wm.reset_slide();
        } else {
            self.wm.slide.restore();
        }
        self.redraw = true;
    }

    fn cancel_swipe(&mut self) {
        let holding = std::mem::take(&mut self.input.holding_slide);
        match self.input.swipe.take() {
            Some(swipe) if matches!(swipe.owner, SwipeOwner::Application) => {
                self.seat.get_pointer().unwrap().gesture_swipe_end(
                    self,
                    &pointer::GestureSwipeEndEvent {
                        serial: SERIAL_COUNTER.next_serial(),
                        time: swipe.begin.time,
                        cancelled: true,
                    },
                );
            }
            Some(_) => self.restore_slide(),
            None if holding => self.restore_slide(),
            None => {}
        }
    }

    fn end_hold(&mut self, time: u32, cancelled: bool) {
        if std::mem::take(&mut self.input.holding) {
            self.seat.get_pointer().unwrap().gesture_hold_end(
                self,
                &pointer::GestureHoldEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    cancelled,
                },
            );
        }
    }

    fn prepare_frame(&mut self, time: u32) {
        self.cancel_swipe();
        self.end_hold(time, true);
        self.end_pinch(time, true);
        self.stop_scroll(time);
    }

    fn switchable_windows(&self) -> impl Iterator<Item = WindowId> {
        let desks = self.wm.desks.iter().enumerate();
        let active = self.wm.active_id();
        desks
            .clone()
            .filter(move |(_, (id, _))| *id == active)
            .chain(desks.filter(move |(_, (id, _))| {
                *id != active && (!self.extra.has_desk(*id) || self.extra.local_desk(*id))
            }))
            .flat_map(|(index, _)| self.wm.windows(index))
            .map(|window| window.user_data().get::<Placement>().unwrap().id)
    }

    pub(crate) fn remember_window(&mut self, id: WindowId) {
        if self.input.recent.first() == Some(&id) {
            return;
        }
        let live: HashSet<_> = self.switchable_windows().map(|id| id.0).collect();
        self.input
            .recent
            .retain(|old| *old != id && live.contains(&old.0));
        self.input.recent.insert(0, id);
    }

    fn switcher_order(&self) -> Vec<WindowId> {
        let windows: Vec<_> = self.switchable_windows().collect();
        let mut remaining: HashSet<_> = windows.iter().map(|id| id.0).collect();
        self.input
            .recent
            .iter()
            .copied()
            .chain(windows)
            .filter(|id| {
                if !remaining.remove(&id.0) {
                    return false;
                }
                if let Some(partner) = self.snap_partner(*id) {
                    remaining.remove(&partner.0);
                }
                true
            })
            .collect()
    }

    pub(crate) fn window_switcher(&self) -> Option<(Vec<WindowId>, WindowId)> {
        let switcher = self.input.switcher.as_ref()?;
        if switcher.deadline.is_some() || self.desktop.page != Page::Overview || self.lock.active()
        {
            return None;
        }
        let windows = self.switcher_order();
        windows
            .contains(&switcher.selected)
            .then_some((windows, switcher.selected))
    }

    pub(crate) fn cancel_window_switcher(&mut self) {
        self.input.switcher = None;
    }

    fn switcher_valid(&self, switcher: &WindowSwitcher) -> bool {
        !self.lock.active()
            && !self.lock_requested
            && !self.locker_running
            && self.consent.is_none()
            && self.menu.is_none()
            && ((switcher.deadline.is_none() && self.desktop.page == Page::Overview)
                || (self.desktop.page == switcher.page
                    && self.focused_window_id() == switcher.focus))
    }

    fn show_window_switcher(&mut self) {
        self.input.switcher.as_mut().unwrap().deadline = None;
        self.show_page(Page::Overview);
        self.wm.changed = true;
        self.redraw = true;
    }

    fn step_window_switcher(&mut self, reverse: bool) {
        if self.lock_requested
            || self.locker_running
            || self.frame_input.active()
            || !self.input.buttons.is_empty()
            || !self.input.touches.is_empty()
        {
            return;
        }
        let windows = self.switcher_order();
        if windows.is_empty() {
            self.finish_window_switcher(false);
            return;
        }
        let focus = self.focused_window_id();
        let current = self.input.switcher.as_ref().map(|s| s.selected).or(focus);
        let len = windows.len();
        let selected = windows[match windows.iter().position(|&id| Some(id) == current) {
            Some(i) if reverse => (i + len - 1) % len,
            Some(i) => (i + 1) % len,
            None if reverse => len - 1,
            None => 0,
        }];
        if let Some(switcher) = &mut self.input.switcher {
            switcher.selected = selected;
            self.show_window_switcher();
        } else {
            self.input.switcher = Some(WindowSwitcher {
                page: self.desktop.page,
                focus,
                selected,
                logo: self.seat.get_keyboard().unwrap().modifier_state().logo,
                deadline: Some(Instant::now() + Duration::from_millis(150)),
            });
        }
    }

    fn finish_window_switcher(&mut self, commit: bool) {
        let Some(switcher) = self.input.switcher.take() else {
            return;
        };
        // Skip intermediate top windows when returning to the desktop or changing desks.
        if commit
            && self.switcher_valid(&switcher)
            && self.switcher_order().contains(&switcher.selected)
        {
            self.input.switch_target = Some(switcher.selected);
            self.focus_window(switcher.selected);
        } else if switcher.deadline.is_none() && self.desktop.page == Page::Overview {
            self.panel_clip = None;
            self.wm.changed = true;
            self.redraw = true;
            let restore = switcher
                .focus
                .filter(|_| !self.lock.active())
                .and_then(|id| self.wm.locate(id))
                .filter(|(_, window)| self.window_desk(window).is_some());
            if restore.is_some() {
                self.input.switch_target = switcher.focus;
            }
            self.show_page(switcher.page);
            if let Some((_, window)) = restore
                && self.focused_window_id() != switcher.focus
            {
                self.focus(Some(window));
            }
        }
        self.input.switch_target = None;
    }

    pub(crate) fn frame_menu_deadline(&self) -> Option<Instant> {
        self.input
            .frame_hold
            .as_ref()
            .map(|(deadline, _)| *deadline)
            .into_iter()
            .chain(self.input.switcher.as_ref().and_then(|s| s.deadline))
            .chain(self.input.shelf.deadline())
            .min()
    }

    pub(crate) fn fire_frame_menu(&mut self) {
        if let Some(switcher) = &self.input.switcher {
            if !self.switcher_valid(switcher)
                || (self.wm.changed && !self.switcher_order().contains(&switcher.selected))
            {
                self.finish_window_switcher(false);
            } else if switcher
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.show_window_switcher();
            }
        }
        let Some((_, focus)) = self
            .input
            .frame_hold
            .take_if(|(deadline, _)| Instant::now() >= *deadline)
        else {
            return;
        };
        let point = self.input.touch_location;
        if self.input.touches.len() != 1
            || self.seat.get_keyboard().unwrap().current_focus() != focus
            || self.lock.active()
            || !self.input.buttons.is_empty()
            || self.seat.get_pointer().unwrap().is_grabbed()
        {
            self.cancel_frame();
            self.input.sequence = TouchSequence::Failed;
            return;
        }
        if let TouchSequence::Possible {
            frame: Some(ref hit),
            ..
        } = self.input.sequence
            && (self.frame_hit(point).as_ref() != Some(hit) || !self.resume_edge_frame())
        {
            self.input.sequence = TouchSequence::Failed;
            return;
        }
        if matches!(self.input.sequence, TouchSequence::Frame) {
            self.frame_motion(point);
            if let Some(hit) = self.frame_input.pressed()
                && hit.part == Part::Caption
                && self.frame_input.hovered() == Some(hit)
            {
                self.open_window_menu(hit.window.clone(), point.to_i32_round());
            }
        }
    }

    fn resume_edge_frame(&mut self) -> bool {
        let TouchSequence::Possible {
            frame: Some(ref hit),
            start,
            time,
            ..
        } = self.input.sequence
        else {
            return false;
        };
        if !self.input.buttons.is_empty()
            || self.seat.get_pointer().unwrap().is_grabbed()
            || self.frame_hit(start).as_ref() != Some(hit)
        {
            return false;
        }
        let hit = hit.clone();
        self.prepare_frame(time.as_millis() as u32);
        self.frame_press(hit, start, time.as_millis() as u32);
        self.input.sequence = TouchSequence::Frame;
        true
    }

    pub(crate) fn begin_client_drag(
        &mut self,
        window: Window,
        edge: Option<xdg_toplevel::ResizeEdge>,
        touch: bool,
        start: Point<f64, Logical>,
    ) {
        if self.menu.is_some()
            || self.lock.active()
            || !self.windows_visible()
            || !self
                .window_at(start)
                .is_some_and(|(target, _)| *target == window)
            || self.frame_input.active()
        {
            return;
        }
        let pointer = self.seat.get_pointer().unwrap();
        let contacts = self.seat.get_touch().unwrap();
        let location = if touch {
            if self.input.touches.len() != 1
                || !matches!(self.input.sequence, TouchSequence::Content)
                || !self.input.buttons.is_empty()
                || pointer.is_grabbed()
            {
                return;
            }
            self.cancel_client_touches(&contacts);
            self.input.sequence = TouchSequence::Frame;
            self.input.touch_location
        } else {
            if !self.input.touches.is_empty()
                || contacts.is_grabbed()
                || self.input.buttons.len() != 1
                || !self.input.buttons.contains(&BTN_LEFT)
            {
                return;
            }
            self.release_pointer(0);
            pointer.current_location()
        };
        self.prepare_frame(0);
        self.client_frame_press(
            Hit {
                window,
                part: edge.map_or(Part::Caption, Part::Resize),
            },
            start,
        );
        if location != start && self.frame_input.active() {
            self.frame_motion(location);
        }
    }

    #[cfg(feature = "tty")]
    pub(crate) fn tablet_frame_available(&self) -> bool {
        (self.consent.is_none() || self.input.consent_contacts.is_empty())
            && self.menu.is_none()
            && self.input.touches.is_empty()
            && self.input.buttons.is_empty()
            && !self.seat.get_pointer().unwrap().is_grabbed()
    }

    fn pointer_drives_frame(&self) -> bool {
        #[cfg(feature = "tty")]
        if self.tablet.frame_grabbed() {
            return false;
        }
        !matches!(self.input.sequence, TouchSequence::Frame) && self.input.buttons.is_empty()
    }

    pub(crate) fn recheck_pointer(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let current = pointer.current_location();
        let location = self.clamp_pointer(current);
        if location != current && pointer.is_grabbed() {
            self.release_pointer(0);
        }
        self.update_pointer(location, 0, true);
    }

    fn pointer_motion(&mut self, location: Point<f64, Logical>, time: u32) {
        self.input.pointer_active = true;
        self.update_pointer(location, time, false);
    }

    fn update_pointer(&mut self, location: Point<f64, Logical>, time: u32, recheck: bool) {
        let pointer = self.seat.get_pointer().unwrap();
        if self.input.pointer_active && self.consent.is_none() {
            if self.menu.is_some() {
                self.menu_motion(location);
            } else if self.pointer_drives_frame() {
                self.frame_motion(location);
            }
        }
        let focus = if self.frame_input.active() {
            None
        } else {
            self.hit(location)
        };
        if recheck
            && pointer.current_location() == location
            && pointer.current_focus().as_ref() == focus.as_ref().map(|(surface, _)| surface)
        {
            return;
        }
        if pointer.current_focus().as_ref() != focus.as_ref().map(|(surface, _)| surface) {
            if self
                .input
                .swipe
                .as_ref()
                .is_some_and(|s| matches!(s.owner, SwipeOwner::Application))
            {
                self.cancel_swipe();
            }
            self.end_pinch(time, true);
        }
        self.redraw |= self.cursor.is_some() || self.consent.is_some();
        pointer.motion(
            self,
            focus,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    fn consent_contact(
        &mut self,
        source: (String, Option<TouchSlot>),
        down: bool,
        point: Point<f64, Logical>,
    ) {
        let Some(consent) = self.consent.as_mut() else {
            return;
        };
        if down {
            #[cfg(feature = "tty")]
            if self.consent_pen {
                self.decide(false);
                return;
            }
            self.input.consent_armed = self.input.consent_contacts.insert(source)
                && self.input.consent_contacts.len() == 1
                && self.consent_ready;
            if self.input.consent_armed {
                consent.press(point);
                self.redraw = true;
            }
        } else if self.input.consent_contacts.remove(&source)
            && std::mem::take(&mut self.input.consent_armed)
            && self.consent_ready
        {
            self.redraw = true;
            if let Some(allow) = consent.release(point) {
                self.decide(allow);
            }
        }
    }

    pub fn input_event<B: InputBackend>(&mut self, event: InputEvent<B>, mapped: Option<&Output>) {
        if !matches!(
            event,
            InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
        ) {
            self.idle_activity();
            if matches!(
                event,
                InputEvent::TouchDown { .. }
                    | InputEvent::TouchMotion { .. }
                    | InputEvent::TouchUp { .. }
                    | InputEvent::TouchCancel { .. }
                    | InputEvent::TouchFrame { .. }
            ) {
                self.metrics.touch_input();
            } else {
                self.metrics.input(Instant::now());
            }
        }
        let pending = std::mem::take(&mut self.redraw);
        self.dispatch_input(event, mapped);
        self.metrics.input_dispatched(self.redraw);
        self.redraw |= pending;
    }

    fn dispatch_input<B: InputBackend>(&mut self, event: InputEvent<B>, mapped: Option<&Output>) {
        let usable = self.usable_area();
        let output = mapped.unwrap_or(&self.output);
        let position = |event: &dyn AbsolutePositionEvent<B>| {
            // Winit supplies physical window pixels. Smithay 0.7 normalizes touch Y by width.
            let point = if self.wm.kind == DisplayKind::Nested {
                (event.x(), event.y()).into()
            } else {
                event.position_transformed(output.current_mode().unwrap().size.to_logical(1))
            };
            crate::outputs::input_position(output, point)
        };
        let serial = SERIAL_COUNTER.next_serial();
        let locked = self.lock.active();
        if locked
            && self.lock.surface().is_none()
            && !matches!(
                event,
                InputEvent::Keyboard { .. } | InputEvent::DeviceRemoved { .. }
            )
        {
            return;
        }
        if !locked && self.consent.is_some() {
            match &event {
                InputEvent::Keyboard { .. }
                | InputEvent::PointerMotion { .. }
                | InputEvent::PointerMotionAbsolute { .. }
                | InputEvent::DeviceRemoved { .. } => {}
                InputEvent::PointerButton { event } if event.button_code() == BTN_LEFT => {
                    self.consent_contact(
                        (event.device().id(), None),
                        event.state() == ButtonState::Pressed,
                        self.seat.get_pointer().unwrap().current_location(),
                    );
                    return;
                }
                InputEvent::TouchDown { event } => {
                    self.input.pointer_active = false;
                    self.input.touch_location = position(event);
                    self.consent_contact(
                        (event.device().id(), Some(event.slot())),
                        true,
                        self.input.touch_location,
                    );
                    return;
                }
                InputEvent::TouchMotion { event } => {
                    if self.input.consent_armed
                        && self
                            .input
                            .consent_contacts
                            .contains(&(event.device().id(), Some(event.slot())))
                    {
                        self.input.touch_location = position(event);
                    }
                    return;
                }
                InputEvent::TouchUp { event } => {
                    self.consent_contact(
                        (event.device().id(), Some(event.slot())),
                        false,
                        self.input.touch_location,
                    );
                    return;
                }
                InputEvent::TouchCancel { event } => {
                    self.input.consent_armed = false;
                    self.input
                        .consent_contacts
                        .remove(&(event.device().id(), Some(event.slot())));
                    return;
                }
                _ => return,
            }
        }
        match event {
            InputEvent::Keyboard { event } => {
                let key = event.key_code();
                let keyboard = self.seat.get_keyboard().unwrap();
                if keyboard.pressed_keys().contains(&key) == (event.state() == KeyState::Pressed) {
                    return;
                }
                if event.state() == KeyState::Pressed {
                    self.input.clear_menu_click();
                }
                if (locked || self.consent.is_some()) && keyboard.is_grabbed() {
                    keyboard.unset_grab(self);
                }
                if locked && keyboard.current_focus() != self.lock.surface() {
                    keyboard.set_focus(self, self.lock.surface(), serial);
                }
                let shortcut = keyboard.input(
                    self,
                    key,
                    event.state(),
                    serial,
                    event.time_msec(),
                    |state, modifiers, keysym| {
                        if event.state() == KeyState::Released {
                            return if state.input.shortcuts.remove(&key)
                                || (!locked && state.consent.is_some())
                            {
                                FilterResult::Intercept(None)
                            } else {
                                FilterResult::Forward
                            };
                        }
                        if modifiers.logo
                            && matches!(keysym.modified_sym(), Keysym::l | Keysym::L)
                            && state.locker.is_some()
                            && !state.locker_running
                        {
                            state.lock_requested = true;
                            state.input.shortcuts.insert(key);
                            return FilterResult::Intercept(None);
                        }
                        if locked {
                            return if state.lock.surface().is_some() {
                                FilterResult::Forward
                            } else {
                                state.input.shortcuts.insert(key);
                                FilterResult::Intercept(None)
                            };
                        }
                        let sym = keysym.modified_sym();
                        if state.consent.is_some() {
                            state.input.shortcuts.insert(key);
                            return FilterResult::Intercept(Some(Shortcut::ConsentKey(sym)));
                        }
                        let alt_only =
                            modifiers.alt && !modifiers.logo && !modifiers.ctrl && !modifiers.shift;
                        let logo = modifiers.logo && !modifiers.ctrl && !modifiers.alt;
                        let logo_only = logo && !modifiers.shift;
                        let action = match sym {
                            _ if state.input.switcher.is_some() => match sym {
                                Keysym::Tab | Keysym::ISO_Left_Tab => {
                                    Shortcut::Cycle(modifiers.shift)
                                }
                                Keysym::Left => Shortcut::Cycle(true),
                                Keysym::Right => Shortcut::Cycle(false),
                                Keysym::Return | Keysym::KP_Enter => Shortcut::FinishSwitch(true),
                                sym if sym.is_modifier_key() => return FilterResult::Forward,
                                _ => Shortcut::FinishSwitch(false),
                            },
                            Keysym::Escape if logo && modifiers.shift => Shortcut::RecoverShell,
                            Keysym::Escape
                                if modifiers.ctrl
                                    && modifiers.alt
                                    && !modifiers.logo
                                    && !modifiers.shift =>
                            {
                                Shortcut::EndSession
                            }
                            _ if state.menu.is_some() => {
                                if sym.is_modifier_key() {
                                    return FilterResult::Forward;
                                }
                                Shortcut::MenuKey(sym)
                            }
                            Keysym::p | Keysym::P if logo_only => Shortcut::PenTools,
                            Keysym::v | Keysym::V if logo_only => Shortcut::Page(Page::Clipboard),
                            Keysym::slash
                                if modifiers.ctrl
                                    && modifiers.alt
                                    && !modifiers.logo
                                    && !modifiers.shift =>
                            {
                                Shortcut::Page(Page::Shortcuts)
                            }
                            Keysym::Print if state.desktop.can_annotate => {
                                Shortcut::Page(Page::Capture)
                            }
                            Keysym::bracketleft | Keysym::bracketright if alt_only => {
                                Shortcut::Window(WindowAction::Snap(sym == Keysym::bracketright))
                            }
                            Keysym::m | Keysym::M
                                if modifiers.alt
                                    && modifiers.shift
                                    && !modifiers.logo
                                    && !modifiers.ctrl
                                    && state.desktop.can_search_files =>
                            {
                                Shortcut::Page(Page::Files)
                            }
                            Keysym::z | Keysym::Z if logo_only => Shortcut::Undo,
                            Keysym::i | Keysym::I if logo_only => Shortcut::Page(Page::Settings),
                            Keysym::space if alt_only => Shortcut::Window(WindowAction::Menu),
                            Keysym::F4 if alt_only => Shortcut::Window(WindowAction::Close),
                            Keysym::f | Keysym::F if logo_only => {
                                Shortcut::Window(WindowAction::Fullscreen)
                            }
                            Keysym::Down if logo_only => Shortcut::Window(WindowAction::Minimize),
                            Keysym::Escape if state.frame_input.active() => Shortcut::CancelFrame,
                            Keysym::Escape if state.desktop.page != Page::Desktop => {
                                Shortcut::Page(Page::Desktop)
                            }
                            Keysym::d | Keysym::D if modifiers.logo => Shortcut::Page(Page::Home),
                            Keysym::space if modifiers.logo => Shortcut::Page(Page::Launcher),
                            Keysym::comma if modifiers.logo => Shortcut::Page(Page::Controls),
                            Keysym::Up if modifiers.logo => Shortcut::Page(Page::Overview),
                            Keysym::n | Keysym::N if modifiers.logo => {
                                Shortcut::Page(Page::Notifications)
                            }
                            Keysym::h | Keysym::H if modifiers.logo => Shortcut::Page(Page::Hub),
                            Keysym::Tab | Keysym::ISO_Left_Tab
                                if logo
                                    || (modifiers.alt && !modifiers.logo && !modifiers.ctrl) =>
                            {
                                Shortcut::Cycle(modifiers.shift)
                            }
                            Keysym::Page_Up
                                if modifiers.logo && state.desktop.settings.vertical =>
                            {
                                Shortcut::Adjacent(-1)
                            }
                            Keysym::Page_Down
                                if modifiers.logo && state.desktop.settings.vertical =>
                            {
                                Shortcut::Adjacent(1)
                            }
                            Keysym::m | Keysym::M if logo_only => {
                                Shortcut::Window(WindowAction::Maximize)
                            }
                            Keysym::w | Keysym::W if logo_only => {
                                Shortcut::Window(WindowAction::Close)
                            }
                            sym if logo_only && (Keysym::_1..=Keysym::_8).contains(&sym) => {
                                Shortcut::Pin((sym.raw() - Keysym::_1.raw()) as usize)
                            }
                            Keysym::Left if logo && modifiers.shift => {
                                Shortcut::Window(WindowAction::Move(-1))
                            }
                            Keysym::Right if logo && modifiers.shift => {
                                Shortcut::Window(WindowAction::Move(1))
                            }
                            Keysym::Left if modifiers.logo => Shortcut::Adjacent(-1),
                            Keysym::Right if modifiers.logo => Shortcut::Adjacent(1),
                            Keysym::backslash if modifiers.logo => Shortcut::Split,
                            _ => return FilterResult::Forward,
                        };
                        state.input.shortcuts.insert(key);
                        FilterResult::Intercept(Some(action))
                    },
                );
                #[cfg(feature = "tty")]
                if !locked && self.consent_pen && event.state() == KeyState::Pressed {
                    self.decide(false);
                    return;
                }
                if shortcut.is_none()
                    && !locked
                    && self.input.switcher.is_none()
                    && event.state() == KeyState::Pressed
                    && let Some(surface) = keyboard.current_focus()
                {
                    self.activation_input(serial, &surface);
                }
                // Forward modifier releases before switching focus so clients never retain Alt/Super.
                if event.state() == KeyState::Released
                    && let Some(switcher) = &self.input.switcher
                {
                    let modifiers = keyboard.modifier_state();
                    if (switcher.logo && !modifiers.logo) || (!switcher.logo && !modifiers.alt) {
                        self.finish_window_switcher(true);
                    }
                }
                match shortcut.flatten() {
                    Some(Shortcut::ConsentKey(sym)) => {
                        if !self.input.consent_contacts.is_empty() {
                            self.input.consent_armed = false;
                            return;
                        }
                        let modifiers = keyboard.modifier_state();
                        if self.consent_ready
                            && !modifiers.logo
                            && !modifiers.alt
                            && !modifiers.ctrl
                            && let Some(consent) = self.consent.as_mut()
                        {
                            self.redraw = true;
                            if let Some(allow) = consent.key(sym) {
                                self.decide(allow);
                            }
                        }
                    }
                    Some(Shortcut::RecoverShell) => self.recover_shell(),
                    Some(Shortcut::EndSession) => {
                        self.request_consent(winnerboard_core::Action::EndSession);
                    }
                    Some(Shortcut::PenTools) => self.open_pen_tools(),
                    Some(Shortcut::Undo) => self.undo_layout(),
                    Some(Shortcut::CancelFrame) => {
                        self.undo_frame();
                        if matches!(self.input.sequence, TouchSequence::Frame) {
                            self.input.sequence = TouchSequence::Failed;
                        }
                    }
                    Some(Shortcut::MenuKey(sym)) => self.menu_key(sym),
                    Some(Shortcut::Page(page))
                        if page == self.desktop.page || page == Page::Desktop =>
                    {
                        self.dismiss_page()
                    }
                    Some(Shortcut::Page(page)) => self.show_page(page),
                    Some(Shortcut::Cycle(reverse)) => self.step_window_switcher(reverse),
                    Some(Shortcut::FinishSwitch(commit)) => self.finish_window_switcher(commit),
                    Some(Shortcut::Adjacent(direction)) => self.adjacent(direction),
                    Some(Shortcut::Pin(index)) => self.activate_pin(index),
                    Some(Shortcut::Split) => self.toggle_split(),
                    Some(Shortcut::Window(action)) => {
                        if !self.windows_visible() {
                            return;
                        }
                        let Some(id) = self.focused_window_id() else {
                            return;
                        };
                        let Some((index, window)) = self.wm.locate(id) else {
                            return;
                        };
                        let Some(desk) = self.window_desk(&window) else {
                            return;
                        };
                        if desk
                            .space
                            .elements()
                            .next_back()
                            .is_some_and(|front| front != &window && self.wm.is_fullscreen(front))
                        {
                            return;
                        }
                        match action {
                            WindowAction::Menu => {
                                if let Some(anchor) = desk.space.element_location(&window) {
                                    self.open_window_menu(window, desk.origin + anchor);
                                }
                            }
                            WindowAction::Fullscreen => self.toggle_fullscreen(id),
                            WindowAction::Minimize => self.shelf_window(id),
                            WindowAction::Maximize => self.toggle_maximize(id),
                            WindowAction::Snap(right) => self.snap_window(id, right),
                            WindowAction::Close => self.close_window(id),
                            WindowAction::Move(direction) => {
                                let target = (index as i32 + direction)
                                    .rem_euclid(self.wm.desks.len() as i32);
                                self.move_window(id, self.wm.desks[target as usize].0);
                                self.focus_window(id);
                            }
                        }
                    }
                    None => {}
                }
            }
            InputEvent::PointerMotionAbsolute { event } => {
                self.pointer_motion(position(&event), event.time_msec());
            }
            InputEvent::PointerMotion { event } => {
                let location = self.seat.get_pointer().unwrap().current_location() + event.delta();
                let location = if let Some(output) = mapped {
                    let area = if self.lock.active() {
                        Rectangle::from_size(crate::outputs::logical_size(output))
                    } else {
                        crate::occlusion::usable(output)
                    };
                    location.constrain(
                        Rectangle::new(
                            output.current_location() + area.loc,
                            (area.size.w - 1, area.size.h - 1).into(),
                        )
                        .to_f64(),
                    )
                } else {
                    self.clamp_pointer(location)
                };
                self.pointer_motion(location, event.time_msec());
            }
            InputEvent::PointerButton { event } => {
                let pointer = self.seat.get_pointer().unwrap();
                let button = event.button_code();
                if event.state() == ButtonState::Pressed {
                    self.input.switcher.take_if(|s| s.deadline.is_some());
                    self.input.clear_menu_click();
                }
                let location = pointer.current_location();
                if event.state() == ButtonState::Pressed {
                    if !locked && self.local_desk(location).is_none() {
                        return;
                    }
                    self.cancel_swipe();
                }
                if self.menu.is_some() {
                    let pressed = event.state() == ButtonState::Pressed;
                    if button == BTN_LEFT
                        && self.input.menu_left != pressed
                        && self.input.touches.is_empty()
                    {
                        self.input.menu_left = pressed;
                        self.menu_button(location, pressed);
                    } else if button != BTN_LEFT && pressed {
                        self.dismiss_window_menu();
                    }
                    return;
                }
                if self.frame_input.active() {
                    if self.pointer_drives_frame()
                        && button == BTN_LEFT
                        && event.state() == ButtonState::Released
                    {
                        self.frame_release(location, event.time_msec());
                        self.pointer_motion(location, event.time_msec());
                    }
                    return;
                }
                if event.state() == ButtonState::Pressed {
                    if !locked
                        && !self.windows_visible()
                        && self
                            .local_desk(location)
                            .is_some_and(|desk| desk.id != self.wm.active_id())
                    {
                        self.show_page(Page::Desktop);
                    }
                    let mut frame = self.frame_hit(location);
                    if !locked
                        && button == BTN_LEFT
                        && self.windows_visible()
                        && self
                            .local_desk(location)
                            .is_some_and(|desk| location.y < f64::from(desk.origin.y + desk.area.h))
                        && self.seat.get_keyboard().unwrap().modifier_state().logo
                        && !self.over_keyboard(location)
                    {
                        if let Some(hit) = &mut frame {
                            hit.part = Part::Caption;
                        } else if let Some((window, _)) = self.window_at(location) {
                            frame = Some(Hit {
                                window: window.clone(),
                                part: Part::Caption,
                            });
                        }
                    }
                    if let Some(hit) = frame {
                        if button == BTN_RIGHT
                            && matches!(hit.part, Part::Caption | Part::Menu)
                            && !locked
                        {
                            self.open_window_menu(hit.window, location.to_i32_round());
                        } else if button == BTN_LEFT
                            && self.input.buttons.is_empty()
                            && self.input.touches.is_empty()
                            && !pointer.is_grabbed()
                        {
                            self.prepare_frame(event.time_msec());
                            self.release_pointer(event.time_msec());
                            self.frame_press(hit, location, event.time_msec());
                        }
                        return;
                    }
                    if !self.input.buttons.insert(button) {
                        return;
                    }
                    pointer.motion(
                        self,
                        self.hit(location),
                        &MotionEvent {
                            location,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                    self.focus_at(location);
                } else if !self.input.buttons.remove(&button) {
                    return;
                } else if button == BTN_RIGHT
                    && let Some(click) = &mut self.input.menu_click
                {
                    if pointer.has_grab(click.serial) {
                        click.released = Some(Instant::now());
                    } else {
                        self.input.clear_menu_click();
                    }
                }
                pointer.button(
                    self,
                    &ButtonEvent {
                        button,
                        state: event.state(),
                        serial,
                        time: event.time_msec(),
                    },
                );
                if !locked
                    && event.state() == ButtonState::Pressed
                    && let Some(surface) = pointer.current_focus()
                {
                    self.activation_input(serial, &surface);
                }
                if !locked
                    && button == BTN_RIGHT
                    && event.state() == ButtonState::Pressed
                    && pointer.has_grab(serial)
                    && let Some((mut surface, _)) =
                        pointer.grab_start_data().and_then(|grab| grab.focus)
                {
                    while let Some(parent) = get_parent(&surface) {
                        surface = parent;
                    }
                    self.input.menu_click = Some(MenuClick {
                        surface,
                        serial,
                        released: None,
                    });
                }
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event }
                if self.menu.is_none() && !self.frame_input.active() =>
            {
                self.cancel_swipe();
                self.end_hold(event.time_msec(), true);
                let speed = self.desktop.settings.scroll_speed;
                #[cfg(feature = "tty")]
                let speed = self
                    .tablet
                    .scroll_speed(&event.device().id())
                    .unwrap_or(speed);
                let speed = f64::from(speed) / 100.0;
                let source = event.source();
                if self
                    .input
                    .scrolling
                    .iter()
                    .flatten()
                    .any(|active| *active != source)
                {
                    self.stop_scroll(event.time_msec());
                }
                let pointer = self.seat.get_pointer().unwrap();
                let location = pointer.current_location();
                pointer.motion(
                    self,
                    self.hit(location),
                    &MotionEvent {
                        location,
                        serial,
                        time: event.time_msec(),
                    },
                );
                let mut frame = AxisFrame::new(event.time_msec()).source(source);
                for (index, axis) in [Axis::Horizontal, Axis::Vertical].into_iter().enumerate() {
                    frame = frame.relative_direction(axis, event.relative_direction(axis));
                    if matches!(source, AxisSource::Finger | AxisSource::Continuous) {
                        match event.amount(axis) {
                            Some(0.0) => {
                                if self.input.scrolling[index].take().is_some() {
                                    frame = frame.stop(axis);
                                }
                            }
                            Some(amount) => {
                                self.input.scrolling[index] = Some(source);
                                frame = frame.value(axis, amount * speed);
                            }
                            None => {}
                        }
                    } else {
                        let ticks = event.amount_v120(axis).unwrap_or_default();
                        if ticks != 0.0 {
                            frame = frame.v120(axis, (ticks * speed).round() as i32);
                        }
                        let amount = event.amount(axis).unwrap_or(ticks / 120.0 * 15.0);
                        if amount != 0.0 {
                            frame = frame.value(axis, amount * speed);
                        }
                    }
                }
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            InputEvent::GesturePinchBegin { event }
                if !locked
                    && self.menu.is_none()
                    && !self.frame_input.active()
                    && self.input.touches.is_empty() =>
            {
                self.prepare_frame(event.time_msec());
                let pointer = self.seat.get_pointer().unwrap();
                let location = pointer.current_location();
                self.pointer_motion(location, event.time_msec());
                if self.desktop.settings.gestures.pinch_launcher
                    && matches!(event.fingers(), 3 | 4)
                    && self.swipe_axes::<B>(&event).is_some()
                {
                    self.input.pinch = Some(Pinch {
                        device: event.device().id(),
                        launcher_scale: Some(1.0),
                    });
                } else if pointer.current_focus().is_some() {
                    self.input.pinch = Some(Pinch {
                        device: event.device().id(),
                        launcher_scale: None,
                    });
                    pointer.gesture_pinch_begin(
                        self,
                        &pointer::GesturePinchBeginEvent {
                            serial: SERIAL_COUNTER.next_serial(),
                            time: event.time_msec(),
                            fingers: event.fingers(),
                        },
                    );
                }
            }
            InputEvent::GesturePinchUpdate { event } if !locked => {
                let Some(pinch) = self
                    .input
                    .pinch
                    .as_mut()
                    .filter(|p| p.device == event.device().id())
                else {
                    return;
                };
                if let Some(scale) = &mut pinch.launcher_scale {
                    *scale = event.scale();
                    return;
                }
                self.seat.get_pointer().unwrap().gesture_pinch_update(
                    self,
                    &pointer::GesturePinchUpdateEvent {
                        time: event.time_msec(),
                        delta: event.delta(),
                        scale: event.scale(),
                        rotation: event.rotation(),
                    },
                );
            }
            InputEvent::GesturePinchEnd { event }
                if self
                    .input
                    .pinch
                    .as_ref()
                    .is_some_and(|p| p.device == event.device().id()) =>
            {
                self.end_pinch(event.time_msec(), locked || event.cancelled())
            }
            InputEvent::GestureHoldBegin { event }
                if !locked
                    && self.menu.is_none()
                    && !self.frame_input.active()
                    && self.input.touches.is_empty() =>
            {
                self.prepare_frame(event.time_msec());
                if self
                    .swipe_axes::<B>(&event)
                    .is_some_and(|axes| axes != [SwipeAction::Application; 2])
                {
                    self.grab_slide(Duration::from_micros(event.time()));
                    self.input.holding_slide = true;
                } else {
                    let pointer = self.seat.get_pointer().unwrap();
                    if pointer.current_focus().is_some() {
                        self.input.holding = true;
                        pointer.gesture_hold_begin(
                            self,
                            &pointer::GestureHoldBeginEvent {
                                serial,
                                time: event.time_msec(),
                                fingers: event.fingers(),
                            },
                        );
                    }
                }
            }
            InputEvent::GestureHoldEnd { event } => {
                self.end_hold(event.time_msec(), locked || event.cancelled());
                if std::mem::take(&mut self.input.holding_slide) {
                    self.restore_slide();
                }
            }
            InputEvent::GestureSwipeBegin { event }
                if !locked
                    && self.menu.is_none()
                    && !self.frame_input.active()
                    && self.input.touches.is_empty() =>
            {
                let Some(axes) = self.swipe_axes::<B>(&event) else {
                    return;
                };
                self.prepare_frame(event.time_msec());
                let pointer = self.seat.get_pointer().unwrap();
                let focus = pointer.current_focus();
                let begin = pointer::GestureSwipeBeginEvent {
                    serial,
                    time: event.time_msec(),
                    fingers: event.fingers(),
                };
                let owner = if axes == [SwipeAction::Application; 2] {
                    if focus.is_none() {
                        return;
                    }
                    pointer.gesture_swipe_begin(self, &begin);
                    SwipeOwner::Application
                } else {
                    self.grab_slide(Duration::from_micros(event.time()));
                    SwipeOwner::Pending
                };
                self.input.swipe = Some(Swipe {
                    begin,
                    device: event.device().id(),
                    focus,
                    axes,
                    delta: Point::default(),
                    owner,
                });
            }
            InputEvent::GestureSwipeUpdate { event } if !locked => {
                let Some(mut swipe) = self
                    .input
                    .swipe
                    .take_if(|s| s.device == event.device().id())
                else {
                    return;
                };
                swipe.delta += event.delta();
                let mut movement = event.delta();
                if matches!(swipe.owner, SwipeOwner::Pending) {
                    swipe.owner = swipe.resolve(self.visible_strip());
                    if matches!(swipe.owner, SwipeOwner::Application) {
                        self.restore_slide();
                        let pointer = self.seat.get_pointer().unwrap();
                        if swipe.focus.is_none() || pointer.current_focus() != swipe.focus {
                            return;
                        }
                        pointer.gesture_swipe_begin(self, &swipe.begin);
                    }
                    movement = swipe.delta;
                }
                match swipe.owner {
                    SwipeOwner::Pending => {}
                    SwipeOwner::Application => {
                        self.seat.get_pointer().unwrap().gesture_swipe_update(
                            self,
                            &pointer::GestureSwipeUpdateEvent {
                                time: event.time_msec(),
                                delta: movement,
                            },
                        )
                    }
                    SwipeOwner::Slide(target, vertical) => self.drag_slide(
                        if vertical { movement.y } else { movement.x },
                        Duration::from_micros(event.time()),
                        vertical,
                        target,
                        usable.size,
                    ),
                }
                self.input.swipe = Some(swipe);
            }
            InputEvent::GestureSwipeEnd { event } => {
                let Some(swipe) = self
                    .input
                    .swipe
                    .take_if(|s| s.device == event.device().id())
                else {
                    return;
                };
                let cancelled = locked || event.cancelled();
                match swipe.owner {
                    SwipeOwner::Pending => self.restore_slide(),
                    SwipeOwner::Application => self.seat.get_pointer().unwrap().gesture_swipe_end(
                        self,
                        &pointer::GestureSwipeEndEvent {
                            serial,
                            time: event.time_msec(),
                            cancelled,
                        },
                    ),
                    SwipeOwner::Slide(target, vertical) => {
                        let (along, cross) = if vertical {
                            (swipe.delta.y, swipe.delta.x)
                        } else {
                            (swipe.delta.x, swipe.delta.y)
                        };
                        if cancelled || along.abs() <= cross.abs() * 1.5 {
                            self.restore_slide();
                        } else {
                            self.finish_slide(
                                target,
                                vertical,
                                Duration::from_micros(event.time()),
                            );
                        }
                    }
                }
            }
            InputEvent::TouchDown { event } => {
                self.input.switcher.take_if(|s| s.deadline.is_some());
                self.input.pointer_active = false;
                self.input.clear_menu_click();
                let location = position(&event);
                let slot = event.slot();
                if !locked && self.local_desk(location).is_none() {
                    return;
                }
                let Entry::Vacant(contact) = self.input.touches.entry(slot) else {
                    return;
                };
                contact.insert(None);
                let first = self.input.touches.len() == 1;
                self.input.edge_candidate = None;
                #[cfg(feature = "tty")]
                if first
                    && !locked
                    && self.desktop.settings.pen_only
                    && self.tablet.pen_near()
                    && !self
                        .hit(location)
                        .is_some_and(|(surface, _)| self.tablet.pen_canvas(&surface))
                {
                    self.input.sequence = TouchSequence::Failed;
                    return;
                }
                if !first && matches!(self.input.sequence, TouchSequence::Failed) {
                    return;
                }
                self.cancel_swipe();
                if self.menu.is_some() {
                    if first && !self.input.menu_left {
                        self.input.touch_location = location;
                        self.input.sequence = TouchSequence::Menu;
                        self.menu_button(location, true);
                    } else {
                        self.input.sequence = TouchSequence::Failed;
                        self.dismiss_window_menu();
                    }
                    return;
                }
                let frame = self.frame_hit(location);
                if first {
                    self.input.touch_location = location;
                    if self.frame_input.active()
                        || (frame.is_some()
                            && (!self.input.buttons.is_empty()
                                || self.seat.get_pointer().unwrap().is_grabbed()))
                    {
                        self.input.sequence = TouchSequence::Failed;
                        return;
                    }
                    let time = Duration::from_micros(event.time());
                    let local = location - usable.loc.to_f64();
                    let width = i32::from(self.desktop.settings.edge_width);
                    let app_edges = !self.desktop.settings.fullscreen_gestures
                        && self.windows_visible()
                        && self.wm.front_fullscreen()
                        && !self
                            .fullscreen_handle()
                            .is_some_and(|handle| handle.to_f64().contains(location));
                    let gestures = self.desktop.settings.gestures;
                    let edge = if locked
                        || !usable.to_f64().contains(location)
                        || self.over_keyboard(location)
                        || app_edges
                    {
                        None
                    } else if local.y >= f64::from(usable.size.h - width) {
                        self.prepare_frame(event.time_msec());
                        self.grab_slide(time);
                        Some(Edge::Bottom)
                    } else if local.y < f64::from(width) {
                        gestures.top.page().map(Edge::Top)
                    } else if local.x >= f64::from(usable.size.w - width)
                        && gestures.right.page().is_some()
                    {
                        gestures.right.page().map(Edge::Right)
                    } else if (self.desktop.page == Page::Home
                        || (self.desktop.page == Page::Desktop
                            && self.wm.space().elements().len() == 0))
                        && frame.is_none()
                        && Rectangle::from_size(self.wm.work_area())
                            .to_f64()
                            .contains(local)
                    {
                        gestures.home.page().map(Edge::Left)
                    } else {
                        None
                    };
                    self.input.sequence = match edge {
                        Some(edge) if frame.is_none() && !matches!(edge, Edge::Bottom) => {
                            self.input.edge_candidate = Some((edge, location, time));
                            TouchSequence::Content
                        }
                        Some(edge) => TouchSequence::Possible {
                            start: location,
                            frame: frame.filter(|_| !matches!(edge, Edge::Bottom)),
                            edge,
                            time,
                        },
                        None => {
                            if let Some(hit) = frame {
                                self.prepare_frame(event.time_msec());
                                self.frame_press(hit, location, event.time_msec());
                                TouchSequence::Frame
                            } else {
                                TouchSequence::Content
                            }
                        }
                    };
                    let pressed = match &self.input.sequence {
                        TouchSequence::Possible { frame, .. } => frame.as_ref(),
                        TouchSequence::Frame => self.frame_input.pressed(),
                        _ => None,
                    };
                    if pressed.is_some_and(|hit| hit.part == Part::Caption) {
                        self.input.frame_hold = Some((
                            Instant::now() + Duration::from_millis(480),
                            self.seat.get_keyboard().unwrap().current_focus(),
                        ));
                    }
                } else if frame.is_some() || !matches!(self.input.sequence, TouchSequence::Content)
                {
                    self.cancel_touches();
                }
                if matches!(self.input.sequence, TouchSequence::Content) {
                    let touch = self.seat.get_touch().unwrap();
                    if first {
                        self.focus_at(location);
                    }
                    let target = self.hit(location);
                    // Smithay routes every slot to the first surface until the grab ends.
                    if !first
                        && !touch
                            .grab_start_data()
                            .and_then(|grab| grab.focus)
                            .zip(target.as_ref())
                            .is_some_and(|((owner, _), (surface, _))| owner == *surface)
                    {
                        self.input.touches.remove(&slot);
                        return;
                    }
                    touch.down(
                        self,
                        target,
                        &touch::DownEvent {
                            slot,
                            location,
                            serial,
                            time: event.time_msec(),
                        },
                    );
                    if let Some((surface, _)) = touch.grab_start_data().and_then(|grab| grab.focus)
                    {
                        self.metrics.touch.forward(&surface);
                        self.input
                            .touches
                            .insert(slot, surface.client().map(|client| client.id()));
                        if !locked {
                            self.activation_input(serial, &surface);
                        }
                    }
                    touch.frame(self);
                }
            }
            InputEvent::TouchMotion { event } => {
                let slot = event.slot();
                let location = position(&event);
                if !self.input.touches.contains_key(&slot) {
                    return;
                }
                let now = Duration::from_micros(event.time());
                self.input.touch_location = location;
                if let TouchSequence::Content = self.input.sequence
                    && let Some((edge, start, time)) = self.input.edge_candidate
                {
                    let delta = location - start;
                    if delta.x.abs().max(delta.y.abs()) >= SWIPE_SLOP {
                        self.input.edge_candidate = None;
                        let (inward, cross) = edge.movement(delta);
                        if inward > cross * 1.5 {
                            self.cancel_client_touches(&self.seat.get_touch().unwrap());
                            self.input.sequence = TouchSequence::Possible {
                                start,
                                edge,
                                time,
                                frame: None,
                            };
                        }
                    }
                }
                if let TouchSequence::Possible {
                    start, edge, time, ..
                } = self.input.sequence
                {
                    let delta = location - start;
                    if !within_slop(delta) {
                        self.input.frame_hold = None;
                    }
                    if delta.x.abs().max(delta.y.abs()) < SWIPE_SLOP {
                        return;
                    }
                    let horizontal = delta.x.abs() > delta.y.abs();
                    if matches!(edge, Edge::Bottom) && horizontal {
                        self.input.sequence = TouchSequence::Dragging {
                            target: if self.desktop.settings.workspace_swipe {
                                Target::Workspace
                            } else {
                                Target::Recent
                            },
                            start,
                            delta: Point::default(),
                        };
                    } else {
                        let (inward, cross) = edge.movement(delta);
                        let valid = inward > cross;
                        if !valid && self.resume_edge_frame() {
                            self.frame_motion(location);
                            return;
                        }
                        if !valid {
                            self.cancel_touches();
                            return;
                        }
                        let mut axis = GestureAxis::default();
                        axis.begin(time);
                        self.input.sequence = TouchSequence::Swipe {
                            start,
                            edge,
                            axis,
                            delta: Point::default(),
                            anchor: location,
                            since: now,
                        };
                    }
                }
                match &mut self.input.sequence {
                    TouchSequence::Menu => {
                        if self.menu.is_some() {
                            self.menu_motion(location);
                        }
                    }
                    TouchSequence::Frame => self.frame_motion(location),
                    TouchSequence::Failed | TouchSequence::Possible { .. } => {}
                    TouchSequence::Dragging {
                        start,
                        delta,
                        target,
                    } => {
                        let target = *target;
                        let next = location - *start;
                        let dx = next.x - delta.x;
                        *delta = next;
                        self.drag_slide(dx, now, false, target, usable.size);
                    }
                    TouchSequence::Swipe {
                        edge,
                        start,
                        delta,
                        axis,
                        anchor,
                        since,
                    } => {
                        *delta = location - *start;
                        let (distance, _) = edge.movement(*delta);
                        let movement = distance - axis.position;
                        if movement != 0.0 {
                            axis.drag(movement, now);
                        }
                        if (location.x - anchor.x)
                            .abs()
                            .max((location.y - anchor.y).abs())
                            >= 8.0
                        {
                            *anchor = location;
                            *since = now;
                        }
                        if matches!(edge, Edge::Bottom) && movement != 0.0 {
                            self.drag_overview(-movement, now);
                        }
                    }
                    TouchSequence::Content => {
                        let touch = self.seat.get_touch().unwrap();
                        if self.metrics.enabled
                            && let Some((surface, _)) =
                                touch.grab_start_data().and_then(|grab| grab.focus)
                        {
                            self.metrics.touch.forward(&surface);
                        }
                        touch.motion(
                            self,
                            self.hit(location),
                            &touch::MotionEvent {
                                slot,
                                location,
                                time: event.time_msec(),
                            },
                        );
                        touch.frame(self);
                    }
                }
            }
            InputEvent::TouchUp { event } if self.input.touches.remove(&event.slot()).is_some() => {
                if self.input.touches.is_empty() {
                    self.metrics.touch.end_contact();
                }
                self.input.frame_hold = None;
                if matches!(
                    self.input.sequence,
                    TouchSequence::Possible { frame: Some(_), .. }
                ) && !self.resume_edge_frame()
                {
                    self.input.sequence = TouchSequence::Content;
                    return;
                }
                match self.input.sequence {
                    TouchSequence::Content => {
                        let touch = self.seat.get_touch().unwrap();
                        touch.up(
                            self,
                            &touch::UpEvent {
                                slot: event.slot(),
                                serial,
                                time: event.time_msec(),
                            },
                        );
                        touch.frame(self);
                    }
                    TouchSequence::Menu => {
                        self.input.sequence = TouchSequence::Content;
                        if self.menu.is_some() {
                            self.menu_button(self.input.touch_location, false);
                        }
                    }
                    TouchSequence::Frame => {
                        self.input.sequence = TouchSequence::Content;
                        self.frame_release(self.input.touch_location, event.time_msec());
                        self.frame_input.clear_hover();
                    }
                    TouchSequence::Failed => {}
                    TouchSequence::Swipe {
                        edge,
                        delta,
                        axis,
                        since,
                        ..
                    } => {
                        let now = Duration::from_micros(event.time());
                        if matches!(edge, Edge::Bottom) {
                            self.restore_slide();
                        }
                        let (_, cross) = edge.movement(delta);
                        if axis.position > cross && commits(axis.position, axis.velocity_at(now)) {
                            self.show_page(match edge {
                                Edge::Bottom
                                    if now.saturating_sub(since)
                                        >= Duration::from_millis(
                                            self.desktop.settings.overview_delay.into(),
                                        ) =>
                                {
                                    Page::Overview
                                }
                                Edge::Bottom => Page::Home,
                                Edge::Top(page) | Edge::Left(page) | Edge::Right(page) => page,
                            });
                        }
                    }
                    TouchSequence::Possible {
                        edge: Edge::Top(_) | Edge::Left(_) | Edge::Right(_),
                        ..
                    } => {}
                    TouchSequence::Possible {
                        edge: Edge::Bottom, ..
                    } => {
                        if self.desktop.shelf_hidden {
                            self.input.shelf.reveal_until =
                                Some(Instant::now() + Duration::from_secs(3));
                        }
                        self.restore_slide();
                    }
                    TouchSequence::Dragging { .. } => {
                        if let TouchSequence::Dragging { delta, target, .. } = self.input.sequence
                            && delta.x.abs() > delta.y.abs()
                        {
                            self.finish_slide(target, false, Duration::from_micros(event.time()));
                        } else {
                            self.restore_slide();
                        }
                    }
                }
            }
            InputEvent::TouchCancel { event }
                if self.menu.is_some() || self.input.touches.contains_key(&event.slot()) =>
            {
                self.dismiss_window_menu();
                self.cancel_touches();
                self.input.touches.remove(&event.slot());
            }
            InputEvent::DeviceRemoved { .. } => self.cancel_input(),
            _ => {}
        }
    }
}
