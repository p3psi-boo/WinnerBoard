pub mod agent;
pub mod components;
pub mod delta;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u16 = 1;
pub const MAX_SNAPSHOT_SIZE: usize = 65_536;
pub const MAX_SHELL_COMMAND_SIZE: usize = 8192;
pub const MAX_APP_ICONS: usize = 96;
pub const MAX_CLIPBOARD_BYTES: usize = 8192;
pub const PREVIEW_SIZE: [u32; 2] = [256, 144];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayId(pub u32);

pub enum RdpEncoder {
    Auto,
    Nvenc(Option<u8>),
    Vaapi(Option<String>),
    Software,
}

impl RdpEncoder {
    pub fn parse(
        enabled: bool,
        mode: Option<String>,
        device: Option<String>,
    ) -> Result<Option<Self>, &'static str> {
        if !enabled {
            return if mode.is_some() || device.is_some() {
                Err("encoder and encode-device require AVC")
            } else {
                Ok(None)
            };
        }
        Ok(Some(match (mode.as_deref().unwrap_or("auto"), device) {
            ("auto", None) => Self::Auto,
            ("software", None) => Self::Software,
            ("nvenc", None) => Self::Nvenc(None),
            ("nvenc", Some(id)) if id.bytes().all(|b| b.is_ascii_digit()) => Self::Nvenc(Some(
                id.parse()
                    .map_err(|_| "expected an NVENC ordinal from 0 to 255")?,
            )),
            ("vaapi", None) => Self::Vaapi(None),
            ("vaapi", Some(path))
                if path
                    .strip_prefix("/dev/dri/renderD")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
            {
                Self::Vaapi(Some(path))
            }
            (_, Some(_)) => {
                return Err(
                    "encode-device requires nvenc with an ordinal or vaapi with /dev/dri/renderD<number>",
                );
            }
            _ => return Err("expected encoder auto|nvenc|vaapi|software"),
        }))
    }
}

