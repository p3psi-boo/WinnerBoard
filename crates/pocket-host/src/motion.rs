use std::{collections::BTreeMap, time::Instant};

use pocketjs_core::{Ui, spec::prop};
use winnerboard_motion::{Spring, Transition};

struct Track {
    value: Transition<1>,
    target: f64,
    unit: f64,
    limit: (f64, f64),
}

#[derive(Default)]
pub struct Tracks(BTreeMap<(i32, u8), Track>);

impl Tracks {
    pub fn set(&mut self, node: i32, name: &str, from: f64, to: f64, direct: bool) {
        // Express opacity and scale in thousandths to use the same rest threshold as pixels.
        let (property, unit, limit) = match name {
            "translateX" => (prop::TRANSLATE_X, 1.0, (-8192.0, 8192.0)),
            "translateY" => (prop::TRANSLATE_Y, 1.0, (-8192.0, 8192.0)),
            "width" => (prop::WIDTH, 1.0, (0.0, 8192.0)),
            "height" => (prop::HEIGHT, 1.0, (0.0, 8192.0)),
            "radius" => (prop::RADIUS, 1.0, (0.0, 4096.0)),
            "scale" => (prop::SCALE, 1000.0, (0.0, 16.0)),
            "scaleX" => (prop::SCALE_X, 1000.0, (0.0, 16.0)),
            "scaleY" => (prop::SCALE_Y, 1000.0, (0.0, 16.0)),
            "opacity" => (prop::OPACITY, 1000.0, (0.0, 1.0)),
            "" => {
                self.0.retain(|&(id, _), _| id != node);
                return;
            }
            _ => return,
        };
        let key = (node, property);
        if !(limit.0..=limit.1).contains(&from)
            || !(limit.0..=limit.1).contains(&to)
            || (self.0.len() >= 256 && !self.0.contains_key(&key))
        {
            return;
        }
        let track = self.0.entry(key).or_insert_with(|| Track {
            value: Transition::new([from * unit]),
            target: to,
            unit,
            limit,
        });
        track.target = to;
        if direct {
            track.value = Transition::new([to * unit]);
        } else {
            track.value.retarget([to * unit], Instant::now());
        }
    }

    pub fn draw(&mut self, ui: &mut Ui, now: Instant, spring: Spring, reduced: bool) -> bool {
        self.0.retain(|&(node, property), track| {
            if !ui.node_exists(node) {
                return false;
            }
            if reduced {
                ui.set_prop(node, property, track.target);
                return false;
            }
            track.value.advance(now, spring);
            let value = track.value.values()[0] / track.unit;
            ui.set_prop(node, property, value.clamp(track.limit.0, track.limit.1));
            track.value.is_animating()
        });
        !self.0.is_empty()
    }
}
