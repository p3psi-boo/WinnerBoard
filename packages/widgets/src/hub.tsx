import { For, Match, Show, Switch, createEffect, createMemo, createSignal, onCleanup } from "solid-js";
import { getOps } from "@pocketjs/framework/host";
import { Text, View } from "@pocketjs/framework/solid/components";
import {
  activateWorkspace, activeDisplay, clock, desktop, displays, listOffset, onContextMenu, onShellKey, request, setList, showPage,
  pressWidget, textField, widgetEntries, workspaces, type Desktop, type Widget, type WidgetEntry,
} from "@winnerboard/sdk";
import { AppIcon, Icon, SelectionMenu, TouchButton } from "@winnerboard/ui";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";
import { openSettings, widgetNames } from "./settings";

function progressLabel(progress: number | null) {
  return progress == null ? "" : "  " + progress + "%";
}

export function WidgetCard(props: { entry: WidgetEntry; width: number; height: number }) {
  const buttonWidth = () => Math.min(100, Math.max(48, Math.floor((props.width - 96) / (props.entry.buttons?.length || 1))));
  const textWidth = () => props.width - 24 - (props.entry.buttons?.length ?? 0) * buttonWidth();
  return (
    <View class={desktop()?.settings.dark
      ? "flex-row items-center rounded-[16] bg-slate-800 px-3 overflow-hidden"
      : "flex-row items-center rounded-[16] bg-white px-3 overflow-hidden"}
      style={{ height: props.height, width: props.width }}>
      <View class="flex-col justify-center gap-1" style={{ width: textWidth() }}>
        <Text class={desktop()?.settings.dark ? "text-sm font-bold text-teal-100" : "text-sm font-bold text-teal-800"}>
          {clip(props.entry.title, textWidth())}
        </Text>
        <Text class={desktop()?.settings.dark ? "text-lg text-white" : "text-lg text-slate-900"}>
          {clip(props.entry.value, textWidth(), "text-lg")}
        </Text>
      </View>
      <For each={props.entry.buttons}>
        {button => <TouchButton label={clip(button.label, buttonWidth() - 24)} onPress={() => pressWidget(props.entry, button.id)} />}
      </For>
    </View>
  );
}

export function noticeCount() {
  const state = desktop();
  return state ? state.notifications.length + Number(!!state.agent) + Number(!!state.agentPrompt) + state.agentTasks.length
    + widgetEntries("notifications").length : 0;
}

let prefill: { page: "launcher" | "hub"; text: string; expires: number } | undefined;

export function takePrefill(page: "launcher" | "hub") {
  const pending = prefill;
  prefill = undefined;
  if (pending?.page === page && Date.now() < pending.expires) return pending.text;
}

const dark = () => desktop()?.settings.dark;

type Notice = Desktop["notifications"][number];

function source(notice: Notice) {
  return notice.app && notice.urgency !== 2 ? notice.urgency + ":" + notice.app : String(notice.id);
}

