import { For, Show, createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { Text, View } from "@pocketjs/framework/solid/components";
import {
  activateWorkspace, activeDisplay, activeWorkspace, desktop, displays, focusWindow, listOffset, onContextMenu,
  onShellGesture, onShellKey, onWindowPreviews, request, setLayout, setList, showPage, textField, workspaces,
  type Layout, type Window, type WindowPreview, type Workspace,
} from "@winnerboard/sdk";
import { AccentFill, AppIcon, Icon, TouchButton } from "@winnerboard/ui";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";

const layouts: readonly Layout[] = ["floating", "split", "columns", "rows", "tiled"];
const [group, setGroup] = createSignal<string>();

export function appKey(window: Window) {
  return window.desktopId ?? window.appId ?? "#" + window.id;
}

export function showGroup(id: string) {
  setGroup(id);
  showPage("overview");
}

function DeskPreview(props: { desk: Workspace; width: number }) {
  const boxes = createMemo(() => props.desk.windows.flatMap(w => w.bounds ? [w.bounds] : []).slice(0, 8).reverse());
  return (
    <View class="rounded-[8] overflow-hidden bg-slate-300" style={{ width: props.width, height: 48 }}>
      <For each={boxes()}>{([x, y, width, height], i) =>
        <View class={i() === boxes().length - 1
          ? "absolute top-0 left-0 bg-white rounded-[4] border-2 border-teal-700"
          : "absolute top-0 left-0 bg-slate-100 rounded-[4] border-2 border-slate-400"}
          style={{ translateX: Math.round(props.width * x / 10000), translateY: Math.round(48 * y / 10000),
            width: Math.max(5, Math.round(props.width * width / 10000)), height: Math.max(5, Math.round(48 * height / 10000)) }} />
      }</For>
    </View>
  );
}

export function WindowList(props: Area) {
  const switcher = () => desktop()?.switcher;
  const snap = () => desktop()?.snapSuggestion;
  const chooser = () => !!(switcher() || snap());
  const dark = () => desktop()?.settings.dark;
  const [deskId, selectDesk] = createSignal(activeWorkspace()?.id);
  const desk = () => workspaces().find(w => w.id === deskId()) ?? activeWorkspace()!;
  const remote = (w: Workspace) => displays().some(d => d.workspace === w.id && d.id !== activeDisplay()?.id);
  const [zoom, setZoom] = createSignal(1);
  const [cursor, setCursor] = createSignal(0);
  const [moving, setMoving] = createSignal<number>();
  const [target, setTarget] = createSignal(-1);
  const [context, setContext] = createSignal<number>();
  const [editing, setEditing] = createSignal<number>();
  const [name, setName] = createSignal("");
  const field = textField(() => editing() == null ? undefined : {
    id: "desk", text: name(), x: props.left + Math.min(props.width - 108, 16 + Array.from(name()).length * 10),
    y: props.top + 16, limit: 40,
  }, setName);
  const saveName = () => {
    if (editing() && name().trim()) request({ renameDesk: { id: editing()!, name: name() } });
    setEditing(undefined);
  };
  const entries = createMemo(() => {
    const ids = switcher()?.[0] ?? snap()?.[2];
    const desks = ids || group() ? workspaces() : [desk()];
    const entries = desks.flatMap(workspace => workspace.windows.flatMap(window => {
      if (ids ? !ids.includes(window.id) : group() && appKey(window) !== group()) return [];
      const pair = !snap() && (!group() || switcher()) && window.partner && workspace.windows.find(w => w.id === window.partner);
      if (pair && !ids && workspace.windows.indexOf(window) > workspace.windows.indexOf(pair)) return [];
      const windows = pair ? [window, pair].sort((a, b) => (a.bounds?.[0] ?? 0) - (b.bounds?.[0] ?? 0)) : [window];
      return [{ workspace, window, windows }];
    }));
    return ids ? entries.sort((a, b) => ids.indexOf(a.window.id) - ids.indexOf(b.window.id)) : entries;
  });
  onCleanup(() => setGroup(undefined));
  const index = () => switcher() ? entries().findIndex(entry => entry.window.id === switcher()![1])
    : Math.min(cursor(), entries().length - 1);
  const small = () => props.height < 300 || props.width < 420;
  const header = () => switcher() ? 0 : snap() || small() ? 60 : 108;
  const deskSpace = () => props.width - (small() ? 152 : props.width >= 692 ? 390 : 244);
  const perPage = () => Math.max(1, Math.floor(deskSpace() / (small() ? 88 : 118)));
  const [page, setPage] = createSignal(Math.floor(Math.max(0, workspaces().indexOf(desk())) / perPage()));
  const pages = () => Math.ceil(workspaces().length / perPage());
  const first = () => Math.min(page(), pages() - 1) * perPage();
  const desks = () => workspaces().slice(first(), first() + perPage());
  const deskWidth = () => Math.min(small() ? 108 : 132, Math.floor(deskSpace() / desks().length));
  const deskAt = (x: number, y: number) => {
    const i = Math.floor((x - props.left - 4) / deskWidth());
    return !chooser() && y >= props.top && y < props.top + header() - 8 && i >= 0 && i < desks().length ? first() + i : -1;
  };
  const grid = createMemo(() => {
    const count = entries().length;
    const available = props.height - header();
    const previews = desktop()?.previews;
    const columns = Math.max(1, Math.min(count, Math.floor(props.width / (switcher() ? 208 : (previews ? 238 : 208) * zoom()))));
    const paired = entries().some(item => item.windows.length > 1);
    const cell = Math.min(Math.floor(props.width / columns), !previews ? 280 : paired ? 720 : 548);
    const rows = switcher() ? 1 : Math.ceil(count / columns);
    const maxHeight = switcher() ? available : Math.max(116, Math.floor(available / Math.min(3, rows || 1)));
    const thumb = previews ? Math.max(64, Math.min(512, Math.floor((cell - 32) / (paired && count === 1 ? 32 : 16)) * 16,
      Math.floor((maxHeight - 64) / 9) * 16)) : 0;
    const picture = thumb ? thumb * 9 / 16 : Math.min(72, maxHeight - 64);
    const row = picture + 64;
    const top = header() + Math.max(0, Math.floor((available - row * rows) / 2));
    const start = switcher() ? Math.max(0, Math.min(count - columns, index() - Math.floor(columns / 2))) : 0;
    return { cell, columns, rows, row, picture, top, start, thumb };
  });
  const visible = createMemo(() => Array.from({ length: grid().rows }, (_, i) => grid().start + i * grid().columns));
  const rowTop = () => props.top + grid().top;
  const columnLeft = (first: number) => Math.floor((props.width - Math.min(entries().length - first, grid().columns) * grid().cell) / 2);
  const pictureWidth = (count: number) => count === 1 ? grid().thumb : Math.floor((grid().cell - 36) / 32) * 16;
  const itemAt = (x: number, y: number) => {
    const { start, row, cell, columns } = grid();
    if (y < rowTop() || y >= props.top + props.height) return;
    const first = start + Math.floor((y - rowTop() + listOffset()) / row) * columns;
    const col = Math.floor((x - props.left - columnLeft(first)) / cell);
    if (col < 0 || col >= columns) return;
    const entry = entries()[first + col];
    if (!entry) return;
    const right = x - props.left - columnLeft(first) - col * cell >= cell / 2;
    return entry.windows.length > 1 && right ? entry.windows[1] : entry.windows[0];
  };
  const select = (workspace: Workspace) => {
    if (moving()) {
      request({ moveWindow: { window: moving()!, workspace: workspace.id } });
      setMoving(undefined);
      setTarget(-1);
    } else if (workspace.id === desk().id && !group() && !remote(workspace)) {
      activateWorkspace(workspace);
    } else {
      setGroup(undefined);
      selectDesk(workspace.id);
      setCursor(0);
      setContext(undefined);
      setList(rowTop(), props.height - grid().top, 0, 0, props.left, props.width);
    }
  };
  const choose = (window: Window, workspace: Workspace) => {
    if (snap()) request({ pairWindow: window.id });
    else if (remote(workspace) && !switcher()) setMoving(window.id);
    else focusWindow(window);
  };
  const selected = () => entries().flatMap(entry => entry.windows).find(w => w.id === context());
  createEffect(() => {
    if (context() && !selected()) setContext(undefined);
    if (moving() && !entries().some(entry => entry.windows.some(w => w.id === moving()))) setMoving(undefined);
  });
  const resize = (scale: number, offset?: number) => {
    const before = grid();
    const i = Math.max(0, index());
    const y = Math.floor(i / before.columns) * before.row - listOffset();
    const anchor = y >= 0 && y < props.height - before.top ? i : Math.floor(listOffset() / before.row) * before.columns;
    setZoom(Math.max(0.75, Math.min(1.75, scale)));
    const { top, columns, row, rows } = grid();
    const height = props.height - top;
    setList(rowTop(), height, Math.max(0, rows * row - height),
      offset ?? Math.max(0, Math.floor(anchor / columns) * row - Math.max(0, y)), props.left, props.width);
  };
  let pinch: { scale: number; offset: number } | undefined;
  let pressed: { window: number } | { desk: number } | undefined;
  onContextMenu((x, y) => {
    if (chooser()) return false;
    const workspace = workspaces()[deskAt(x, y)];
    if (workspace) {
      setName(workspace.name);
      setEditing(workspace.id);
    } else {
      const window = itemAt(x, y);
      if (!window) return false;
      setContext(window.id);
    }
    return true;
  });
  onShellGesture((kind, x, y, ratio) => {
    if (chooser()) return false;
    if (kind === "zoom" && entries().length) {
      pinch ??= { scale: zoom(), offset: listOffset() };
      resize(pinch.scale * ratio);
      return true;
    }
    if (kind === "zoomEnd" || kind === "cancel") {
      if (kind === "cancel" && pinch) resize(pinch.scale, pinch.offset);
      pinch = undefined;
      if (pressed) setMoving(undefined);
      pressed = undefined;
      setTarget(-1);
      return false;
    }
    if (kind === "down") {
      if (editing() || context() || moving()) return false;
      const workspace = workspaces()[deskAt(x, y)];
      const window = itemAt(x, y);
      pressed = workspace ? { desk: workspace.id } : window ? { window: window.id } : undefined;
      return !!pressed;
    }
    if (!pressed) return false;
    if (kind === "drag" || kind === "drop") {
      if ("window" in pressed) setMoving(pressed.window);
      setTarget(deskAt(x, y));
      if (kind === "drop") {
        const workspace = workspaces()[target()];
        if (workspace) {
          if ("desk" in pressed) request({ reorderDesk: { id: pressed.desk, index: target() } });
          else select(workspace);
        }
        setMoving(undefined);
        setTarget(-1);
        pressed = undefined;
      }
      return true;
    }
    return false;
  });
  onWindowPreviews(() => {
    const { start, columns, cell, row, picture, rows, thumb } = grid();
    const bottom = props.top + props.height;
    const rects: WindowPreview[] = [];
    if (thumb) for (let r = Math.max(0, Math.floor(listOffset() / row)); r < rows; r++) {
      const y = Math.round(rowTop() + r * row + 8 - listOffset());
      if (y >= bottom || rects.length >= 12) break;
      if (y + picture <= rowTop()) continue;
      const first = start + r * columns;
      entries().slice(first, first + columns).forEach(({ windows }, i) => {
        const width = pictureWidth(windows.length);
        const x = props.left + columnLeft(first) + i * cell + Math.floor((cell - width * windows.length) / 2);
        windows.forEach((window, j) => rects.push([window.id, x + j * width, y, width, picture, rowTop(), bottom]));
      });
    }
    return rects;
  });
  onShellKey(key => {
    if (switcher()) return;
    if (editing()) {
      if (key === "Enter") saveName();
      else field.key(key);
      return;
    }
    if (moving()) {
      if (key === "Enter") {
        const workspace = workspaces()[target()];
        if (workspace) select(workspace);
      } else if (key === "Backspace") {
        setMoving(undefined);
        setTarget(-1);
      } else {
        const next = nextIndex(key, Math.max(0, target()), workspaces().length);
        setPage(Math.floor(next / perPage()));
        setTarget(next);
      }
      return;
    }
    if (key === "PageUp" || key === "PageDown") {
      if (!chooser() && workspaces().length > 1) {
        const i = nextIndex(key === "PageUp" ? "ArrowLeft" : "ArrowRight", workspaces().indexOf(desk()), workspaces().length);
        setPage(Math.floor(i / perPage()));
        select(workspaces()[i]);
      }
      return;
    }
    if (key === "+" || key === "=" || key === "-" || key === "0") {
      if (entries().length && !pinch) resize(key === "0" ? 1 : zoom() + (key === "-" ? -0.25 : 0.25));
      return;
    }
    const entry = entries()[index()];
    if (entry && key === "Enter") return choose(entry.window, entry.workspace);
    if (entry && key === " " && !chooser()) {
      setTarget(workspaces().indexOf(entry.workspace));
      setMoving(entry.window.id);
      return;
    }
    const { columns, row, rows, top } = grid();
    setCursor(nextIndex(key, Math.max(0, index()), entries().length, columns));
    if (index() >= 0) reveal(props, top, row, rows, Math.floor(index() / columns));
  });
  return (
    <View class="w-full flex-col" style={{ height: props.height }}>
      <Show when={!switcher()}>
        <View class="w-full justify-start" style={{ height: header() }}>
          <View class={dark() ? "w-full flex-row px-1 items-center justify-between rounded-[24] bg-slate-800"
            : "w-full flex-row px-1 items-center justify-between rounded-[24] bg-slate-50"}
            style={{ height: header() - 8 }}>
            <Show when={snap()}>
              <Text class={dark() ? "text-sm font-bold text-white pl-3" : "text-sm font-bold text-slate-900 pl-3"}>
                {clip("Pair a window", props.width - 72)}
              </Text>
            </Show>
            <Show when={!snap() && editing()}>
              <View class="flex-row h-12 items-center pl-3 rounded-[16] bg-white" style={{ width: props.width - 132 }}>
                <Text class="text-base text-slate-900">{clip(name() + field.composing(), props.width - 152, "text-base")}</Text>
              </View>
              <TouchButton label="Save" selected onPress={saveName} />
            </Show>
            <Show when={!snap() && !editing() && selected()}>{w => (
              <View class="flex-row items-center">
                <Show when={workspaces().length > 1}>
                  <TouchButton label="Move" onPress={() => { setMoving(w().id); setContext(undefined); }} />
                </Show>
                <Show when={w().fullscreen || w().canMaximize || w().minimized}>
                  <TouchButton label={w().minimized ? "Show" : w().fullscreen ? "Windowed" : w().maximized ? "Restore" : "Maximize"}
                    onPress={() => {
                      if (w().minimized) focusWindow(w());
                      else if (w().fullscreen) request({ exitFullscreen: w().id });
                      else request({ toggleMaximize: w().id });
                      setContext(undefined);
                    }} />
                </Show>
              </View>
            )}</Show>
            <Show when={!snap() && !editing() && !selected()}>
              <View class="flex-row items-center">
                <For each={desks()}>{(workspace, i) => {
                  const active = () => target() === first() + i() || (!moving() && workspace.id === desk().id && !group());
                  return (
                    <View focusable onPress={() => select(workspace)}
                      class={active() ? "flex-col items-center justify-center rounded-[20] bg-teal-100"
                        : "flex-col items-center justify-center rounded-[20] hover:bg-slate-200 active:bg-teal-200"}
                      style={{ width: deskWidth(), height: header() - 16 }}>
                      <AccentFill selected={active()} tint radius={20} />
                      <Show when={!small()}><DeskPreview desk={workspace} width={deskWidth() - 24} /></Show>
                      <Text class={dark() && !active() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>
                        {clip(workspace.name, deskWidth() - 10)}
                      </Text>
                    </View>
                  );
                }}</For>
                <Show when={pages() > 1}>
                  <TouchButton label="..." onPress={() => setPage((page() + 1) % pages())} />
                </Show>
                <Show when={workspaces().length < 16 && !moving()}>
                  <TouchButton label={small() ? "+" : "+ Desk"} onPress={() => request({ createDesk: "" })} />
                </Show>
              </View>
            </Show>
            <View class="flex-row items-center">
              <Show when={!snap() && !editing() && !selected() && !small() && !moving()}>
                <Show when={props.width >= 692 && !group() && desk().layout} keyed>{layout =>
                  <>
                    <TouchButton label="Undo" onPress={() => request("undoLayout")} />
                    <TouchButton label={layout[0].toUpperCase() + layout.slice(1)} onPress={() =>
                      setLayout(desk(), layouts[(layouts.indexOf(layout) + 1) % layouts.length])} />
                  </>
                }</Show>
                <TouchButton label={group() ? "Show all" : "Desks"} onPress={() => group() ? setGroup(undefined) : showPage("desks")} />
              </Show>
              <View focusable onPress={() => {
                if (editing()) setEditing(undefined);
                else if (context()) setContext(undefined);
                else if (moving()) { setMoving(undefined); setTarget(-1); }
                else showPage("desktop");
              }} class="w-12 h-12 items-center justify-center rounded-full bg-slate-100 hover:bg-white active:bg-slate-200">
                <Icon name="close" size={22} />
              </View>
            </View>
          </View>
        </View>
      </Show>
      <Show when={entries().length} fallback={
        <View class="w-full flex-col items-center justify-center gap-3" style={{ height: props.height - header() }}>
          <Show when={props.height - header() >= 100}>
            <Text class={dark() ? "text-base font-bold text-white" : "text-base font-bold text-slate-900"}>No open windows</Text>
          </Show>
          <TouchButton label="Open launcher" selected onPress={() => showPage("launcher")} />
        </View>
      }>
        <View style={{ height: grid().top - header() }} />
        <Rows {...props} items={visible()} top={rowTop()} height={props.height - grid().top} row={grid().row} render={first => (
          <View class="w-full flex-row" style={{ paddingL: columnLeft(first) }}>
            <For each={entries().slice(first, first + grid().columns)}>{(entry, i) => {
              const active = () => entry.windows.some(w => w.id === moving() || w.id === context()) || first + i() === index();
              const title = () => {
                const showDesk = group() && !chooser() || switcher() && entry.workspace.id !== activeWorkspace()?.id;
                return (showDesk ? entry.workspace.name + " · " : "") + entry.windows.map(w => w.title).join(" + ");
              };
              const labelWidth = () => grid().cell - (chooser() ? 24 : entry.windows.length > 1 ? 120 : 68);
              const icon = () => !!grid().thumb && labelWidth() >= 156;
              return (
                <View class="items-center justify-center" style={{ width: grid().cell, height: grid().row }}>
                  <View class={active() ? "flex-col items-center rounded-[20] bg-teal-100"
                    : dark() ? "flex-col items-center rounded-[20] bg-slate-800" : "flex-col items-center rounded-[20] bg-white"}
                    style={{ width: grid().cell - 12, height: grid().row - 12 }}>
                    <AccentFill selected={active()} tint radius={20} />
                    <View class="flex-row items-center justify-center" style={{ height: grid().picture + 4 }}>
                      <For each={entry.windows}>{window =>
                        <View focusable onPress={() => choose(window, entry.workspace)}
                          class="h-full items-center justify-center rounded-[16] hover:bg-slate-200 active:bg-teal-200"
                          style={{ width: Math.floor((grid().cell - 16) / entry.windows.length) }}>
                          <AppIcon id={appKey(window)} name={window.title} size={44} />
                        </View>
                      }</For>
                    </View>
                    <View class="flex-row items-center justify-center">
                      <View focusable onPress={() => choose(entry.window, entry.workspace)} class="h-12 flex-row items-center justify-center gap-2"
                        style={{ width: labelWidth() }}>
                        <Show when={icon()}><AppIcon id={appKey(entry.window)} name={entry.window.title} size={24} /></Show>
                        <Text class={dark() && !active() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>
                          {clip(title(), labelWidth() - (icon() ? 40 : 8))}
                        </Text>
                      </View>
                      <Show when={!chooser() && entry.windows.length > 1}>
                        <TouchButton label="Ungroup" onPress={() => request({ ungroupWindow: entry.window.id })} />
                      </Show>
                      <Show when={!chooser() && entry.windows.length === 1}>
                        <View focusable onPress={() => request({ closeWindow: entry.window.id })}
                          class="w-12 h-12 items-center justify-center rounded-full bg-slate-100 hover:bg-white active:bg-slate-200">
                          <Icon name="close" size={18} />
                        </View>
                      </Show>
                    </View>
                  </View>
                </View>
              );
            }}</For>
          </View>
        )} />
      </Show>
    </View>
  );
}
