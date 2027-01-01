use smithay::{
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge,
    utils::{IsAlive, Logical, Point, Rectangle},
};
use winnerboard_core::WindowId;

use crate::{
    State,
    frame::{HEIGHT, Hit, Part},
    wm::{DragStart, Placement},
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Snap {
    Left,
    Right,
    Top,
}

#[derive(Default)]
pub(crate) struct Interaction {
    hover: Option<Hit>,
    press: Option<Press>,
    click: Option<(WindowId, Point<f64, Logical>, u32)>,
}

struct Press {
    hit: Hit,
    before: DragStart,
    start: Point<f64, Logical>,
    original: Rectangle<i32, Logical>,
    current: Rectangle<i32, Logical>,
    click_time: Option<u32>,
    dragging: bool,
    snap: Option<Snap>,
}

impl Interaction {
    pub(crate) fn snap(&self) -> Option<Snap> {
        self.press.as_ref()?.snap
    }

    pub(crate) fn active(&self) -> bool {
        self.press.is_some()
    }

    pub(crate) fn hovered(&self) -> Option<&Hit> {
        self.hover.as_ref()
    }

    pub(crate) fn clear_hover(&mut self) {
        self.hover = None;
    }

    pub(crate) fn pressed(&self) -> Option<&Hit> {
        self.press.as_ref().map(|press| &press.hit)
    }

    pub(crate) fn holding(&self, window: &smithay::desktop::Window) -> bool {
        self.press
            .as_ref()
            .is_some_and(|press| !press.dragging && press.hit.window == *window)
    }
}

pub(crate) fn within_slop(delta: Point<f64, Logical>) -> bool {
    delta.x.hypot(delta.y) < 5.0
}

impl State {
    pub(crate) fn frame_press(&mut self, hit: Hit, point: Point<f64, Logical>, time: u32) {
        self.begin_frame_press(hit, point, Some(time));
    }

    pub(crate) fn client_frame_press(&mut self, hit: Hit, point: Point<f64, Logical>) {
        self.begin_frame_press(hit, point, None);
    }

    fn begin_frame_press(&mut self, hit: Hit, point: Point<f64, Logical>, time: Option<u32>) {
        if self.frame_input.active()
            || self.lock.active()
            || !self.windows_visible()
            || !hit.window.alive()
            || self.window_desk(&hit.window).is_none()
        {
            return;
        }
        self.focus(Some(hit.window.clone()));
        let Some(mut original) = self
            .window_desk(&hit.window)
            .and_then(|desk| desk.space.element_geometry(&hit.window))
        else {
            return;
        };
        if let Some(visible) = hit
            .window
            .user_data()
            .get::<Placement>()
            .unwrap()
            .visible
            .get()
        {
            original = visible;
        }
        if time.is_none() || hit.part != Part::Caption {
            self.frame_input.click = None;
        }
        self.frame_input.hover = time.map(|_| hit.clone());
        self.frame_input.press = Some(Press {
            before: self.wm.drag_start(&hit.window),
            hit,
            start: point,
            original,
            current: original,
            click_time: time,
            dragging: false,
            snap: None,
        });
        self.redraw = true;
    }

    pub(crate) fn refresh_frame_hover(&mut self) {
        if self
            .frame_input
            .pressed()
            .is_some_and(|hit| hit.part == Part::Divider && self.wm.divider(&hit.window).is_none())
        {
            self.cancel_frame();
        }
        if self.input.pointer_active && !self.frame_input.active() && self.menu.is_none() {
            self.frame_motion(self.seat.get_pointer().unwrap().current_location());
        }
    }

    pub(crate) fn frame_motion(&mut self, point: Point<f64, Logical>) {
        if self.menu.is_some() || self.lock.active() || !self.windows_visible() {
            self.cancel_frame();
            return;
        }
        let desk = self.frame_input.pressed().and_then(|hit| {
            let desk = self.window_desk(&hit.window)?;
            (hit.window.alive()
                && self.focused_window_id()
                    == Some(hit.window.user_data().get::<Placement>().unwrap().id)
                && desk.space.elements().next_back() == Some(&hit.window)
                && (hit.part != Part::Divider || self.wm.divider(&hit.window).is_some()))
            .then_some((desk.origin, desk.area))
        });
        if self.frame_input.active() && desk.is_none() {
            self.cancel_frame();
            return;
        }
        if let (Some(press), Some((origin, _))) = (&self.frame_input.press, desk)
            && press.hit.part == Part::Caption
            && !press.dragging
            && !within_slop(point - press.start)
        {
            self.input.frame_hold = None;
            let window = press.hit.window.clone();
            let fraction = (press.start.x - f64::from(origin.x + press.original.loc.x))
                / f64::from(press.original.size.w.max(1));
            let restored = if self.restore_drag(&window, point - origin.to_f64(), fraction) {
                let Some(rect) = self
                    .window_desk(&window)
                    .and_then(|desk| desk.space.element_geometry(&window))
                else {
                    self.cancel_frame();
                    return;
                };
                Some(rect)
            } else {
                None
            };
            let Some(press) = &mut self.frame_input.press else {
                return;
            };
            if let Some(rect) = restored {
                press.start = point;
                press.original = rect;
                press.current = rect;
            }
            press.dragging = true;
            press.click_time = None;
            self.frame_input.click = None;
        }
        if let (Some(press), Some((origin, area))) = (&mut self.frame_input.press, desk) {
            let delta = point - press.start;
            let offset = delta.to_i32_round();
            let mut rect = press.original;
            match press.hit.part {
                Part::Caption if press.dragging => {
                    let window = &press.hit.window;
                    let point = point - origin.to_f64();
                    const EDGE: f64 = 12.0;
                    let snap = if !self.wm.can_float(window) {
                        None
                    } else if point.y < EDGE && self.wm.can_maximize(window) {
                        Some(Snap::Top)
                    } else if point.x < EDGE && self.wm.can_snap(window, false) {
                        Some(Snap::Left)
                    } else if point.x >= f64::from(area.w) - EDGE && self.wm.can_snap(window, true)
                    {
                        Some(Snap::Right)
                    } else {
                        None
                    };
                    self.redraw |= press.snap != snap;
                    press.snap = snap;
                    rect.loc += offset;
                    if rect != press.current {
                        self.redraw |= self.wm.move_floating(&press.hit.window, rect.loc);
                    }
                }
                Part::Divider => {
                    rect.loc.x += offset.x;
                    if rect != press.current && self.wm.resize_group(&press.before, offset.x, false)
                    {
                        press.dragging = true;
                        self.redraw = true;
                    }
                }
                Part::Resize(edge) => {
                    use ResizeEdge::*;
                    match edge {
                        Left | TopLeft | BottomLeft => {
                            rect.loc.x += offset.x;
                            rect.size.w -= offset.x;
                        }
                        Right | TopRight | BottomRight => rect.size.w += offset.x,
                        _ => {}
                    }
                    match edge {
                        Top | TopLeft | TopRight => {
                            rect.loc.y += offset.y;
                            rect.size.h -= offset.y;
                        }
                        Bottom | BottomLeft | BottomRight => rect.size.h += offset.y,
                        _ => {}
                    }
                    if rect != press.current
                        && self
                            .wm
                            .resize_floating(&press.hit.window, rect, edge, false)
                    {
                        press.dragging = true;
                        self.redraw = true;
                    }
                }
                _ => {}
            }
            press.current = rect;
        }
        let hover = self.frame_hit(point);
        if hover != self.frame_input.hover {
            self.frame_input.hover = hover;
            self.redraw = true;
        }
    }

    fn take_frame_press(&mut self) -> Option<Press> {
        self.input.frame_hold = None;
        let press = self.frame_input.press.take()?;
        #[cfg(feature = "tty")]
        self.tablet.clear_frame_grab();
        self.redraw = true;
        Some(press)
    }

    fn finish_frame_press(&mut self) -> Option<Press> {
        let press = self.take_frame_press()?;
        if press.dragging && press.hit.window.alive() {
            match press.hit.part {
                Part::Resize(edge) => {
                    self.wm
                        .resize_floating(&press.hit.window, press.current, edge, true);
                }
                Part::Divider => {
                    self.wm.resize_group(
                        &press.before,
                        press.current.loc.x - press.original.loc.x,
                        true,
                    );
                }
                _ => {}
            }
        }
        Some(press)
    }

    pub(crate) fn frame_release(&mut self, point: Point<f64, Logical>, time: u32) {
        self.frame_motion(point);
        let Some(press) = self.finish_frame_press() else {
            return;
        };
        let previous = self.frame_input.click.take();
        let id = press.hit.window.user_data().get::<Placement>().unwrap().id;
        if let Some(snap) = press.snap {
            match snap {
                Snap::Top => self.toggle_maximize(id),
                Snap::Left | Snap::Right => self.snap_window(id, snap == Snap::Right),
            }
            return;
        }
        if self.frame_input.hovered() != Some(&press.hit) {
            return;
        }
        match press.hit.part {
            Part::Menu => {
                let Some(desk) = self.window_desk(&press.hit.window) else {
                    return;
                };
                self.open_window_menu(
                    press.hit.window,
                    desk.origin + press.original.loc + Point::from((HEIGHT / 2, 0)),
                );
                return;
            }
            Part::Minimize => self.shelf_window(id),
            Part::Maximize => self.toggle_maximize(id),
            Part::Close => self.close_window(id),
            Part::Caption => {
                let Some(start) = press.click_time else {
                    return;
                };
                if time.wrapping_sub(start) > 400 {
                    return;
                }
                if previous.is_some_and(|(window, at, last)| {
                    window == id && start.wrapping_sub(last) <= 400 && within_slop(press.start - at)
                }) {
                    self.toggle_maximize(id);
                } else {
                    self.frame_input.click = Some((id, point, time));
                }
            }
            Part::Resize(_) | Part::Divider => {}
        }
        self.frame_input.hover = self.frame_hit(point);
    }

    pub(crate) fn cancel_frame(&mut self) {
        self.finish_frame_press();
        self.clear_frame_feedback();
        if self.lock.active() {
            self.cancel_snap_suggestion();
        }
    }

    pub(crate) fn undo_frame(&mut self) {
        if let Some(press) = self.take_frame_press()
            && press.dragging
            && press.hit.window.alive()
        {
            if press.hit.part == Part::Divider {
                self.wm.resize_group(&press.before, 0, true);
            } else {
                self.wm.undo_drag(press.hit.window, press.before);
            }
        }
        self.clear_frame_feedback();
    }

    fn clear_frame_feedback(&mut self) {
        self.redraw |= self.frame_input.hover.take().is_some();
        self.frame_input.click = None;
    }
}
