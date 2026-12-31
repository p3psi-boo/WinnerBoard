export const PROTOCOL_VERSION = 1;
export const COMPONENT_SDK_VERSION = 1;
export const AGENT_PERMISSIONS = ["status", "desks", "windows", "display", "tasks", "commands"] as const;
export type AgentPermission = typeof AGENT_PERMISSIONS[number];

export type Layout = "floating" | "split" | "columns" | "rows" | "tiled";
export type Page = "desktop" | "home" | "launcher" | "overview" | "hub" | "controls" | "notifications" | "desks" | "settings" | "pen";
export type Widget = "calendar" | "tasks" | "note" | "recent" | "documents" | "workspaces" | "weather" | "homeAssistant" | "agents";

export interface Display {
  readonly id: number;
  readonly kind: "nested" | "physical" | "virtual" | "remote";
  readonly size: [number, number];
  readonly logical: [number, number];
  readonly usable: [x: number, y: number, width: number, height: number];
  readonly scale: number;
  readonly rotation: number;
  readonly refresh: number;
  readonly workspace: number;
}

export interface Window {
  readonly id: number;
  readonly identifier: string;
  readonly title: string;
  readonly appId: string | null;
  readonly desktopId: string | null;
  readonly maximized: boolean;
  readonly minimized: boolean;
  readonly fullscreen: boolean;
  readonly canMaximize: boolean;
}

export type WindowPreview = readonly [
  window: Window["id"], x: number, y: number, width: number, height: number, clipTop: number, clipBottom: number,
];

export interface Workspace {
  readonly id: number;
  readonly name: string;
  readonly layout: Layout | null;
  readonly windows: readonly Window[];
}

export interface App {
  readonly id: string;
  readonly name: string;
  readonly keywords: string;
  readonly startupClass: string | null;
  readonly icon: string | null;
}

export type ComponentEntry =
  | {
      readonly mount: "theme";
      readonly accent: "teal" | "indigo" | "amber";
      readonly dark: boolean;
      readonly largeText: boolean;
      readonly reduceMotion: boolean;
      readonly highContrast: boolean;
      readonly fontFamily?: "sans" | "serif" | "monospace";
      readonly symbolicIcons?: boolean;
      readonly cornerRadius?: number;
      readonly touchSize?: 44 | 45 | 46 | 47 | 48;
      readonly springPercent?: number;
      readonly motionCurve?: "smooth" | "spring";
    }
  | {
      readonly mount: "widget";
      readonly location: "home" | "hub" | "shelf" | "notifications";
      readonly title: string;
      readonly value: string;
    }
  | { readonly mount: "layout"; readonly columns: number; readonly gap: number };

interface ComponentMetadata {
  readonly id: string;
  readonly version: number;
  readonly minSdk: number;
  readonly maxSdk: number;
  readonly minWidth: number;
  readonly maxWidth: number;
  readonly inputs: readonly ("pointer" | "keyboard" | "touch" | "pen")[];
}

type StaticComponent = ComponentMetadata & {
  readonly permissions: readonly [];
  readonly entry: ComponentEntry & { readonly program?: never };
};

type ComputeWidget<Program> = ComponentMetadata & {
  readonly permissions: readonly ["compute"];
  readonly entry: WidgetEntry & Program;
};

export type WidgetEntry = Extract<ComponentEntry, { mount: "widget" }>;
export type Component = StaticComponent | ComputeWidget<{ readonly program?: never }>;
export type ComponentManifest = StaticComponent | ComputeWidget<{ readonly program: string }>;

export type ServiceAccess = "launch" | "documents" | "contacts" | "system" | "network" | "hub" | "annotations" | "previews";

