import { createEffect, createRenderEffect, createSignal, onCleanup } from "solid-js";
import {
  PROTOCOL_VERSION, type Action, type Command, type ContextMenu, type Display, type Gesture,
  type Layout, type MotionRect, type Page, type PenSample, type SlotEntry, type Snapshot, type WidgetEntry, type Window, type WindowPreview, type Workspace,
} from "./protocol";

export * from "./protocol";

declare global {
  var __winnerboardUpdate: (snapshot: Snapshot) => void;
  var __winnerboardPosition: (position: number) => void;
  var __winnerboardCommand: (command: string) => void;
  var __winnerboardKey: (key: string) => void;
  var __winnerboardImeFocus: () => string;
  var __winnerboardIme: (preedit: string, commit: string, before: number, after: number) => void;
  var __winnerboardGesture: Gesture;
  var __winnerboardContext: ContextMenu;
  var __winnerboardPen: (
    phase: PenSample["phase"], x: number, y: number, time: number, pressure: number | null,
    tiltX: number | null, tiltY: number | null, rotation: number | null, distance: number | null,
    eraser: boolean, button: number | null, pressed: boolean | null,
  ) => boolean;
  var __winnerboardClock: (time: number) => void;
  var __winnerboardAppIcons: (entries: [string, number][]) => void;
  var __winnerboardPreviews: (() => string) | undefined;
  var __winnerboardList: (top: number, height: number, max: number, target: number, left: number, width: number) => void;
  var __winnerboardOffset: (offset: number) => void;
  var __winnerboardMotion: ((node: number, key: keyof MotionStyle | "", from: number, to: number, direct: boolean) => void) | undefined;
}

const motionKeys = ["translateX", "translateY", "width", "height", "scale", "scaleX", "scaleY", "opacity", "radius"] as const;
export type MotionStyle = Partial<Record<typeof motionKeys[number], number>>;

/** Bind to nodeRef. Only target changes cross into Rust; direct() lets a gesture take over. */
export function motion(target: () => MotionStyle, options: { from?: MotionStyle; direct?: () => boolean } = {}) {
  return (node: { id: number }) => {
    const set = globalThis.__winnerboardMotion;
    if (!set) return;
    const previous: MotionStyle = {};
    let direct = false;
    createRenderEffect(() => {
      const values = target();
      const immediate = options.direct?.() ?? false;
      for (const key of motionKeys) {
        const to = values[key];
        if (to == null || (previous[key] === to && direct === immediate)) continue;
        set(node.id, key, previous[key] ?? options.from?.[key] ?? to, to, immediate);
        previous[key] = to;
      }
      direct = immediate;
    });
    onCleanup(() => set(node.id, "", 0, 0, true));
  };
}

const [snapshot, setSnapshot] = createSignal<Snapshot>();
const [shelfPosition, setShelfPosition] = createSignal(0);
const [listOffset, setListOffset] = createSignal(0);
const [clock, setClock] = createSignal(new Date());
const [appIcons, setAppIcons] = createSignal(new Map<string, number>());
export const appTexture = (id: string) => appIcons().get(id);
export { clock, shelfPosition, listOffset, snapshot };

type Listener<T> = { handle?: T };

function listeners<T>() {
  // Dispatch keeps its original order even if a handler mounts or removes a slot.
  let stack: Listener<T>[] = [];
  function subscribe(handle: T) {
    const listener: Listener<T> = { handle };
    stack = [listener, ...stack];
    onCleanup(() => {
      listener.handle = undefined;
      stack = stack.filter(entry => entry !== listener);
    });
  }
  return [() => stack, subscribe] as const;
}

const [keyHandlers, onShellKey] = listeners<(key: string) => void>();
const [gestures, onShellGesture] = listeners<Gesture>();
const [contextMenus, onContextMenu] = listeners<ContextMenu>();
const [penHandlers, onPen] = listeners<(sample: PenSample) => boolean>();
const [previewProviders, onWindowPreviews] = listeners<() => readonly WindowPreview[]>();
export { onShellKey, onShellGesture, onContextMenu, onPen, onWindowPreviews };

function utf8Size(ch: string) {
  const code = ch.codePointAt(0)!;
  return code < 128 ? 1 : code < 2048 ? 2 : code < 65536 ? 3 : 4;
}