pub fn rdp_desktop_size(monitors: &[[u16; 2]]) -> Option<[u16; 2]> {
    if !(2..=4).contains(&monitors.len()) {
        return None;
    }
    let mut width = 0;
    let mut height = 0;
    for &[w, h] in monitors {
        if !(320..=4096).contains(&w) || w % 2 != 0 || !(240..=4096).contains(&h) {
            return None;
        }
        width += w;
        height = height.max(h);
    }
    (width <= 8192 && u32::from(width) * u32::from(height) <= 3840 * 2400)
        .then_some([width, height])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DisplayKind {
    Nested,
    Virtual,
    Physical,
    Remote,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub session: SessionId,
    pub display: DisplayId,
    pub seat: SeatId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub id: DisplayId,
    pub kind: DisplayKind,
    pub size: [i32; 2],
    pub logical: [i32; 2],
    pub position: [i32; 2],
    pub usable: [i32; 4],
    pub workspace: WorkspaceId,
    pub scale: u16,
    pub rotation: u16,
    pub refresh: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DisplayConfig {
    pub id: DisplayId,
    pub size: [i32; 2],
    pub scale: u16,
    pub rotation: u16,
    pub refresh: Option<i32>,
    pub position: Option<[i32; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub id: SeatId,
    pub display: DisplayId,
    pub focus: Option<WindowId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub id: WindowId,
    pub identifier: String,
    pub app_id: Option<String>,
    pub desktop_id: Option<String>,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    pub can_maximize: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partner: Option<WindowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<[i32; 4]>,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub name: String,
    pub layout: Option<Layout>,
    pub windows: Vec<Window>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Layout {
    #[default]
    Floating,
    Split,
    Columns,
    Rows,
    Tiled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Page {
    #[default]
    Desktop,
    Home,
    Launcher,
    ShelfMenu,
    Clipboard,
    Files,
    Shortcuts,
    Capture,
    Overview,
    Desks,
    Hub,
    Controls,
    Notifications,
    Settings,
    Pen,
}

impl Page {
    pub fn is_panel(self) -> bool {
        match self {
            Self::Desktop | Self::Home | Self::Overview => false,
            Self::Launcher
            | Self::ShelfMenu
            | Self::Clipboard
            | Self::Files
            | Self::Shortcuts
            | Self::Capture
            | Self::Desks
            | Self::Hub
            | Self::Controls
            | Self::Notifications
            | Self::Settings
            | Self::Pen => true,
        }
    }

    pub fn takes_focus(self) -> bool {
        self.is_panel() || self == Self::Overview
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub keywords: String,
    pub startup_class: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CaptureTarget {
    Screen,
    Area,
    Window(WindowId),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: u32,
    pub app: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<(String, String)>,
    pub urgency: u8,
    pub progress: Option<u8>,
}

impl Notice {
    pub fn text(&self) -> &str {
        if self.body.is_empty() {
            &self.summary
        } else {
            &self.body
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    pub id: u32,
    pub name: String,
    pub folder: String,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: u32,
    pub name: String,
    pub email: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ServiceAccess {
    Launch,
    Documents,
    Contacts,
    System,
    Network,
    Hub,
    Annotations,
    Previews,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemStatus {
    pub wifi: Option<bool>,
    #[serde(default)]
    pub networks: Vec<(String, bool)>,
    #[serde(default)]
    pub outputs: Vec<(String, bool)>,
    pub bluetooth: Option<bool>,
    pub power_saver: Option<bool>,
    pub suspend: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubData {
    pub weather: Option<String>,
    pub devices: Vec<(String, String, bool)>,
    pub agents: Vec<(String, String, Option<u8>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Widget {
    Calendar,
    Note,
    Tasks,
    Recent,
    Documents,
    Workspaces,
    Weather,
    HomeAssistant,
    Agents,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceMode {
    #[default]
    Auto,
    Compact,
    Desktop,
    Paper,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EdgeAction {
    Off,
    Controls,
    Notifications,
    Launcher,
    Hub,
    Overview,
}

impl EdgeAction {
    pub fn page(self) -> Option<Page> {
        Some(match self {
            Self::Off => return None,
            Self::Controls => Page::Controls,
            Self::Notifications => Page::Notifications,
            Self::Launcher => Page::Launcher,
            Self::Hub => Page::Hub,
            Self::Overview => Page::Overview,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SwipeAction {
    Auto,
    Windows,
    Desks,
    Strip,
    Overview,
    Application,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GestureBindings {
    pub top: EdgeAction,
    pub home: EdgeAction,
    pub right: EdgeAction,
    pub three_horizontal: SwipeAction,
    pub three_vertical: SwipeAction,
    pub four_horizontal: SwipeAction,
    pub four_vertical: SwipeAction,
    pub pinch_launcher: bool,
}

impl Default for GestureBindings {
    fn default() -> Self {
        Self {
            top: EdgeAction::Controls,
            home: EdgeAction::Hub,
            right: EdgeAction::Off,
            three_horizontal: SwipeAction::Auto,
            three_vertical: SwipeAction::Auto,
            four_horizontal: SwipeAction::Auto,
            four_vertical: SwipeAction::Auto,
            pinch_launcher: false,
        }
    }
}

impl GestureBindings {
    pub fn valid(&self) -> bool {
        self.three_horizontal != SwipeAction::Overview
            && self.four_horizontal != SwipeAction::Overview
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PointerOptions {
    pub speed: Option<i16>,
    pub scroll_speed: Option<u16>,
    pub natural_scroll: Option<bool>,
    pub tap: Option<bool>,
    pub disable_while_typing: Option<bool>,
    pub three_finger_drag: Option<bool>,
}

impl PointerOptions {
    pub fn valid(&self) -> bool {
        self.speed.is_none_or(|s| (-100..=100).contains(&s))
            && self.scroll_speed.is_none_or(|s| (25..=300).contains(&s))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PointerInfo {
    pub id: u32,
    pub touchpad: bool,
    pub customized: bool,
    pub persistent: bool,
    pub values: PointerOptions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub device_mode: DeviceMode,
    pub use_components: bool,
    pub disabled_components: std::collections::BTreeSet<String>,
    pub vertical: bool,
    pub grid: u8,
    pub reduce_motion: bool,
    pub high_contrast: bool,
    pub dark: bool,
    pub large_text: bool,
    pub auto_lock_minutes: u16,
    pub touchpad_speed: i16,
    pub mouse_speed: i16,
    pub natural_scroll: bool,
    pub mouse_natural_scroll: bool,
    pub tap: bool,
    pub disable_while_typing: bool,
    pub three_finger_drag: bool,
    pub pen_only: bool,
    pub gestures: GestureBindings,
    pub workspace_swipe: bool,
    pub edge_width: u8,
    pub overview_delay: u16,
    pub fullscreen_gestures: bool,
    pub pin_hub: bool,
    pub auto_hide_shelf: bool,
    pub scroll_speed: u16,
    pub mouse_scroll_speed: u16,
    pub pinned: Vec<String>,
    pub recent: Vec<String>,
    pub note: String,
    pub tasks: Vec<(String, bool)>,
    pub widgets: Vec<Widget>,
    pub wide_widgets: Vec<Widget>,
    pub restore_session: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            device_mode: DeviceMode::Auto,
            use_components: true,
            disabled_components: Default::default(),
            vertical: false,
            grid: 0,
            reduce_motion: false,
            high_contrast: false,
            dark: false,
            large_text: false,
            auto_lock_minutes: 0,
            touchpad_speed: 0,
            mouse_speed: 0,
            natural_scroll: true,
            mouse_natural_scroll: false,
            tap: true,
            disable_while_typing: true,
            three_finger_drag: false,
            pen_only: false,
            gestures: GestureBindings::default(),
            workspace_swipe: false,
            edge_width: 16,
            overview_delay: 300,
            fullscreen_gestures: true,
            pin_hub: false,
            auto_hide_shelf: false,
            scroll_speed: 100,
            mouse_scroll_speed: 100,
            pinned: Vec::new(),
            recent: Vec::new(),
            note: String::new(),
            tasks: Vec::new(),
            widgets: vec![
                Widget::Calendar,
                Widget::Note,
                Widget::Tasks,
                Widget::Recent,
                Widget::Documents,
                Widget::Workspaces,
                Widget::Weather,
                Widget::HomeAssistant,
                Widget::Agents,
            ],
            wide_widgets: vec![Widget::Tasks],
            restore_session: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: u32,
    pub pid: u32,
    pub allowed: bool,
    pub permissions: Vec<agent::AgentPermission>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppPage {
    pub query: String,
    pub index: usize,
    pub pages: usize,
    pub count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Desktop {
    pub agent: Option<AgentInfo>,
    pub agent_tasks: Vec<(String, String, Option<u8>)>,
    pub agent_prompt: Option<agent::AgentPrompt>,
    pub agent_commands: Vec<(String, String)>,
    pub components: Vec<components::Component>,
    pub components_available: bool,
    pub can_annotate: bool,
    pub capture_window: Option<WindowId>,
    #[serde(rename = "annotationRequest")]
    pub frame_request: Option<u32>,
    pub keyboard_height: i32,
    #[serde(default)]
    pub shelf_hidden: bool,
    pub page: Page,
    pub switcher: Option<(Vec<WindowId>, WindowId)>,
    pub snap_suggestion: Option<(WindowId, bool, Vec<WindowId>)>,
    pub previews: bool,
    pub settings: Settings,
    pub apps: Vec<App>,
    pub app_page: Option<AppPage>,
    #[serde(default)]
    pub frequent: Vec<String>,
    #[serde(default)]
    pub folders: Vec<(String, Vec<String>)>,
    #[serde(default)]
    pub saved_desks: Vec<(String, usize)>,
    pub notifications: Vec<Notice>,
    pub notifications_available: bool,
    pub battery: Option<u8>,
    pub charging: bool,
    pub temperature: Option<i16>,
    pub constrained: bool,
    #[serde(default)]
    pub tablet_mode: bool,
    pub connection: Option<String>,
    pub volume: Option<u8>,
    pub muted: bool,
    pub brightness: Option<u8>,
    pub sharing: bool,
    pub can_lock: bool,
    pub can_control_system: bool,
    pub can_launch: bool,
    pub can_search_contacts: bool,
    pub can_network: bool,
    pub can_search_files: bool,
    pub hub_available: bool,
    pub hub_width: i32,
    pub can_pin_hub: bool,
    pub hub: HubData,
    pub system: SystemStatus,
    pub documents: Vec<Document>,
    pub contacts: Vec<Contact>,
    pub query: String,
    pub remote_control: bool,
    pub rdp_session: bool,
    pub clipboard_available: bool,
    pub clipboard_service: bool,
    #[serde(default)]
    pub clipboard_history_enabled: bool,
    #[serde(default)]
    pub clipboard_history: Vec<(u32, String)>,
    pub can_drag_three: bool,
    pub pointers: Vec<PointerInfo>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub displays: Vec<Display>,
    pub seats: Vec<Seat>,
    pub workspaces: Vec<Workspace>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u16,
    pub sequence: u64,
    pub reload: bool,
    pub scope: Scope,
    pub session: Session,
    pub desktop: Desktop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command<A = Action> {
    pub version: u16,
    pub scope: Scope,
    pub action: A,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Action {
    ActivateWorkspace(WorkspaceId),
    CreateDesk(String),
    RenameDesk {
        id: WorkspaceId,
        name: String,
    },
    ReorderDesk {
        id: WorkspaceId,
        index: usize,
    },
    RemoveDesk(WorkspaceId),
    UndoLayout,
    CreateDisplay {
        workspace: WorkspaceId,
        size: [i32; 2],
    },
    RemoveDisplay(DisplayId),
    SetDisplay(DisplayConfig),
    ConfigureDisplays(Vec<DisplayConfig>),
    AssignDisplay {
        id: DisplayId,
        workspace: WorkspaceId,
    },
    FocusWindow(WindowId),
    PairWindow(WindowId),
    UngroupWindow(WindowId),
    ShelfWindow(WindowId),
    ToggleMaximize(WindowId),
    ExitFullscreen(WindowId),
    CloseWindow(WindowId),
    MoveWindow {
        window: WindowId,
        workspace: WorkspaceId,
    },
    SetLayout {
        workspace: WorkspaceId,
        layout: Layout,
    },
    ShowPage(Page),
    PanelBounds {
        page: Page,
        /// Logical output coordinates: x, y, width, height.
        rect: [i32; 4],
        radius: i32,
    },
    Launch(String),
    LaunchFrom {
        app: String,
        rect: [i32; 4],
    },
    MotionTargets {
        page: Page,
        rects: Vec<(WindowId, [i32; 4])>,
    },
    BrowseApps {
        query: String,
        index: usize,
    },
    ArrangeApp {
        id: String,
        target: String,
        group: bool,
    },
    RenameFolder {
        id: String,
        name: String,
    },
    RemoveFromFolder(String),
    SaveDesk,
    RestoreDesk(usize),
    DeleteSavedDesk(usize),
    Search(String),
    OpenDocument(u32),
    PinDocument {
        id: u32,
        pinned: bool,
    },
    Compose(u32),
    RevokeAccess(ServiceAccess),
    RefreshHub,
    ToggleDevice(usize),
    ReorderPin {
        id: String,
        index: usize,
    },
    SetPinned {
        id: String,
        pinned: bool,
    },
    SetVertical(bool),
    SetGrid(u8),
    ReduceMotion(bool),
    HighContrast(bool),
    Dark(bool),
    LargeText(bool),
    AutoLockMinutes(u16),
    SetPointer {
        id: u32,
        options: PointerOptions,
    },
    TouchpadSpeed(i16),
    MouseSpeed(i16),
    NaturalScroll(bool),
    MouseNaturalScroll(bool),
    Tap(bool),
    DisableWhileTyping(bool),
    ThreeFingerDrag(bool),
    PenOnly(bool),
    Gestures(GestureBindings),
    WorkspaceSwipe(bool),
    EdgeWidth(u8),
    OverviewDelay(u16),
    FullscreenGestures(bool),
    ResetGestures,
    PinHub(bool),
    AutoHideShelf(bool),
    ScrollSpeed(u16),
    MouseScrollSpeed(u16),
    SetDeviceMode(DeviceMode),
    UseComponents(bool),
    SetComponent {
        id: String,
        enabled: bool,
    },
    PressWidget(components::WidgetPress),
    Annotate {
        select: bool,
    },
    Screenshot {
        target: CaptureTarget,
        annotate: bool,
    },
    AcceptAgent(u32),
    RevokeAgent(u32),
    AnswerAgent {
        connection: u32,
        id: u32,
        approved: bool,
    },
    InvokeAgent {
        connection: u32,
        id: String,
    },
    Lock,
    EndSession,
    RecoverShell,
    RevokeClipboardService,
    SetWifi(bool),
    ConnectNetwork(String),
    SelectOutput(String),
    SetBluetooth(bool),
    SetPowerSaver(bool),
    Suspend,
    SetVolume(u8),
    SetMuted(bool),
    SetBrightness(u8),
    SaveNote(String),
    AddTask(String),
    ToggleTask(usize),
    RemoveTask(usize),
    SetWidget {
        widget: Widget,
        index: Option<usize>,
    },
    WideWidget {
        widget: Widget,
        wide: bool,
    },
    Dismiss(u32),
    CopyNotification(u32),
    ShareNotification {
        connection: u32,
        id: u32,
    },
    NotificationAction {
        id: u32,
        key: String,
    },
    StopSharing,
    SendClipboard,
    ClipboardHistory(bool),
    SelectClip(u32),
    RemoveClip(u32),
    ClearClipHistory,
    ReceiveClipboard,
}

#[derive(Serialize, Deserialize)]
pub enum RemoteClipboard {
    Request,
    Offer(String),
    Ready,
    Closed,
    Received(String),
    Failed,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum RemoteInput {
    Connected(u32),
    Disconnected,
    MonitorLayout(Vec<[u16; 2]>),
    LayoutReady,
    Resize {
        width: u32,
        height: u32,
    },
    Key {
        code: u32,
        pressed: bool,
    },
    Button {
        code: u32,
        pressed: bool,
    },
    Motion {
        x: u32,
        y: u32,
    },
    Scroll {
        x: i32,
        y: i32,
    },
    Touch {
        id: u32,
        x: u32,
        y: u32,
        down: bool,
    },
    TouchCancel,
    TouchFrame,
    Pen {
        id: u8,
        x: u32,
        y: u32,
        down: bool,
        pressure: Option<u16>,
        tilt: Option<[i16; 2]>,
        rotation: Option<u16>,
        eraser: bool,
        barrel: bool,
    },
    PenOut(u8),
}
