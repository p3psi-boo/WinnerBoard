use std::{
    cell::Cell,
    time::{Duration, Instant},
};

use smithay::{
    desktop::{Space, Window, WindowSurfaceType},
    output::Output,
    utils::{Logical, Point, Rectangle, Scale, Size},
};
use winnerboard_core::{Page, WindowId, WorkspaceId};
use winnerboard_motion::{Axis, Spring, Transition};

use crate::{
    State,
    input::commits,
    wm::{Placement, WindowManager},
};

type Rect = Rectangle<i32, Logical>;

#[derive(Default)]
pub(crate) struct Transitions {
    shelf: Vec<(WindowId, Rect)>,
    pub overview: Option<Vec<(WindowId, Rect)>>,
    pub overview_deadline: Option<Instant>,
    pub reveal: Cell<f64>,
    pub home: bool,
    launch: Option<(String, Rect, Instant)>,
}

impl Transitions {
    pub fn suspend(&mut self) {
        *self = Self {
            shelf: std::mem::take(&mut self.shelf),
            ..Self::default()
        };
    }

    pub fn launch(&mut self, app: String, rect: Rect) {
        self.launch = Some((app, rect, Instant::now()));
    }

    pub fn take_launch(&mut self, app: Option<&str>) -> Option<Rect> {
        self.launch
            .take_if(|(id, _, _)| Some(id.as_str()) == app)
            .filter(|(_, _, start)| start.elapsed() <= Duration::from_secs(5))
            .map(|(_, rect, _)| rect)
    }

    pub fn shelf(&self, id: WindowId) -> Option<Rect> {
        self.shelf
            .iter()
            .find(|(window, _)| *window == id)
            .map(|entry| entry.1)
    }

    pub(crate) fn shelf_at(&self, point: Point<f64, Logical>) -> Option<WindowId> {
        self.shelf
            .iter()
            .find(|(_, rect)| rect.to_f64().contains(point))
            .map(|(id, _)| *id)
    }

    pub fn overview(&self, id: WindowId) -> Option<Rect> {
        self.overview
            .as_ref()?
            .iter()
            .find(|(window, _)| *window == id)
            .map(|entry| entry.1)
    }
}

impl State {
    pub(crate) fn transition_to_overview(&self) -> bool {
        self.desktop.page == Page::Overview
            && self.panel_clip.is_none()
            && self.desktop.previews
            && !self.reduce_motion()
            && (self.shared_overview() || self.transitions.overview_deadline.is_some())
    }

    fn shared_overview(&self) -> bool {
        self.transitions
            .overview
            .as_ref()
            .is_some_and(|rects| !rects.is_empty())
    }

    pub(crate) fn grab_slide(&mut self, time: Duration) {
        if self.transition_to_overview() && self.shared_overview() && !self.home {
            self.wm.slide.reveal = true;
            self.wm.slide.vertical = true;
            self.wm.slide.presented =
                self.transitions.reveal.get() * f64::from(self.wm.work_area().h);
        }
        self.wm.slide.grab(time);
    }

    pub(crate) fn motion_rect(&self, [x, y, w, h]: [i32; 4]) -> Option<Rect> {
        let size = self.usable_area().size;
        ((1..=size.w).contains(&w)
            && (1..=size.h).contains(&h)
            && (0..=size.w - w).contains(&x)
            && (0..=size.h - h).contains(&y))
        .then(|| Rectangle::new((x, y).into(), (w, h).into()))
    }

    pub(crate) fn motion_targets(&mut self, page: Page, rects: Vec<(WindowId, [i32; 4])>) {
        let overview = page == Page::Overview;
        if (overview && (self.desktop.page != page || !self.desktop.previews || rects.len() > 12))
            || (!overview && (page != Page::Desktop || rects.len() > 96))
        {
            return;
        }
        let targets = rects
            .into_iter()
            .filter_map(|(id, rect)| Some((id, self.motion_rect(rect)?)))
            .collect();
        if overview {
            self.transitions.overview = Some(targets);
            self.transitions.overview_deadline = None;
            self.redraw = true;
        } else {
            self.transitions.shelf = targets;
        }
    }

