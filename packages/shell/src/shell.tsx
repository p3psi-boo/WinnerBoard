import { For, Match, Show, Switch, createEffect, createMemo, createSignal, untrack, type Component } from "solid-js";
import { Image, Text, View, useViewport } from "@pocketjs/framework/solid/components";
import {
  accent, activateWorkspace, activeDisplay, activeWorkspace, attachShell, clock, desktop, displays, focusWindow, focusedWindow,
  motion, motionRect, onContextMenu, onShellGesture, onShellKey, pressWidget, request, shelfPosition, showPage, slotEntry, theme, widgetEntries,
  workspaces, type MotionRect, type Page, type SlotEntry,
} from "@winnerboard/sdk";
import { AccentFill, AppIcon, Icon, TouchButton, touchStyle } from "@winnerboard/ui";
import {
  type Area, Capture, Controls, Desks, Hub, Launcher, Notifications, Options, PenTools, Settings, Shortcuts, WidgetCard,
  WindowList, appKey, clip, controlsHeight, launcherHeight, noticeCount, openSettings, showGroup,
} from "@winnerboard/widgets";

const panels = {
  launcher: { title: "Launcher", width: 516, height: 496 },
  shelfMenu: { title: "Shelf", width: 300, height: 460 },
  clipboard: { title: "Clipboard", width: 396, height: 556 },
  files: { title: "Recent files", width: 396, height: 512 },
  capture: { title: "Screen capture", width: 360, height: 360 },
  shortcuts: { title: "Keyboard shortcuts", width: 520, height: 560 },
  overview: { title: "Overview", width: 880, height: 640 },
  notifications: { title: "Notifications", width: 392, height: 372 },
  hub: { title: "Personal Hub", width: 648, height: 690 },
  controls: { title: "Quick settings", width: 360, height: 552 },
  pen: { title: "Pen tools", width: 328, height: 360 },
  settings: { title: "Settings", width: 482, height: 568 },
  desks: { title: "Desks", width: 414, height: 498 },
};

function time() {
  return String(clock().getHours()).padStart(2, "0") + ":" + String(clock().getMinutes()).padStart(2, "0");
}

function date() {
  const weekday = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
  const month = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
  return weekday[clock().getDay()] + ", " + month[clock().getMonth()] + " " + clock().getDate();
}

function toggle(page: Page) {
  showPage(desktop()?.page === page ? "desktop" : page);
}

export type Task = { id: string; name: string; windows: number[] };

function deskTasks(): Task[] {
  const state = desktop();
  if (!state) return [];
  const running = new Map<string, Task>();
  const spaces = workspaces().filter(w => !displays().some(d => d.workspace === w.id && d.id !== activeDisplay()?.id))
    .sort((a, b) => Number(b.id === activeWorkspace()?.id) - Number(a.id === activeWorkspace()?.id));
  for (const workspace of spaces) {
    for (const window of workspace.windows) {
      const id = appKey(window);
      const entry = running.get(id);
      if (entry) entry.windows.push(window.id);
      else running.set(id, { id, name: window.title, windows: [window.id] });
    }
  }
  const entries = state.settings.pinned.flatMap(id => {
    const app = state.apps.find(a => a.id === id);
    if (!app) return [];
    const windows = running.get(id)?.windows ?? [];
    running.delete(id);
    return [{ id, name: app.name, windows }];
  });
  return [...entries, ...[...running.values()].sort((a, b) => Math.min(...a.windows) - Math.min(...b.windows))];
}

const [menu, setMenu] = createSignal<{ x: number; id?: string; overflow?: number }>({ x: 0 });

function shelfActions(tasks: Task[]) {
  const state = desktop()!;
  const { id, overflow } = menu();
  const task = tasks.find(t => t.id === id);
  if (overflow != null && overflow < tasks.length) {
    return tasks.slice(overflow).map(item => ({
      app: item.id,
      title: state.apps.find(a => a.id === item.id)?.name ?? item.name,
      value: item.windows.length > 1 ? item.windows.length + " windows" : undefined,
      run: () => {
        if (item.windows.length > 1) showGroup(item.id);
        else if (item.windows.length) request({ focusWindow: item.windows[0] });
        else request({ launch: item.id });
      },
    }));
  }
  if (!task) return [
    { title: "Auto-hide shelf", checked: state.settings.autoHideShelf, run: () => request({ autoHideShelf: !state.settings.autoHideShelf }) },
    { title: "Desks & shelf", icon: "settings" as const, run: () => openSettings("Desks & shelf") },
  ];
  const pinned = state.settings.pinned.includes(task.id);
  const canLaunch = state.canLaunch && state.apps.some(app => app.id === task.id);
  const actions: { title: string; run: () => void }[] = [];
  if (canLaunch) actions.push(
    { title: "New window", run: () => request({ launch: task.id }) },
    { title: pinned ? "Unpin" : "Pin to shelf", run: () => {
      request({ setPinned: { id: task.id, pinned: !pinned } });
      showPage("desktop");
    } },
  );
  if (task.windows.length) {
    actions.push({ title: task.windows.length > 1 ? "Show windows" : "Show window", run: () => {
      if (task.windows.length > 1) showGroup(task.id);
      else request({ focusWindow: task.windows[0] });
    } });
    actions.push({ title: task.windows.length > 1 ? "Close all windows" : "Close window", run: () => {
      for (const id of task.windows) request({ closeWindow: id });
      showPage("desktop");
    } });
  }
  return actions;
}

