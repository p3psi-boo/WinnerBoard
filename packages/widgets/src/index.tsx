import { For, Show, createEffect, createMemo, createSignal } from "solid-js";
import { Text, View, useViewport } from "@pocketjs/framework/solid/components";
import {
  activeWorkspace, desktop, displays, listOffset, motionRect, onContextMenu, onShellGesture, onShellKey,
  request, showPage, textField, workspaces, type Action, type App, type Page, type Window,
} from "@winnerboard/sdk";
import { AccentFill, AppIcon, Icon, TouchButton, type SymbolName } from "@winnerboard/ui";
import { takePrefill } from "./hub";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";
import { Options, settingLinks } from "./settings";
export { clip, type Area } from "./panel";
export { Settings, Options, Controls, controlsHeight, Desks, PenTools, Capture, Shortcuts, openSettings } from "./settings";
export { Hub, Notifications, WidgetCard, noticeCount } from "./hub";

const shortcuts = [
  { page: "hub", name: "Hub" },
  { page: "overview", name: "Overview" },
  { page: "desks", name: "Desks" },
  { page: "notifications", name: "Inbox" },
  { page: "controls", name: "Controls" },
  { page: "settings", name: "Settings" },
] as const satisfies readonly { page: Page & SymbolName; name: string }[];

type Tile = App & { members?: App[] };
type Entry = Tile | { name: string; icon: SymbolName; window?: Window; action: Action | (() => void) | null };

function columns(width: number) {
  return Math.max(3, Math.floor(width / 90));
}

export function launcherHeight(width: number) {
  const state = desktop();
  const suggestions = state?.canSearchFiles || state?.settings.recent.length || state?.frequent.length;
  if (state?.appPage) return 496;
  return 96 + (suggestions ? 88 : 0) + Math.ceil(((state?.apps.length ?? 0) + shortcuts.length + Number(state?.canSearchFiles)) / columns(width)) * 92;
}