export function Notifications(props: Area) {
  const [unfolded, setUnfolded] = createSignal<string>();
  const groups = createMemo(() => {
    const bySource = new Map<string, Notice[]>();
    for (const notice of desktop()!.notifications) {
      const key = source(notice);
      const group = bySource.get(key);
      if (group) group.push(notice);
      else bySource.set(key, [notice]);
    }
    return bySource;
  });
  const siblings = (notice: Notice) => {
    const group = groups().get(source(notice));
    return group?.[0] === notice ? group.length - 1 : 0;
  };
  const notices = createMemo(() => {
    const state = desktop()!;
    return [
      ...state.agentPrompt && state.agent ? [{ ...state.agentPrompt, connection: state.agent.id }] : [],
      ...state.agent ? [state.agent] : [],
      ...[...groups()].flatMap(([key, group]) => key === unfolded() ? group : group[0]),
      ...state.agentTasks.map(([name, status, progress]): WidgetEntry => ({
        mount: "widget", location: "notifications", title: name, value: status + progressLabel(progress),
      })),
      ...widgetEntries("notifications"),
    ];
  });
  const [index, setIndex] = createSignal(0);
  const answer = (item: { connection: number; id: number }, approved: boolean) =>
    request({ answerAgent: { connection: item.connection, id: item.id, approved } });
  const [reading, setReading] = createSignal<number>();
  const detail = createMemo(() => desktop()?.notifications.find(n => n.id === reading()));
  const [line, setLine] = createSignal(0);
  const lines = createMemo(() => {
    const notice = detail();
    if (!notice) return [];
    // PocketJS regular atlas slots for text-lg (18 px) and text-sm (14 px).
    const slot = desktop()?.settings.largeText ? 3 : 1;
    const width = props.width - 24;
    const ops = getOps();
    const text = [notice.summary, notice.body].filter(Boolean).join("\n").split(/\r?\n/).flatMap(paragraph => {
      const ends = ops.wrapText?.(paragraph, slot, width) ?? [];
      let start = 0;
      return [...ends, paragraph.length].map(end => {
        const value = paragraph.slice(start, end);
        start = end;
        return value;
      });
    });
    return [
      ...Array.from({ length: Math.ceil(text.length / 2) }, (_, i) => text.slice(i * 2, i * 2 + 2)),
      ...notice.actions.map(([key, label]) => ({ key, label })),
    ];
  });
  const selected = () => Math.min(index(), notices().length - 1);
  const row = () => notices().some(n => "actions" in n && n.actions.length) ? 148 : 96;
  const [target, setTarget] = createSignal<Notice>();
  const [button, setButton] = createSignal(0);
  let scroll = 0;
  const open = (notice: Notice) => {
    const key = source(notice);
    if (siblings(notice) && unfolded() !== key) {
      setUnfolded(key);
      setIndex(notices().indexOf(notice));
      reveal(props, 0, row(), notices().length, selected());
    } else {
      setIndex(notices().indexOf(notice));
      setLine(0);
      setReading(notice.id);
      reveal(props, 52, 52, lines().length, 0);
    }
  };
  const back = () => {
    setReading(undefined);
    reveal(props, 0, row(), notices().length, selected());
  };
  const close = () => {
    setTarget(undefined);
    const header = detail() ? 52 : 0;
    const height = props.height - header;
    setList(props.top + header, height, Math.max(0, (detail() ? lines().length * 52 : notices().length * row()) - height), scroll, props.left, props.width);
  };
  const clearPending = () => {
    if (desktop()?.page !== prefill?.page) prefill = undefined;
  };
  createEffect(clearPending);
  onCleanup(clearPending);
  createEffect(() => {
    if (reading() != null && !detail()) back();
    const notice = target();
    if (!notice) return;
    const current = desktop()?.notifications.find(n => n.id === notice.id);
    if (JSON.stringify(current) !== JSON.stringify(notice)) close();
  });
  onContextMenu((x, y) => {
    if (target() || x < props.left || x >= props.left + props.width ||
      y < props.top || y >= props.top + props.height) return false;
    const offset = y - props.top + listOffset();
    const i = Math.floor(offset / row());
    const notice = detail() ?? notices()[i];
    if (!notice || !("actions" in notice) || (!detail() && (offset % row() < 4 || offset % row() >= row() - 4))) return false;
    scroll = listOffset();
    if (!detail()) setIndex(i);
    setButton(0);
    setTarget(notice);
    return true;
  });
  const actions = createMemo(() => {
    const notice = target();
    if (!notice) return;
    const open = (page: "launcher" | "hub") => {
      close();
      const text = (notice.body.trim() || notice.summary).replace(/[\u0000-\u001f\u007f]/g, " ");
      prefill = { page, text: Array.from(text).slice(0, page === "launcher" ? 100 : 192).join(""), expires: Date.now() + 1500 };
      showPage(page);
    };
    const appAction = (key: string) => notice.actions.some(([id]) => id === key) ? () => {
      close();
      request({ notificationAction: { id: notice.id, key } });
    } : undefined;
    const agent = desktop()?.agent;
    return {
      copy: () => { close(); request({ copyNotification: notice.id }); },
      search: () => open("launcher"),
      note: () => open("hub"),
      translate: appAction("translate"),
      explain: appAction("explain"),
      agent: agent?.allowed && agent.permissions.includes("selection") ? () => {
        close();
        request({ shareNotification: { connection: agent.id, id: notice.id } });
      } : undefined,
    };
  });
  onShellKey(key => {
    const menu = actions();
    if (menu) {
      const buttons = [...Object.values(menu).filter(fn => fn !== undefined), close];
      if (key === "Escape" || key === "Backspace") close();
      else if (key === "Enter" || key === " ") buttons[button()]?.();
      else setButton(nextIndex(key, button(), buttons.length, Math.max(1, Math.floor(props.width / 88))));
      return;
    }
    const current = detail();
    if (current) {
      if (key === "Backspace" || key === "ArrowLeft") return back();
      if (key === "Enter" || key === " ") {
        const item = lines()[line()];
        if (item && !Array.isArray(item)) request({ notificationAction: { id: current.id, key: item.key } });
        return;
      }
      setLine(nextIndex(key, line(), lines().length));
      reveal(props, 52, 52, lines().length, line());
      return;
    }
    const notice = notices()[selected()];
    if (!notice) return;
    if ("prompt" in notice && (key === "Enter" || key === "Backspace")) return answer(notice, key === "Enter");
    if ("mount" in notice && (key === "Enter" || key === " ")) return pressWidget(notice, notice.buttons?.[key === "Enter" ? 0 : 1]?.id);
    if (key === "Enter" && "permissions" in notice) return openSettings("Agent access");
    if ((key === "Enter" || key === " ") && "actions" in notice) {
      if (key === "Enter" && notice.actions.length && (!siblings(notice) || unfolded() === source(notice))) {
        return request({ notificationAction: { id: notice.id, key: notice.actions[0][0] } });
      }
      return open(notice);
    }
    if (key === "ArrowLeft" && unfolded()) return setUnfolded(undefined);
    if (key === "Backspace" && "actions" in notice) return request({ dismiss: notice.id });
    setIndex(nextIndex(key, selected(), notices().length));
    reveal(props, 0, row(), notices().length, selected());
  });
  return (
    <Show when={notices().length} fallback={
      <View class="w-full flex-col items-center justify-center gap-3" style={{ height: props.height }}>
        <Icon name="notifications" size={52} />
        <Text class={dark() ? "text-base text-white" : "text-base text-slate-800"}>
          {desktop()?.notificationsAvailable ? "No notifications" : "Notifications unavailable"}
        </Text>
      </View>
    }>
      <Show when={!actions()} fallback={
        <SelectionMenu actions={actions()!} selected={button()} onClose={close}
          width={props.width} height={props.height} />
      }>
      <Show when={detail()} fallback={
      <Rows {...props} items={notices()} row={row()} render={notice => "prompt" in notice ? (
        <View class={dark() ? "w-full flex-col justify-center pl-3 bg-slate-800 rounded-[16]" : "w-full flex-col justify-center pl-3 bg-white rounded-[16]"}
          style={{ height: row() - 8 }}>
          <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>{clip(notice.prompt, props.width - 24)}</Text>
          <View class="flex-row items-center">
            <TouchButton label="Decline" onPress={() => answer(notice, false)} />
            <TouchButton label="Review" selected={notices()[selected()] === notice} onPress={() => answer(notice, true)} />
          </View>
        </View>
      ) : "permissions" in notice ? (
        <View class={dark()
          ? notices()[selected()] === notice
            ? "w-full flex-col justify-center pl-3 gap-1 bg-teal-900 rounded-[16]"
            : "w-full flex-col justify-center pl-3 gap-1 bg-slate-800 rounded-[16]"
          : notices()[selected()] === notice
            ? "w-full flex-col justify-center pl-3 gap-1 bg-teal-100 rounded-[16]"
            : "w-full flex-col justify-center pl-3 gap-1 bg-white rounded-[16]"}
          style={{ height: row() - 8 }} focusable onPress={() => openSettings("Agent access")}>
          <Text class={dark() ? "text-base font-bold text-white" : "text-base font-bold text-slate-900"}>{notice.allowed ? "Agent connected" : "Agent access request"}</Text>
          <Text class={dark() ? "text-sm text-slate-100" : "text-sm text-slate-700"}>{"Process " + notice.pid + (notice.allowed ? "  /  Manage" : "  /  Review")}</Text>
        </View>
      ) : "mount" in notice ? <WidgetCard entry={notice} width={props.width} height={row() - 8} /> : (
        <View class={dark() ? "w-full flex-col justify-center pl-3 bg-slate-800 rounded-[16]" : "w-full flex-col justify-center pl-3 bg-white rounded-[16]"} style={{ height: row() - 8 }}>
          <View class="w-full flex-row items-center justify-between">
            <View class="flex-col justify-center gap-1 h-20" focusable onPress={() => open(notice)} style={{ width: props.width - 64 }}>
              <Text class={dark()
                ? notice.urgency === 2 ? "text-xs font-bold text-red-200" : "text-xs font-bold text-teal-200"
                : notice.urgency === 2 ? "text-xs font-bold text-red-700" : "text-xs font-bold text-teal-800"}>
                {clip(notice.app, props.width - 134) + progressLabel(notice.progress)}
              </Text>
              <Text class={dark()
                ? desktop()?.settings.largeText ? "text-lg font-bold text-white" : "text-sm font-bold text-white"
                : desktop()?.settings.largeText ? "text-lg font-bold text-slate-900" : "text-sm font-bold text-slate-900"}>
                {clip(notice.summary, props.width - 72, desktop()?.settings.largeText ? "text-lg font-bold" : "text-sm font-bold")}
              </Text>
              <Text class={dark() ? "text-sm text-slate-100" : "text-sm text-slate-700"}>{clip(notice.body, props.width - 72, "text-sm")}</Text>
            </View>
            <Show when={siblings(notice)} fallback={
            <View focusable onPress={() => request({ dismiss: notice.id })} class={dark()
              ? notice === notices()[selected()]
                ? "w-12 h-12 items-center justify-center rounded-full bg-teal-200 active:bg-teal-100"
                : "w-12 h-12 items-center justify-center rounded-full bg-slate-400 active:bg-teal-200"
              : notice === notices()[selected()]
                ? "w-12 h-12 items-center justify-center rounded-full bg-teal-100 active:bg-teal-200"
                : "w-12 h-12 items-center justify-center rounded-full active:bg-teal-100"}>
              <Icon name="close" size={20} />
            </View>
            }>
              <View class="w-12">
                <TouchButton selected={notice === notices()[selected()]}
                  label={unfolded() === source(notice) ? "−" : "+" + siblings(notice)}
                  onPress={() => unfolded() === source(notice) ? setUnfolded(undefined) : open(notice)} />
              </View>
            </Show>
          </View>
          <Show when={notice.progress != null}>
            <View class={dark() ? "rounded-sm bg-slate-600" : "rounded-sm bg-slate-100"} style={{ width: props.width - 28, height: 4 }}>
              <View class={dark() ? "rounded-sm bg-teal-200" : "rounded-sm bg-teal-700"} style={{ width: Math.round((props.width - 28) * (notice.progress ?? 0) / 100), height: 4 }} />
            </View>
          </Show>
          <Show when={notice.actions.length}>
            <View class="flex-row items-center">
              <For each={notice.actions.slice(0, 2)}>{action => (
                <TouchButton label={clip(action[1], (props.width - 72) / 2)}
                  onPress={() => request({ notificationAction: { id: notice.id, key: action[0] } })} />
              )}</For>
            </View>
          </Show>
        </View>
      )} />
      }>
        {notice => (
          <View class="w-full flex-col" style={{ height: props.height }}>
            <View class="w-full flex-row items-center justify-between" style={{ height: 52 }}>
              <TouchButton label="Back" onPress={back} />
              <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>
                {clip(notice().app, props.width - 188) + progressLabel(notice().progress)}
              </Text>
              <View focusable onPress={() => request({ dismiss: notice().id })} class="w-12 h-12 items-center justify-center rounded-full bg-teal-100">
                <Icon name="close" size={20} />
              </View>
            </View>
            <Rows {...props} top={props.top + 52} height={props.height - 52} items={lines()} row={52} render={item =>
              Array.isArray(item) ? (
                <View class="w-full flex-col justify-center px-3">
                  <For each={item}>{text => <Text class={dark()
                    ? desktop()?.settings.largeText ? "text-lg text-white" : "text-sm text-slate-100"
                    : desktop()?.settings.largeText ? "text-lg text-slate-900" : "text-sm text-slate-800"}>{text}</Text>}</For>
                </View>
              ) : (
                <TouchButton label={clip(item.label, props.width - 32)} selected={lines()[line()] === item}
                  onPress={() => request({ notificationAction: { id: notice().id, key: item.key } })} />
              )
            } />
          </View>
        )}
      </Show>
      </Show>
    </Show>
  );
}

