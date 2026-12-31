use serde::{Deserialize, Serialize};
use winnerboard_motion::Spring;

pub const COMPONENT_SDK_VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentInput {
    Pointer,
    Keyboard,
    Touch,
    Pen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComponentPermission {
    Compute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Component<E = Entry> {
    pub id: String,
    pub version: u32,
    pub min_sdk: u16,
    pub max_sdk: u16,
    pub min_width: u16,
    pub max_width: u16,
    pub inputs: Vec<ComponentInput>,
    pub permissions: Vec<ComponentPermission>,
    pub entry: E,
}

impl Component {
    pub fn widths(&self) -> std::ops::RangeInclusive<i32> {
        i32::from(self.min_width)..=i32::from(self.max_width)
    }

    pub fn theme(&self) -> Option<&Theme> {
        match &self.entry {
            Entry::Theme(theme) => Some(theme),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FontFamily {
    #[default]
    Sans,
    Serif,
    Monospace,
}

impl FontFamily {
    pub fn name(self) -> &'static str {
        match self {
            Self::Sans => "Sans",
            Self::Serif => "Serif",
            Self::Monospace => "Monospace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    Teal,
    Amber,
    Indigo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetLocation {
    Home,
    Hub,
    Shelf,
    Notifications,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionCurve {
    Smooth,
    Spring,
}

fn optional<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Theme {
    pub accent: Accent,
    pub dark: bool,
    pub large_text: bool,
    pub reduce_motion: bool,
    pub high_contrast: bool,
    #[serde(default)]
    pub font_family: FontFamily,
    #[serde(default)]
    pub symbolic_icons: bool,
    #[serde(
        default,
        deserialize_with = "optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub corner_radius: Option<u8>,
    #[serde(
        default,
        deserialize_with = "optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub touch_size: Option<u8>,
    #[serde(
        default,
        deserialize_with = "optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub spring_percent: Option<u8>,
    #[serde(
        default,
        deserialize_with = "optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub motion_curve: Option<MotionCurve>,
}

impl Theme {
    pub fn spring(&self) -> Spring {
        Spring {
            percent: self.spring_percent.unwrap_or(100),
            bounce: self.motion_curve == Some(MotionCurve::Spring),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "mount",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Entry {
    Theme(Theme),
    Widget {
        location: WidgetLocation,
        title: String,
        value: String,
    },
    Layout {
        columns: u8,
        gap: u8,
    },
}