type Field = { id: string; text: string; x: number; y: number; limit: number };
type Editor = {
  instance: number;
  focus: () => Field | undefined;
  insert: (preedit: string, commit: string, before: number) => void;
  clear: () => void;
};
const editors: Editor[] = [];
let nextEditor = 0;
let activeEditor: Editor | undefined;
let activeField: string | undefined;

export function attachShell() {
  let gesture: Listener<Gesture> | null | undefined;
  let stroke: { handlers: ReturnType<typeof penHandlers>; consumed: boolean } | undefined;
  const hooks = {
    __winnerboardUpdate(next) {
      if (next.version !== PROTOCOL_VERSION) throw new Error("Unsupported WinnerBoard protocol version");
      if (next.sequence > (snapshot()?.sequence ?? 0)) setSnapshot(next);
    },
    __winnerboardPosition: setShelfPosition,
    __winnerboardOffset: setListOffset,
    __winnerboardClock: time => setClock(new Date(time)),
    __winnerboardAppIcons: entries => setAppIcons(new Map(entries)),
    __winnerboardKey: key => keyHandlers()[0]?.handle?.(key),
    __winnerboardPreviews() {
      const state = desktop();
      if (!state?.previews || state.page !== "overview") return "[]";
      return JSON.stringify(previewProviders()[0]?.handle?.().slice(0, 12) ?? []);
    },
    __winnerboardGesture(kind, x, y, ratio) {
      // A removed slot must not pass the rest of a drag or pinch to another slot.
      if (kind === "down" || (kind === "zoom" && gesture === undefined)) {
        gesture = gestures().find(({ handle }) => handle?.(kind, x, y, ratio));
        if (!gesture && kind === "zoom") gesture = null;
        return !!gesture;
      }
      const owner = gesture;
      if (kind === "drop" || kind === "cancel" || kind === "zoomEnd") gesture = undefined;
      return owner?.handle?.(kind, x, y, ratio) ?? false;
    },
    __winnerboardContext(...args) {
      return contextMenus().some(({ handle }) => handle?.(...args));
    },
    __winnerboardPen(phase, x, y, time, pressure, tiltX, tiltY, rotation, distance, eraser, button, pressed) {
      if (phase === "down") stroke = { handlers: penHandlers(), consumed: false };
      const contact = stroke;
      if (phase === "up" || phase === "cancel" || phase === "leave") stroke = undefined;
      if (!contact && (phase === "move" || phase === "up" || phase === "cancel")) return false;
      const handlers = contact?.handlers ?? penHandlers();
      if (!handlers.length) return false;
      const sample: PenSample = { phase, x, y, time, pressure, tiltX, tiltY, rotation, distance, eraser, button, pressed };
      const owner = handlers.findIndex(({ handle }) => handle?.(sample));
      if (contact && !contact.consumed && owner >= 0) {
        contact.handlers = handlers.slice(0, owner + 1);
        contact.consumed = true;
      }
      return owner >= 0 || contact?.consumed === true;
    },
    __winnerboardImeFocus() {
      for (let i = editors.length - 1; i >= 0; i--) {
        const editor = editors[i]!;
        const field = editor.focus();
        if (!field) continue;
        if (editor !== activeEditor || field.id !== activeField) activeEditor?.clear();
        activeEditor = editor;
        activeField = field.id;
        return JSON.stringify([`${editor.instance}:${field.id}`, field.text, field.x, field.y, 2, 23]);
      }
      activeEditor?.clear();
      activeEditor = undefined;
      activeField = undefined;
      return "";
    },
    __winnerboardIme(preedit, commit, before) {
      if (activeEditor && activeEditor.focus()?.id === activeField) activeEditor.insert(preedit, commit, before);
    },
  } satisfies Partial<typeof globalThis>;
  const names = Object.keys(hooks);
  if (names.some(name => Reflect.has(globalThis, name))) throw new Error("A Shell is already attached");
  Object.assign(globalThis, hooks);
  onCleanup(() => {
    for (const name of names) Reflect.deleteProperty(globalThis, name);
    setSnapshot(undefined);
    setShelfPosition(0);
    setListOffset(0);
    setAppIcons(new Map());
  });
}