export interface Desktop {
  readonly page: Page;
  readonly agent: { id: number; pid: number; allowed: boolean; permissions: readonly AgentPermission[] } | null;
  readonly agentTasks: readonly [string, string, number | null][];
  readonly agentCommands: readonly [string, string][];
  readonly components: readonly Component[];
  readonly componentsAvailable: boolean;
  readonly canAnnotate: boolean;
  readonly keyboardHeight: number;
  readonly previews: boolean;
  readonly apps: readonly App[];
  readonly appPage: { readonly query: string; readonly index: number; readonly pages: number; readonly count: number } | null;
  readonly settings: {
    readonly deviceMode: "auto" | "compact" | "desktop" | "paper";
    readonly useComponents: boolean;
    readonly vertical: boolean;
    readonly grid: number;
    readonly reduceMotion: boolean;
    readonly highContrast: boolean;
    readonly dark: boolean;
    readonly largeText: boolean;
    readonly autoLockMinutes: number;
    readonly touchpadSpeed: number;
    readonly mouseSpeed: number;
    readonly naturalScroll: boolean;
    readonly mouseNaturalScroll: boolean;
    readonly tap: boolean;
    readonly disableWhileTyping: boolean;
    readonly threeFingerDrag: boolean;
    readonly penOnly: boolean;
    readonly workspaceSwipe: boolean;
    readonly edgeWidth: number;
    readonly overviewDelay: number;
    readonly fullscreenGestures: boolean;
    readonly pinHub: boolean;
    readonly scrollSpeed: number;
    readonly mouseScrollSpeed: number;
    readonly restoreSession: boolean;
    readonly pinned: readonly string[];
    readonly recent: readonly string[];
    readonly note: string;
    readonly tasks: readonly [string, boolean][];
    readonly widgets: readonly Widget[];
    readonly wideWidgets: readonly Widget[];
  };
  readonly notifications: readonly {
    id: number;
    app: string;
    summary: string;
    body: string;
    actions: [string, string][];
    urgency: number;
    progress: number | null;
  }[];
  readonly notificationsAvailable: boolean;
  readonly battery: number | null;
  readonly charging: boolean;
  readonly temperature: number | null;
  readonly constrained: boolean;
  readonly connection: string | null;
  readonly volume: number | null;
  readonly muted: boolean;
  readonly brightness: number | null;
  readonly sharing: boolean;
  readonly remoteControl: boolean;
  readonly rdpSession: boolean;
  readonly clipboardAvailable: boolean;
  readonly clipboardService: boolean;
  readonly canLock: boolean;
  readonly canControlSystem: boolean;
  readonly canLaunch: boolean;
  readonly canSearchContacts: boolean;
  readonly canNetwork: boolean;
  readonly canDragThree: boolean;
  readonly canSearchFiles: boolean;
  readonly system: { wifi: boolean | null; bluetooth: boolean | null; powerSaver: boolean | null; suspend: boolean };
  readonly documents: readonly { id: number; name: string; folder: string }[];
  readonly contacts: readonly { id: number; name: string; email: string }[];
  readonly query: string;
  readonly hubAvailable: boolean;
  readonly hubWidth: number;
  readonly canPinHub: boolean;
  readonly hub: {
    weather: string | null;
    devices: readonly [string, string, boolean][];
    agents: readonly [string, string, number | null][];
  };
  readonly message: string | null;
}

export interface Scope {
  readonly session: number;
  readonly display: number;
  readonly seat: number;
}

export interface Snapshot {
  readonly version: typeof PROTOCOL_VERSION;
  readonly sequence: number;
  readonly scope: Scope;
  readonly desktop: Desktop;
  readonly session: {
    readonly id: number;
    readonly displays: readonly Display[];
    readonly seats: readonly { id: number; display: number; focus: number | null }[];
    readonly workspaces: readonly Workspace[];
  };
}

export interface Command<A = Action> {
  readonly version: typeof PROTOCOL_VERSION;
  readonly scope: Scope;
  readonly action: A;
}

export type MotionRect = [x: number, y: number, width: number, height: number];