function Calendar(props: { width: number }) {
  const today = () => (clock().getDay() + 6) % 7;
  return (
    <View class="w-full flex-col justify-center gap-3" style={{ height: 116 }}>
      <Text class={dark() ? "text-base font-bold text-white" : "text-base font-bold text-slate-900"}>
        {["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"][clock().getMonth()] + " " + clock().getFullYear()}
      </Text>
      <View class="w-full flex-row justify-between">
        <For each={["M", "T", "W", "T", "F", "S", "S"]}>
          {(label, i) => <View class={i() === today()
            ? dark() ? "flex-col h-14 items-center justify-center rounded-[16] bg-teal-200"
              : "flex-col h-14 items-center justify-center rounded-[16] bg-teal-800"
            : "flex-col h-14 items-center justify-center"} style={{ width: Math.floor(props.width / 7) }}>
            <Text class={dark() ? i() === today() ? "text-xs text-slate-900" : "text-xs text-slate-200"
              : i() === today() ? "text-xs text-white" : "text-xs text-slate-600"}>{label}</Text>
            <Text class={dark() ? i() === today() ? "text-base font-bold text-slate-900" : "text-base font-bold text-white"
              : i() === today() ? "text-base font-bold text-white" : "text-base font-bold text-slate-900"}>
              {new Date(clock().getFullYear(), clock().getMonth(), clock().getDate() - today() + i()).getDate()}
            </Text>
          </View>}
        </For>
      </View>
    </View>
  );
}

