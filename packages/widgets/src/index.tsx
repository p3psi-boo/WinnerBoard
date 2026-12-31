import { For, Show, createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { Text, View, useViewport } from "@pocketjs/framework/solid/components";
import {
  activateWorkspace, activeWorkspace, desktop, displays, focusWindow, listOffset, motionRect, onShellGesture, onShellKey, onWindowPreviews,
  request, setLayout, setList, showPage, textField, workspaces, type Action, type App, type Layout, type Page, type Window, type WindowPreview,
} from "@winnerboard/sdk";
import { AppIcon, Icon, TouchButton, type SymbolName } from "@winnerboard/ui";
import { takePrefill } from "./hub";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";
import { settingLinks } from "./settings";
export { clip, type Area } from "./panel";
export { Settings, Controls, Desks, PenTools } from "./settings";
export { Hub, Notifications, WidgetCard, noticeCount } from "./hub";

const shortcuts = [
  { page: "hub", name: "Hub" },
  { page: "overview", name: "Overview" },
  { page: "desks", name: "Desks" },
  { page: "notifications", name: "Inbox" },
  { page: "controls", name: "Controls" },
  { page: "settings", name: "Settings" },
] as const satisfies readonly { page: Page & SymbolName; name: string }[];

type Entry = App | { name: string; icon: SymbolName; window?: Window; action: Action | (() => void) | null };

function columns(width: number) {
  return Math.max(3, Math.floor(width / 90));
}

export function launcherHeight(width: number) {
  const state = desktop();
  return 96 + Math.ceil(((state?.apps.length ?? 0) + (state?.documents.length ?? 0) + shortcuts.length) / columns(width)) * 92;
}

export function Launcher(props: Area) {
  const viewport = useViewport();
  const page = () => desktop()?.appPage;
  const [query, setQuery] = createSignal(page()?.query ?? desktop()?.query ?? "");
  const [editing, setEditing] = createSignal(false);
  const [selected, setSelected] = createSignal(0);
  const paging = () => (page()?.pages ?? 1) > 1 && page()?.query === query();
  const header = () => props.height < (paging() ? 144 : 188) ? 48 : 96;
  const row = () => props.height - header() < 92 || query().trim() ? 48 : 92;
  const count = () => row() === 48 ? 1 : columns(props.width);
  const items = createMemo(() => {
    const state = desktop();
    if (!state) return [];
    const choices: Entry[] = state.appPage ? [] : [...state.apps];
    if (!editing()) {
      for (const { page, name } of shortcuts) choices.push({ name, icon: page, action: { showPage: page } });
      if (query()) {
        if (state.agent?.allowed) {
          for (const [id, title] of state.agentCommands) {
            choices.push({ name: "Agent · " + title, icon: "code", action: { invokeAgent: { connection: state.agent.id, id } } });
          }
        }
        if (state.apps.some(app => app.id === "winnerboard-ink")) {
          choices.push({ name: "Pen tools", icon: "ink", action: { showPage: "pen" } });
        }
        for (const workspace of workspaces()) {
          if (displays().some(d => d.workspace === workspace.id && workspace.id !== activeWorkspace()?.id)) continue;
          choices.push({ name: workspace.name, icon: "workspace", action: { activateWorkspace: workspace.id } });
          for (const window of workspace.windows) {
            choices.push({ name: window.title, icon: "overview", window, action: { focusWindow: window.id } });
          }
        }
        if (state.canLock) choices.push({ name: "Lock", icon: "controls", action: "lock" });
        choices.push({ name: "New desk", icon: "desks", action: { createDesk: "" } },
          { name: "Undo layout", icon: "overview", action: "undoLayout" });
        if (query().trim()) for (const link of settingLinks()) choices.push({ ...link, icon: "settings" });
      }
    }
    const terms = query().trim().toLowerCase().split(/\s+/);
    const results = choices.filter(item => {
      const text = ("id" in item ? [item.name, item.id, item.keywords].join(" ") : item.name).toLowerCase();
      return terms.every(term => text.includes(term));
    });
    if (state.appPage?.query === query()) results.unshift(...state.apps.slice(0, state.appPage.count));
    if (!editing() && query() === state.query) {
      for (const contact of state.contacts) {
        results.push({ name: contact.name + " · " + contact.email, icon: "mail", action: state.canLaunch ? { compose: contact.id } : null });
      }
      for (const doc of state.documents) {
        results.push({ name: doc.name, icon: "files", action: { openDocument: doc.id } });
      }
    }
    return results;
  });
  const rows = createMemo(() => Array.from({ length: Math.ceil(items().length / count()) }, (_, i) => i * count()));
  const pinned = (app: App) => !!desktop()?.settings.pinned.includes(app.id);
  let requestedPage = page()?.index ?? 0;
  let submitBy = 0;
  const choose = (item: Entry) => {
    submitBy = 0;
    if ("action" in item) {
      if (!item.action) return;
      if (typeof item.action === "function") return item.action();
      request(item.action);
      if (typeof item.action === "object" && "invokeAgent" in item.action) showPage("desktop");
    }
    else if (editing()) request({ setPinned: { id: item.id, pinned: !pinned(item) } });
    else {
      const index = items().indexOf(item);
      const cell = Math.floor(props.width / count());
      const compact = row() === 48;
      const size = compact ? 32 : 44;
      const x = props.left + index % count() * cell + (compact ? 12 : (cell - size) / 2);
      const y = props.top + header() + Math.floor(index / count()) * row() - listOffset() + (compact ? 6 : 9);
      request({ launchFrom: { app: item.id, rect: motionRect(viewport(), x, y, size, size) } });
    }
  };
  const waiting = () => {
    const current = page();
    return current && (current.query !== query() || current.index !== requestedPage);
  };
  const submit = () => {
    const item = items()[selected()];
    if (item) choose(item);
  };
  createEffect(() => {
    if (waiting() || !submitBy) return;
    const ready = page() && desktop()?.page === "launcher" && Date.now() <= submitBy;
    submitBy = 0;
    if (ready) submit();
  });
  const browse = (index: number) => {
    requestedPage = index;
    submitBy = 0;
    setSelected(0);
    if (page()) request({ browseApps: { query: query(), index } });
    reveal(props, header(), row(), rows().length, 0);
  };
  const turn = (delta: number) => {
    const current = page();
    if (current && paging()) browse((requestedPage + delta + current.pages) % current.pages);
  };
  const reset = (text: string) => {
    setQuery(text);
    browse(0);
    if (!editing()) request({ search: text });
  };
  const text = takePrefill("launcher");
  if (text !== undefined) reset(text);
  const compact = () => paging() && header() === 48;
  const searchWidth = () => compact() ? Math.max(121, props.width - 112) : props.width;
  const field = textField(() => ({
    id: "search", text: query(), limit: 100,
    x: props.left + Math.min(searchWidth() - 56, 47 + Array.from(query()).length * 10),
    y: props.top + 12,
  }), reset);
  onShellKey(key => {
    if (key === "Enter") {
      if (waiting()) submitBy = Date.now() + 500;
      else submit();
      return;
    }
    submitBy = 0;
    if (field.key(key)) return;
    if (paging()) {
      if (key === "PageUp" || (key === "ArrowLeft" && (count() === 1 || selected() === 0))) return turn(-1);
      if (key === "PageDown" || (key === "ArrowRight" && (count() === 1 || selected() === items().length - 1))) return turn(1);
    }
    setSelected(nextIndex(key, selected(), items().length, count()));
    reveal(props, header(), row(), rows().length, Math.floor(selected() / count()));
  });
  const pager = () => (
    <View class="flex-row items-center gap-2">
      <TouchButton label="<" onPress={() => turn(-1)} />
      <Show when={!compact() && props.width >= 300}>
        <Text class={desktop()?.settings.dark ? "text-sm text-white" : "text-sm text-slate-800"}>
          {(page()?.index ?? 0) + 1} / {page()?.pages}
        </Text>
      </Show>
      <TouchButton label=">" onPress={() => turn(1)} />
    </View>
  );
  return (
    <View class="w-full flex-col">
      <View class="w-full h-12 flex-row items-center justify-between pl-4 bg-white rounded-[24]">
        <View class="flex-row items-center gap-2">
          <Icon name="search" size={22} />
          <Text class={field.composing() ? "text-base text-teal-800" : query() ? "text-base text-slate-950" : "text-base text-slate-600"}>
            {query() || field.composing() ? Array.from(query() + field.composing()).slice(-Math.floor((searchWidth() - 105) / 16)).join("")
              : compact() ? "" : !editing() && props.width >= 350 ? "Search apps and commands" : "Search apps"}
          </Text>
        </View>
        <Show when={compact()}>{pager()}</Show>
        <View focusable onPress={() => query() ? reset("") : showPage("desktop")}
          class="w-12 h-12 items-center justify-center rounded-full hover:bg-slate-100 active:bg-teal-100">
          <Icon name="close" size={20} />
        </View>
      </View>
      <Show when={header() > 48}>
        <View class="h-12 w-full flex-row justify-between items-center pl-2">
          <Show when={paging()} fallback={
            <Text class={desktop()?.settings.dark ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>
              {editing() ? "Pinned " + desktop()?.settings.pinned.length + " / 8" : query() ? "Results" : desktop()?.documents.length ? "Apps and recent files" : "All apps"}
            </Text>
          }>{pager()}</Show>
          <Show when={desktop()?.apps.length || (page() && editing())}>
            <TouchButton label={editing() ? "Done" : "Edit pins"} selected={desktop()?.settings.dark} onPress={() => { setEditing(!editing()); reset(""); }} />
          </Show>
        </View>
      </Show>
      <Show when={items().length} fallback={<Text class={desktop()?.settings.dark ? "text-sm text-white pl-2" : "text-sm text-slate-600 pl-2"}>No matches</Text>}>
        <Rows {...props} items={rows()} top={props.top + header()} height={props.height - header()} row={row()} render={start => (
          <View class="w-full flex-row">
            <For each={items().slice(start, start + count())}>
              {(item, index) => (
                <View
                  focusable onPress={() => choose(item)}
                  class={row() === 48
                    ? selected() === start + index() ? "flex-row rounded-[16] gap-2 items-center pl-3 bg-teal-100 active:bg-teal-200"
                      : desktop()?.settings.dark
                      ? "flex-row rounded-[16] gap-2 items-center pl-3 hover:bg-slate-700 active:bg-teal-800"
                      : "flex-row rounded-[16] gap-2 items-center pl-3 hover:bg-white active:bg-teal-100"
                    : selected() === start + index()
                    ? "flex-col rounded-[16] gap-2 items-center justify-center bg-teal-100 active:bg-teal-200"
                    : desktop()?.settings.dark
                    ? "flex-col rounded-[16] gap-2 items-center justify-center hover:bg-slate-700 active:bg-teal-800"
                    : "flex-col rounded-[16] gap-2 items-center justify-center hover:bg-white active:bg-teal-100"}
                  style={{ width: Math.floor(props.width / count()), height: row() - 4 }}
                >
                  {"action" in item && !item.window
                    ? <Icon name={item.icon} size={row() === 48 ? 32 : 44} />
                    : <AppIcon id={"action" in item ? item.window?.desktopId ?? item.window?.appId ?? "" : item.id} name={item.name} size={row() === 48 ? 32 : 44} />}
                  <Text class={desktop()?.settings.dark && selected() !== start + index()
                    ? desktop()?.settings.largeText ? "text-base text-white" : "text-xs text-white"
                    : desktop()?.settings.largeText ? "text-base text-slate-900" : "text-xs text-slate-900"}>
                    {clip(item.name, Math.floor(props.width / count()) - (row() === 48 ? 80 : 8), desktop()?.settings.largeText ? "text-base" : "text-xs")}
                  </Text>
                  <Show when={"id" in item && pinned(item)}>
                    <View class="absolute top-1 right-1 w-5 h-5 items-center justify-center rounded-full bg-white">
                      <Icon name={editing() ? "check" : "pin"} size={17} />
                    </View>
                  </Show>
                </View>
              )}
            </For>
          </View>
        )} />
      </Show>
    </View>
  );
}

const layouts: readonly Layout[] = ["floating", "split", "columns", "rows", "tiled"];

const [group, setGroup] = createSignal<string>();
const [zoom, setZoom] = createSignal(1);
const maxZoom = 1.75;
export function appKey(window: Window) {
  return window.desktopId ?? window.appId ?? "#" + window.id;
}

export function showGroup(id: string) {
  setGroup(id);
  showPage("overview");
}

const overviewEntries = () => workspaces().flatMap(workspace =>
  workspace.windows.filter(window => !group() || appKey(window) === group()).map(window => ({ workspace, window })));

export function overviewGrid(width: number) {
  const count = overviewEntries().length;
  const large = desktop()?.settings.largeText;
  const stacked = count > 0 && activeWorkspace()?.layout && width < (large ? 408 : 344);
  const toolbar = stacked ? 104 : 56;
  const previews = desktop()?.previews && count > 0;
  const columns = previews ? Math.max(1, Math.min(count, Math.floor(width / Math.max(204, 272 * zoom())))) : 1;
  const cell = Math.floor(width / columns);
  const units = Math.min(count > Math.max(1, Math.floor(width / 272)) ? 12 : 16, Math.floor((width - 16) / 16) / maxZoom);
  const thumb = previews ? Math.min(Math.floor((cell - 16) / 16), Math.round(units * zoom())) * 16 : 0;
  const imageHeight = thumb * 9 / 16;
  const row = previews ? imageHeight + 92 : Math.max(large ? 80 : 72, Math.round(88 * zoom()));
  const icon = !previews && cell >= 520 ? Math.round(42 * zoom()) : 0;
  const actions = (window: Window) => {
    if (cell >= 480 || (window.fullscreen && !window.minimized && cell >= 364)) return large ? 280 : 248;
    if (window.fullscreen && !window.minimized) return large ? 184 : 164;
    return large ? 152 : 132;
  };
  const rows = Math.ceil(count / columns);
  return { toolbar, stacked, icon, actions, columns, cell, thumb, imageHeight, row, rows, height: toolbar + (rows ? rows * row : 160) };
}

export function WindowList(props: Area) {
  const entries = createMemo(overviewEntries);
  const grid = createMemo(() => overviewGrid(props.width));
  const [index, setIndex] = createSignal(0);
  const selected = () => Math.min(index(), entries().length - 1);
  const start = () => props.top + grid().toolbar;
  const rows = createMemo(() => Array.from({ length: grid().rows }, (_, i) => i * grid().columns));
  const dark = () => desktop()?.settings.dark;
  const [moving, setMoving] = createSignal<number>();
  const [target, setTarget] = createSignal(-1);
  const [firstDesk, setFirstDesk] = createSignal(0);
  const pageSize = () => Math.max(1, Math.floor((props.width - 96) / 104));
  const deskWidth = () => Math.floor((props.width - 96) / Math.min(pageSize(), workspaces().length || 1));
  const targets = () => workspaces().slice(firstDesk(), firstDesk() + pageSize());
  let pressed: number | undefined;
  const fullZoom = () => props.width >= (desktop()?.settings.largeText ? 840 : 752);
  const percent = () => Math.round(zoom() * 100) + "%";
  let pinch: { scale: number; offset: number } | undefined;
  const resize = (scale: number, restoreOffset?: number) => {
    const before = grid();
    const offset = listOffset();
    const y = Math.floor(selected() / before.columns) * before.row - offset;
    const focused = y >= 0 && y < props.height - before.toolbar;
    const anchor = focused ? selected() : Math.floor(offset / before.row) * before.columns;
    setZoom(Math.max(0.75, Math.min(maxZoom, scale)));
    const { toolbar, columns, row, rows } = grid();
    const height = props.height - toolbar;
    const top = Math.floor(anchor / columns) * row;
    const target = focused ? Math.max(0, top - Math.max(0, Math.min(y, height - row))) : top + offset % before.row * row / before.row;
    setList(start(), height, Math.max(0, rows * row - height), restoreOffset ?? target, props.left, props.width);
  };
  const move = (workspace: number) => {
    const window = moving();
    if (window) request({ moveWindow: { window, workspace } });
    setMoving(undefined);
    setTarget(-1);
  };
  onShellGesture((kind, x, y, ratio) => {
    const { cell, columns, row } = grid();
    if (kind === "zoom" && entries().length) {
      pinch ??= { scale: zoom(), offset: listOffset() };
      resize(pinch.scale * ratio);
      return true;
    }
    if (kind === "zoomEnd" || kind === "cancel") {
      if (kind === "cancel" && pinch) resize(pinch.scale, pinch.offset);
      pinch = undefined;
      if (pressed != null) setMoving(undefined);
      pressed = undefined;
      setTarget(-1);
      return false;
    }
    if (kind === "down") {
      if (y < start() || y >= props.top + props.height || x < props.left || x >= props.left + columns * cell) return false;
      const i = Math.floor((y - start() + listOffset()) / row) * columns + Math.floor((x - props.left) / cell);
      pressed = entries()[i]?.window.id;
      return pressed != null;
    }
    if (pressed == null) return false;
    if (kind === "drag" || kind === "drop") {
      const i = Math.floor((x - props.left) / deskWidth());
      setMoving(pressed);
      setTarget(y >= props.top && y < start() && i >= 0 && i < targets().length ? i : -1);
      if (kind === "drop") {
        const desk = targets()[target()];
        if (desk) move(desk.id);
        else setMoving(undefined);
        pressed = undefined;
      }
      return true;
    }
    return false;
  });
  onWindowPreviews(() => {
    const { cell, columns, row, thumb, imageHeight } = grid();
    const bottom = props.top + props.height;
    const rects: WindowPreview[] = [];
    if (thumb) {
      for (let i = Math.max(0, Math.floor(listOffset() / row)) * columns; i < entries().length; i++) {
        const y = Math.round(start() + Math.floor(i / columns) * row + 40 - listOffset());
        if (y >= bottom || rects.length >= 12) break;
        if (y + imageHeight <= start()) continue;
        const x = props.left + i % columns * cell + Math.floor((cell - thumb) / 2);
        rects.push([entries()[i].window.id, x, y, thumb, imageHeight, start(), bottom]);
      }
    }
    return rects;
  });
  onCleanup(() => {
    setGroup(undefined);
    setZoom(1);
  });
  onShellKey(key => {
    if (moving()) {
      if (key === "Enter") {
        const desk = targets()[target()];
        if (desk) move(desk.id);
      } else {
        const next = nextIndex(key, Math.max(0, firstDesk() + target()), workspaces().length);
        setFirstDesk(Math.floor(next / pageSize()) * pageSize());
        setTarget(next % pageSize());
      }
      return;
    }
    if (key === "+" || key === "=" || key === "-" || key === "0") {
      if (entries().length && !pinch) resize(key === "0" ? 1 : zoom() + (key === "-" ? -0.25 : 0.25));
      return;
    }
    if (key === "Enter") {
      const entry = entries()[selected()];
      if (entry) focusWindow(entry.window);
      return;
    }
    const { columns, row, rows, toolbar } = grid();
    setIndex(nextIndex(key, selected(), entries().length, columns));
    reveal(props, toolbar, row, rows, Math.floor(selected() / columns));
  });
  return (
    <View class="w-full flex-col">
      <View class={grid().stacked && !moving() ? "w-full flex-col items-center justify-center" : "w-full flex-row items-center justify-between"} style={{ height: grid().toolbar }}>
        <Show when={moving()} fallback={
          <>
            <View class={dark() ? "flex-row bg-slate-700 rounded-[24]" : "flex-row bg-white rounded-[24]"}>
              <TouchButton label={group() ? "Show all" : "Desks"} onPress={() => group() ? setGroup(undefined) : showPage("desks")} />
              <Show when={props.width >= 544}>
                <TouchButton label="Undo" onPress={() => request("undoLayout")} />
              </Show>
              <Show when={entries().length && !fullZoom()}>
                <TouchButton label={percent()} onPress={() => resize(zoom() >= maxZoom ? 0.75 : (Math.floor(zoom() * 4) + 1) / 4)} />
              </Show>
            </View>
            <Show when={entries().length && fullZoom()}>
              <View class={dark() ? "flex-row bg-slate-700 rounded-[24]" : "flex-row bg-white rounded-[24]"}>
                <TouchButton label="-" onPress={() => resize(zoom() - 0.25)} />
                <TouchButton label={percent()} onPress={() => resize(1)} />
                <TouchButton label="+" onPress={() => resize(zoom() + 0.25)} />
              </View>
            </Show>
            <Show when={activeWorkspace()?.layout}>
              <View class={dark() ? "flex-row bg-slate-700 rounded-[24]" : "flex-row bg-white rounded-[24]"}>
                <Show when={props.width >= (desktop()?.settings.largeText ? 744 : 648)} fallback={
                  <TouchButton label={"Layout: " + activeWorkspace()?.layout} onPress={() => {
                    const desk = activeWorkspace();
                    if (desk?.layout) setLayout(desk, layouts[(layouts.indexOf(desk.layout) + 1) % layouts.length]);
                  }} />
                }>
                  <For each={layouts}>
                    {layout => <TouchButton label={layout[0].toUpperCase() + layout.slice(1)}
                      selected={activeWorkspace()?.layout === layout} onPress={() => {
                        const workspace = activeWorkspace();
                        if (workspace) setLayout(workspace, layout);
                      }} />}
                  </For>
                </Show>
              </View>
            </Show>
          </>
        }>
          <View class="flex-row items-center bg-white rounded-[24]">
            <For each={targets()}>{(desk, i) =>
              <View focusable onPress={() => move(desk.id)} style={{ width: deskWidth() }}
                class={target() === i() ? "h-12 rounded-[24] bg-teal-100 items-center justify-center" : "h-12 items-center justify-center active:bg-teal-200"}>
                <Text class="text-sm font-bold text-slate-900">{clip(desk.name, deskWidth() - 12)}</Text>
              </View>}
            </For>
            <Show when={workspaces().length > pageSize()}>
              <View focusable class="w-12 h-12 items-center justify-center rounded-full active:bg-teal-100"
                onPress={() => setFirstDesk(firstDesk() + pageSize() >= workspaces().length ? 0 : firstDesk() + pageSize())}>
                <Text class="text-lg font-bold text-teal-800">...</Text>
              </View>
            </Show>
            <View focusable class="w-12 h-12 items-center justify-center rounded-full active:bg-teal-100" onPress={() => setMoving(undefined)}>
              <Icon name="close" size={20} />
            </View>
          </View>
        </Show>
      </View>
      <Show when={entries().length} fallback={
        <View class="w-full flex-col items-center justify-center gap-3" style={{ height: props.height - grid().toolbar }}>
          <Show when={props.height - grid().toolbar >= 144}><Icon name="overview" size={48} /></Show>
          <Show when={props.height - grid().toolbar >= 80}>
            <Text class={desktop()?.settings.dark ? "text-base text-white" : "text-base text-slate-800"}>No open windows</Text>
          </Show>
          <TouchButton label="Open launcher" selected onPress={() => showPage("launcher")} />
        </View>
      }>
        <Rows {...props} items={rows()} top={start()} height={props.height - grid().toolbar} row={grid().row} render={first => (
          <View class="w-full flex-row">
            <For each={entries().slice(first, first + grid().columns)}>
              {({ window, workspace }, i) => (
                <View class="items-center justify-center" style={{ width: grid().cell, height: grid().row }}>
                  <View class={window.id === moving() || first + i() === selected()
                    ? dark() ? "rounded-[16] bg-teal-900" : "rounded-[16] bg-teal-100"
                    : dark() ? "rounded-[16] bg-slate-800" : "rounded-[16] bg-white"}
                    style={{ width: grid().cell - 8, height: grid().row - 8 }}>
                    <View class={grid().thumb ? "flex-col items-center" : "h-full flex-row items-center justify-between"}>
                      <View focusable onPress={() => {
                        if (displays().some(d => d.workspace === workspace.id && d.id !== 1)) setMoving(window.id);
                        else focusWindow(window);
                      }} class="flex-col items-center justify-center rounded-[16] active:bg-teal-200"
                        style={{ width: grid().cell - (grid().thumb ? 8 : grid().actions(window)) }}>
                        <Show when={grid().thumb} fallback={
                          <View class="w-full flex-row items-center pl-3 gap-3" style={{ height: grid().row - 8 }}>
                            <Show when={grid().icon}><AppIcon id={window.desktopId ?? window.appId ?? ""} name={window.title} size={grid().icon} /></Show>
                            <View class="flex-col gap-1">
                              <Text class={dark() ? "text-xs font-bold text-teal-200" : "text-xs font-bold text-teal-800"}>{clip(workspace.name, Math.min(84, grid().cell - grid().actions(window) - 24))}</Text>
                              <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>{clip(window.title, grid().cell - grid().actions(window) - 24 - (grid().icon ? grid().icon + 12 : 0))}</Text>
                            </View>
                          </View>
                        }>
                          <View class="w-full h-9 flex-row items-center justify-center gap-2">
                            <Text class={dark() ? "text-xs font-bold text-teal-200" : "text-xs font-bold text-teal-800"}>{clip(workspace.name, Math.min(84, grid().cell - 152))}</Text>
                            <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>{clip(window.title, grid().cell - 100)}</Text>
                          </View>
                          <View class={dark() ? "bg-slate-900 items-center justify-center" : "bg-slate-100 items-center justify-center"} style={{ width: grid().thumb, height: grid().imageHeight }}>
                            <AppIcon id={window.desktopId ?? window.appId ?? ""} name={window.title} size={44} />
                          </View>
                        </Show>
                      </View>
                      <View class="flex-row items-center justify-center">
                        <Show when={window.fullscreen && !window.minimized} fallback={
                          <Show when={(grid().thumb ? grid().cell >= 256 : grid().cell >= 480) && (window.minimized || window.canMaximize)}>
                            <TouchButton label={window.minimized ? "Show" : window.maximized ? "Restore" : "Maximize"}
                              onPress={() => window.minimized ? focusWindow(window) : request({ toggleMaximize: window.id })} />
                          </Show>
                        }>
                          <TouchButton label="Windowed" onPress={() => request({ exitFullscreen: window.id })} />
                        </Show>
                        <Show when={workspaces().length > 1 && (!window.fullscreen || window.minimized || grid().cell >= 364)}>
                          <TouchButton label="Move" selected={moving() === window.id} onPress={() => {
                            setTarget(0);
                            setMoving(moving() === window.id ? undefined : window.id);
                          }} />
                        </Show>
                        <View focusable onPress={() => request({ closeWindow: window.id })} class={dark() ? "w-12 h-12 rounded-full items-center justify-center bg-slate-200 active:bg-white" : "w-12 h-12 rounded-full items-center justify-center active:bg-slate-200"}>
                          <Icon name="close" size={21} />
                        </View>
                      </View>
                    </View>
                  </View>
                </View>
              )}
            </For>
          </View>
        )} />
      </Show>
    </View>
  );
}
