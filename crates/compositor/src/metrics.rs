use smithay::backend::renderer::{
    element::RenderElementStates,
    utils::{CommitCounter, with_renderer_surface_state},
};
use std::{
    fmt,
    time::{Duration, Instant},
};
use wayland_server::{Resource, Weak, protocol::wl_surface::WlSurface};

const WINDOW: usize = 512;

struct Samples {
    values: [u64; WINDOW],
    total: usize,
}

impl Default for Samples {
    fn default() -> Self {
        Self {
            values: [0; WINDOW],
            total: 0,
        }
    }
}

impl Samples {
    fn record(&mut self, elapsed: Duration) {
        self.push(elapsed.as_micros() as u64);
    }

    fn push(&mut self, value: u64) {
        self.values[self.total % WINDOW] = value;
        self.total += 1;
    }
}

impl fmt::Display for Samples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut values = self.values;
        let n = self.total.min(WINDOW);
        values[..n].sort_unstable();
        let percentile = |p: usize| values[(n * p).div_ceil(100).saturating_sub(1)];
        write!(
            f,
            r#"{{"total":{},"window":{n},"p50":{},"p95":{},"p99":{},"max":{}}}"#,
            self.total,
            percentile(50),
            percentile(95),
            percentile(99),
            percentile(100)
        )
    }
}

#[derive(Default)]
pub(crate) struct InputSource {
    dispatch: Option<Instant>,
    client: Option<(Weak<WlSurface>, CommitCounter, Instant)>,
    pending: Option<Instant>,
    submitted: Option<Instant>,
    to_submit: Samples,
    to_software_feedback: Samples,
    to_hardware_feedback: Samples,
}

impl InputSource {
    // Forwarding a contact is not a redraw. Wait for damage on its actual grab target.
    pub(crate) fn forward(&mut self, surface: &WlSurface) {
        let Some(time) = self.dispatch.take() else {
            return;
        };
        let target = surface.downgrade();
        if self.client.as_ref().is_some_and(|(old, ..)| old == &target) {
            return;
        }
        self.client =
            with_renderer_surface_state(surface, |state| (target, state.current_commit(), time));
    }

    pub(crate) fn end_contact(&mut self) {
        // Keep an already committed change through any wait for the next page flip.
        self.client.take_if(|(target, before, _)| {
            target
                .upgrade()
                .ok()
                .and_then(|surface| {
                    with_renderer_surface_state(&surface, |state| state.current_commit())
                })
                .is_none_or(|now| now == *before)
        });
    }

    fn sample_client(&mut self, states: &RenderElementStates) {
        let Some((target, before, time)) = &self.client else {
            return;
        };
        if let Ok(surface) = target.upgrade() {
            if with_renderer_surface_state(&surface, |state| state.current_commit())
                == Some(*before)
            {
                return;
            }
            if states.element_was_presented(&surface) {
                self.pending = Some(self.pending.map_or(*time, |old| old.min(*time)));
            }
        }
        self.client = None;
    }
}

#[derive(Default)]
pub(crate) struct Metrics {
    pub(crate) enabled: bool,
    pub(crate) graphics: serde_json::Value,
    battery: Option<u8>,
    temperature: Option<i16>,
    constrained: bool,
    input_calls: u64,
    input_calls_per_frame: Samples,
    pub(crate) touch: InputSource,
    pub(crate) pen: InputSource,
    other: InputSource,
    in_flight: Option<Instant>,
    submitted_input: Option<Instant>,
    start: Option<Instant>,
    interval: Duration,
    did_submit: bool,
    last_end: Option<Instant>,
    last_submit: Option<Instant>,
    frame_cost: Samples,
    submit_interval: Samples,
    input_to_submit: Samples,
    input_to_feedback: Samples,
    input_to_hw_feedback: Samples,
    skipped: u64,
    continuous: bool,
    previous_flip: Option<(Duration, u64, Duration)>,
    observed_intervals: u64,
    missed_refreshes: u64,
    longest_refresh_gap: u64,
    hardware: u64,
    software: u64,
    late_frames: u64,
    missed_deadlines: u128,
    streak: u128,
    longest_streak: u128,
}

impl Metrics {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub(crate) fn power(
        &mut self,
        battery: Option<u8>,
        temperature: Option<i16>,
        constrained: bool,
    ) {
        if self.enabled {
            self.battery = battery;
            self.temperature = temperature;
            self.constrained = constrained;
        }
    }

    pub(crate) fn input(&mut self, time: Instant) {
        if self.enabled {
            self.input_calls += 1;
            self.other.dispatch.get_or_insert(time);
        }
    }

    pub fn touch_input(&mut self) {
        if self.enabled {
            self.input_calls += 1;
            self.touch.dispatch.get_or_insert_with(Instant::now);
        }
    }

