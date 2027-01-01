import { For, Show, createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import { Text, View } from "@pocketjs/framework/solid/components";
import {
  DEFAULT_GESTURES, accent, activateWorkspace, activeDisplay, activeWorkspace, desktop, displays, listOffset, onShellGesture, onShellKey,
  request, showPage, textField, workspaces, type Desktop, type Display, type GestureBindings, type PointerOptions, type ServiceAccess, type Widget,
} from "@winnerboard/sdk";
import { AccentFill, AppIcon, Icon, TouchButton, type SymbolName } from "@winnerboard/ui";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";

export const widgetNames: Record<Widget, string> = {
  calendar: "Calendar", tasks: "Tasks", note: "Quick note", recent: "Recent apps",
  documents: "Recent files", workspaces: "Desks", weather: "Weather", homeAssistant: "Home", agents: "Agents",
};

interface Option {
  title: string;
  app?: string;
  icon?: SymbolName;
  value?: string;
  checked?: boolean;
  run?: () => void;
  action?: { icon: SymbolName; selected?: boolean; run: () => void };
  step?: (direction: number) => void;
}

export function Options(props: Area & { items: readonly Option[]; section: string; back?: () => void; target?: string }) {
  const [cursor, setCursor] = createSignal(Math.max(0, props.items.findIndex(item => item.title === props.target)));
  const selected = () => Math.min(cursor(), props.items.length - 1);
  const header = () => props.section ? 52 : 0;
  const row = () => desktop()?.settings.largeText ? 68 : 56;
  createEffect(on(() => props.height, height => {
    if (height > header() && selected() > 0) reveal(props, header(), row(), props.items.length, selected());
  }));
  onShellKey(key => {
    const item = props.items[selected()];
    if (key === "Backspace") return props.back?.();
    if (item?.action && key === (item.action.icon === "close" ? "Delete" : "ArrowRight")) return item.action.run();
    if (key === "Enter" || key === " ") return item?.run ? item.run() : item?.step?.(1);
    if (item?.step && (key === "ArrowLeft" || key === "ArrowRight")) {
      return item.step(key === "ArrowLeft" ? -1 : 1);
    }
    setCursor(nextIndex(key, selected(), props.items.length));
    reveal(props, header(), row(), props.items.length, selected());
  });
  return (
    <View class="w-full flex-col" style={{ height: props.height }}>
      <Show when={header()}>
        <View class="w-full flex-row justify-between items-center" style={{ height: header() }}>
          <Show when={props.back}>
            <View class="rounded-[24] bg-white"><TouchButton label="Back" onPress={() => props.back?.()} /></View>
          </Show>
          <Text class={desktop()?.settings.dark ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>
            {clip(props.section, props.width - (props.back ? 84 : 8))}
          </Text>
        </View>
      </Show>
      <Rows {...props} top={props.top + header()} height={Math.max(0, props.height - header())} row={row()} items={props.items}
        render={item => {
          const dark = () => desktop()?.settings.dark && item !== props.items[selected()];
          const actions = item.step ? 96 : item.action ? 48 : 0;
          const room = () => props.width - (item.icon || item.app ? 68 : 32) - actions - (item.checked != null ? 56 : 0);
          return (
            <View class={item === props.items[selected()]
              ? accent() === "amber" ? "w-full flex-row items-center justify-between rounded-[16] bg-amber-100"
                : accent() === "indigo" ? "w-full flex-row items-center justify-between rounded-[16] bg-indigo-100"
                : "w-full flex-row items-center justify-between rounded-[16] bg-teal-100"
              : dark() ? "w-full flex-row items-center justify-between rounded-[16] bg-slate-800"
                : "w-full flex-row items-center justify-between rounded-[16] bg-white"}
              style={{ height: row() - 6 }}>
              <AccentFill selected={item === props.items[selected()]} tint radius={16} />
              <View focusable={!!item.run} onPress={() => item.run?.()} class="h-full flex-row pl-3 gap-3 items-center"
                style={{ width: props.width - actions }}>
                <Show when={item.icon}>{icon =>
                  <View class={dark() ? "rounded-[13] bg-slate-100" : ""}><Icon name={icon()} size={26} /></View>
                }</Show>
                <Show when={item.app}>{app => <AppIcon id={app()} name={item.title} size={28} />}</Show>
                <View class="flex-col justify-center" style={{ width: room() }}>
                  <Text class={dark()
                    ? desktop()?.settings.largeText ? "text-lg font-bold text-white" : "text-sm font-bold text-white"
                    : desktop()?.settings.largeText ? "text-lg font-bold text-slate-950" : "text-sm font-bold text-slate-900"}>
                    {clip(item.title, room(), desktop()?.settings.largeText ? "text-lg font-bold" : "text-sm font-bold")}
                  </Text>
                  <Show when={item.value}>
                    <Text class={dark() ? "text-sm text-slate-100" : "text-sm text-slate-700"}>{clip(item.value!, room(), "text-sm")}</Text>
                  </Show>
                </View>
                <Show when={item.checked != null}>
                  <View class={item.checked
                    ? "w-12 h-7 flex-row items-center justify-end rounded-full px-1 bg-teal-800"
                    : "w-12 h-7 flex-row items-center justify-start rounded-full px-1 bg-slate-400"}>
                    <View class="w-5 h-5 rounded-full bg-white" />
                  </View>
                </Show>
              </View>
              <Show when={item.action}>{action =>
                <View focusable class={action().selected
                  ? "w-12 h-12 rounded-full items-center justify-center bg-teal-200 active:bg-teal-300"
                  : dark() ? "w-12 h-12 rounded-full items-center justify-center bg-slate-200 active:bg-slate-300"
                  : "w-12 h-12 rounded-full items-center justify-center hover:bg-slate-200 active:bg-slate-300"} onPress={action().run}>
                  <Icon name={action().icon} size={20} />
                </View>
              }</Show>
              <Show when={item.step}>
                <View class="flex-row items-center">
                  <For each={[-1, 1]}>{step =>
                    <View focusable class="w-12 h-12 rounded-full items-center justify-center active:bg-teal-600" onPress={() => item.step?.(step)}>
                      <Text class={dark() ? "text-xl text-white" : "text-xl text-slate-900"}>{step === 1 ? "+" : "-"}</Text>
                    </View>}
                  </For>
                </View>
              </Show>
            </View>
          );
        }} />
    </View>
  );
}

function cycle<T>(items: readonly T[], current: T, step: number) {
  return items[(items.indexOf(current) + step + items.length) % items.length];
}

function clamp(n: number, min: number, max: number) {
  return Math.max(min, Math.min(max, n));
}

function sharingOptions(state: Desktop): Option[] {
  if (!state.sharing) return [];
  if (state.rdpSession) return [{ title: "Disconnect", value: "Remote session", run: () => request("stopSharing") }];
  const rows: Option[] = [
    { title: "Stop sharing", value: state.remoteControl ? "Remote control" : "View only", run: () => request("stopSharing") },
  ];
  if (state.clipboardAvailable) rows.push(
    { title: "Send copied text to remote", run: () => request("sendClipboard") },
    { title: "Copy text from remote", run: () => request("receiveClipboard") },
  );
  return rows;
}

function quickTiles(state: Desktop) {
  const { settings, system } = state;
  const tiles = sharingOptions(state);
  if (state.canControlSystem) {
    if (system.wifi != null) tiles.push({
      title: "Wi-Fi", icon: "wifi", checked: system.wifi, value: system.networks.find(n => n[1])?.[0],
      run: () => request({ setWifi: !system.wifi }),
    });
    if (system.bluetooth != null) tiles.push({ title: "Bluetooth", checked: system.bluetooth, run: () => request({ setBluetooth: !system.bluetooth }) });
    if (system.powerSaver != null) tiles.push({ title: "Power saver", checked: system.powerSaver, run: () => request({ setPowerSaver: !system.powerSaver }) });
  }
  if (settings.deviceMode !== "paper" && !state.components.some(c => c.entry.mount === "theme")) {
    tiles.push({ title: "Dark theme", checked: settings.dark, run: () => request({ dark: !settings.dark }) });
  }
  if (state.canAnnotate) tiles.push({ title: "Screen capture", icon: "ink", run: () => showPage("capture") });
  return tiles;
}

function quickRows(width: number) {
  const state = desktop()!;
  const tiles = quickTiles(state);
  const columns = width < (state.settings.largeText ? 356 : 264) ? 1 : 2;
  const rows: (Option[] | "volume" | "brightness")[] = [];
  for (let i = 0; i < tiles.length; i += columns) rows.push(tiles.slice(i, i + columns));
  if (state.volume != null) rows.push("volume");
  if (state.brightness != null) rows.push("brightness");
  return rows;
}

export function controlsHeight(width: number) {
  const state = desktop()!;
  const choices = Math.max(state.system.networks.length, state.system.outputs.length);
  return Math.max(140 + quickRows(width).length * 68, 132 + Math.min(choices, 4) * (state.settings.largeText ? 68 : 56));
}

export function Controls(props: Area) {
  const state = () => desktop()!;
  const dark = () => state().settings.dark;
  const [detail, setDetail] = createSignal<"networks" | "outputs">();
  const [confirm, setConfirm] = createSignal(false);
  const rows = createMemo(() => quickRows(props.width));
  const items = createMemo(() => (detail() ? state().system[detail()!] : []).map(([title, active]): Option => ({
    title, value: active ? detail() === "networks" ? "Connected" : "Current output" : undefined,
    icon: active ? "check" : undefined,
    run: () => {
      if (!active) request(detail() === "networks" ? { connectNetwork: title } : { selectOutput: title });
      setDetail(undefined);
    },
  })));
  createEffect(() => {
    if (detail() && (!state().canControlSystem || !state().system[detail()!].length)) setDetail(undefined);
  });
  const footer = createMemo<Option[]>(() => {
    const buttons: Option[] = [{ title: "Settings", run: () => showPage("settings") }];
    if (state().canLock) buttons.push({ title: "Lock", run: () => request("lock") });
    if (state().canLock && state().canControlSystem && state().system.suspend) {
      buttons.push({ title: confirm() ? "Confirm" : "Sleep", run: () => {
        if (confirm()) request("suspend");
        setConfirm(!confirm());
      } });
    }
    return buttons;
  });
  const [cursor, select] = createSignal(-1);
  const height = () => props.height - 60;
  const hasOutputs = () => state().canControlSystem && !!state().system.outputs.length;
  const hasNetworks = (tile: Option) => tile.title === "Wi-Fi" && !!state().system.networks.length;
  const trackLeft = () => props.left + (state().settings.largeText ? 106 : 88);
  const trackWidth = (kind: "volume" | "brightness") =>
    props.left + props.width - trackLeft() - (kind === "volume" && hasOutputs() ? 52 : 12);
  const trackValue = (kind: "volume" | "brightness", x: number) =>
    clamp(Math.round(100 * (x - trackLeft() - 10) / (trackWidth(kind) - 20)), kind === "volume" ? 0 : 1, 100);
  const [drag, setDrag] = createSignal<{ kind: "volume" | "brightness"; value: number }>();
  const change = (kind: "volume" | "brightness", value: number) => {
    if (kind === "volume") request({ setVolume: clamp(value, 0, 100) });
    else request({ setBrightness: clamp(value, 1, 100) });
  };
  let pressed: "volume" | "brightness" | undefined;
  let tap = 0;
  let last = 0;
  onShellGesture((event, x, y) => {
    if (detail() || !state().canControlSystem) return false;
    if (event === "down") {
      const row = rows()[Math.floor((y - props.top + listOffset()) / 68)];
      if (typeof row !== "string" || y < props.top || y >= props.top + height()
        || x < trackLeft() || x >= trackLeft() + trackWidth(row)) return false;
      pressed = row;
      tap = trackValue(row, x);
      return true;
    }
    if (!pressed) return false;
    if (event === "drag" || event === "drop") {
      const value = trackValue(pressed, x);
      setDrag({ kind: pressed, value });
      if (event === "drop" || Date.now() - last >= 60) {
        change(pressed, value);
        last = Date.now();
      }
    }
    if (event === "cancel" || event === "drop") {
      pressed = undefined;
      setDrag(undefined);
    }
    return true;
  });
  const actions = createMemo(() => {
    const entries: { row: number; run?: () => void; step?: (d: number) => void }[] = [];
    rows().forEach((item, row) => {
      if (typeof item === "string") {
        if (!state().canControlSystem) return;
        entries.push({ row, run: item === "volume" ? () => request({ setMuted: !state().muted }) : undefined,
          step: d => change(item, state()[item]! + d * 5) });
        if (item === "volume" && hasOutputs()) entries.push({ row, run: () => setDetail("outputs") });
      } else for (const tile of item) {
        entries.push({ row, run: tile.run });
        if (hasNetworks(tile)) entries.push({ row, run: () => setDetail("networks") });
      }
    });
    for (const button of footer()) entries.push({ row: -1, run: button.run });
    return entries;
  });
  onShellKey(key => {
    const list = actions();
    const active = list[cursor()];
    if (key === "Enter" || key === " ") return (active ?? list[0])?.run?.();
    if (active?.step && (key === "ArrowLeft" || key === "ArrowRight")) return active.step(key === "ArrowRight" ? 1 : -1);
    const next = cursor() < 0 ? (key === "Backtab" || key === "ArrowUp" ? list.length - 1 : 0) : nextIndex(key, cursor(), list.length);
    select(next);
    const row = list[next]?.row;
    if (row != null && row >= 0) reveal({ ...props, height: height() }, 0, 68, rows().length, row);
  });
  const focused = (row: number, col = 0) => cursor() >= 0 && cursor() === actions().findIndex(a => a.row === row) + col
    && actions()[cursor()]?.row === row;
  const status = () => [
    state().battery != null ? state().battery + "%" + (state().charging ? " charging" : "") : null,
    state().connection, state().constrained ? "Saving power" : null,
    state().temperature != null ? state().temperature + "°C" : null,
  ].filter(Boolean).join(" · ");
  return (
    <Show when={!detail()} fallback={
      <Options {...props} section={detail() === "networks" ? "Wi-Fi" : "Audio output"} back={() => setDetail(undefined)} items={items()} />
    }>
      <View class="w-full flex-col" style={{ height: props.height }}>
        <Rows {...props} height={height()} items={rows().map((_, i) => i)} row={68} render={index => {
          const tiles = () => {
            const row = rows()[index];
            return Array.isArray(row) ? row : [];
          };
          const slider = () => {
            const row = rows()[index];
            return typeof row === "string" && row;
          };
          return (
            <View class="w-full flex-row items-center justify-between">
              <For each={tiles()}>{(tile, i) => {
                const width = () => tiles().length === 2 ? Math.floor((props.width - 8) / 2) : props.width;
                const column = () => i() + Number(i() > 0 && hasNetworks(tiles()[0]));
                const room = () => width() - (hasNetworks(tile) ? 48 : 0);
                const icon = () => room() >= (tile.icon === "wifi" ? 108 : 160) && tile.icon;
                return (
                  <View class={tile.checked ? "flex-row items-center rounded-[24] bg-teal-800"
                    : dark() ? "flex-row items-center rounded-[24] bg-slate-800" : "flex-row items-center rounded-[24] bg-white"}
                    style={{ width: width(), height: 60 }}>
                    <AccentFill selected={!!tile.checked} />
                    <View focusable onPress={() => tile.run?.()} class={focused(index, column())
                      ? "h-full flex-row items-center gap-2 pl-3 rounded-[24] border-2 border-teal-500"
                      : "h-full flex-row items-center gap-2 pl-3 rounded-[24] active:bg-teal-600"} style={{ width: room() }}>
                      <Show when={icon()}>{name =>
                        <View class="w-6 h-6 rounded-full bg-slate-100"><Icon name={name()} size={24} /></View>
                      }</Show>
                      <View class="flex-col justify-center">
                        <Text class={tile.checked || dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>
                          {clip(tile.title, room() - (icon() ? 50 : 20))}
                        </Text>
                        <Show when={tile.value || tile.checked != null}>
                          <Text class={tile.checked || dark() ? "text-xs text-white" : "text-xs text-slate-700"}>
                            {clip(tile.value || (tile.checked ? "On" : "Off"), room() - (icon() ? 50 : 20), "text-xs")}
                          </Text>
                        </Show>
                      </View>
                    </View>
                    <Show when={hasNetworks(tile)}>
                      <TouchButton label=">" selected={focused(index, column() + 1)} onPress={() => setDetail("networks")} />
                    </Show>
                  </View>
                );
              }}</For>
              <Show when={slider()} keyed>{kind => {
                const value = () => drag()?.kind === kind ? drag()!.value : state()[kind]!;
                const thumb = () => Math.round((trackWidth(kind) - 20) * value() / 100);
                return (
                  <View class={focused(index) ? "w-full flex-row items-center rounded-[24] border-2 border-teal-500"
                    : "w-full flex-row items-center"} style={{ height: 60 }}>
                    <View class="flex-col justify-center pl-2 h-full" style={{ width: trackLeft() - props.left }}
                      focusable={kind === "volume" && state().canControlSystem}
                      onPress={() => kind === "volume" && state().canControlSystem && request({ setMuted: !state().muted })}>
                      <Text class={dark() ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>
                        {kind === "brightness" ? "Brightness" : state().muted ? "Muted" : "Volume"}
                      </Text>
                      <Text class={dark() ? "text-sm text-white" : "text-sm text-slate-700"}>{value() + "%"}</Text>
                    </View>
                    <View focusable={state().canControlSystem} class="h-12 flex-col justify-center" style={{ width: trackWidth(kind) }}
                      onPress={() => state().canControlSystem && change(kind, tap)}>
                      <View class={dark() ? "w-full h-3 rounded-[6] bg-slate-600" : "w-full h-3 rounded-[6] bg-slate-200"}>
                        <View class={state().canControlSystem ? "h-3 rounded-[6] bg-teal-700" : "h-3 rounded-[6] bg-slate-400"}
                          style={{ width: state().canControlSystem ? thumb() + 10 : Math.round(trackWidth(kind) * value() / 100) }}>
                          <AccentFill selected={state().canControlSystem} radius={6} />
                        </View>
                      </View>
                      <Show when={state().canControlSystem}>
                        <View class="absolute left-0 top-3 w-5 h-6 rounded-full bg-teal-800"
                          style={{ translateX: thumb() }}>
                          <AccentFill selected radius={10} />
                        </View>
                      </Show>
                    </View>
                    <Show when={kind === "volume" && hasOutputs()}>
                      <TouchButton label=">" selected={focused(index, 1)} onPress={() => setDetail("outputs")} />
                    </Show>
                  </View>
                );
              }}</Show>
            </View>
          );
        }} />
        <View class="w-full flex-row items-center justify-between" style={{ height: 60 }}>
          <Text class={dark() ? "text-xs text-white" : "text-xs text-slate-700"}>
            {clip(status(), props.width - 90 - (footer().length - 1) * 74, "text-xs")}
          </Text>
          <View class="flex-row items-center">
            <For each={footer()}>{(button, i) =>
              <TouchButton label={button.title} selected={focused(-1, i())} onPress={() => button.run?.()} />
            }</For>
          </View>
        </View>
      </View>
    </Show>
  );
}

function displaySettings(screen: Display): Option[] {
  const { id, size, rotation, scale } = screen;
  const mode = { id, size, rotation, scale };
  const current = workspaces().find(d => d.id === screen.workspace);
  const rows: Option[] = [
    { title: "Rotation", value: rotation + "°", step: d => request({ setDisplay: { ...mode, rotation: (rotation + 90 * d + 360) % 360 } }) },
    { title: "Scale", value: scale + "%", step: d => request({ setDisplay: { ...mode, scale: clamp(scale + 25 * d, 100, 300) } }) },
  ];
  if (screen.kind === "virtual") {
    const sizes = ["390x700", "844x512", "1024x640", "1280x720", "1920x1080", "2560x1440", "3840x2160"];
    rows.unshift({ title: "Resolution", value: size.join(" x "), step: d => {
      const [w, h] = cycle(sizes, size.join("x"), d).split("x").map(Number);
      request({ setDisplay: { ...mode, size: [w, h] } });
    } });
    rows.push({ title: "Refresh rate", value: screen.refresh / 1000 + " Hz", step: d =>
      request({ setDisplay: { ...mode, refresh: cycle([30000, 60000, 90000, 120000], screen.refresh, d) } }) });
  }
  rows.push({ title: "Logical size", value: screen.logical.join(" x ") + (screen.kind === "virtual" ? "" : " / " + (screen.refresh / 1000).toFixed(1) + " Hz") });
  if (screen.usable[2] !== screen.logical[0] || screen.usable[3] !== screen.logical[1]) {
    rows.push({ title: "Usable area", value: screen.usable.slice(2).join(" x ") });
  }
  if (id !== activeDisplay()?.id) {
    const others = displays().filter(d => d.id !== id);
    if (others.length) {
      const right = others.reduce((a, b) => a.position[0] + a.logical[0] >= b.position[0] + b.logical[0] ? a : b);
      const left = others.reduce((a, b) => a.position[0] <= b.position[0] ? a : b);
      const top = others.reduce((a, b) => a.position[1] <= b.position[1] ? a : b);
      const bottom = others.reduce((a, b) => a.position[1] + a.logical[1] >= b.position[1] + b.logical[1] ? a : b);
      const positions: [number, number][] = [
        [right.position[0] + right.logical[0], right.position[1]],
        [bottom.position[0], bottom.position[1] + bottom.logical[1]],
        [left.position[0] - screen.logical[0], left.position[1]],
        [top.position[0], top.position[1] - screen.logical[1]],
      ];
      const index = positions.findIndex(([x, y]) => screen.position[0] === x && screen.position[1] === y);
      rows.push({ title: "Position", value: ["Right", "Below", "Left", "Above"][index] ?? screen.position.join(", "),
        step: d => request({ setDisplay: { ...mode, position: positions[(Math.max(index, 0) + d + 4) % 4] } }) });
    }
    const available = workspaces().filter(w => w.id === current?.id || !displays().some(screen => screen.workspace === w.id));
    if (current && available.length > 1) {
      rows.push({ title: "Desk", value: current.name, step: d => request({ assignDisplay: { id, workspace: cycle(available, current, d).id } }) });
    }
    if (screen.kind === "virtual") rows.push({ title: "Remove display", run: () => request({ removeDisplay: id }) });
  }
  return rows;
}

const sections = [
  { title: "Appearance", icon: "motion" },
  { title: "Displays", icon: "desks" },
  { title: "Desks & shelf", icon: "overview" },
  { title: "Input", icon: "terminal" },
  { title: "Hub widgets", icon: "hub" },
  { title: "Privacy & restore", icon: "controls" },
] as const;
type Section = typeof sections[number]["title"] | "Agent access";
const [section, setSection] = createSignal<Section | "">("");
let target: { title: string; display?: number } | undefined;

export function openSettings(name: Section, item?: typeof target) {
  target = item;
  setSection(name);
  showPage("settings");
}

export function PenTools(props: Area) {
  const items = createMemo<Option[]>(() => {
    const s = desktop()!.settings;
    const rows: Option[] = [
      { title: "Quick note", icon: "ink", run: () => request({ launch: "winnerboard-ink" }) },
      { title: "Pen only", checked: s.penOnly, run: () => request({ penOnly: !s.penOnly }) },
    ];
    if (desktop()?.canAnnotate) rows.push(
      { title: "Annotate screen", value: "Capture this display once", run: () => request({ annotate: { select: false } }) },
      { title: "Select area", value: "Crop a single capture", run: () => request({ annotate: { select: true } }) },
    );
    return rows;
  });
  return <Options {...props} items={items()} section="" />;
}

export function Capture(props: Area) {
  const [annotate, setAnnotate] = createSignal(false);
  const items = createMemo<Option[]>(() => {
    const state = desktop()!;
    if (!state.canAnnotate) return [{ title: "Screen capture is off" }];
    const capture = (target: "screen" | "area" | { window: number }) => request({ screenshot: { target, annotate: annotate() } });
    const rows: Option[] = [
      { title: "Full screen", icon: "expand", run: () => capture("screen") },
      { title: "Select area", icon: "workspace", run: () => capture("area") },
    ];
    const id = state.captureWindow;
    if (id != null) rows.push({ title: "Active window", icon: "overview",
      value: activeWorkspace()?.windows.find(w => w.id === id)?.title, run: () => capture({ window: id }) });
    rows.push({ title: "Annotate", icon: "ink", checked: annotate(), value: annotate() ? "Open in Ink" : "Save to Pictures", run: () => setAnnotate(!annotate()) });
    return rows;
  });
  return <Options {...props} items={items()} section="" />;
}

export function Shortcuts(props: Area) {
  const [query, setQuery] = createSignal("");
  const [cursor, setCursor] = createSignal(0);
  const matches = createMemo(() => {
    const state = desktop()!;
    const entries = [
      ["Launcher", "Super + Space"], ["Overview", "Super + Up"], ["Switch windows", "Alt + Tab"],
      ["Switch in reverse", "Alt + Shift + Tab"], ["Previous / next desk", "Super + Left / Right"],
      ["Move window to desk", "Super + Shift + Left / Right"], ["Snap left / right", "Alt + [ / ]"],
      ["Window menu", "Alt + Space"], ["Maximize / restore", "Super + M"], ["Minimize", "Super + Down"],
      ["Full screen", "Super + F"], ["Close window", "Alt + F4"], ["Toggle split", "Super + \\"],
      ["Undo layout", "Super + Z"],
      ["Quick settings", "Super + ,"], ["Notifications", "Super + N"], ["Settings", "Super + I"],
      ["Personal Hub", "Super + H"], ["Show desktop", "Super + D"], ["Keyboard shortcuts", "Ctrl + Alt + /"],
    ];
    if (state.canLaunch) entries.push(["Open pinned app", "Super + 1 ... 8"]);
    if (!state.rdpSession) entries.push(["Clipboard history", "Super + V"]);
    if (state.canSearchFiles) entries.push(["Recent files", "Alt + Shift + M"]);
    if (state.canAnnotate) entries.push(["Screen capture", "Print Screen"]);
    if (state.apps.some(app => app.id === "winnerboard-ink")) entries.push(["Pen tools", "Super + P"]);
    if (state.canLock) entries.push(["Lock", "Super + L"]);
    const terms = query().trim().toLowerCase().split(/\s+/);
    return entries.filter(entry => terms.every(term => entry.join(" ").toLowerCase().includes(term)));
  });
  const row = () => desktop()?.settings.largeText || props.width < 448 ? 64 : 52;
  const field = textField(() => ({
    id: "shortcut-filter", text: query(), limit: 48, x: props.left + Math.min(props.width - 40, 48 + query().length * 10), y: props.top + 12,
  }), text => {
    setQuery(text);
    setCursor(0);
    reveal(props, 56, row(), matches().length, 0);
  });
  onShellKey(key => {
    if (field.key(key)) return;
    setCursor(nextIndex(key, cursor(), matches().length));
    reveal(props, 56, row(), matches().length, cursor());
  });
  return (
    <View class="w-full flex-col">
      <View class="h-14 w-full items-center">
        <View class="w-full h-12 flex-row pl-4 gap-2 items-center rounded-[24] bg-white">
          <Icon name="search" size={22} />
          <Text class="text-base text-slate-800">{clip(query() + field.composing() || "Search shortcuts", props.width - 60, "text-base")}</Text>
        </View>
      </View>
      <Show when={matches().length} fallback={<Text class={desktop()?.settings.dark ? "text-sm text-white" : "text-sm text-slate-800"}>No matches</Text>}>
        <Rows {...props} top={props.top + 56} height={props.height - 56} row={row()} items={matches()} render={entry =>
          <View class={row() === 52 ? "w-full flex-row justify-between px-3 items-center" : "w-full flex-col justify-center px-3 items-start"}
            style={{ height: row() - 4 }}>
            <Show when={entry === matches()[cursor()]}><View class="absolute inset-0 bg-teal-100 rounded-[16]" /></Show>
            <AccentFill tint selected={entry === matches()[cursor()]} radius={16} />
            <Text class={desktop()?.settings.dark && entry !== matches()[cursor()] ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-900"}>{entry[0]}</Text>
            <Text class={desktop()?.settings.dark && entry !== matches()[cursor()] ? "text-sm text-slate-100" : "text-sm text-slate-700"}>{entry[1]}</Text>
          </View>
        } />
      </Show>
    </View>
  );
}

function settingsMenu(display?: number) {
  const [screen, setScreen] = createSignal(display);
  const [pointer, setPointer] = createSignal(0);
  const [widget, setWidget] = createSignal<Widget>();
  const [revoking, setRevoking] = createSignal<ServiceAccess | "clipboardService">();
  const back = () => {
    setRevoking(undefined);
    if (screen() != null) setScreen(undefined);
    else if (widget()) setWidget(undefined);
    else setSection("");
  };
  const items = (name: Section | "", search = false): Option[] => {
    const state = desktop()!;
    const s = state.settings;
    switch (name) {
      case "Agent access": {
        const agent = state.agent;
        if (!agent) return [];
        const grants: Record<string, string> = {
          status: "Read battery and network",
          windows: "Read titles and focus windows",
          desks: "Read and switch desks",
          display: "Create virtual displays",
          tasks: "Publish tasks and request decisions",
          commands: "List commands in Launcher",
          selection: "Receive text you confirm each time",
        };
        const rows: Option[] = [
          { title: "Local process " + agent.pid, value: agent.allowed ? "Connected" : "Requesting access" },
          ...agent.permissions.map(key => ({ title: grants[key] })),
          { title: agent.allowed ? "Revoke access" : "Deny", run: () => request({ revokeAgent: agent.id }) },
        ];
        if (!agent.allowed) rows.push({ title: "Allow this connection", run: () => request({ acceptAgent: agent.id }) });
        return rows;
      }
      case "Appearance": {
        const modes = ["auto", "compact", "desktop", "paper"] as const;
        const paper = s.deviceMode === "paper";
        const theme = state.components.map(c => c.entry).find(e => e.mount === "theme");
        const rows: Option[] = [
          { title: "Device mode", value: { auto: state.tabletMode ? "Automatic (tablet)" : "Automatic", compact: "Single window", desktop: "Desktop", paper: "E-ink" }[s.deviceMode],
            step: d => request({ setDeviceMode: cycle(modes, s.deviceMode, d) }) },
        ];
        if (!paper && !theme) rows.push({ title: "Dark theme", checked: s.dark, run: () => request({ dark: !s.dark }) });
        if (!paper && !theme?.highContrast) rows.push({ title: "High contrast", checked: s.highContrast, run: () => request({ highContrast: !s.highContrast }) });
        if (!theme?.largeText) rows.push({ title: "Large text", checked: s.largeText, run: () => request({ largeText: !s.largeText }) });
        if (!paper && !theme?.reduceMotion) rows.push({ title: "Reduce motion", checked: s.reduceMotion, run: () => request({ reduceMotion: !s.reduceMotion }) });
        if (state.componentsAvailable) {
          rows.push({ title: "Signed components", checked: s.useComponents, run: () => request({ useComponents: !s.useComponents }) });
          if (s.useComponents) {
            for (const id of [...state.components.map(c => c.id), ...s.disabledComponents].sort()) {
              const active = state.components.find(c => c.id === id);
              rows.push({ title: id, value: active && active.entry.mount + " / v" + active.version, checked: !!active,
                run: () => request({ setComponent: { id, enabled: !active } }) });
            }
          }
        }
        return rows;
      }
      case "Input": {
        const physical = activeDisplay()?.kind === "physical";
        const g = s.gestures;
        const edge = ["off", "controls", "notifications", "launcher", "hub", "overview"] as const;
        const binding = <K extends Exclude<keyof GestureBindings, "pinchLauncher">>(
          title: string, key: K, choices: readonly GestureBindings[K][],
        ): Option => ({
          title, value: g[key][0].toUpperCase() + g[key].slice(1),
          step: d => request({ gestures: { ...g, [key]: cycle(choices, g[key], d) } }),
        });
        const rows: Option[] = [
          binding("Top edge", "top", edge),
          binding("Home swipe", "home", edge),
          binding("Right edge", "right", edge),
          { title: "Bottom swipe", value: s.workspaceSwipe ? "Switch desks" : "Recent windows", run: () => request({ workspaceSwipe: !s.workspaceSwipe }) },
          { title: "Edge width", value: s.edgeWidth + " px", step: d => request({ edgeWidth: clamp(s.edgeWidth + d * 4, 8, 32) }) },
          { title: "Overview hold", value: s.overviewDelay + " ms", step: d => request({ overviewDelay: clamp(s.overviewDelay + d * 50, 150, 750) }) },
          { title: "Full-screen edges", value: s.fullscreenGestures ? "Normal" : "Handle only",
            run: () => request({ fullscreenGestures: !s.fullscreenGestures }) },
        ];
        if (physical) {
          const horizontal = ["auto", "windows", "desks", "strip", "application"] as const;
          const vertical = [...horizontal, "overview"] as const;
          rows.push(
            binding("3-finger horizontal", "threeHorizontal", horizontal),
            binding("3-finger vertical", "threeVertical", vertical),
            binding("4-finger horizontal", "fourHorizontal", horizontal),
            binding("4-finger vertical", "fourVertical", vertical),
            { title: "Pinch for launcher", checked: g.pinchLauncher,
              run: () => request({ gestures: { ...g, pinchLauncher: !g.pinchLauncher } }) },
          );
        }
        if (s.workspaceSwipe || s.edgeWidth !== 16 || s.overviewDelay !== 300 || !s.fullscreenGestures
          || (Object.keys(DEFAULT_GESTURES) as (keyof GestureBindings)[]).some(key => g[key] !== DEFAULT_GESTURES[key])) {
          rows.push({ title: "Reset gestures", run: () => request("resetGestures") });
        }
        if (physical && state.pointers.length) {
          const device = state.pointers.find(p => p.id === pointer());
          rows.push({ title: "Pointer device", value: device ? (device.touchpad ? "Touchpad " : "Mouse ") + device.id : "Defaults",
            step: d => setPointer(cycle([0, ...state.pointers.map(p => p.id)], device?.id ?? 0, d)) });
          if (device) {
            const { id, values: v } = device;
            const set = (options: Partial<PointerOptions>) => request({ setPointer: { id, options } });
            const { speed, scrollSpeed } = v;
            if (speed != null) rows.push({ title: "Pointer speed", value: String(speed), step: d => set({ speed: clamp(speed + d * 10, -100, 100) }) });
            if (scrollSpeed != null) rows.push({ title: "Scroll speed", value: scrollSpeed + "%", step: d => set({ scrollSpeed: clamp(scrollSpeed + d * 25, 25, 300) }) });
            if (v.naturalScroll != null) rows.push({ title: "Natural scrolling", checked: v.naturalScroll, run: () => set({ naturalScroll: !v.naturalScroll }) });
            if (v.tap != null) rows.push({ title: "Tap to click", checked: v.tap, run: () => set({ tap: !v.tap }) });
            if (v.disableWhileTyping != null) rows.push({ title: "Disable while typing", checked: v.disableWhileTyping, run: () => set({ disableWhileTyping: !v.disableWhileTyping }) });
            if (v.threeFingerDrag != null) rows.push({ title: "Three-finger drag", checked: v.threeFingerDrag, run: () => set({ threeFingerDrag: !v.threeFingerDrag }) });
            if (device.customized) rows.push({ title: "Use defaults", value: device.persistent ? undefined : "Session only", run: () => set({}) });
            return rows;
          }
        }
        rows.push(
          { title: physical ? "Touchpad scroll speed" : "Scroll speed", value: s.scrollSpeed + "%", step: d => request({ scrollSpeed: clamp(s.scrollSpeed + d * 25, 25, 300) }) },
          { title: "Pen only", checked: s.penOnly, run: () => request({ penOnly: !s.penOnly }) },
        );
        if (physical) {
          rows.push(
            { title: "Touchpad speed", value: String(s.touchpadSpeed), step: d => request({ touchpadSpeed: clamp(s.touchpadSpeed + d * 10, -100, 100) }) },
            { title: "Natural touchpad scrolling", checked: s.naturalScroll, run: () => request({ naturalScroll: !s.naturalScroll }) },
            { title: "Tap to click", checked: s.tap, run: () => request({ tap: !s.tap }) },
            { title: "Disable while typing", checked: s.disableWhileTyping, run: () => request({ disableWhileTyping: !s.disableWhileTyping }) },
            { title: "Mouse speed", value: String(s.mouseSpeed), step: d => request({ mouseSpeed: clamp(s.mouseSpeed + d * 10, -100, 100) }) },
            { title: "Mouse scroll speed", value: s.mouseScrollSpeed + "%", step: d => request({ mouseScrollSpeed: clamp(s.mouseScrollSpeed + d * 25, 25, 300) }) },
            { title: "Natural mouse scrolling", checked: s.mouseNaturalScroll, run: () => request({ mouseNaturalScroll: !s.mouseNaturalScroll }) },
          );
          if (state.canDragThree) rows.push({ title: "Three-finger drag", checked: s.threeFingerDrag, run: () => request({ threeFingerDrag: !s.threeFingerDrag }) });
        }
        return rows;
      }
      case "Displays": {
        const current = displays().find(d => d.id === screen());
        if (current) return displaySettings(current);
        const rows: Option[] = displays().map(d => ({ title: "WB-" + d.id + "  /  " + d.kind, icon: "desks",
          value: d.size.join(" x ") + "  " + d.scale + "%", run: () => setScreen(d.id) }));
        const free = workspaces().find(w => !displays().some(d => d.workspace === w.id));
        if (free && displays().length < 8) {
          rows.push({ title: "Add virtual display", value: free.name, run: () => request({ createDisplay: { workspace: free.id, size: [1280, 720] } }) });
        } else if (!free && workspaces().length < 16) {
          rows.push({ title: "New desk", run: () => request({ createDesk: "" }) });
        }
        return rows;
      }
      case "Desks & shelf": {
        const rows: Option[] = [
          { title: "Manage desks", run: () => showPage("desks") },
          { title: "Auto-hide shelf", checked: s.autoHideShelf, run: () => request({ autoHideShelf: !s.autoHideShelf }) },
          { title: "Vertical desks", checked: s.vertical, run: () => request({ setVertical: !s.vertical }) },
          { title: "Desk grid", value: s.grid ? s.grid + " columns" : "Off", step: d => request({ setGrid: cycle([0, 2, 3, 4], s.grid, d) }) },
          { title: "Undo last layout", run: () => request("undoLayout") },
        ];
        if (search) return rows;
        s.pinned.forEach((id, i) => rows.push({
          title: state.apps.find(app => app.id === id)?.name ?? id, value: "Shelf " + (i + 1),
          step: d => request({ reorderPin: { id, index: clamp(i + d, 0, s.pinned.length - 1) } }),
        }));
        return rows;
      }
      case "Hub widgets": {
        const id = widget();
        if (!id) {
          const all = Object.keys(widgetNames) as Widget[];
          const rows: Option[] = [...s.widgets, ...all.filter(w => !s.widgets.includes(w))].map(w => ({
            title: widgetNames[w], value: s.widgets.includes(w) ? "Position " + (s.widgets.indexOf(w) + 1) : "Hidden",
            run: () => setWidget(w),
          }));
          if (state.canPinHub || s.pinHub) {
            rows.unshift({ title: "Pin right sidebar", checked: s.pinHub, run: () => request({ pinHub: !s.pinHub }) });
          }
          return rows;
        }
        const i = s.widgets.indexOf(id);
        const wide = s.wideWidgets.includes(id);
        const rows: Option[] = [{ title: "Show in Hub", checked: i !== -1,
          run: () => request({ setWidget: { widget: id, index: i === -1 ? s.widgets.length : null } }) }];
        if (i >= 0) rows.push(
          { title: "Position", value: String(i + 1), step: d => request({ setWidget: { widget: id, index: clamp(i + d, 0, s.widgets.length - 1) } }) },
          { title: "Full width", checked: wide, run: () => request({ wideWidget: { widget: id, wide: !wide } }) },
        );
        return rows;
      }
      case "Privacy & restore": {
        const rows = sharingOptions(state);
        if (state.canLock) rows.push({ title: "Auto-lock", value: s.autoLockMinutes ? s.autoLockMinutes + " min" : "Off",
          step: d => request({ autoLockMinutes: cycle([0, 1, 2, 5, 10, 15, 30, 60, 120], s.autoLockMinutes, d) }) });
        if (state.apps.length) rows.push({
          title: "Restore apps on login", value: s.restoreSession ? "On" : "Off",
        });
        const access: [ServiceAccess | "clipboardService", string, boolean][] = [
          ["system", "System controls", state.canControlSystem],
          ["documents", "File search", state.canSearchFiles],
          ["contacts", "Contact search", state.canSearchContacts],
          ["previews", "Window previews", state.previews],
          ["annotations", "Screenshot notes", state.canAnnotate],
          ["network", "Network sources", state.canNetwork],
          ["hub", "Hub sources", state.hubAvailable],
          ["launch", "Start applications", state.canLaunch],
        ];
        if (state.clipboardService) access.push(["clipboardService", "Clipboard service", true]);
        for (const [id, title, enabled] of access) {
          rows.push({
            title,
            value: !enabled ? "Off" : revoking() === id ? "Confirm: off until sign-out"
              : id === "clipboardService" ? "Running · Revoke" : "Allowed · Revoke",
            run: enabled ? () => {
              if (revoking() !== id) return setRevoking(id);
              setRevoking(undefined);
              if (id === "clipboardService") request("revokeClipboardService");
              else request({ revokeAccess: id });
            } : undefined,
          });
        }
        return rows;
      }
      default: return [
        ...sections.map(item => ({ ...item, run: () => setSection(item.title) })),
        { title: "Keyboard shortcuts", value: "Ctrl + Alt + /", run: () => showPage("shortcuts") },
        ...state.rdpSession ? [] : [{ title: "Clipboard history", value: "Super + V", run: () => showPage("clipboard") }],
        ...state.agent ? [{ title: "Agent access", value: state.agent.allowed ? "Connected" : "Review request", run: () => setSection("Agent access") }] : [],
        ...state.canAnnotate ? [{ title: "Pen tools", run: () => showPage("pen") }] : [],
        ...state.rdpSession ? [] : [
          { title: "Restart desktop shell", run: () => request("recoverShell") },
          { title: "End session", run: () => request("endSession") },
        ],
      ];
    }
  };
  return { items, screen, setScreen, widget, back };
}

export function settingLinks() {
  const menu = settingsMenu();
  const links = sections.flatMap(({ title: name }) => [
    { name, action: () => openSettings(name) },
    ...menu.items(name, true).map(({ title }) => ({
      name: title, action: () => openSettings(name, { title }),
    })),
  ]);
  for (const display of displays()) {
    for (const { title } of displaySettings(display)) {
      links.push({ name: title + " · WB-" + display.id, action: () => openSettings("Displays", { title, display: display.id }) });
    }
  }
  return links;
}

export function Settings(props: Area) {
  const initial = target;
  target = undefined;
  const { screen, setScreen, widget, back, items: options } = settingsMenu(initial?.display);
  const items = createMemo(() => options(section()));
  onCleanup(() => setSection(""));
  createEffect(() => {
    if (screen() != null && !displays().some(d => d.id === screen())) setScreen(undefined);
    if (section() === "Agent access" && !desktop()?.agent) setSection("");
  });
  const title = () => {
    const id = widget();
    if (id) return widgetNames[id];
    if (screen()) return "WB-" + screen();
    return section();
  };
  return (
    <Show when={title() || "Settings"} keyed>
      {name => <Options {...props} section={name === "Settings" ? "" : name} back={section() ? back : undefined} items={items()} target={initial?.title} />}
    </Show>
  );
}

export function Desks(props: Area) {
  const [saved, setSaved] = createSignal(false);
  const [deleting, setDeleting] = createSignal<number>();
  const templates = createMemo<Option[]>(() => {
    const rows: Option[] = [];
    const desk = activeWorkspace();
    if (desk && desk.windows.some(window => window.desktopId) && (desktop()?.savedDesks.length ?? 0) < 6) {
      rows.push({ title: "Save current desk", value: desk.name, icon: "desks", run: () => request("saveDesk") });
    }
    const desks = desktop()?.savedDesks ?? [];
    for (let index = desks.length - 1; index >= 0; index--) {
      const [name, size] = desks[index];
      const count = desks.slice(0, index + 1).filter(desk => desk[0] === name).length;
      const title = count > 1 ? name + " (" + count + ")" : name;
      const confirm = deleting() === index;
      rows.push({
        title: confirm ? "Delete " + title + "?" : title, value: confirm ? "Select again to delete" : size + (size === 1 ? " app window" : " app windows"),
        run: () => {
          if (confirm) { request({ deleteSavedDesk: index }); setDeleting(undefined); }
          else request({ restoreDesk: index });
        },
        action: { icon: "close", run: () => setDeleting(confirm ? undefined : index) },
      });
    }
    return rows.length ? rows : [{ title: "No saved desks" }];
  });
  const [index, setIndex] = createSignal(workspaces().findIndex(w => w.id === activeWorkspace()?.id));
  const [edit, setEdit] = createSignal<number>();
  const [name, setName] = createSignal("");
  const [confirm, setConfirm] = createSignal(false);
  const selected = () => Math.min(Math.max(0, index()), workspaces().length - 1);
  const owner = (id: number) => displays().find(d => d.workspace === id && d.id !== activeDisplay()?.id);
  const canMerge = () => workspaces().filter(w => !owner(w.id)).length > 1;
  const header = () => edit() != null ? 104 : 52;
  const save = () => {
    const id = edit();
    if (id == null) return;
    if (id === 0) request({ createDesk: name() });
    else if (name().trim()) request({ renameDesk: { id, name: name().trim() } });
    setEdit(undefined);
    setConfirm(false);
  };
  const start = (id: number) => {
    setName(workspaces().find(w => w.id === id)?.name ?? "");
    setEdit(id);
    setConfirm(false);
    reveal(props, header(), 68, workspaces().length, 0);
  };
  const field = textField(() => edit() == null ? undefined : {
    id: "desk-" + edit(), text: name(), x: props.left + Math.min(props.width - 82, 12 + Array.from(name()).length * 10),
    y: props.top + 12, limit: 40,
  }, setName);
  onShellKey(key => {
    if (key === "s" && edit() == null && desktop()?.canLaunch) return setSaved(true);
    if (edit() != null) {
      if (key === "Enter") save();
      else field.key(key);
      return;
    }
    const current = workspaces()[selected()];
    if (key === "Enter" && current && !owner(current.id)) return activateWorkspace(current);
    if (key === " " && current) return start(current.id);
    if (key === "+" && workspaces().length < 16) return start(0);
    setIndex(nextIndex(key, selected(), workspaces().length));
    reveal(props, header(), 68, workspaces().length, selected());
  });
  const reorder = (step: number) => {
    const id = edit();
    if (!id) return;
    const index = workspaces().findIndex(w => w.id === id);
    request({ reorderDesk: { id, index: clamp(index + step, 0, workspaces().length - 1) } });
  };
  return (
    <View class="w-full flex-col" style={{ height: props.height }}>
      <Show when={saved()}>
        <Options {...props} section="Saved desks" items={templates()} back={() => { setDeleting(undefined); setSaved(false); }} />
      </Show>
      <Show when={!saved()}>
        <Show when={edit() != null} fallback={
          <View class="w-full flex-row justify-between items-center" style={{ height: 52 }}>
            <View class="bg-white rounded-[24]"><TouchButton label="Undo" onPress={() => request("undoLayout")} /></View>
            <Show when={desktop()?.canLaunch}><TouchButton label="Saved" onPress={() => setSaved(true)} /></Show>
            <Show when={workspaces().length < 16}><TouchButton label="New desk" selected onPress={() => start(0)} /></Show>
          </View>
        }>
          <View class="w-full h-12 flex-row items-center justify-between pl-3 bg-white rounded-[24]">
            <Text class="text-base text-slate-900">{clip(name() + field.composing() || "Desk name", props.width - 96, "text-base")}</Text>
            <TouchButton label="Save" selected onPress={save} />
          </View>
          <View class="w-full flex-row items-center justify-between" style={{ height: 56 }}>
            <View class="flex-row bg-white rounded-[24]">
              <TouchButton label="Cancel" onPress={() => setEdit(undefined)} />
              <Show when={edit()}>
                <TouchButton label="&lt;" onPress={() => reorder(-1)} />
                <TouchButton label="&gt;" onPress={() => reorder(1)} />
              </Show>
            </View>
            <Show when={edit() && !owner(edit()!) && canMerge()}>
              <TouchButton selected label={confirm() ? "Confirm" : "Merge"} onPress={() => {
                if (!confirm()) return setConfirm(true);
                request({ removeDesk: edit()! });
                setEdit(undefined);
              }} />
            </Show>
          </View>
        </Show>
        <Rows {...props} items={workspaces()} height={props.height - header()} top={props.top + header()} row={68}
          render={w => (
            <View class={w === workspaces()[selected()] || w.id === edit()
              ? "w-full flex-row h-16 justify-between items-center rounded-[16] bg-teal-100"
              : "w-full flex-row h-16 justify-between items-center rounded-[16] bg-white"}>
              <View focusable onPress={() => owner(w.id) ? showPage("settings") : activateWorkspace(w)}
                class="h-full flex-row items-center pl-3 gap-2" style={{ width: props.width - 78 }}>
                <Show when={activeWorkspace()?.id === w.id}><Icon name="check" size={20} /></Show>
                <View class="flex-col">
                  <Text class={desktop()?.settings.largeText ? "text-lg font-bold text-slate-900" : "text-base font-bold text-slate-900"}>
                    {clip(w.name, props.width - 128, desktop()?.settings.largeText ? "text-lg font-bold" : "text-base font-bold")}
                  </Text>
                  <Text class="text-sm text-slate-700">
                    {(owner(w.id) ? "WB-" + owner(w.id)?.id + " / " : "") + w.windows.length + (w.windows.length === 1 ? " window" : " windows")}
                  </Text>
                </View>
              </View>
              <TouchButton label="Edit" onPress={() => start(w.id)} />
            </View>
          )} />
      </Show>
    </View>
  );
}
