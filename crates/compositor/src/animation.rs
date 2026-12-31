use std::time::{Duration, Instant};

use smithay::utils::{Logical, Point, Size};
use winnerboard_core::{Page, WorkspaceId};
use winnerboard_motion::Axis;

use crate::{State, input::commits, wm::WindowManager};

struct Pages {
    desks: Vec<WorkspaceId>,
    active: usize,
    span: i32,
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
    pub fn start(&mut self, offset: f64, vertical: bool) {
        self.pages = None;
        self.reveal = false;
        self.vertical = vertical;
        self.axis.position = offset;
        self.restore();
    }

    pub fn grab(&mut self, time: Duration) {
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
        self.axis.snap(0.0);
        self.last_frame = Some(Instant::now());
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
            || self.wm.slide.pages.as_ref().is_none_or(|p| p.span != span)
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
        if next == pages.active || self.extra.has_desk(id) || self.wm.desk_space(id).is_none() {
            self.restore_slide();
            return;
        }
        let offset = slide.position() + (next as f64 - pages.active as f64) * f64::from(pages.span);
        let mut pages = self.wm.slide.pages.take().unwrap();
        self.activate_workspace(id);
        if !self.reduce_motion() && self.wm.active_id() == id {
            pages.active = next;
            self.wm.slide.start(offset, vertical);
            self.wm.slide.pages = Some(pages);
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
        if commits(
            distance.abs(),
            self.wm.slide.velocity_at(now) * distance.signum(),
        ) {
            if distance < 0.0 && self.desktop.page != Page::Overview {
                self.show_page(Page::Overview);
                self.wm.reset_slide();
            } else if distance > 0.0 && self.desktop.page == Page::Overview {
                self.dismiss_page();
                self.wm.reset_slide();
                if !self.reduce_motion() && self.windows_visible() {
                    self.wm
                        .slide
                        .start(distance - f64::from(self.wm.work_area().h), true);
                }
            }
        }
        self.restore_slide();
    }
}

impl WindowManager {
    pub fn reset_slide(&mut self) {
        if self.slide.presented != 0.0 {
            self.apply_offset(Point::default());
        }
        self.slide = Slide::default();
    }

    pub fn advance(&mut self, now: Instant, spring_percent: Option<u8>) {
        let Some(last) = self.slide.last_frame else {
            return;
        };
        self.slide
            .axis
            .advance(now.saturating_duration_since(last), spring_percent);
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