export function Hub(props: Area) {
  const text = takePrefill("hub");
  const [editing, setEditing] = createSignal<"note" | "tasks">();
  const [draft, setDraft] = createSignal("");
  const [cursor, setCursor] = createSignal(0);
  const [offsets, setOffsets] = createSignal<Partial<Record<Widget, number>>>({});
  const state = () => desktop()!;
  const agents = createMemo(() => [...state().agentTasks, ...state().hub.agents]);
  const settings = () => state().settings;
  if (text !== undefined) {
    setEditing("note");
    const note = settings().note;
    setDraft(Array.from(note ? note + " " + text : text).slice(0, 192).join(""));
  }
  const recent = () => settings().recent.flatMap(id => state().apps.filter(app => app.id === id));
  const desks = () => workspaces().filter(w => !displays().some(d => d.id !== activeDisplay()?.id && d.workspace === w.id));
  const count = (id: Widget) => {
    switch (id) {
      case "agents": return agents().length;
      case "homeAssistant": return state().hub.devices.length;
      case "workspaces": return desks().length;
      case "documents": return state().documents.length;
      case "tasks": return settings().tasks.length;
      case "recent": return recent().length;
      case "weather": return state().hub.weather ? 1 : 0;
      default: return 1;
    }
  };
  const widgets = createMemo(() => [
    ...settings().widgets.filter(id => id === "tasks" || count(id)),
    ...widgetEntries("hub"),
  ]);
  const rows = createMemo(() => {
    const groups: (Widget | WidgetEntry)[][] = [];
    let open = false;
    for (const id of widgets()) {
      const small = props.width >= 550 && (typeof id !== "string" || !settings().wideWidgets.includes(id));
      if (small && open) {
        groups[groups.length - 1].push(id);
        open = false;
      } else {
        groups.push([id]);
        open = small;
      }
    }
    return groups;
  });
  const edit = (id: "note" | "tasks") => {
    if (state().page === "desktop") showPage("hub");
    setEditing(id);
    setDraft(id === "note" ? settings().note : "");
  };
  const finish = () => {
    setEditing(undefined);
    if (state().hubWidth > 0) showPage("desktop");
  };
  const save = () => {
    if (editing() === "note") request({ saveNote: draft() });
    else if (draft().trim()) request({ addTask: draft().trim() });
    finish();
  };
  const field = textField(() => state().page === "hub" && editing() ? {
    id: editing()!, text: draft(), limit: editing() === "note" ? 192 : 40,
    x: props.left + Math.min(props.width - 36, 16 + Array.from(draft()).length * 10),
    y: props.top + 16,
  } : undefined, setDraft);
  const selected = () => widgets()[Math.min(cursor(), widgets().length - 1)];
  const bodyClass = () => dark()
    ? settings().largeText ? "text-lg text-white" : "text-base text-white"
    : settings().largeText ? "text-lg text-slate-900" : "text-base text-slate-900";
  const countPerPage = (id: Widget) => id === "recent" ? 3 : 2;
  const offset = (id: Widget) => (offsets()[id] ?? 0) < count(id) ? offsets()[id] ?? 0 : 0;
  const next = (id: Widget) => setOffsets({ ...offsets(), [id]: offset(id) + countPerPage(id) });
  const header = 52;
  const rowHeight = 184;
  const open = (id: Widget, i: number) => {
    switch (id) {
      case "note": return edit("note");
      case "tasks": return request({ toggleTask: i });
      case "recent": return request({ launch: recent()[i].id });
      case "workspaces": return activateWorkspace(desks()[i]);
      case "documents": return request({ openDocument: state().documents[i].id });
      case "homeAssistant": if (state().hub.devices[i][2]) request({ toggleDevice: i }); break;
    }
  };
  onShellKey(key => {
    if (state().page !== "hub") return;
    if (editing()) {
      if (key === "Escape") finish();
      else if (key === "Enter") save();
      else field.key(key);
      return;
    }
    const id = selected();
    if (key === "Enter" && typeof id === "string") return id === "tasks" ? edit(id) : open(id, offset(id));
    if (id && typeof id !== "string" && (key === "Enter" || key === " ")) return pressWidget(id, id.buttons?.[key === "Enter" ? 0 : 1]?.id);
    if (key.length === 1 && settings().widgets.includes("note")) {
      edit("note");
      field.key(key);
      return;
    }
    setCursor(nextIndex(key, cursor(), widgets().length));
    reveal(props, header, rowHeight, rows().length, Math.max(0, rows().findIndex(row => row.includes(selected()))));
  });
  const label = (id: Widget, i: number) => {
    switch (id) {
      case "tasks": return settings().tasks[i][0];
      case "workspaces": return desks()[i].name;
      case "documents": return state().documents[i].name;
      case "homeAssistant": {
        const [name, value] = state().hub.devices[i];
        return name + "  /  " + value;
      }
      case "agents": {
        const [name, status, progress] = agents()[i];
        return name + "  /  " + status + progressLabel(progress);
      }
      default: return "";
    }
  };
  return (
    <View class="w-full flex-col" style={{ height: props.height }}>
      <Show when={editing()} fallback={
        <>
          <View class="w-full flex-row items-center justify-between" style={{ height: header }}>
            <View class={dark() ? "flex-row bg-slate-800 rounded-[24]" : "flex-row bg-white rounded-[24]"}>
              <TouchButton label="Widgets" onPress={() => openSettings("Hub widgets")} />
              <Show when={state().hubAvailable}><TouchButton label="Refresh" onPress={() => request("refreshHub")} /></Show>
            </View>
            <Show when={state().apps.some(app => app.id === "winnerboard-ink")}>
              <TouchButton label="Ink" selected onPress={() => showPage("pen")} />
            </Show>
          </View>
          <Rows {...props} items={rows()} row={rowHeight} height={props.height - header} top={props.top + header} render={row => (
            <View class="w-full flex-row gap-3">
              <For each={row}>
                {id => {
                  const width = () => Math.floor((props.width + 12) / row.length) - 12;
                  if (typeof id !== "string") return <WidgetCard entry={id} width={width()} height={rowHeight - 10} />;
                  const indices = () => Array.from({ length: Math.min(count(id) - offset(id), countPerPage(id)) }, (_, i) => i + offset(id));
                  return (
                    <View class={dark()
                      ? selected() === id ? "rounded-[16] bg-teal-900 flex-col px-3" : "rounded-[16] bg-slate-800 flex-col px-3"
                      : id === "note" ? "rounded-[16] bg-amber-100 flex-col px-3"
                      : selected() === id ? "rounded-[16] bg-teal-100 flex-col px-3" : "rounded-[16] bg-white flex-col px-3"}
                      style={{ height: rowHeight - 10, width: width() }}>
                      <View class="w-full flex-row h-12 items-center justify-between">
                        <Text class={dark() ? "text-sm font-bold text-teal-200" : "text-sm font-bold text-teal-800"}>{widgetNames[id]}</Text>
                        <View class="flex-row items-center">
                          <Show when={id === "tasks" && count(id) < 32}><TouchButton label="Add" onPress={() => edit("tasks")} /></Show>
                          <Show when={count(id) > countPerPage(id)}><TouchButton label="Next" onPress={() => next(id)} /></Show>
                        </View>
                      </View>
                      <Switch fallback={
                        <For each={indices()}>{i =>
                          <View class="w-full h-14 flex-row items-center justify-between">
                            <View focusable={id !== "agents"} onPress={() => open(id, i)}
                              class={dark() ? "flex-row items-center h-12 gap-2 rounded-xl active:bg-slate-900" : "flex-row items-center h-12 gap-2 rounded-xl active:bg-slate-100"}
                              style={{ width: width() - (id === "tasks" ? 76 : 24) }}>
                              <Show when={id === "tasks"}>
                                <View class={dark()
                                  ? settings().tasks[i][1]
                                    ? "w-6 h-6 rounded-full border-2 border-teal-200 bg-teal-200 items-center justify-center"
                                    : "w-6 h-6 rounded-full border-2 border-teal-200 items-center justify-center"
                                  : "w-6 h-6 rounded-full border-2 border-teal-800 items-center justify-center"}>
                                  <Show when={settings().tasks[i][1]}><Icon name="check" size={18} /></Show>
                                </View>
                              </Show>
                              <Text class={bodyClass()}>
                                {clip(label(id, i), width() - (id === "tasks" ? 112 : 28), settings().largeText ? "text-lg" : "text-base")}
                              </Text>
                            </View>
                            <Show when={id === "tasks"}>
                              <View class={dark() ? "w-12 h-12 items-center justify-center rounded-full bg-slate-400 active:bg-teal-200" : "w-12 h-12 items-center justify-center rounded-full active:bg-slate-200"} focusable
                                onPress={() => request({ removeTask: i })}><Icon name="close" size={18} /></View>
                            </Show>
                          </View>
                        }</For>
                      }>
                        <Match when={id === "calendar"}><Calendar width={width() - 24} /></Match>
                        <Match when={id === "note"}>
                          <View focusable onPress={() => edit("note")} class="w-full overflow-hidden" style={{ height: 110 }}>
                            <Text class={bodyClass()}>{settings().note || "Write a note"}</Text>
                          </View>
                        </Match>
                        <Match when={id === "weather"}><Text class={dark() ? "text-xl text-white" : "text-xl text-slate-900"}>{state().hub.weather}</Text></Match>
                        <Match when={id === "recent"}>
                          <View class="w-full flex-row justify-between">
                            <For each={indices()}>{i =>
                              <View class={dark() ? "h-24 flex-col items-center justify-center rounded-xl gap-2 active:bg-slate-900" : "h-24 flex-col items-center justify-center rounded-xl gap-2 active:bg-slate-100"} style={{ width: Math.floor((width() - 24) / 3) }}
                                focusable onPress={() => open(id, i)}>
                                <AppIcon id={recent()[i].id} name={recent()[i].name} size={42} />
                                <Text class={dark() ? "text-xs text-white" : "text-xs text-slate-900"}>{clip(recent()[i].name, (width() - 36) / 3, "text-xs")}</Text>
                              </View>
                            }</For>
                          </View>
                        </Match>
                        <Match when={id === "tasks" && !count(id)}>
                          <View class="w-full h-24 items-center justify-center" focusable onPress={() => edit("tasks")}>
                            <Text class={dark() ? "text-base text-slate-100" : "text-base text-slate-700"}>New task</Text>
                          </View>
                        </Match>
                      </Switch>
                    </View>
                  );
                }}
              </For>
            </View>
          )} />
        </>
      }>
        <View class={dark() ? "flex-col justify-between w-full rounded-[16] bg-slate-800 p-3" : "flex-col justify-between w-full rounded-[16] bg-white p-3"} style={{ height: props.height }}>
          <View class="overflow-hidden flex-col" style={{ height: props.height - 76 }}
            focusable={state().page === "desktop"} onPress={() => { if (state().page === "desktop") showPage("hub"); }}>
            <Text class={dark()
              ? field.composing() ? "text-lg text-teal-200" : "text-lg text-white"
              : field.composing() ? "text-lg text-teal-800" : "text-lg text-slate-900"}>
              {draft() + field.composing() || (editing() === "tasks" ? "New task" : "Quick note")}
            </Text>
          </View>
          <View class="w-full flex-row items-center justify-between">
            <TouchButton label="Cancel" onPress={finish} />
            <TouchButton label="Clear" onPress={() => setDraft("")} />
            <TouchButton label={editing() === "tasks" ? "Add" : "Save"} selected onPress={save} />
          </View>
        </View>
      </Show>
    </View>
  );
}