export function Launcher(props: Area) {
  const viewport = useViewport();
  const page = () => desktop()?.appPage;
  const [query, setQuery] = createSignal(page()?.query ?? desktop()?.query ?? "");
  const [selected, setSelected] = createSignal(0);
  const [folderId, setFolderId] = createSignal<string>();
  const [rename, setRename] = createSignal<string>();
  const [context, setContext] = createSignal<Tile>();
  const [drop, setDrop] = createSignal<{ app: Tile; x: number; y: number; id?: string; group: boolean }>();
  const dark = () => desktop()?.settings.dark;
  const folders = createMemo(() => {
    const apps = desktop()?.apps ?? [];
    return desktop()?.folders.flatMap(([name, ids]) => {
      const members = ids.flatMap(id => apps.filter(app => app.id === id));
      return members.length > 1 ? [{ ...members[0], name, members }] : [];
    }) ?? [];
  });
  const folder = () => folders().find(item => item.id === folderId());
  const paging = () => !folder() && (page()?.pages ?? 1) > 1 && page()?.query === query();
  const suggestions = createMemo(() => {
    const state = desktop();
    if (!state?.canLaunch || query() || folder() || props.height < 284 || page()?.index) return [];
    const recent: Entry[] = [];
    for (const id of new Set([...state.settings.recent.slice(0, 1), ...state.frequent, ...state.settings.recent])) {
      const app = state.apps.find(app => app.id === id);
      if (app) recent.push(app);
    }
    for (const [i, doc] of state.documents.slice(0, 2).entries()) {
      recent.splice(1 + 2 * i, 0, { name: doc.name, icon: "files", action: { openDocument: doc.id } });
    }
    return recent.slice(0, Math.max(1, Math.floor(props.width / 138)));
  });
  const header = () => (props.height < (paging() ? 144 : 188) ? 48 : 96) + (suggestions().length ? 88 : 0);
  const row = () => props.height - header() < 92 || query().trim() ? 48 : 92;
  const count = () => row() === 48 ? 1 : columns(props.width);
  const items = createMemo<Entry[]>(() => {
    const state = desktop();
    if (!state) return [];
    const open = folder();
    if (open) return open.members;
    const choices: Entry[] = [];
    for (const { page, name } of shortcuts) choices.push({ name, icon: page, action: { showPage: page } });
    if (state.canSearchFiles) choices.push({ name: "Recent files", icon: "files", action: { showPage: "files" } });
    if (query().trim()) {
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
      if (!state.rdpSession) choices.push({ name: "Clipboard history", icon: "code", action: { showPage: "clipboard" } });
      choices.push({ name: "Keyboard shortcuts", icon: "terminal", action: { showPage: "shortcuts" } });
      if (state.canAnnotate) choices.push({ name: "Screen capture · Screenshot", icon: "ink", action: { showPage: "capture" } });
      for (const link of settingLinks()) choices.push({ ...link, icon: "settings" });
    }
    const search = query().trim().toLowerCase();
    const terms = search.split(/\s+/);
    const apps = state.appPage
      ? state.appPage.query === query() ? state.apps.slice(0, state.appPage.count) : []
      : state.apps.filter(app => {
        const text = [app.name, app.id, app.keywords].join(" ").toLowerCase();
        return terms.every(term => text.includes(term));
      });
    if (!search) {
      const tiles = apps.flatMap(app => {
        const group = folders().find(folder => folder.members.some(member => member.id === app.id));
        return group ? group.id === app.id ? [group] : [] : [app];
      });
      return [...tiles, ...choices];
    }
    const results: Entry[] = [...apps, ...choices.filter(item => terms.every(term => item.name.toLowerCase().includes(term)))];
    if (query() === state.query) {
      for (const contact of state.contacts) {
        results.push({ name: contact.name + " · " + contact.email, icon: "mail", action: state.canLaunch ? { compose: contact.id } : null });
      }
      for (const doc of state.documents) {
        results.push({ name: doc.name, icon: "files", action: state.canLaunch ? { openDocument: doc.id } : { showPage: "files" } });
      }
    }
    const preference = [...state.frequent, ...state.settings.recent];
    const rank = (entry: Entry) => {
      const name = entry.name.toLowerCase();
      const match = name === search ? 0 : name.startsWith(search) ? 1 : name.includes(search) ? 2 : 3;
      const index = "id" in entry ? preference.indexOf(entry.id) : -1;
      return match * 16 + (index < 0 ? 15 : index);
    };
    return results.sort((a, b) => rank(a) - rank(b));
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
    } else if (item.members) {
      setFolderId(item.id);
      setSelected(0);
      reveal(props, header(), row(), rows().length, 0);
    } else {
      const index = items().findIndex(app => "id" in app && app.id === item.id);
      const recent = suggestions().indexOf(item);
      if (index < 0 && recent < 0) return;
      const cell = Math.floor(props.width / count());
      const compact = row() === 48 || recent >= 0;
      const size = compact ? 32 : 44;
      const x = props.left + (recent >= 0 ? 12 + recent * Math.floor(props.width / suggestions().length)
        : index % count() * cell + (compact ? 12 : (cell - size) / 2));
      const y = props.top + (recent >= 0 ? 88 : header() + Math.floor(index / count()) * row() - listOffset() + (compact ? 6 : 9));
      request({ launchFrom: { app: item.id, rect: motionRect(viewport(), x, y, size, size) } });
    }
  };
  const waiting = () => {
    const current = page();
    return current && (current.query !== query() || current.index !== requestedPage);
  };
  const submit = () => {
    const item = selected() < 0 ? suggestions()[suggestions().length + selected()] : items()[selected()];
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
    setFolderId(undefined);
    setQuery(text);
    browse(0);
    request({ search: text });
  };
  const text = takePrefill("launcher");
  if (text !== undefined) reset(text);
  const compact = () => paging() && header() === 48;
  const searchWidth = () => compact() ? Math.max(121, props.width - 112) : props.width;
  const field = textField(() => context() || (folder() && rename() == null) ? undefined : ({
    id: rename() == null ? "search" : "folder", text: rename() ?? query(), limit: rename() == null ? 100 : 32,
    x: props.left + Math.min(searchWidth() - 56, 47 + Array.from(rename() ?? query()).length * 10),
    y: props.top + 12,
  }), text => rename() == null ? reset(text) : setRename(text));
  const saveName = () => {
    const name = rename()?.trim();
    if (name && folderId()) request({ renameFolder: { id: folderId()!, name } });
    setRename(undefined);
  };
  const back = () => {
    setRename(undefined);
    setFolderId(undefined);
    setSelected(0);
    reveal(props, header(), row(), rows().length, 0);
  };
  const appAt = (x: number, y: number) => {
    const left = x - props.left;
    const top = y - props.top - header();
    const width = Math.floor(props.width / count());
    const column = Math.floor(left / width);
    if (context() || left < 0 || top < 0 || column >= count() || y >= props.top + props.height) return;
    const index = Math.floor((top + listOffset()) / row()) * count() + column;
    const item = items()[index];
    if (item && "id" in item) return { item, index, center: Math.abs(left - (column + .5) * width) < width * .27 };
  };
  onContextMenu((x, y) => {
    const app = appAt(x, y);
    if (!app) return false;
    setSelected(app.index);
    setContext(app.item);
    return true;
  });
  let dragging: Tile | undefined;
  onShellGesture((kind, x, y) => {
    if (kind === "down") {
      dragging = !folder() && !query() && row() > 48 ? appAt(x, y)?.item : undefined;
      return !!dragging;
    }
    if (!dragging) return false;
    const target = appAt(x, y);
    const valid = target && target.item.id !== dragging.id;
    const group = !!target?.center && !dragging.members;
    if (kind === "drag") setDrop({
      app: dragging, x: x - props.left - 24, y: y - props.top - 24, id: valid ? target.item.id : undefined, group,
    });
    if (kind === "drop" || kind === "cancel") {
      if (kind === "drop" && valid) {
        const from = items().findIndex(app => "id" in app && app.id === dragging?.id);
        setSelected(target.index - Number(group && from >= 0 && from < target.index));
        request({ arrangeApp: { id: dragging.id, target: target.item.id, group } });
      }
      dragging = undefined;
      setDrop(undefined);
    }
    return true;
  });
  onShellKey(key => {
    if (rename() != null) {
      if (key === "Enter") saveName();
      else field.key(key);
      return;
    }
    if (folder() && key === "Backspace") return back();
    if (key === "Enter") {
      if (waiting()) submitBy = Date.now() + 500;
      else submit();
      return;
    }
    submitBy = 0;
    if (field.key(key)) return;
    if (suggestions().length && selected() < 0) {
      setSelected(key === "ArrowDown" || key === "Tab" ? 0 :
        nextIndex(key, selected() + suggestions().length, suggestions().length) - suggestions().length);
      return;
    }
    if (suggestions().length && key === "ArrowUp" && selected() < count()) {
      setSelected(-suggestions().length);
      return;
    }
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
  const current = () => {
    if (drop()) return;
    const item = items()[selected()];
    if (item && "id" in item) return item;
  };
  const highlighted = (item: Entry, index: number) => drop()
    ? "id" in item && item.id === drop()?.id
    : selected() === index;
  const pin = (app: App) => request({ setPinned: { id: app.id, pinned: !pinned(app) } });
  const closeMenu = () => {
    setContext(undefined);
    reveal(props, header(), row(), rows().length, Math.floor(selected() / count()));
  };
  const options = createMemo(() => {
    const app = context();
    if (!app) return [];
    return [
      { title: app.members ? "Open folder" : "Open", run: () => { closeMenu(); choose(app); } },
      app.members ? { title: "Rename folder", run: () => { closeMenu(); choose(app); setRename(app.name); } }
        : { title: pinned(app) ? "Unpin from shelf" : "Pin to shelf", run: () => { pin(app); closeMenu(); } },
      ...folder() ? [{ title: "Remove from folder", run: () => {
        request({ removeFromFolder: app.id });
        closeMenu();
        back();
      } }] : [],
    ];
  });
  const suggestionWidth = () => Math.floor(props.width / Math.max(1, suggestions().length));
  return (
    <View class="w-full flex-col">
      <Show when={context()}>{app =>
        <Options {...props} items={options()} section={app().name} back={closeMenu} />
      }</Show>
      <Show when={!context()}>
        <Show when={folder()}>{open =>
          <View class="w-full h-12 flex-row items-center justify-between pl-2 bg-white rounded-[24]">
            <TouchButton label="Back" onPress={back} />
            <View focusable onPress={() => setRename(open().name)} class="h-12 items-center justify-center">
              <Text class={rename() == null ? "text-base font-bold text-slate-900" : "text-base font-bold text-teal-800"}>
                {clip((rename() ?? open().name) + field.composing(), props.width - 156, "text-base font-bold")}
              </Text>
            </View>
            <TouchButton label={rename() == null ? "Rename" : "Save"} selected={rename() != null}
              onPress={() => rename() == null ? setRename(open().name) : saveName()} />
          </View>
        }</Show>
        <Show when={!folder()}>
          <View class="w-full h-12 flex-row items-center justify-between pl-4 bg-white rounded-[24]">
            <View class="flex-row items-center gap-2">
              <Icon name="search" size={22} />
              <Text class={field.composing() ? "text-base text-teal-800" : query() ? "text-base text-slate-950" : "text-base text-slate-600"}>
                {query() || field.composing() ? Array.from(query() + field.composing()).slice(-Math.floor((searchWidth() - 105) / 16)).join("")
                  : compact() ? "" : props.width < 350 ? "Search apps" : desktop()?.canSearchFiles ? "Search apps, files and settings" : "Search apps and settings"}
              </Text>
            </View>
            <Show when={compact()}>{pager()}</Show>
            <View focusable onPress={() => query() ? reset("") : showPage("desktop")}
              class="w-12 h-12 items-center justify-center rounded-full hover:bg-slate-100 active:bg-teal-100">
              <Icon name="close" size={20} />
            </View>
          </View>
        </Show>
        <Show when={suggestions().length}>
          <View class="w-full flex-col justify-end" style={{ height: 88 }}>
            <View class="h-7 pl-2 items-center">
              <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>Continue</Text>
            </View>
            <View class="flex-row">
              <For each={suggestions()}>{(item, i) =>
                <View class="items-center justify-center" style={{ width: suggestionWidth(), height: 56 }}>
                  <View focusable onPress={() => choose(item)} style={{ width: suggestionWidth() - 6, height: 52 }}
                    class={selected() === i() - suggestions().length
                      ? "flex-row items-center pl-3 gap-2 rounded-[16] bg-teal-100"
                      : dark() ? "flex-row items-center pl-3 gap-2 rounded-[16] bg-slate-800 hover:bg-slate-700"
                      : "flex-row items-center pl-3 gap-2 rounded-[16] bg-white hover:bg-teal-100"}>
                    {"id" in item ? <AppIcon id={item.id} name={item.name} size={32} /> : <Icon name={item.icon} size={32} />}
                    <Text class={dark() && selected() !== i() - suggestions().length ? "text-sm text-white" : "text-sm text-slate-900"}>
                      {clip(item.name, suggestionWidth() - 68, "text-sm")}
                    </Text>
                  </View>
                </View>
              }</For>
            </View>
          </View>
        </Show>
        <Show when={header() > 48}>
          <View class="h-12 w-full flex-row justify-between items-center pl-2">
            <Show when={paging()} fallback={
              <Text class={desktop()?.settings.dark ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>
                {drop() ? drop()?.group ? "Group apps" : "Move app" : query() ? items().length ? "Best match" : "Search" : folder() ? "Folder apps" : "All apps"}
              </Text>
            }>{pager()}</Show>
            <Show when={current()}>{app =>
              <TouchButton label={app().members || folder() ? "Options" : pinned(app()) ? "Unpin" : "Pin to shelf"}
                onPress={() => app().members || folder() ? setContext(app()) : pin(app())} />
            }</Show>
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
                      ? highlighted(item, start + index()) ? "flex-row rounded-[16] gap-2 items-center pl-3 bg-teal-100 active:bg-teal-200"
                        : desktop()?.settings.dark
                        ? "flex-row rounded-[16] gap-2 items-center pl-3 hover:bg-slate-700 active:bg-teal-800"
                        : "flex-row rounded-[16] gap-2 items-center pl-3 hover:bg-white active:bg-teal-100"
                      : highlighted(item, start + index())
                      ? "flex-col rounded-[16] gap-2 items-center justify-center bg-teal-100 active:bg-teal-200"
                      : desktop()?.settings.dark
                      ? "flex-col rounded-[16] gap-2 items-center justify-center hover:bg-slate-700 active:bg-teal-800"
                      : "flex-col rounded-[16] gap-2 items-center justify-center hover:bg-white active:bg-teal-100"}
                    style={{ width: Math.floor(props.width / count()), height: row() - 4, opacity: "id" in item && drop()?.app.id === item.id ? .45 : 1 }}
                  >
                    <AccentFill selected={highlighted(item, start + index())} radius={16} tint />
                    {"id" in item && item.members
                      ? <View class="rounded-[16] bg-slate-200" style={{ width: row() === 48 ? 32 : 44, height: row() === 48 ? 32 : 44 }}>
                        <For each={item.members.slice(0, 4)}>{(app, i) =>
                          <View class="absolute top-0 left-0" style={{
                            translateX: 3 + i() % 2 * (row() === 48 ? 14 : 20),
                            translateY: item.members?.length === 2 ? row() === 48 ? 10 : 13 : 3 + Math.floor(i() / 2) * (row() === 48 ? 14 : 20),
                          }}>
                            <AppIcon id={app.id} name={app.name} size={row() === 48 ? 12 : 18} />
                          </View>
                        }</For>
                      </View>
                      : "action" in item && !item.window
                      ? <Icon name={item.icon} size={row() === 48 ? 32 : 44} />
                      : <AppIcon id={"action" in item ? item.window?.desktopId ?? item.window?.appId ?? "" : item.id} name={item.name} size={row() === 48 ? 32 : 44} />}
                    <Text class={dark() && !highlighted(item, start + index())
                      ? desktop()?.settings.largeText ? "text-base text-white" : "text-xs text-white"
                      : desktop()?.settings.largeText ? "text-base text-slate-900" : "text-xs text-slate-900"}>
                      {clip(item.name, Math.floor(props.width / count()) - (row() === 48 ? 80 : 8), desktop()?.settings.largeText ? "text-base" : "text-xs")}
                    </Text>
                    <Show when={"id" in item && !item.members && pinned(item)}>
                      <View class="absolute top-1 right-1 w-5 h-5 items-center justify-center rounded-full bg-white">
                        <Icon name="pin" size={17} />
                      </View>
                    </Show>
                  </View>
                )}
              </For>
            </View>
          )} />
        </Show>
        <Show when={drop()}>{drag =>
          <View class="absolute left-0 top-0" style={{ translateX: drag().x, translateY: drag().y, hitPass: 1 }}>
            <AppIcon id={drag().app.id} name={drag().app.name} size={48} />
          </View>
        }</Show>
      </Show>
    </View>
  );
}

export { WindowList, appKey, showGroup } from "./overview";