export function textField(
  focus: () => Field | undefined,
  update: (text: string) => void,
) {
  const [composing, setComposing] = createSignal("");
  const insert = (preedit: string, commit: string, before: number) => {
    const field = focus();
    if (!field) return;
    const chars = Array.from(field.text);
    while (chars.length && before > 0) before -= utf8Size(chars.pop()!);
    if (before !== 0) return;
    const text = [...chars, ...Array.from(commit.replace(/[\u0000-\u001f\u007f]/g, ""))].slice(0, field.limit).join("");
    if (text !== field.text) update(text);
    setComposing(preedit);
  };
  const editor = { instance: ++nextEditor, focus, insert, clear: () => setComposing("") };
  editors.push(editor);
  let id: string | undefined;
  createEffect(() => {
    const next = focus()?.id;
    if (id !== next) setComposing("");
    id = next;
  });
  onCleanup(() => {
    editors.splice(editors.indexOf(editor), 1);
    if (activeEditor === editor) {
      activeEditor = undefined;
      activeField = undefined;
    }
  });
  return {
    composing,
    key(key: string) {
      const field = focus();
      if (!field) return false;
      if (key === "Backspace") update(Array.from(field.text).slice(0, -1).join(""));
      else if (Array.from(key).length === 1) insert("", key, 0);
      else return false;
      return true;
    },
  };
}

export function setList(top: number, height: number, max: number, target: number, left: number, width: number) {
  globalThis.__winnerboardList(top, height, max, target, left, width);
}

export function desktop() {
  return snapshot()?.desktop;
}

export function slotEntry(location: Page | "shelf"): SlotEntry | undefined {
  for (const { entry } of desktop()?.components ?? []) {
    if (entry.mount === "slot" && entry.location === location) return entry;
  }
}

export function widgetEntries(location: WidgetEntry["location"]) {
  return desktop()?.components.flatMap(({ entry }) =>
    entry.mount === "widget" && entry.location === location ? [entry] : []) ?? [];
}

export function pressWidget(entry: WidgetEntry, button = entry.buttons?.[0]?.id) {
  const widget = desktop()?.components.find(c => c.entry === entry);
  if (widget?.instance != null && button && entry.buttons?.some(b => b.id === button)) {
    request({ pressWidget: { id: widget.id, instance: widget.instance, button } });
  }
}

export function theme() {
  const entry = desktop()?.components.find(c => c.entry.mount === "theme")?.entry;
  return entry?.mount === "theme" ? entry : undefined;
}

export function accent() {
  return theme()?.accent ?? "teal";
}

export function accentStyle(selected: boolean, tint = false) {
  if (!selected || desktop()?.settings.highContrast) return;
  const rgb = accent();
  if (typeof rgb === "string") return;
  // The same signed color sits under dark text on rows and white text on buttons.
  const scale = tint ? 0.24 : Math.min(1, 115 / Math.max(1, ...rgb));
  return { bgColor: "#" + rgb.map(c => Math.round((tint ? 194 : 0) + scale * c).toString(16).padStart(2, "0")).join("") };
}

export function workspaces(): readonly Workspace[] {
  return snapshot()?.session.workspaces ?? [];
}

export function activeDisplay() {
  const state = snapshot();
  return state?.session.displays.find(d => d.id === state.scope.display);
}

export function displays(): readonly Display[] {
  return snapshot()?.session.displays ?? [];
}

export function activeWorkspace() {
  return workspaces().find(w => w.id === activeDisplay()?.workspace);
}

export function focusedWindow() {
  const state = snapshot();
  return state?.session.seats.find(seat => seat.id === state.scope.seat)?.focus;
}

export function request(action: Action) {
  const state = snapshot();
  if (state) {
    globalThis.__winnerboardCommand(JSON.stringify({ version: state.version, scope: state.scope, action } satisfies Command));
  }
}

/** Convert a slot's viewport coordinates to the active output's usable logical space. */
export function motionRect(viewport: { w: number; h: number }, x: number, y: number, w: number, h: number): MotionRect {
  const usable = activeDisplay()?.usable;
  const sx = (usable?.[2] ?? viewport.w) / viewport.w;
  const sy = (usable?.[3] ?? viewport.h) / viewport.h;
  const left = Math.round(x * sx);
  const top = Math.round(y * sy);
  return [left, top, Math.round((x + w) * sx) - left, Math.round((y + h) * sy) - top];
}

export function activateWorkspace(workspace: Workspace) {
  request({ activateWorkspace: workspace.id });
}

export function focusWindow(window: Window) {
  request({ focusWindow: window.id });
}

export function showPage(page: Page) {
  request({ showPage: page });
}

export function setLayout(workspace: Workspace, layout: Layout) {
  request({ setLayout: { workspace: workspace.id, layout } });
}
