import "./main";
import { createRoot } from "solid-js";
import { jump, spring } from "@pocketjs/framework/animation";
import { useViewport } from "@pocketjs/framework/solid/components";
import { COMPONENT_SDK_VERSION, DEFAULT_GESTURES, PROTOCOL_VERSION, listOffset, type Action, type Desktop } from "@winnerboard/sdk";

const { w, h } = createRoot(dispose => {
  const size = useViewport()();
  dispose();
  return size;
});
const size: [number, number] = [w, h];
const components: Desktop["components"] = [{
  id: "preview.viewport", version: 1, minSdk: COMPONENT_SDK_VERSION, maxSdk: COMPONENT_SDK_VERSION, minWidth: 320, maxWidth: 1024,
  inputs: ["pointer", "touch", "keyboard"], permissions: [],
  entry: { mount: "widget", location: "home", title: "Viewport", value: w + " × " + h },
}];
let desktop: Desktop = {
  page: "desktop", agent: null, agentTasks: [], agentPrompt: null, agentCommands: [], components, componentsAvailable: true,
  canAnnotate: false, captureWindow: null, keyboardHeight: 0, shelfHidden: false, previews: false, switcher: null, snapSuggestion: null,
  apps: [{ id: "preview-files", name: "Files", keywords: "", startupClass: null, icon: null }],
  appPage: null, frequent: [], folders: [], savedDesks: [],
  settings: {
    deviceMode: "auto", useComponents: true, disabledComponents: [], vertical: false, grid: 4,
    reduceMotion: false, highContrast: false, dark: false, largeText: false,
    autoLockMinutes: 0, touchpadSpeed: 0, mouseSpeed: 0, naturalScroll: true, mouseNaturalScroll: false,
    tap: true, disableWhileTyping: true, threeFingerDrag: false, penOnly: false, workspaceSwipe: false,
    gestures: DEFAULT_GESTURES, edgeWidth: 16, overviewDelay: 300, fullscreenGestures: true, pinHub: false, autoHideShelf: false,
    scrollSpeed: 100, mouseScrollSpeed: 100, restoreSession: false, pinned: ["preview-files"], recent: [], note: "", tasks: [],
    widgets: ["calendar", "tasks", "note"], wideWidgets: [],
  },
  notifications: [{ id: 1, app: "WinnerBoard", summary: "Preview ready", body: "", actions: [], urgency: 1, progress: null }],
  notificationsAvailable: true, battery: 82, charging: false, temperature: null, constrained: false, tabletMode: false,
  connection: "Wi-Fi", volume: 50, muted: false, brightness: 75, sharing: false, remoteControl: false, rdpSession: false,
  clipboardAvailable: false, clipboardService: false, clipboardHistoryEnabled: false, clipboardHistory: [],
  canLock: false, canControlSystem: false, canLaunch: false, canSearchContacts: false,
  canNetwork: false, canDragThree: false, pointers: [], canSearchFiles: false,
  system: { wifi: null, bluetooth: null, powerSaver: null, suspend: false, networks: [], outputs: [] },
  documents: [], contacts: [], query: "", hubAvailable: false,
  hubWidth: 0, canPinHub: w >= 960 && h >= 480,
  hub: { weather: null, devices: [], agents: [] }, message: null,
};

let sequence = 0;
function publish() {
  globalThis.__winnerboardUpdate({
    version: PROTOCOL_VERSION, sequence: ++sequence, scope: { session: 1, display: 1, seat: 1 }, desktop,
    session: {
      id: 1, displays: [{ id: 1, kind: "virtual", size, logical: size, position: [0, 0], usable: [0, 0, w, h], scale: 100, rotation: 0, refresh: 60000, workspace: 1 }],
      seats: [{ id: 1, display: 1, focus: null }],
      workspaces: [{ id: 1, name: "Desk 1", layout: null, windows: [] }],
    },
  });
}

globalThis.__winnerboardMotion = (node, key, from, to, direct) => {
  if (!key) return;
  if (direct || desktop.settings.reduceMotion || from === to) jump(node, key, to);
  else spring(node, key, to);
};
globalThis.__winnerboardList = (_, __, max, target) => {
  globalThis.__winnerboardOffset(Math.min(max, target < 0 ? listOffset() : target));
};
globalThis.__winnerboardCommand = command => {
  const { action }: { action: Action } = JSON.parse(command);
  if (action === "resetGestures") {
    desktop = { ...desktop, settings: { ...desktop.settings, gestures: DEFAULT_GESTURES, edgeWidth: 16, overviewDelay: 300, fullscreenGestures: true, workspaceSwipe: false } };
  } else if (typeof action === "string") return;
  else if ("useComponents" in action || "setComponent" in action) {
    const disabled = new Set(desktop.settings.disabledComponents);
    if ("setComponent" in action) {
      const { id, enabled } = action.setComponent;
      if (enabled) disabled.delete(id);
      else disabled.add(id);
    }
    const useComponents = "useComponents" in action ? action.useComponents : desktop.settings.useComponents;
    desktop = { ...desktop, components: components.filter(c => useComponents && !disabled.has(c.id)),
      settings: { ...desktop.settings, useComponents, disabledComponents: [...disabled] } };
  }
  else if ("pinHub" in action) {
    desktop = { ...desktop, hubWidth: action.pinHub && desktop.canPinHub ? 360 : 0, settings: { ...desktop.settings, ...action } };
  } else if ("showPage" in action) desktop = { ...desktop, page: action.showPage };
  else if ("launch" in action || "launchFrom" in action) desktop = { ...desktop, page: "desktop" };
  else if ("dismiss" in action) desktop = { ...desktop, notifications: desktop.notifications.filter(n => n.id !== action.dismiss) };
  else if ("setVolume" in action) desktop = { ...desktop, volume: action.setVolume };
  else if ("setMuted" in action) desktop = { ...desktop, muted: action.setMuted };
  else if ("setBrightness" in action) desktop = { ...desktop, brightness: action.setBrightness };
  else if ("dark" in action || "highContrast" in action || "largeText" in action || "reduceMotion" in action
    || "autoHideShelf" in action || "scrollSpeed" in action || "mouseScrollSpeed" in action
    || "gestures" in action || "workspaceSwipe" in action || "edgeWidth" in action || "overviewDelay" in action || "fullscreenGestures" in action) {
    desktop = { ...desktop, settings: { ...desktop.settings, ...action } };
  } else return;
  publish();
};
publish();
