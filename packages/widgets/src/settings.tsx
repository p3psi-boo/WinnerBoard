import { For, Show, createEffect, createMemo, createSignal, on, onCleanup } from "solid-js";
import { Text, View } from "@pocketjs/framework/solid/components";
import {
  DEFAULT_GESTURES, accent, activateWorkspace, activeDisplay, activeWorkspace, desktop, displays, onShellKey,
  request, showPage, textField, workspaces, type Desktop, type Display, type GestureBindings, type PointerOptions, type ServiceAccess, type Widget,
} from "@winnerboard/sdk";
import { AccentFill, Icon, TouchButton, type SymbolName } from "@winnerboard/ui";
import { Rows, clip, nextIndex, reveal, type Area } from "./panel";

export const widgetNames: Record<Widget, string> = {
  calendar: "Calendar", tasks: "Tasks", note: "Quick note", recent: "Recent apps",
  documents: "Recent files", workspaces: "Desks", weather: "Weather", homeAssistant: "Home", agents: "Agents",
};

interface Option {
  title: string;
  icon?: SymbolName;
  value?: string;
  checked?: boolean;
  run?: () => void;
  step?: (direction: number) => void;
}

function Options(props: Area & { items: readonly Option[]; section: string; back?: () => void; target?: string }) {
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
          const room = () => props.width - (item.icon ? 68 : 32) - (item.step ? 100 : item.checked != null ? 56 : 0);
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
                style={{ width: props.width - (item.step ? 96 : 0) }}>
                <Show when={item.icon}>{icon => <Icon name={icon()} size={26} />}</Show>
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

export function Controls(props: Area) {
  const [confirm, setConfirm] = createSignal(false);
  const items = createMemo<Option[]>(() => {
    const state = desktop()!;
    const { system, settings, canControlSystem } = state;
    const rows: Option[] = [
      ...sharingOptions(state),
      { title: "Settings", icon: "settings", run: () => showPage("settings") },
    ];
    if (canControlSystem) {
      if (system.wifi != null) rows.push({ title: "Wi-Fi", checked: system.wifi, run: () => request({ setWifi: !system.wifi }) });
      if (system.bluetooth != null) rows.push({ title: "Bluetooth", checked: system.bluetooth, run: () => request({ setBluetooth: !system.bluetooth }) });
    }
    if (state.volume != null) {
      const volume = state.volume;
      rows.push({ title: state.muted ? "Muted" : "Volume", value: volume + "%",
        run: canControlSystem ? () => request({ setMuted: !state.muted }) : undefined,
        step: canControlSystem ? d => request({ setVolume: clamp(volume + d * 5, 0, 100) }) : undefined });
    }
    if (state.brightness != null) {
      const brightness = state.brightness;
      rows.push({ title: "Brightness", value: brightness + "%",
        step: canControlSystem ? d => request({ setBrightness: clamp(brightness + d * 5, 1, 100) }) : undefined });
    }
    if (canControlSystem && system.powerSaver != null) {
      rows.push({ title: "Power saver", checked: system.powerSaver, run: () => request({ setPowerSaver: !system.powerSaver }) });
    }
    if (state.canAnnotate) rows.push({ title: "Pen tools", icon: "ink", run: () => showPage("pen") });
    if (settings.deviceMode !== "paper" && !state.components.some(c => c.entry.mount === "theme")) {
      rows.push({ title: "Dark theme", checked: settings.dark, run: () => request({ dark: !settings.dark }) });
    }
    if (state.canLock) rows.push({ title: "Lock screen", run: () => request("lock") });
    if (state.canLock && canControlSystem && system.suspend) {
      rows.push({ title: confirm() ? "Confirm sleep" : "Sleep", run: () => {
        if (confirm()) request("suspend");
        setConfirm(!confirm());
      } });
    }
    return rows;
  });
  const status = () => [
    desktop()?.constrained ? "Saving power" : null,
    desktop()?.connection,
    desktop()?.battery != null ? desktop()?.battery + "%" + (desktop()?.charging ? " charging" : "") : null,
    desktop()?.temperature != null ? desktop()?.temperature + "°C" : null,
    activeDisplay()?.size.join(" x "),
  ].filter(Boolean).join("   /   ");
  return <Options {...props} items={items()} section={props.height >= 200 ? status() : ""} />;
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
          title: "Restore apps on login", value: "Windows, not unsaved work",
          checked: s.restoreSession, run: () => request({ restoreSession: !s.restoreSession }),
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
      <Show when={edit() != null} fallback={
        <View class="w-full flex-row justify-between items-center" style={{ height: 52 }}>
          <View class="bg-white rounded-[24]"><TouchButton label="Undo" onPress={() => request("undoLayout")} /></View>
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
    </View>
  );
}