export type Action =
  | { setDeviceMode: Desktop["settings"]["deviceMode"] }
  | { useComponents: boolean }
  | { acceptAgent: number }
  | { revokeAgent: number }
  | { invokeAgent: { connection: number; id: string } }
  | { revokeAccess: ServiceAccess }
  | { annotate: { select: boolean } }
  | { activateWorkspace: number }
  | { createDesk: string }
  | { renameDesk: { id: number; name: string } }
  | { reorderDesk: { id: number; index: number } }
  | { removeDesk: number }
  | "undoLayout"
  | { createDisplay: { workspace: number; size: [number, number] } }
  | { setDisplay: Pick<Display, "id" | "size" | "rotation" | "scale"> & Partial<Pick<Display, "refresh">> }
  | { removeDisplay: number }
  | { assignDisplay: { id: number; workspace: number } }
  | { focusWindow: number }
  | { shelfWindow: number }
  | { toggleMaximize: number }
  | { exitFullscreen: number }
  | { panelBounds: { page: Page; rect: [number, number, number, number]; radius: number } }
  | { moveWindow: { window: number; workspace: number } }
  | { closeWindow: number }
  | { setLayout: { workspace: number; layout: Layout } }
  | { showPage: Page }
  | { launch: string }
  | { launchFrom: { app: string; rect: MotionRect } }
  | { motionTargets: { page: "desktop" | "overview"; rects: [number, MotionRect][] } }
  | { search: string }
  | { browseApps: { query: string; index: number } }
  | { compose: number }
  | { openDocument: number }
  | { reorderPin: { id: string; index: number } }
  | { setPinned: { id: string; pinned: boolean } }
  | { setVertical: boolean }
  | { setGrid: number }
  | { reduceMotion: boolean }
  | { highContrast: boolean }
  | { largeText: boolean }
  | { dark: boolean }
  | { autoLockMinutes: number }
  | { touchpadSpeed: number }
  | { mouseSpeed: number }
  | { naturalScroll: boolean }
  | { mouseNaturalScroll: boolean }
  | { tap: boolean }
  | { disableWhileTyping: boolean }
  | { threeFingerDrag: boolean }
  | { penOnly: boolean }
  | { workspaceSwipe: boolean }
  | { edgeWidth: number }
  | { overviewDelay: number }
  | { fullscreenGestures: boolean }
  | "resetGestures"
  | { pinHub: boolean }
  | { scrollSpeed: number }
  | { mouseScrollSpeed: number }
  | { restoreSession: boolean }
  | { setWifi: boolean }
  | { setBluetooth: boolean }
  | { setPowerSaver: boolean }
  | "lock" | "suspend" | "endSession" | "recoverShell" | "revokeClipboardService"
  | { setVolume: number }
  | { setMuted: boolean }
  | { setBrightness: number }
  | { saveNote: string }
  | { addTask: string }
  | { removeTask: number }
  | { toggleTask: number }
  | { setWidget: { widget: Widget; index: number | null } }
  | { wideWidget: { widget: Widget; wide: boolean } }
  | "refreshHub"
  | { toggleDevice: number }
  | { dismiss: number }
  | { copyNotification: number }
  | { notificationAction: { id: number; key: string } }
  | "sendClipboard" | "receiveClipboard" | "stopSharing";

export type AgentAction =
  | { agentCommands: readonly (readonly [string, string])[] }
  | Extract<Action, { activateWorkspace: number } | { focusWindow: number } | { createDisplay: unknown }>
  | { agentTask: { name: string; status: string; progress: number | null } };

export interface AgentSnapshot {
  readonly version: typeof PROTOCOL_VERSION;
  readonly sequence: number;
  readonly scope: Readonly<Scope>;
  readonly permissions: readonly AgentPermission[];
  readonly status?: Pick<Desktop, "battery" | "charging" | "connection">;
  readonly desks?: readonly (Pick<Workspace, "id" | "name"> & { readonly active: boolean })[];
  readonly windows?: readonly Pick<Window, "id" | "title">[];
}

export type Gesture = (kind: "down" | "drag" | "drop" | "cancel" | "zoom" | "zoomEnd", x: number, y: number, ratio: number) => boolean;
export type ContextMenu = (x: number, y: number, source: "pointer" | "touch" | "pen") => boolean;

export interface PenSample {
  readonly phase: "down" | "move" | "up" | "cancel" | "hover" | "leave" | "button";
  readonly x: number;
  readonly y: number;
  readonly time: number;
  readonly pressure: number | null;
  readonly tiltX: number | null;
  readonly tiltY: number | null;
  readonly rotation: number | null;
  readonly distance: number | null;
  readonly eraser: boolean;
  readonly button: number | null;
  readonly pressed: boolean | null;
}