    pub(crate) fn change_scene(&mut self, page: Page) {
        if page == Page::Desktop
            && (self.desktop.page == Page::Home || self.transition_to_overview())
            && !self.reduce_motion()
            && self.wm.slide.overview_reveal().is_none()
        {
            for window in self.wm.space().elements() {
                let placement = window.user_data().get::<Placement>().unwrap();
                if self.desktop.page == Page::Home {
                    placement
                        .entry
                        .set(Some(Entry::Open(self.transitions.shelf(placement.id))));
                } else if let Some(rect) = self.transitions.overview(placement.id) {
                    placement.entry.set(Some(Entry::Preview(rect)));
                }
            }
        }
        // On return the previous Shell buffer still contains the thumbnail.
        if self.desktop.page != Page::Overview || page != Page::Desktop {
            self.transitions.overview = None;
        }
        self.transitions.reveal.set(0.0);
        self.transitions.home =
            page == Page::Home && self.windows_visible() && !self.reduce_motion();
        self.transitions.overview_deadline = (page == Page::Overview
            && self.windows_visible()
            && self.wm.space().elements().len() != 0
            && self.desktop.previews
            && !self.reduce_motion())
        .then(|| Instant::now() + Duration::from_millis(150));
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Entry {
    Open(Option<Rect>),
    Preview(Rect),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pose {
    pub rect: Rect,
    pub alpha: f32,
    pub decoration: f32,
}

impl Pose {
    pub fn normal(rect: Rect) -> Self {
        Self {
            rect,
            alpha: 1.0,
            decoration: 1.0,
        }
    }

    pub fn anchor(rect: Rect, anchor: Option<Rect>) -> Self {
        let target = anchor.unwrap_or(rect);
        let scale = anchor.map_or(0.88, |_| {
            (f64::from(target.size.w) / f64::from(rect.size.w.max(1)))
                .min(f64::from(target.size.h) / f64::from(rect.size.h.max(1)))
        });
        let size = rect.size.to_f64().upscale(scale).to_i32_round();
        let center = target.loc + (target.size - size).to_point().downscale(2);
        Self {
            rect: Rectangle::new(center, size),
            alpha: 0.0,
            decoration: 0.0,
        }
    }

    pub fn preview(window: &Window, target: Rect) -> Self {
        // Match the letterboxed window bbox used by copy_preview, including client shadows.
        let bounds = window.bbox();
        let geometry = window.geometry();
        let scale = (f64::from(target.size.w) / f64::from(bounds.size.w.max(1)))
            .min(f64::from(target.size.h) / f64::from(bounds.size.h.max(1)));
        let content = Self::anchor(bounds, Some(target)).rect;
        let loc = content.loc
            + (geometry.loc - bounds.loc)
                .to_f64()
                .upscale(scale)
                .to_i32_round();
        Self {
            decoration: 0.0,
            ..Self::normal(Rectangle::new(
                loc,
                geometry.size.to_f64().upscale(scale).to_i32_round(),
            ))
        }
    }

    fn values(self) -> [f64; 6] {
        [
            self.rect.loc.x.into(),
            self.rect.loc.y.into(),
            self.rect.size.w.into(),
            self.rect.size.h.into(),
            f64::from(self.alpha) * 1000.0,
            f64::from(self.decoration) * 1000.0,
        ]
    }

    pub fn between(self, other: Self, progress: f64) -> Self {
        let a = self.values();
        let b = other.values();
        Self::from_values(std::array::from_fn(|i| a[i] + progress * (b[i] - a[i])))
    }

    fn from_values([x, y, w, h, alpha, decoration]: [f64; 6]) -> Self {
        Self {
            rect: Rectangle::new(
                (x.round() as i32, y.round() as i32).into(),
                ((w.round() as i32).max(1), (h.round() as i32).max(1)).into(),
            ),
            alpha: (alpha / 1000.0).clamp(0.0, 1.0) as f32,
            decoration: (decoration / 1000.0).clamp(0.0, 1.0) as f32,
        }
    }
}

pub(crate) struct Flight {
    path: Transition<6>,
}

impl Flight {
    pub fn new(from: Pose) -> Self {
        Self {
            path: Transition::new(from.values()),
        }
    }

    pub fn sample(&mut self, target: Pose, now: Instant, spring: Spring) -> Pose {
        self.path.retarget(target.values(), now);
        self.path.advance(now, spring);
        Pose::from_values(self.path.values())
    }

    pub fn hold(&mut self) -> Pose {
        let values = self.path.values();
        self.path = Transition::new(values);
        Pose::from_values(values)
    }

    pub fn moving(&self) -> bool {
        self.path.is_animating()
    }
}

pub(crate) fn scale(from: Rect, to: Rect) -> Scale<f64> {
    (
        f64::from(to.size.w) / f64::from(from.size.w.max(1)),
        f64::from(to.size.h) / f64::from(from.size.h.max(1)),
    )
        .into()
}

pub(crate) fn inverse(
    window: &Window,
    area: Rect,
    point: Point<f64, Logical>,
) -> Point<f64, Logical> {
    let Some(visible) = window.user_data().get::<Placement>().unwrap().visible.get() else {
        return point;
    };
    area.loc.to_f64() + (point - visible.loc.to_f64()).downscale(scale(area, visible))
}

pub(crate) fn window_under(
    space: &Space<Window>,
    point: Point<f64, Logical>,
) -> Option<(&Window, Point<f64, Logical>)> {
    for window in space.elements().rev() {
        let area = space.element_geometry(window)?;
        let local = inverse(window, area, point) - (area.loc - window.geometry().loc).to_f64();
        if window.bbox_with_popups().to_f64().contains(local)
            && window
                .surface_under(local, WindowSurfaceType::ALL)
                .is_some()
        {
            return Some((window, point - local));
        }
    }
    None
}

#[derive(Default)]
pub(crate) struct Moving(pub std::cell::Cell<bool>);

pub(crate) fn moving(output: &Output) -> bool {
    output
        .user_data()
        .get::<Moving>()
        .is_some_and(|m| m.0.get())
}

struct Pages {
    desks: Vec<WorkspaceId>,
    active: usize,
    span: i32,
    shortcut: bool,
}

#[derive(Default)]
pub struct Slide {
    axis: Axis,
    presented: f64,
    vertical: bool,
    pages: Option<Pages>,
    reveal: bool,
    last_frame: Option<Instant>,
}

impl Slide {
    pub fn switch(
        &mut self,
        from: WorkspaceId,
        to: WorkspaceId,
        forward: bool,
        vertical: bool,
        size: Size<i32, Logical>,
    ) -> Self {
        let span = if vertical { size.h } else { size.w };
        let mut slide = Self {
            vertical,
            ..Self::default()
        };
        let mut pages = match self.pages.take() {
            Some(pages) if self.vertical == vertical && pages.span == span => {
                slide.axis = self.axis;
                pages
            }
            _ => Pages {
                desks: vec![from],
                active: 0,
                span,
                shortcut: true,
            },
        };
        let next = if let Some(index) = pages.desks.iter().position(|id| *id == to) {
            index
        } else if forward {
            pages.desks.push(to);
            pages.desks.len() - 1
        } else {
            pages.desks.insert(0, to);
            pages.active += 1;
            0
        };
        slide.axis.position += (next as f64 - pages.active as f64) * f64::from(span);
        slide.presented = slide.axis.position;
        pages.active = next;
        pages.shortcut = true;
        slide.pages = Some(pages);
        slide.settle();
        slide
    }

    fn grab(&mut self, time: Duration) {
        self.axis.position = self.presented;
        self.axis.begin(time);
        self.last_frame = None;
    }

    fn orient(&mut self, vertical: bool, reveal: bool) {
        if self.vertical != vertical || self.reveal != reveal {
            self.vertical = vertical;
            self.reveal = reveal;
            self.axis.position = 0.0;
        }
        self.last_frame = Some(Instant::now());
    }

    pub fn drag(&mut self, delta: f64, time: Duration, vertical: bool) {
        self.pages = None;
        self.orient(vertical, false);
        self.axis.drag(delta, time);
    }

    pub fn drag_bounded(&mut self, delta: f64, time: Duration, vertical: bool, min: f64, max: f64) {
        self.pages = None;
        self.orient(vertical, false);
        self.axis.drag_bounded(delta, time, min, max, 96.0);
    }

    pub fn destination(&self, first: usize, last: usize, step: f64, now: Duration) -> usize {
        let distance = self.position();
        let velocity = self.velocity_at(now);
        let forward = velocity * distance.signum();
        // Project a short coast, without carrying a reversal into another page.
        let mut steps = ((distance + (velocity / 6.0).clamp(-step, step)) / step).round();
        if commits(distance.abs(), forward) {
            if steps == 0.0 {
                steps = distance.signum();
            }
        } else if distance.abs() < step * 0.5 {
            return first;
        }
        (first as f64 - steps).clamp(0.0, last as f64) as usize
    }

    pub fn position(&self) -> f64 {
        self.axis.position
    }

    pub fn velocity_at(&self, time: Duration) -> f64 {
        self.axis.velocity_at(time)
    }

    pub fn restore(&mut self) {
        self.axis.hold();
        self.settle();
    }

    fn settle(&mut self) {
        self.axis.snap(0.0);
        self.last_frame = Some(Instant::now());
    }

    pub fn release(&mut self, time: Duration, offset: f64, span: f64) {
        self.axis.release_at(time, span * 4.0);
        self.axis.position = offset;
        self.settle();
    }

    pub fn is_animating(&self) -> bool {
        self.axis.is_animating()
    }

    fn offset(&self, distance: i32) -> Point<i32, Logical> {
        if self.vertical {
            (0, distance).into()
        } else {
            (distance, 0).into()
        }
    }

    pub fn offset_presented(&self) -> Point<i32, Logical> {
        if self.reveal {
            Point::default()
        } else {
            self.offset(self.presented.round() as i32)
        }
    }

    pub fn overview_reveal(&self) -> Option<i32> {
        self.reveal.then_some(self.presented.round() as i32)
    }

    pub fn paging(&self) -> bool {
        self.pages.is_some()
    }

    pub fn moving_space(&self) -> bool {
        self.paging() || self.presented != 0.0 || self.is_animating()
    }

    pub fn previews(&self) -> impl Iterator<Item = (WorkspaceId, Point<i32, Logical>)> {
        self.pages.iter().flat_map(move |pages| {
            pages
                .desks
                .iter()
                .enumerate()
                .filter_map(move |(index, &id)| {
                    let offset = self.presented.round() as i32
                        + (index as i32 - pages.active as i32) * pages.span;
                    (index != pages.active && offset.abs() < pages.span)
                        .then(|| (id, self.offset(offset)))
                })
        })
    }
}

impl State {
    pub(crate) fn drag_desk(
        &mut self,
        delta: f64,
        time: Duration,
        vertical: bool,
        size: Size<i32, Logical>,
    ) {
        let span = if vertical { size.h } else { size.w };
        if self.wm.slide.vertical != vertical
            || self
                .wm
                .slide
                .pages
                .as_ref()
                .is_none_or(|p| p.span != span || p.shortcut)
        {
            let mut desks: Vec<_> = self
                .wm
                .desks
                .iter()
                .map(|d| d.0)
                .filter(|id| !self.extra.has_desk(*id))
                .collect();
            let mut active = desks
                .iter()
                .position(|id| *id == self.wm.active_id())
                .unwrap();
            let grid = usize::from(self.desktop.settings.grid);
            if grid > 1 {
                if vertical {
                    desks = desks
                        .into_iter()
                        .skip(active % grid)
                        .step_by(grid)
                        .collect();
                    active /= grid;
                } else {
                    desks = desks.chunks(grid).nth(active / grid).unwrap().to_vec();
                    active %= grid;
                }
            }
            self.wm.slide.pages = Some(Pages {
                desks,
                active,
                span,
                shortcut: false,
            });
        }
        let slide = &mut self.wm.slide;
        slide.orient(vertical, false);
        let pages = slide.pages.as_ref().unwrap();
        let span = f64::from(span);
        slide.axis.drag_bounded(
            delta,
            time,
            -((pages.desks.len() - 1 - pages.active) as f64) * span,
            pages.active as f64 * span,
            span * 0.22,
        );
        self.redraw = true;
    }

    pub(crate) fn finish_desk(&mut self, now: Duration, vertical: bool) {
        let slide = &self.wm.slide;
        let Some(pages) = &slide.pages else {
            self.restore_slide();
            return;
        };
        let next = slide.destination(
            pages.active,
            pages.desks.len() - 1,
            f64::from(pages.span),
            now,
        );
        let id = pages.desks[next];
        if self.extra.has_desk(id) || self.wm.desk_space(id).is_none() {
            self.restore_slide();
            return;
        }
        let offset = slide.position() + (next as f64 - pages.active as f64) * f64::from(pages.span);
        let span = f64::from(pages.span);
        let axis = slide.axis;
        let mut pages = self.wm.slide.pages.take().unwrap();
        if next != pages.active {
            self.activate_workspace(id);
        }
        if !self.reduce_motion() && self.wm.active_id() == id {
            pages.active = next;
            self.wm.slide.vertical = vertical;
            self.wm.slide.axis = axis;
            self.wm.slide.release(now, offset, span);
            self.wm.slide.pages = Some(pages);
        } else {
            self.wm.reset_slide();
        }
        self.redraw = true;
    }

    pub(crate) fn drag_overview(&mut self, delta: f64, time: Duration) {
        let height = f64::from(self.wm.work_area().h);
        let reveal = self.desktop.page == Page::Overview && !self.home;
        let slide = &mut self.wm.slide;
        slide.pages = None;
        slide.orient(true, reveal);
        let start = if reveal { 0.0 } else { -height };
        slide
            .axis
            .drag_bounded(delta, time, start, start + height, height * 0.15);
        self.redraw = true;
    }

    pub(crate) fn finish_overview(&mut self, now: Duration) {
        let distance = self.wm.slide.position();
        let axis = self.wm.slide.axis;
        let height = f64::from(self.wm.work_area().h);
        if commits(
            distance.abs(),
            self.wm.slide.velocity_at(now) * distance.signum(),
        ) {
            if distance < 0.0 && self.desktop.page != Page::Overview {
                self.show_page(Page::Overview);
                return;
            } else if distance > 0.0 && self.desktop.page == Page::Overview {
                let shared = self.shared_overview() && self.transition_to_overview();
                self.dismiss_page();
                self.wm.reset_slide();
                if !shared && !self.reduce_motion() && self.windows_visible() {
                    self.wm.slide.axis = axis;
                    self.wm.slide.vertical = true;
                    self.wm.slide.release(now, distance - height, height);
                }
                return;
            }
        }
        if self.reduce_motion() {
            self.wm.reset_slide();
        } else {
            self.wm.slide.release(now, distance, height);
        }
        self.redraw = true;
    }
}

impl WindowManager {
    pub fn reset_slide(&mut self) {
        if self.slide.presented != 0.0 {
            self.apply_offset(Point::default());
        }
        self.slide = Slide::default();
    }

    pub fn advance(&mut self, now: Instant, spring: Option<Spring>) {
        let Some(last) = self.slide.last_frame else {
            return;
        };
        self.slide
            .axis
            .advance(now.saturating_duration_since(last), spring);
        self.slide.last_frame = self.slide.is_animating().then_some(now);
        self.slide.presented = self.slide.axis.position;
        self.apply_offset(self.slide.offset_presented());
        if self.slide.last_frame.is_none() && self.slide.presented == 0.0 {
            self.slide.pages = None;
            self.slide.reveal = false;
        }
    }

    fn apply_offset(&mut self, offset: Point<i32, Logical>) {
        let windows: Vec<_> = self.space().elements().cloned().collect();
        for window in windows {
            let location = self.origin(&window) + offset;
            self.space_mut().map_element(window, location, false);
        }
    }
}
