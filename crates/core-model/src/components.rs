use serde::{Deserialize, Serialize};
use winnerboard_motion::Spring;

pub const COMPONENT_SDK_VERSION: u16 = 1;
pub const MAX_DISABLED_COMPONENTS: usize = 64;

pub fn valid_id(id: &str) -> bool {
    id != "trusted"
        && id.len() <= 64
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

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
    Storage,
    Network,
    System,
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
    #[serde(
        default,
        deserialize_with = "optional",
        skip_serializing_if = "Option::is_none"
    )]
    pub instance: Option<u32>,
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

    pub fn button(&self, press: &WidgetPress) -> Option<(WidgetLocation, WidgetEffect)> {
        if self.id != press.id || self.instance != Some(press.instance) {
            return None;
        }
        let Entry::Widget {
            location, buttons, ..
        } = &self.entry
        else {
            return None;
        };
        buttons
            .iter()
            .find(|button| button.id == press.button)
            .map(|button| (*location, button.effect))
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
    #[serde(untagged)]
    Rgb([u8; 3]),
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
pub enum SlotLocation {
    Home,
    Shelf,
    Launcher,
    Overview,
    Hub,
    Controls,
    Notifications,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SlotItem {
    Pinned {},
    Running {},
    Workspaces {},
    Widgets {},
    Page { page: crate::Page },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetEffect {
    #[default]
    Update,
    Fetch,
    Mute,
    Unmute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetButton {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub effect: WidgetEffect,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetPress {
    pub id: String,
    pub instance: u32,
    pub button: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MotionCurve {
    Smooth,
    Spring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LayoutSlot {
    /// x, y, width, height in ten-thousandths of the available work area.
    pub rect: [u16; 4],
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

impl LayoutSlot {
    pub fn spring(self, base: Spring) -> Spring {
        Spring {
            percent: self.spring_percent.unwrap_or(base.percent),
            bounce: self
                .motion_curve
                .map_or(base.bounce, |c| c == MotionCurve::Spring),
        }
    }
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
    Slot {
        location: SlotLocation,
        columns: u8,
        items: Vec<SlotItem>,
    },
    Widget {
        location: WidgetLocation,
        title: String,
        value: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        buttons: Vec<WidgetButton>,
    },
    Layout {
        columns: u8,
        gap: u8,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        slots: Vec<LayoutSlot>,
    },
}
