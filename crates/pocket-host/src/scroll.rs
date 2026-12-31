use std::time::{Duration, Instant};

use winnerboard_motion::Axis;

#[derive(Default)]
pub struct Scroll {
    left: f64,
    width: f64,
    top: f64,
    height: f64,
    max: f64,
    axis: Axis,
    drag: Option<Drag>,
    finger_start: Option<u32>,
    frame: Option<Instant>,
}

struct Drag {
    id: i32,
    start: u32,
    x: f64,
    y: f64,
    captured: bool,
}

impl Scroll {
    pub fn configure(
        &mut self,
        top: f64,
        height: f64,
        max: f64,
        target: f64,
        left: f64,
        width: f64,
    ) {
        if ![
            top,
            height,
            max,
            target,
            left,
            width,
            left + width,
            top + height,
        ]
        .into_iter()
        .all(f64::is_finite)
            || width <= 0.0
            || height <= 0.0
            || max < 0.0
        {
            *self = Self::default();
            return;
        }
        self.left = left;
        self.width = width;
        self.top = top;
        self.height = height;
        self.max = max;
        if target >= 0.0 || max == 0.0 {
            self.axis.position = target;
            self.stop();
        } else if self.drag.is_none() && self.finger_start.is_none() && self.axis.position > max {
            self.axis.snap(max);
            if self.axis.is_animating() {
                self.frame.get_or_insert_with(Instant::now);
            }
        }
    }

    pub fn stop(&mut self) {
        self.drag = None;
        self.finger_start = None;
        self.frame = None;
        self.axis.hold();
        self.axis.position = self.axis.position.clamp(0.0, self.max);
    }

    fn contains(&self, x: f64, y: f64) -> bool {
        self.max > 0.0
            && (self.left..self.left + self.width).contains(&x)
            && (self.top..self.top + self.height).contains(&y)
    }

    pub fn wheel(&mut self, x: f64, y: f64, delta: f64) -> bool {
        if !delta.is_finite() || delta == 0.0 || !self.contains(x, y) {
            return false;
        }
        self.stop();
        self.axis.position = (self.axis.position + delta).clamp(0.0, self.max);
        true
    }

    pub fn finger(
        &mut self,
        [x, y]: [f64; 2],
        time: u32,
        delta: f64,
        stop: bool,
        reduce_motion: bool,
    ) -> bool {
        let start = match self.finger_start {
            Some(start) => start,
            None if delta != 0.0 && self.contains(x, y) => {
                self.frame = None;
                self.axis.begin(Duration::ZERO);
                self.finger_start = Some(time);
                time
            }
            None => return false,
        };
        let elapsed = Duration::from_millis(time.wrapping_sub(start) as u64);
        if delta != 0.0 {
            self.axis
                .drag_bounded(delta, elapsed, 0.0, self.max, self.height * 0.25);
        }
        if stop {
            self.finger_start = None;
            self.release(elapsed, reduce_motion);
        }
        true
    }

    pub fn cancel_finger(&mut self) {
        if self.finger_start.is_some() {
            self.stop();
        }
    }

    pub fn down(&mut self, id: i32, time: u32, x: f64, y: f64) -> bool {
        if !self.contains(x, y) {
            self.stop();
            return false;
        }
        let captured = self.axis.is_animating();
        self.finger_start = None;
        self.frame = None;
        self.axis.begin(Duration::ZERO);
        self.drag = Some(Drag {
            id,
            start: time,
            x,
            y,
            captured,
        });
        captured
    }

    pub fn motion(&mut self, id: i32, time: u32, x: f64, y: f64) -> bool {
        let Some(drag) = self.drag.as_mut().filter(|d| d.id == id) else {
            return false;
        };
        let delta = drag.y - y;
        if !drag.captured && delta.hypot(x - drag.x) < 8.0 {
            return false;
        }
        drag.captured = true;
        drag.y = y;
        self.axis.drag_bounded(
            delta,
            Duration::from_millis(time.wrapping_sub(drag.start) as u64),
            0.0,
            self.max,
            self.height * 0.25,
        );
        true
    }

    pub fn up(&mut self, id: i32, time: u32, reduce_motion: bool) {
        if let Some(drag) = self.drag.take_if(|d| d.id == id) {
            self.release(
                Duration::from_millis(time.wrapping_sub(drag.start) as u64),
                reduce_motion,
            );
        }
    }

    fn release(&mut self, elapsed: Duration, reduce_motion: bool) {
        if reduce_motion {
            self.stop();
            return;
        }
        self.axis.release_at(elapsed, self.height * 6.0);
        self.rebound();
        self.frame = self.axis.is_animating().then(Instant::now);
    }

    fn rebound(&mut self) {
        let edge = self.axis.position.clamp(0.0, self.max);
        if edge != self.axis.position {
            let limit = self.height * 0.25;
            self.axis.position = self.axis.position.clamp(edge - limit, edge + limit);
            self.axis.snap(edge);
        }
    }

    pub fn advance(&mut self, now: Instant, spring: Option<winnerboard_motion::Spring>) -> f64 {
        if let Some(last) = self.frame {
            self.axis
                .advance(now.saturating_duration_since(last), spring);
            self.rebound();
            self.frame = self.axis.is_animating().then_some(now);
        }
        self.axis.position
    }

    pub fn animating(&self) -> bool {
        self.axis.is_animating()
    }

    pub fn settled(&self) -> bool {
        self.drag.is_none() && self.finger_start.is_none() && !self.animating()
    }
}