function openTask(task: Task, rect: MotionRect) {
  if (task.windows.length > 1) showGroup(task.id);
  else if (task.windows.length) request({ shelfWindow: task.windows[0] });
  else request({ launchFrom: { app: task.id, rect } });
}

function clipboardItems() {
  const state = desktop()!;
  if (state.sharing || state.remoteControl || state.rdpSession) return [{ title: "Unavailable while sharing" }];
  const clips = state.clipboardHistory;
  return [
    ...clips.map(([id, text]) => ({
      title: text, run: () => request({ selectClip: id }), action: { icon: "close" as const, run: () => request({ removeClip: id }) },
    })),
    ...clips.length ? [{ title: "Clear all", run: () => request("clearClipHistory") }] : [],
    { title: "Clipboard history", checked: state.clipboardHistoryEnabled,
      value: !state.clipboardHistoryEnabled ? "Off for this session" : clips.length ? "Select, then paste with Ctrl + V" : "No copied text yet",
      run: () => request({ clipboardHistory: !state.clipboardHistoryEnabled }) },
  ];
}

function fileItems() {
  const state = desktop()!;
  if (!state.documents.length) return [{ title: state.canSearchFiles ? "No recent files" : "File access is off" }];
  return state.documents.map(({ id, name, folder, pinned }) => ({
    title: name, icon: "files" as const, value: (pinned ? "Pinned · " : "") + folder,
    run: state.canLaunch ? () => request({ openDocument: id }) : undefined,
    action: { icon: "pin" as const, selected: pinned, run: () => request({ pinDocument: { id, pinned: !pinned } }) },
  }));
}

