pub mod persistence;

use serde::{Deserialize, Serialize};
use winnerboard_core::{
    App, DisplayKind, Document, HubData, Layout, Notice, Settings, SystemStatus, WorkspaceId,
};

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDesktop {
    pub version: u16,
    pub workspace: WorkspaceId,
    pub layouts: Vec<Layout>,
    #[serde(default)]
    pub desks: Vec<(WorkspaceId, String)>,
    #[serde(flatten)]
    pub recovery: Recovery,
    #[serde(default)]
    pub outputs: Vec<SavedOutput>,
    #[serde(default, alias = "pointerProfiles")]
    pub pointer_profiles: std::collections::BTreeMap<String, winnerboard_core::PointerOptions>,
    pub settings: Settings,
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    #[serde(default)]
    pub windows: Vec<SavedWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<(String, String, SavedWindow)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<(WorkspaceId, u16)>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputKey {
    Primary(DisplayKind),
    Connector(String),
    Extension(u8),
    Virtual(u8),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedOutput {
    pub key: OutputKey,
    pub workspace: WorkspaceId,
    pub position: Option<[i32; 2]>,
    pub size: [i32; 2],
    pub scale: u16,
    pub rotation: u16,
    pub refresh: i32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWindow {
    pub app: String,
    pub workspace: WorkspaceId,
    pub position: [i32; 2],
    pub size: Option<[i32; 2]>,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    pub snapped: Option<bool>,
}

#[derive(Serialize, Deserialize)]
pub enum Request {
    RunWidgets(bool),
    DisabledComponents(std::collections::BTreeSet<String>),
    PressWidget(winnerboard_core::components::WidgetPress),
    Revoke(winnerboard_core::ServiceAccess),
    SearchContacts(String),
    Compose(u32),
    Launch { id: String, pen_only: bool },
    Dismiss(u32),
    NotificationAction { id: u32, key: String },
    SearchDocuments(String),
    OpenDocument(u32),
    PinDocument { id: u32, pinned: bool },
    RefreshHub,
    ToggleDevice(usize),
    RefreshSystem,
    SetWifi(bool),
    ConnectNetwork(String),
    SelectOutput(String),
    SetBluetooth(bool),
    SetPowerSaver(bool),
    Suspend,
    SetVolume(u8),
    SetMuted(bool),
    SetBrightness(u8),
    RefreshControls,
}

#[derive(Serialize, Deserialize)]
pub enum Event {
    Contacts {
        query: String,
        items: Vec<winnerboard_core::Contact>,
    },
    Components(Vec<winnerboard_core::components::Component>),
    AppBatch(Vec<App>),
    Ready {
        apps: Vec<App>,
        notifications: bool,
    },
    Status {
        battery: Option<u8>,
        charging: bool,
        temperature: Option<i16>,
        constrained: bool,
        connection: Option<String>,
    },
    Controls {
        volume: Option<u8>,
        muted: bool,
        brightness: Option<u8>,
    },
    Launched(String),
    Documents {
        query: String,
        items: Vec<Document>,
    },
    System(SystemStatus),
    Hub(HubData),
    Notifications(Vec<Notice>),
    Error(String),
}