    #[cfg(feature = "tty")]
    pub fn pen_input(&mut self) {
        if self.enabled {
            self.input_calls += 1;
            self.pen.dispatch.get_or_insert_with(Instant::now);
        }
    }

    pub(crate) fn input_dispatched(&mut self, redraw: bool) {
        if !self.enabled {
            return;
        }
        for source in [&mut self.touch, &mut self.pen, &mut self.other] {
            if let Some(time) = source.dispatch.take()
                && redraw
            {
                source.pending.get_or_insert(time);
            }
        }
    }

    pub(crate) fn sample_clients(&mut self, states: &RenderElementStates) {
        if self.enabled {
            self.touch.sample_client(states);
            self.pen.sample_client(states);
        }
    }

    pub(crate) fn begin(&mut self, now: Instant, interval: Duration) {
        if !self.enabled {
            return;
        }
        // A long draw is work; a long gap *after* a draw is not evidence of demand.
        if interval != self.interval || self.last_end.is_some_and(|end| now - end > interval * 2) {
            self.continuous = false;
            self.previous_flip = None;
            self.last_submit = None;
            self.streak = 0;
        }
        self.input_calls_per_frame
            .push(std::mem::take(&mut self.input_calls));
        self.interval = interval;
        self.start = Some(now);
        self.did_submit = false;
    }

    pub(crate) fn submitted(&mut self, now: Instant, continuous: bool) {
        if !self.enabled {
            return;
        }
        if self.in_flight.is_some() || !continuous {
            self.previous_flip = None;
        }
        self.continuous = continuous;
        self.did_submit = true;
        if let Some(previous) = self.last_submit.replace(now) {
            self.submit_interval.record(now - previous);
        }
        self.in_flight = Some(now);
        self.submitted_input = [&mut self.touch, &mut self.pen, &mut self.other]
            .into_iter()
            .filter_map(|source| {
                source.submitted = source.pending.take();
                let input = source.submitted?;
                source.to_submit.record(now - input);
                Some(input)
            })
            .min();
        if let Some(input) = self.submitted_input {
            self.input_to_submit.record(now - input);
        }
    }

    pub(crate) fn discard(&mut self) {
        self.in_flight = None;
        self.submitted_input = None;
        for source in [&mut self.touch, &mut self.pen, &mut self.other] {
            source.client = None;
            source.submitted = None;
        }
        self.previous_flip = None;
    }

    pub(crate) fn shown(
        &mut self,
        now: Instant,
        hardware: bool,
        flip: Option<(Duration, u64, Duration)>,
    ) {
        if self.in_flight.take().is_none() {
            return;
        }
        let previous = self.previous_flip.take();
        if hardware
            && self.continuous
            && let Some((time, sequence, refresh)) = flip
            && !time.is_zero()
            && sequence != 0
            && !refresh.is_zero()
            && self.interval == refresh
        {
            self.previous_flip = flip;
            if let Some((last, seq, period)) = previous
                && period == refresh
                && let Some(elapsed) = time.checked_sub(last)
                && let Some(delta) = sequence.checked_sub(seq)
                && delta > 0
                && elapsed
                    .as_nanos()
                    .abs_diff(refresh.as_nanos() * u128::from(delta))
                    < refresh.as_nanos() / 2
            {
                // Each confirmed flip ends the run of unfilled refresh slots.
                self.observed_intervals += 1;
                self.missed_refreshes += delta - 1;
                self.longest_refresh_gap = self.longest_refresh_gap.max(delta - 1);
            }
        }
        // Feedback arrival measures compositor latency, not physical input-to-photon time.
        for source in [&mut self.touch, &mut self.pen, &mut self.other] {
            if let Some(input) = source.submitted.take() {
                if hardware {
                    source.to_hardware_feedback.record(now - input);
                } else {
                    source.to_software_feedback.record(now - input);
                }
            }
        }
        let samples = if hardware {
            self.hardware += 1;
            &mut self.input_to_hw_feedback
        } else {
            self.software += 1;
            &mut self.input_to_feedback
        };
        if let Some(input) = self.submitted_input.take() {
            samples.record(now - input);
        }
    }

    pub(crate) fn end(&mut self, now: Instant) {
        let Some(start) = self.start.take() else {
            return;
        };
        self.last_end = Some(now);
        if !self.did_submit {
            self.skipped += 1;
            // An outstanding flip defers the next draw; no damage consumes no frame.
            if self.in_flight.is_none() {
                self.previous_flip = None;
                for source in [&mut self.touch, &mut self.pen, &mut self.other] {
                    source.pending = None;
                }
                self.last_submit = None;
                self.streak = 0;
            }
            return;
        }
        let cost = now - start;
        self.frame_cost.record(cost);
        // Budget overruns, not inferred physical scanouts. Exact deadlines are on time.
        if cost > self.interval && !self.interval.is_zero() {
            let misses = (cost.as_nanos() - 1) / self.interval.as_nanos();
            self.late_frames += 1;
            self.missed_deadlines += misses;
            self.streak += misses;
            self.longest_streak = self.longest_streak.max(self.streak);
        } else {
            self.streak = 0;
        }
    }

