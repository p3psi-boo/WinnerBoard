pub mod persistence;

use serde::{Deserialize, Serialize};
use winnerboard_core::{
    App, Document, HubData, Layout, Notice, Settings, SystemStatus, WorkspaceId,
};

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDesktop {
    pub version: u16,
    pub workspace: WorkspaceId,
    pub layouts: Vec<Layout>,
    #[serde(default)]
    pub desks: Vec<(WorkspaceId, String)>,
    #[serde(default)]
    pub windows: Vec<SavedWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<(String, String, SavedWindow)>,
    pub settings: Settings,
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
    Revoke(winnerboard_core::ServiceAccess),
    SearchContacts(String),
    Compose(u32),
    Launch(String),
    Dismiss(u32),
    NotificationAction { id: u32, key: String },
    SearchDocuments(String),
    OpenDocument(u32),
    RefreshHub,
    ToggleDevice(usize),
    RefreshSystem,
    SetWifi(bool),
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
