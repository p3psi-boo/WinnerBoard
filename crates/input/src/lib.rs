mod tablet;
use serde::{Deserialize, Serialize};
pub use tablet::{Phase, Tablet, TabletHandler};

#[derive(Clone, Copy, Default, PartialEq, Debug, Serialize, Deserialize)]
pub enum Source {
    Pen,
    Touch,
    #[default]
    Mouse,
}

#[derive(Clone, Copy, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub x: f64,
    pub y: f64,
    pub time: u32,
    pub pressure: Option<f64>,
    pub tilt: Option<[f64; 2]>,
    pub rotation: Option<f64>,
    pub distance: Option<f64>,
    pub source: Source,
}