function SignedSlot(props: { entry: SlotEntry; width: number; height: number; restore?: () => void }) {
  const [selected, select] = createSignal(0);
  const entries = createMemo(() => {
    const result: { label: string; run?: () => void }[] = [];
    const state = desktop();
    if (!state) return result;
    const location = props.entry.location;
    for (const item of props.entry.items) {
      switch (item.kind) {
        case "page": {
          const page = item.page;
          result.push({ label: page === "home" ? "Home" : panels[page].title, run: () => toggle(page) });
          break;
        }
        case "pinned":
          for (const id of state.settings.pinned) {
            const app = state.apps.find(a => a.id === id);
            if (app && state.canLaunch) result.push({ label: app.name, run: () => request({ launch: id }) });
          }
          break;
        case "running":
        case "workspaces":
          for (const desk of workspaces()) {
            if (displays().some(d => d.workspace === desk.id && d.id !== activeDisplay()?.id)) continue;
            if (item.kind === "workspaces") result.push({ label: desk.name, run: () => activateWorkspace(desk) });
            else for (const w of desk.windows) result.push({ label: w.title, run: () => focusWindow(w) });
          }
          break;
        case "widgets":
          if (location === "home" || location === "hub" || location === "notifications" || location === "shelf") {
            for (const widget of widgetEntries(location)) {
              const label = widget.title + ": " + widget.value;
              if (!widget.buttons?.length) result.push({ label });
              else for (const b of widget.buttons) result.push({
                label: b.label + " · " + label, run: () => pressWidget(widget, b.id),
              });
            }
          }
      }
    }
    if (props.restore) result.push({ label: "Default", run: props.restore });
    return result;
  });
  const row = () => desktop()?.settings.largeText && props.height >= 64 ? 64 : 52;
  const columns = () => Math.min(props.entry.columns, Math.max(1, Math.floor(props.width / 112)));
  const capacity = () => columns() * Math.max(1, Math.floor(props.height / row()));
  const overflow = () => entries().length > capacity();
  const size = () => Math.max(1, capacity() - Number(overflow()));
  const index = () => selected() < entries().length ? selected() : 0;
  const start = () => Math.floor(index() / size()) * size();
  const turn = (step: number) => {
    const pages = Math.ceil(entries().length / size());
    if (pages) select(((start() / size() + step + pages) % pages) * size());
  };
  if (props.restore) onShellKey(key => {
    const length = entries().length;
    if (!length) return;
    if (key === "Enter" || key === " ") return entries()[index()]?.run?.();
    if (key === "PageUp" || key === "PageDown") return turn(key === "PageUp" ? -1 : 1);
    const step = key === "ArrowDown" ? columns() : key === "ArrowUp" ? -columns()
      : key === "ArrowRight" || key === "Tab" ? 1 : key === "ArrowLeft" || key === "Backtab" ? -1 : 0;
    if (step) select(((index() + step) % length + length) % length);
  });
  const visible = createMemo(() => {
    const buttons = entries().slice(start(), start() + size());
    if (overflow()) buttons.push({ label: "More", run: () => turn(1) });
    return buttons;
  });
  const width = () => Math.floor(props.width / (capacity() === 1 && overflow() ? 2 : columns()));
  return (
    <View class="overflow-hidden" style={{ width: props.width, height: props.height }}>
      <For each={visible()}>{(entry, i) => (
        <View class="absolute top-0 left-0 justify-center" style={{ width: width(), height: row(),
          translateX: i() % (capacity() === 1 ? 2 : columns()) * width(),
          translateY: capacity() === 1 ? 0 : Math.floor(i() / columns()) * row() }}>
          <Show when={entry.run} fallback={
            <Text class={desktop()?.settings.dark ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>{clip(entry.label, width() - 8)}</Text>
          }>
            {run => <TouchButton label={clip(entry.label, width() - 24)} selected={!!props.restore && i() + start() === index()} onPress={run()} />}
          </Show>
        </View>
      )}</For>
    </View>
  );
}

function Wallpaper(props: { tasks: Task[]; hubWidth: number }) {
  const viewport = useViewport();
  const width = () => Math.max(viewport().w, Math.round(viewport().h * 1.38));
  const tall = () => viewport().w < viewport().h;
  const dark = () => desktop()?.settings.dark;
  const shortcuts = createMemo(() => {
    const state = desktop();
    if (!state || (state.page !== "home" && (state.page !== "desktop"
      || activeWorkspace()?.windows.some(window => !window.minimized)))) return [];
    const tasks = props.tasks.slice();
    for (const id of [...state.settings.recent, "winnerboard-ink"]) {
      const app = state.apps.find(app => app.id === id);
      if (app && !tasks.some(task => task.id === id)) tasks.push({ id, name: app.name, windows: [] });
    }
    const available = viewport().w * 0.86 - (state.page === "desktop" ? props.hubWidth : 0);
    return tasks.slice(0, Math.min(6, Math.floor((available + 8) / 96)));
  });
  const rows = () => Math.floor((viewport().h - 244) / 84);
  const cards = createMemo(() => widgetEntries("home").slice(0,
    shortcuts().length && rows() > 1 ? rows() - 1 : rows()));
  return (
    <View class={dark() ? "absolute top-0 left-0 w-full h-full overflow-hidden bg-slate-950" : "absolute top-0 left-0 w-full h-full overflow-hidden bg-white"}>
      <Show when={!desktop()?.settings.highContrast && !dark()}>
        <Image src="lake.png" class="absolute top-0 left-0"
          style={{ width: width(), height: viewport().h, translateX: Math.round((viewport().w - width()) * 0.64) }} />
      </Show>
      <Show when={slotEntry("home") && (desktop()?.page === "home" ||
        (desktop()?.page === "desktop" && !activeWorkspace()?.windows.some(w => !w.minimized)))}>
        <View class="absolute top-3 left-3">
          <SignedSlot entry={slotEntry("home")!} width={viewport().w - 24 - (desktop()?.page === "desktop" ? props.hubWidth : 0)}
            height={viewport().h - 96} />
        </View>
      </Show>
      <Show when={!slotEntry("home") && viewport().h >= 366 && (desktop()?.page === "home" ||
        (desktop()?.page === "desktop" && (activeWorkspace()?.layout != null ||
          !activeWorkspace()?.windows.some(window => !window.minimized))))}>
        <View class="absolute left-0 top-0 flex-col items-start" style={{
          translateX: Math.round(viewport().w * 0.07), translateY: Math.round(viewport().h * (tall() ? 0.046 : 0.08)),
        }}>
          <Text class={dark() ? "text-5xl text-white" : viewport().h < 512 ? "text-4xl text-slate-900" : "text-5xl text-slate-900"}>{time()}</Text>
          <Text class={dark() ? "text-base text-white pl-1" : "text-base text-slate-800 pl-1"}>{date()}</Text>
          <View class="flex-col mt-4 gap-2">
            <For each={cards()}>
              {entry => <WidgetCard entry={entry} width={Math.min(292, Math.floor(viewport().w * 0.86))} height={76} />}
            </For>
          </View>
        </View>
        <Show when={shortcuts().length && cards().length < rows()}>
          <View class="absolute left-0 bottom-24 flex-row gap-2" style={{ translateX: Math.round(viewport().w * 0.07) }}>
            <For each={shortcuts()}>
              {(task, i) => (
                <View focusable onPress={() => openTask(task, motionRect(viewport(),
                  Math.round(viewport().w * 0.07) + i() * 96 + 23, viewport().h - 165, 42, 42))}
                  class={dark() ? "flex-col items-center justify-center gap-1 bg-slate-800 active:bg-slate-700"
                    : "flex-col items-center justify-center gap-1 bg-slate-50 active:bg-teal-100"}
                  style={{ width: 88, height: 76, radius: theme()?.cornerRadius ?? 16 }}>
                  <AppIcon id={task.id} name={task.name} size={42} />
                  <Text class={dark()
                    ? desktop()?.settings.largeText ? "text-base text-white" : "text-sm text-white"
                    : desktop()?.settings.largeText ? "text-base text-slate-900" : "text-sm text-slate-900"}>
                    {clip(task.name, 78, desktop()?.settings.largeText ? "text-base" : "text-sm")}
                  </Text>
                </View>
              )}
            </For>
          </View>
        </Show>
      </Show>
    </View>
  );
}

function Shelf(props: { tasks: Task[] }) {
  const viewport = useViewport();
  const dark = () => desktop()?.settings.dark;
  const wide = () => viewport().w >= 680;
  const sharing = () => desktop()?.sharing;
  const desk = () => viewport().w >= (sharing() ? 602 : 432);
  const network = () => desktop()?.connection;
  const left = () => (wide() ? 182 : desk() ? 100 : 48) + (sharing() ? wide() ? 114 : 58 : 0);
  const files = () => desktop()?.canSearchFiles && viewport().w >= (sharing() ? 556 : 432);
  const tray = () => (wide() ? 182 : 122) + (files() ? 48 : 0);
  const center = () => viewport().w - 40 - left() - tray();
  const custom = createMemo(() => center() >= 108 && slotEntry("shelf"));
  const shelfWidgets = createMemo(() => custom() ? [] : widgetEntries("shelf").slice(0,
    Math.max(0, Math.floor((viewport().w - 36 - left() - tray() - 208) / 104))));
  const right = () => tray() + shelfWidgets().length * 104;
  const slots = () => Math.max(1, Math.floor((viewport().w - 36 - left() - right()) / 52));
  const overflow = () => props.tasks.length > slots() - 1;
  const tasks = () => custom() ? [] : props.tasks.slice(0, Math.max(0, slots() - 1 - Number(overflow())));
  const extras = () => Math.min(2, slots() - tasks().length - Number(overflow()));
  const openMenu = (x: number, id?: string, overflow?: number) => {
    setMenu({ x, id, overflow });
    showPage("shelfMenu");
  };
  const [drag, setDrag] = createSignal<{ id: string; target: number }>();
  let pressed: string | undefined;
  const start = () => (viewport().w + left() - right() - (tasks().length + extras() + Number(overflow())) * 52 + 4) / 2;
  const itemAt = (x: number) => Math.floor((x - start() + 2) / 52);
  onContextMenu((x, y) => {
    if (custom() || y < viewport().h - 72 || y >= viewport().h - 8) return false;
    openMenu(x, tasks()[itemAt(x)]?.id);
    return true;
  });
  const iconRect = (i: number) => motionRect(viewport(), start() + i * 52 + 3, viewport().h - 61, 42, 42);
  let previous = "";
  createEffect(() => {
    const rects = tasks().flatMap((task, i) => task.windows.map((id): [number, MotionRect] => [id, iconRect(i)])).slice(0, 96);
    const key = JSON.stringify(rects);
    if (previous !== key) {
      previous = key;
      untrack(() => request({ motionTargets: { page: "desktop", rects } }));
    }
  });
  onShellGesture((kind, x, y) => {
    const pins = desktop()?.settings.pinned ?? [];
    if (kind === "down") {
      const item = tasks()[itemAt(x)];
      pressed = y >= viewport().h - 68 && y < viewport().h - 12 && item && pins.includes(item.id) ? item.id : undefined;
      return pressed != null;
    }
    if (!pressed) return false;
    const target = y >= viewport().h - 80 ? pins.indexOf(tasks()[itemAt(x)]?.id) : -1;
    if (kind === "drag") setDrag({ id: pressed, target });
    if (kind === "cancel" || kind === "drop") {
      if (kind === "drop" && target >= 0 && pins[target] !== pressed) request({ reorderPin: { id: pressed, index: target } });
      setDrag(undefined);
      pressed = undefined;
    }
    return true;
  });
  const hot = (page: Page) => desktop()?.page === page;
  return (
    <View class="absolute left-0 bottom-2 w-full flex-row justify-center">
      <View class={dark()
        ? "h-16 flex-row items-center justify-between px-2 bg-slate-800"
        : desktop()?.settings.highContrast
        ? "h-16 flex-row items-center justify-between px-2 bg-white border-2 border-slate-950"
        : "h-16 flex-row items-center justify-between px-2 bg-slate-50 shadow-lg"}
        style={{ width: viewport().w - 24, radius: theme()?.cornerRadius ?? 24 }}>
        <View class="flex-row items-center" style={{ width: left() }}>
          <View focusable onPress={() => toggle("launcher")} style={touchStyle()} class={hot("launcher")
            ? accent() === "amber" ? "w-12 items-center justify-center bg-amber-200"
              : accent() === "indigo" ? "w-12 items-center justify-center bg-indigo-200"
              : "w-12 items-center justify-center bg-teal-200"
            : "w-12 items-center justify-center hover:bg-teal-100 active:bg-teal-200"}>
            <AccentFill selected={hot("launcher")} tint />
            <Icon name="apps" size={42} />
          </View>
          <Show when={desk()}>
            <View focusable onPress={() => toggle("desks")} style={touchStyle()} class={hot("desks")
              ? "flex-row px-3 gap-1 items-center bg-teal-100"
              : dark() ? "flex-row px-3 gap-1 items-center bg-slate-200 active:bg-teal-100"
              : "flex-row px-3 gap-1 items-center hover:bg-slate-200 active:bg-teal-100"}>
              <Icon name="workspace" size={22} />
              <Show when={wide()}>
                <Text class="text-sm font-bold text-slate-800">{clip(activeWorkspace()?.name ?? "", 72)}</Text>
                <Icon name="expand" size={15} />
              </Show>
              <View class="absolute bottom-1 left-0 rounded-sm bg-teal-700" style={{ width: 9, height: 3 }}
                nodeRef={motion(() => ({
                  translateX: 13 + shelfPosition() * Math.min(12, (wide() ? 124 : 18) / Math.max(1, workspaces().length - 1)),
                }))} />
            </View>
          </Show>
          <Show when={sharing()}>
            <View focusable onPress={() => request("stopSharing")} style={touchStyle()} class="px-3 flex-row items-center bg-red-700 active:bg-red-900">
              <Text class="text-sm font-bold text-white">{desktop()?.rdpSession ? wide() ? "Disconnect" : "Exit" : wide() ? "Stop sharing" : "Stop"}</Text>
            </View>
          </Show>
        </View>
        <Show when={custom()}>{entry => <SignedSlot entry={entry()} width={center()} height={52} />}</Show>
        <Show when={!custom()}>
          <View class="flex-row items-center gap-1">
            <For each={tasks().map(task => task.id)}>
              {(id, i) => (
                <View focusable onPress={() => openTask(tasks()[i()], iconRect(i()))}
                  style={{ radius: theme()?.cornerRadius ?? 24 }}
                  class={drag() && (desktop()?.settings.pinned[drag()!.target] === id || drag()!.id === id)
                    ? "w-12 h-14 items-center justify-center bg-teal-200"
                    : "w-12 h-14 items-center justify-center hover:bg-slate-200 active:bg-teal-100"}>
                  <AppIcon id={id} name={tasks()[i()].name} size={42} />
                  <Show when={tasks()[i()].windows.length}>
                    <View class={dark() ? "absolute bottom-0 rounded-sm bg-teal-200" : "absolute bottom-0 rounded-sm bg-teal-800"}
                      style={{ height: 4 }} nodeRef={motion(() => ({
                        width: tasks()[i()].windows.some(id => id === focusedWindow()) ? 22 : tasks()[i()].windows.length > 1 ? 12 : 5,
                      }), { from: { width: 5 } })} />
                  </Show>
                </View>
              )}
            </For>
            <Show when={overflow()}>
              <View focusable onPress={() => openMenu(start() + tasks().length * 52 + 24, undefined, tasks().length)}
                style={touchStyle()} class="w-12 items-center justify-center hover:bg-slate-200 active:bg-teal-100">
                <Text class={dark() ? "text-lg font-bold text-white" : "text-lg font-bold text-slate-900"}>...</Text>
              </View>
            </Show>
            <For each={["hub", "overview"] as const}>
              {page => (
                <Show when={extras() >= (page === "hub" ? 2 : 1)}>
                  <View focusable onPress={() => toggle(page)} style={touchStyle()}
                    class={hot(page)
                      ? "w-12 items-center justify-center bg-teal-200"
                      : "w-12 items-center justify-center hover:bg-slate-200 active:bg-teal-100"}>
                    <Icon name={page} size={42} />
                  </View>
                </Show>
              )}
            </For>
          </View>
        </Show>
        <View class="flex-row items-center justify-end" style={{ width: right() }}>
          <For each={shelfWidgets()}>
            {entry => (
              <View class="flex-col justify-center items-center" style={{ width: 104, height: 48 }}
                focusable={!!entry.buttons?.length} onPress={() => pressWidget(entry)}>
                <Text class={dark() ? "text-xs text-slate-200" : "text-xs text-slate-700"}>{clip(entry.title, 96)}</Text>
                <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>{clip(entry.value, 96)}</Text>
              </View>
            )}
          </For>
          <Show when={files()}>
            <View focusable onPress={() => toggle("files")} style={touchStyle()} class={hot("files")
              ? "w-12 bg-teal-100 items-center justify-center"
              : "w-12 hover:bg-slate-200 active:bg-teal-100 items-center justify-center"}>
              <Icon name="files" size={28} />
            </View>
          </Show>
          <View focusable onPress={() => toggle("notifications")} style={touchStyle()} class={hot("notifications")
            ? "w-12 bg-teal-100 items-center justify-center"
            : "w-12 hover:bg-slate-200 active:bg-teal-100 items-center justify-center"}>
            <Icon name={dark() && !hot("notifications") ? "notifications" : "bell"} size={dark() && !hot("notifications") ? 32 : 24} />
            <Show when={noticeCount()}>
              <View class="absolute top-0 right-0 w-5 h-5 items-center justify-center bg-teal-800 rounded-full">
                <Text class="text-xs font-bold text-white">{noticeCount()}</Text>
              </View>
            </Show>
          </View>
          <View focusable onPress={() => toggle("controls")} style={touchStyle()}
            class={hot("controls")
              ? "flex-row items-center justify-center gap-2 px-3 bg-teal-200"
              : "flex-row items-center justify-center gap-2 px-3 bg-slate-200 active:bg-teal-100"}>
            <Show when={wide() && network()}>
              <Icon name={network() === "Wi-Fi" ? "wifi" : network() === "Ethernet" ? "ethernet" : "offline"} size={20} />
            </Show>
            <Show when={wide() && desktop()?.battery != null}>
              <Text class="text-xs text-slate-900">{(desktop()?.charging ? "+" : "") + desktop()?.battery + "%"}</Text>
            </Show>
            <Text class="text-sm font-bold text-slate-900">{time()}</Text>
          </View>
        </View>
      </View>
    </View>
  );
}

export type { Area };

export type ShellSlots = {
  home?: Component<{ tasks: Task[]; hubWidth: number }>;
  shelf?: Component<{ tasks: Task[] }>;
  hub?: Component<Area & { pinned: boolean }>;
} & Partial<Record<Exclude<keyof typeof panels, "hub">, Component<Area>>>;

export function Shell(props: { slots?: ShellSlots } = {}) {
  attachShell();
  const slots = props.slots;
  const HomeSlot = slots?.home ?? Wallpaper;
  const ShelfSlot = slots?.shelf ?? Shelf;
  const LauncherSlot = slots?.launcher ?? Launcher;
  const OverviewSlot = slots?.overview ?? WindowList;
  const NotificationsSlot = slots?.notifications ?? Notifications;
  const HubSlot = slots?.hub ?? Hub;
  const DesksSlot = slots?.desks ?? Desks;
  const SettingsSlot = slots?.settings ?? Settings;
  const ControlsSlot = slots?.controls ?? Controls;
  const PenSlot = slots?.pen ?? PenTools;
  const CaptureSlot = slots?.capture ?? Capture;
  const ShortcutsSlot = slots?.shortcuts ?? Shortcuts;
  const tasks = createMemo(deskTasks);
  const menuItems = createMemo(() => desktop()?.page === "shelfMenu" ? shelfActions(tasks())
    : desktop()?.page === "clipboard" ? clipboardItems() : desktop()?.page === "files" ? fileItems() : []);
  const Menu = (area: Area) => <Options {...area} items={menuItems()} section="" />;
  const ShelfMenuSlot = slots?.shelfMenu ?? Menu;
  const ClipboardSlot = slots?.clipboard ?? Menu;
  const FilesSlot = slots?.files ?? Menu;
  const viewport = useViewport();
  const page = createMemo(() => desktop()?.page ?? "desktop");
  const keyboard = () => Math.ceil((desktop()?.keyboardHeight ?? 0) * viewport().h / (activeDisplay()?.usable[3] || viewport().h));
  const shelf = () => !keyboard() && !desktop()?.shelfHidden && (viewport().h >= 324 || page() === "desktop" || page() === "home");
  const outputWidth = createMemo(() => activeDisplay()?.usable[2]);
  const hubWidth = createMemo(() => Math.floor((desktop()?.hubWidth ?? 0) * viewport().w / (outputWidth() || viewport().w)));
  const panelPage = createMemo(() => page() === "desktop" && hubWidth() > 0 ? "hub" : page());
  const [useDefault, setDefault] = createSignal(false);
  createEffect(() => { panelPage(); setDefault(false); });
  const chooser = () => page() === "overview" && !!(desktop()?.switcher || desktop()?.snapSuggestion);
  const custom = createMemo(() => {
    const name = panelPage();
    if (name === "desktop" || name === "home" || slots?.[name] || useDefault() || chooser()) return;
    if (name === "notifications" && (desktop()?.agent?.allowed === false || desktop()?.agentPrompt)) return;
    return slotEntry(name);
  });
  const panelWidth = createMemo(() => {
    const name = panelPage();
    if (name === "desktop" || name === "home") return 0;
    if (name === "hub" && hubWidth() > 0) return hubWidth() - 24;
    if (name === "overview") {
      const state = desktop()!;
      if (state.switcher) return Math.min(viewport().w - 24, 32 + 232 * state.switcher[0].length);
      if (state.snapSuggestion) return Math.max(224, Math.floor(viewport().w / 2) - 18);
      if (!slots?.overview && !custom()) return viewport().w;
    }
    return Math.min(panels[name].width, viewport().w - 24);
  });
  const content = createMemo(() => {
    const name = panelPage();
    if (name === "desktop" || name === "home" || slots?.[name] || custom()) return;
    switch (name) {
      case "launcher": return 24 + launcherHeight(panelWidth() - 32);
      case "files":
      case "clipboard":
      case "shelfMenu": return 80 + menuItems().length * (desktop()?.settings.largeText ? 68 : 56);
      case "controls": return controlsHeight(panelWidth() - 32);
      case "capture": return 80 + (desktop()?.canAnnotate ? desktop()?.captureWindow != null ? 4 : 3 : 1) * (desktop()?.settings.largeText ? 68 : 56);
      case "pen": return 80 + (desktop()?.canAnnotate ? 4 : 2) * (desktop()?.settings.largeText ? 68 : 56);
      case "notifications": return 80 + Math.max(150, noticeCount() * 96);
      case "desks": return 184 + workspaces().length * 68;
    }
  });
  const panel = createMemo(() => {
    const name = panelPage();
    if (name === "desktop" || name === "home") return;
    const { w } = viewport();
    const h = viewport().h - keyboard();
    const spec = panels[name];
    const width = panelWidth();
    const pinned = name === "hub" && hubWidth() > 0;
    const available = h - (shelf() ? 96 : 24);
    const overview = name === "overview" && (chooser() || (!slots?.overview && !custom()));
    const full = overview && !chooser();
    const snap = overview && desktop()?.snapSuggestion;
    const height = full ? available + 24 : pinned || snap ? available
      : overview ? Math.min(available, desktop()?.previews ? 208 : 152)
      : Math.min(spec.height, content() ?? spec.height, available);
    const centered = name === "overview" || name === "settings" || name === "shortcuts";
    const x = snap ? (snap[1] ? 12 : w - width - 12)
      : name === "shelfMenu" ? Math.max(12, Math.min(w - width - 12, Math.round(menu().x - width / 2)))
      : centered || name === "capture" ? Math.floor((w - width) / 2)
      : pinned || name === "controls" || name === "notifications" || name === "files" ? w - width - 12 : 12;
    const y = centered ? Math.floor((h - (shelf() ? 72 : 0) - height) / 2) : h - height - (shelf() ? 84 : 12);
    const titleHeight = name === "launcher" || overview ? 0 : 56;
    return { name, pinned, full, overview, x, y, width, height, radius: full ? 0 : theme()?.cornerRadius ?? 24, title: name === "shelfMenu" && menu().id
        ? clip(desktop()?.apps.find(a => a.id === menu().id)?.name ?? tasks().find(t => t.id === menu().id)?.name ?? spec.title, width - 104, "text-lg font-bold")
        : spec.title,
      area: { left: x + 16, top: y + 12 + titleHeight, width: width - 32, height: height - 24 - titleHeight } };
  });
  const outputHeight = createMemo(() => activeDisplay()?.usable[3]);
  const panelMessage = () => panel() && !panel()?.overview && !panel()?.pinned && page() !== "launcher" && desktop()?.message;
  createEffect(() => {
    const p = panel();
    if (!p || p.pinned || (p.name === "overview" && !chooser())) return;
    const sx = (outputWidth() ?? viewport().w) / viewport().w;
    const sy = (outputHeight() ?? viewport().h) / viewport().h;
    const x = Math.floor(p.x * sx);
    const y = Math.floor(p.y * sy);
    untrack(() => request({ panelBounds: { page: p.name, radius: Math.round(p.radius * Math.min(sx, sy)), rect: [
      x, y, Math.ceil((p.x + p.width) * sx) - x, Math.ceil((p.y + p.height) * sy) - y,
    ] } }));
  });
  return (
    <View class="w-full h-full overflow-hidden">
      <HomeSlot tasks={tasks()} hubWidth={hubWidth()} />
      <Show when={desktop()}>
        <Show when={panel()}>
          {p => (
            <>
              <Show when={!p().pinned}>
                <View class="absolute left-0 top-0 w-full h-full" focusable onPress={() => showPage("desktop")} />
              </Show>
              <View nodeRef={motion(() => ({ opacity: 1 }), {
                  from: { opacity: p().pinned || (p().name === "overview" && desktop()?.previews) ? 1 : 0.45 },
                })} class={p().full && !desktop()?.settings.highContrast
                ? "absolute left-0 top-0 flex-col px-4 py-3"
                : desktop()?.settings.dark
                ? "absolute left-0 top-0 flex-col bg-slate-900 px-4 py-3 shadow-lg"
                : desktop()?.settings.highContrast
                ? "absolute left-0 top-0 flex-col bg-white px-4 py-3 border-2 border-slate-950"
                : "absolute left-0 top-0 flex-col bg-slate-100 px-4 py-3 shadow-lg"}
                style={{ translateX: p().x, translateY: p().y, width: p().width, height: p().height, radius: p().radius }}>
                <Show when={page() !== "launcher" && !p().overview}>
                  <View class="w-full h-14 flex-row items-center justify-between pl-2">
                    <View class="flex-col justify-center">
                      <Text class={desktop()?.settings.dark ? "text-xl font-bold text-white" : "text-xl font-bold text-slate-900"}>{p().title}</Text>
                      <Show when={panelMessage()}>{message =>
                        <Text class={desktop()?.settings.dark ? "text-xs text-white" : "text-xs text-slate-800"}>
                          {clip(message(), p().area.width - (page() === "hub" ? 138 : 64), "text-xs")}
                        </Text>
                      }</Show>
                    </View>
                    <View class="flex-row items-center">
                      <Show when={p().name === "hub" && (p().pinned || desktop()?.canPinHub)}>
                        <TouchButton selected label={p().pinned ? "Unpin" : "Pin"} onPress={() => {
                          request({ pinHub: !p().pinned });
                          if (page() === "hub") showPage("desktop");
                        }} />
                      </Show>
                      <Show when={!p().pinned}>
                        <View focusable onPress={() => showPage("desktop")} class="w-12 h-12 items-center justify-center rounded-full bg-slate-100 hover:bg-white active:bg-slate-200">
                          <Icon name="close" size={22} />
                        </View>
                      </Show>
                    </View>
                  </View>
                </Show>
                <Switch>
                  <Match when={custom()}>{entry => <SignedSlot entry={entry()} width={p().area.width} height={p().area.height}
                    restore={() => setDefault(true)} />}</Match>
                  <Match when={page() === "launcher"}><LauncherSlot {...p().area} /></Match>
                  <Match when={page() === "shelfMenu"}><ShelfMenuSlot {...p().area} /></Match>
                  <Match when={page() === "clipboard"}><ClipboardSlot {...p().area} /></Match>
                  <Match when={page() === "files"}><FilesSlot {...p().area} /></Match>
                  <Match when={p().overview}><WindowList {...p().area} /></Match>
                  <Match when={page() === "overview"}><OverviewSlot {...p().area} /></Match>
                  <Match when={page() === "notifications"}><NotificationsSlot {...p().area} /></Match>
                  <Match when={p().name === "hub"}><HubSlot {...p().area} pinned={p().pinned} /></Match>
                  <Match when={page() === "desks"}><DesksSlot {...p().area} /></Match>
                  <Match when={page() === "settings"}><SettingsSlot {...p().area} /></Match>
                  <Match when={page() === "controls"}><ControlsSlot {...p().area} /></Match>
                  <Match when={page() === "pen"}><PenSlot {...p().area} /></Match>
                  <Match when={page() === "capture"}><CaptureSlot {...p().area} /></Match>
                  <Match when={page() === "shortcuts"}><ShortcutsSlot {...p().area} /></Match>
                </Switch>
              </View>
            </>
          )}
        </Show>
        <Show when={!panelMessage() && desktop()?.message}>
          <View class="absolute top-3 left-3 bg-white rounded-[16] px-4 py-3">
            <Text class="text-sm text-slate-900">{desktop()?.message}</Text>
          </View>
        </Show>
        <Show when={shelf()}><ShelfSlot tasks={tasks()} /></Show>
      </Show>
    </View>
  );
}
