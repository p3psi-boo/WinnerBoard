use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct Spring {
    pub percent: u8,
    pub bounce: bool,
}

impl Default for Spring {
    fn default() -> Self {
        Self {
            percent: 100,
            bounce: false,
        }
    }
}

/// A single clock for all channels of a transform. Retarget from the last
/// displayed sample, not from the previous destination or an idle interval.
#[derive(Clone, Copy, Debug)]
pub struct Transition<const N: usize> {
    axes: [Axis; N],
    last: Option<Instant>,
}

impl<const N: usize> Transition<N> {
    pub fn new(values: [f64; N]) -> Self {
        Self {
            axes: values.map(|position| Axis {
                position,
                ..Axis::default()
            }),
            last: None,
        }
    }

    pub fn retarget(&mut self, values: [f64; N], now: Instant) {
        for (axis, target) in self.axes.iter_mut().zip(values) {
            axis.snap(target);
        }
        if self.axes.iter().any(Axis::is_animating) {
            self.last.get_or_insert(now);
        } else {
            self.last = None;
        }
    }

    pub fn values(&self) -> [f64; N] {
        self.axes.map(|axis| axis.position)
    }

    pub fn is_animating(&self) -> bool {
        self.last.is_some()
    }

    pub fn advance(&mut self, now: Instant, spring: Spring) {
        let Some(last) = self.last else { return };
        for axis in &mut self.axes {
            axis.advance(now.saturating_duration_since(last), Some(spring));
        }
        self.last = self
            .axes
            .iter()
            .any(Axis::is_animating)
            .then_some(now.max(last));
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Axis {
    pub position: f64,
    velocity: f64,
    motion: Motion,
}

#[derive(Clone, Copy, Debug, Default)]
enum Motion {
    #[default]
    Idle,
    Dragging {
        last: Duration,
        distance: f64,
        seconds: f64,
    },
    Coasting,
    Snapping(f64),
}

impl Axis {
    const STOP: Duration = Duration::from_millis(80);

    pub fn is_animating(&self) -> bool {
        matches!(self.motion, Motion::Coasting | Motion::Snapping(_))
    }

    pub fn hold(&mut self) {
        self.motion = Motion::Idle;
        self.velocity = 0.0;
    }

    pub fn begin(&mut self, time: Duration) {
        self.hold();
        self.motion = Motion::Dragging {
            last: time,
            distance: 0.0,
            seconds: 0.0,
        };
    }

    pub fn drag(&mut self, delta: f64, time: Duration) {
        let Motion::Dragging {
            last,
            distance,
            seconds,
        } = &mut self.motion
        else {
            return;
        };
        self.position += delta;
        let elapsed = time.saturating_sub(*last);
        *last = time.max(*last);
        if elapsed >= Self::STOP || delta == 0.0 {
            *distance = 0.0;
            *seconds = 0.0;
            self.velocity = 0.0;
            return;
        }

        // Weight distance and time together so batched events share one interval.
        let dt = elapsed.as_secs_f64();
        let weight = if delta * *distance < 0.0 {
            0.0
        } else if *seconds == 0.0 {
            1.0
        } else {
            (-dt / 0.025).exp()
        };
        *distance = *distance * weight + delta;
        *seconds = *seconds * weight + dt;
        self.velocity = if *seconds > 0.0 {
            *distance / *seconds
        } else {
            0.0
        };
    }

    pub fn velocity_at(&self, time: Duration) -> f64 {
        let Motion::Dragging { last, .. } = self.motion else {
            return self.velocity;
        };
        let idle = time.saturating_sub(last).as_secs_f64();
        self.velocity * (1.0 - idle / Self::STOP.as_secs_f64()).max(0.0)
    }

    pub fn drag_bounded(&mut self, delta: f64, time: Duration, min: f64, max: f64, limit: f64) {
        let next = self.position + delta;
        let edge = next.clamp(min, max);
        if (next - edge) * delta <= 0.0 {
            self.drag(delta, time);
            return;
        }
        let from = if (self.position - edge) * delta > 0.0 {
            self.position
        } else {
            edge
        };
        let resistance = (1.0 - (from - edge).abs() / limit).max(0.0);
        let offset = (from - edge + (next - from) * resistance * 0.4).clamp(-limit, limit);
        self.drag(edge + offset - self.position, time);
    }

    pub fn release_at(&mut self, time: Duration, limit: f64) {
        self.velocity = self.velocity_at(time).clamp(-limit, limit);
        self.release();
    }

    pub fn release(&mut self) {
        if matches!(self.motion, Motion::Dragging { .. }) {
            if self.velocity.abs() < 1.0 {
                self.hold();
            } else {
                self.motion = Motion::Coasting;
            }
        }
    }

    pub fn snap(&mut self, target: f64) {
        if (self.position - target).abs() < 0.05 && self.velocity.abs() < 1.0 {
            self.position = target;
            self.hold();
        } else {
            self.motion = Motion::Snapping(target);
        }
    }

    pub fn advance(&mut self, elapsed: Duration, spring: Option<Spring>) {
        let dt = elapsed.as_secs_f64();
        match self.motion {
            Motion::Coasting => {
                let decay = (-6.0 * dt).exp();
                self.position += self.velocity * (1.0 - decay) / 6.0;
                self.velocity *= decay;
                if self.velocity.abs() < 1.0 {
                    self.hold();
                }
            }
            Motion::Snapping(target) => {
                let offset = self.position - target;
                let spring = spring.unwrap_or_default();
                let rate = 28.0 * f64::from(spring.percent) / 100.0;
                let decay = (-rate * dt).exp();
                // Exact damped solution, including when several refreshes were skipped.
                let (cos, sin_over_frequency) = if spring.bounce {
                    let (sin, cos) = (rate * dt).sin_cos();
                    (cos, sin / rate)
                } else {
                    (1.0, dt)
                };
                let step = (self.velocity + rate * offset) * sin_over_frequency;
                let restoring = if spring.bounce {
                    rate * rate * offset * sin_over_frequency
                } else {
                    0.0
                };
                self.position = target + (offset * cos + step) * decay;
                self.velocity = (self.velocity * cos - rate * step - restoring) * decay;
                self.snap(target);
            }
            Motion::Dragging { .. } | Motion::Idle => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamp(frame: u64, hz: u64) -> Duration {
        Duration::from_micros(5_000_000 + frame * 1_000_000 / hz)
    }

    fn swipe(hz: u64) -> (Axis, Duration) {
        let mut axis = Axis::default();
        let mut last = timestamp(0, hz);
        axis.begin(last);
        for frame in 1..=hz / 5 {
            let now = timestamp(frame, hz);
            axis.drag(600.0 * (now - last).as_secs_f64(), now);
            assert!(!axis.is_animating());
            assert!((axis.velocity_at(now) - 600.0).abs() < 1e-9);
            last = now;
        }
        assert!((axis.position - 120.0).abs() < 1e-9);
        (axis, last)
    }

    #[test]
    fn coast_decays_to_rest_at_both_frame_rates() {
        for hz in [60, 120] {
            let (mut axis, mut last) = swipe(hz);
            axis.release_at(last, 1000.0);
            assert!(axis.is_animating());
            for frame in 1..=2 * hz {
                let now = timestamp(hz / 5 + frame, hz);
                let before = axis.position;
                let speed = axis.velocity_at(last);
                axis.advance(now - last, None);
                assert!(axis.position > before);
                assert!((0.0..speed).contains(&axis.velocity_at(now)));
                if frame == hz / 2 {
                    assert!((axis.velocity_at(now) - 600.0 * (-3.0_f64).exp()).abs() < 1e-9);
                }
                last = now;
                if !axis.is_animating() {
                    break;
                }
            }
            assert!(!axis.is_animating());
            assert_eq!(axis.velocity_at(last), 0.0);
            assert!((219.83..219.86).contains(&axis.position));
        }
    }

    #[test]
    fn pause_before_release_removes_momentum() {
        for hz in [60, 120] {
            let (mut axis, last) = swipe(hz);
            let stopped = axis.position;
            assert!((axis.velocity_at(last + Duration::from_millis(40)) - 300.0).abs() < 1e-9);
            axis.release_at(last + Duration::from_millis(80), 1000.0);
            assert!(!axis.is_animating());
            axis.advance(Duration::from_secs(1), None);
            assert_eq!(axis.position, stopped);
        }
    }

    #[test]
    fn reversal_replaces_forward_velocity_and_respects_release_limit() {
        for hz in [60, 120] {
            let (mut axis, last) = swipe(hz);
            let now = timestamp(hz / 5 + 1, hz);
            axis.drag(-400.0 * (now - last).as_secs_f64(), now);
            assert!((axis.velocity_at(now) + 400.0).abs() < 1e-9);
            axis.release_at(now, 300.0);
            assert_eq!(axis.velocity_at(now), -300.0);
            let before = axis.position;
            axis.advance(now - last, None);
            assert!(axis.position < before);
        }
    }

    #[test]
    fn batched_deltas_share_one_interval() {
        let mut axis = Axis::default();
        let start = timestamp(0, 60);
        let now = start + Duration::from_millis(10);
        axis.begin(start);
        axis.drag(2.0, start);
        assert_eq!(axis.velocity_at(start), 0.0);
        axis.drag(3.0, now);
        axis.drag(4.0, now);
        assert_eq!(axis.position, 9.0);
        assert_eq!(axis.velocity_at(now), 900.0);
    }

    #[test]
    fn regrab_interrupts_coast_and_snap() {
        for hz in [60, 120] {
            let (mut axis, last) = swipe(hz);
            axis.release_at(last, 1000.0);
            let now = timestamp(hz / 5 + 1, hz);
            for snap in [false, true] {
                let mut moving = axis;
                if snap {
                    moving.snap(200.0);
                }
                moving.advance(now - last, None);
                assert!(moving.is_animating());
                let caught = moving.position;
                moving.begin(now);
                assert!(!moving.is_animating());
                assert_eq!(moving.velocity_at(now), 0.0);
                moving.advance(now - last, None);
                assert_eq!(moving.position, caught);
                moving.drag(-2.0, timestamp(hz / 5 + 2, hz));
                assert_eq!(moving.position, caught - 2.0);
            }
        }
    }

    #[test]
    fn snap_settles_exactly_and_stays_stopped() {
        for hz in [60, 120] {
            let (mut axis, mut last) = swipe(hz);
            axis.snap(200.0);
            assert!(axis.is_animating());
            for frame in 1..=hz {
                let now = timestamp(hz / 5 + frame, hz);
                let before = axis.position;
                axis.advance(now - last, None);
                assert!((before..=200.0).contains(&axis.position));
                last = now;
            }
            assert!(!axis.is_animating());
            assert_eq!(axis.position, 200.0);
            assert_eq!(axis.velocity_at(last), 0.0);
            axis.advance(Duration::from_secs(1), None);
            assert_eq!(axis.position, 200.0);
        }
    }
}