    pub(crate) fn report(&self) {
        if self.enabled {
            eprintln!(
                concat!(
                    r#"{{"type":"winnerboard_metrics","graphics":{},"frame_cost_us":{},"submit_interval_us":{},"skipped":{},"#,
                    r#""late_frames":{},"missed_deadlines":{},"max_consecutive_misses":{},"#,
                    r#""hardware_observed_intervals":{},"hardware_missed_refreshes":{},"#,
                    r#""hardware_max_consecutive_misses":{},"#,
                    r#""hardware_feedback":{},"software_feedback":{},"input_to_submit_us":{},"#,
                    r#""input_to_software_feedback_us":{},"input_to_hardware_feedback_us":{},"#,
                    r#""touch_to_submit_us":{},"touch_to_software_feedback_us":{},"touch_to_hardware_feedback_us":{},"#,
                    r#""pen_to_submit_us":{},"pen_to_software_feedback_us":{},"pen_to_hardware_feedback_us":{},"#,
                    r#""other_to_submit_us":{},"other_to_software_feedback_us":{},"other_to_hardware_feedback_us":{},"#,
                    r#""input_calls_per_frame":{},"battery_percent":{},"temperature_c":{},"#,
                    r#""constrained":{},"target_frame_interval_us":{}}}"#
                ),
                self.graphics,
                self.frame_cost,
                self.submit_interval,
                self.skipped,
                self.late_frames,
                self.missed_deadlines,
                self.longest_streak,
                self.observed_intervals,
                self.missed_refreshes,
                self.longest_refresh_gap,
                self.hardware,
                self.software,
                self.input_to_submit,
                self.input_to_feedback,
                self.input_to_hw_feedback,
                self.touch.to_submit,
                self.touch.to_software_feedback,
                self.touch.to_hardware_feedback,
                self.pen.to_submit,
                self.pen.to_software_feedback,
                self.pen.to_hardware_feedback,
                self.other.to_submit,
                self.other.to_software_feedback,
                self.other.to_hardware_feedback,
                self.input_calls_per_frame,
                serde_json::json!(self.battery),
                serde_json::json!(self.temperature),
                self.constrained,
                serde_json::json!(
                    self.start
                        .or(self.last_end)
                        .map(|_| self.interval.as_micros())
                )
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Duration as D;

    #[test]
    fn rolling_nearest_rank() {
        let mut samples = Samples::default();
        for i in 0..=WINDOW {
            samples.record(D::from_micros(i as u64));
        }
        assert_eq!(
            samples.to_string(),
            r#"{"total":513,"window":512,"p50":256,"p95":487,"p99":507,"max":512}"#
        );
    }

    #[test]
    fn deferred_input_belongs_to_next_submission() {
        let mut m = Metrics::new(true);
        let t = Instant::now();
        let at = |ms| t + D::from_millis(ms);
        let budget = D::from_millis(10);
        m.input(t);
        m.input(at(1));
        m.input_dispatched(true);
        m.begin(at(2), budget);
        m.submitted(at(3), false);
        m.end(at(4));
        m.input(at(5));
        m.input_dispatched(true);
        m.begin(at(6), budget);
        m.end(at(7));
        m.input(at(8));
        m.input_dispatched(false);
        m.shown(at(10), true, None);
        m.begin(at(11), budget);
        m.submitted(at(12), false);
        m.shown(at(13), false, None);
        m.end(at(14));
        assert_eq!(&m.input_to_submit.values[..2], &[3000, 7000]);
        assert_eq!(m.input_to_hw_feedback.values[0], 10000);
        assert_eq!(m.input_to_feedback.values[0], 8000);
        assert_eq!(m.frame_cost.total, 2);
        m.report();
    }

    #[test]
    fn no_damage_idle_and_long_frames() {
        let mut m = Metrics::new(true);
        let mut t = Instant::now();
        for cost in [0, 31, 20, 10, 21] {
            m.begin(t, D::from_millis(10));
            t += D::from_millis(cost);
            if cost == 0 {
                m.input(t);
                m.input_dispatched(true);
            } else {
                m.submitted(t, false);
                m.shown(t, false, None);
            }
            m.end(t);
            if cost == 20 {
                m.input(t);
                m.input_dispatched(false);
                t += D::from_secs(60);
            }
        }
        assert_eq!(m.input_to_submit.total, 0);
        assert_eq!(m.submit_interval.total, 2);
        assert_eq!(m.late_frames, 3);
        assert_eq!(m.missed_deadlines, 6);
        assert_eq!(m.longest_streak, 4);
    }
}
