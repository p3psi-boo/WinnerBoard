import { For, Show, createMemo, createRenderEffect } from "solid-js";
import { Image, Text, View } from "@pocketjs/framework/solid/components";
import { getOps } from "@pocketjs/framework/host";
import { accentStyle, appTexture, desktop, theme } from "@winnerboard/sdk";

const symbols = {
  settings: 4, ink: 2,
  apps: 0, terminal: 1, hub: 22, overview: 3, controls: 23, desks: 5, notifications: 6, files: 7,
  bell: 8, wifi: 9, ethernet: 10, offline: 11, expand: 12, close: 13, search: 14, workspace: 15,
  browser: 16, code: 17, media: 18, mail: 19, pin: 20, check: 21, vertical: 22, motion: 23,
};

export type SymbolName = keyof typeof symbols;

export function touchStyle() {
  const height = theme()?.touchSize ?? 48;
  return { height, minW: height, radius: Math.min(theme()?.cornerRadius ?? 24, height / 2) };
}

export function AccentFill(props: { selected: boolean; tint?: boolean; radius?: number }) {
  // PocketJS retains omitted inline colors. Removing this layer restores the class palette.
  return (
    <Show when={accentStyle(props.selected, props.tint)}>
      {style => <View class="absolute inset-0" style={{ ...style(), hitPass: 1, radius: props.radius ?? touchStyle().radius }} />}
    </Show>
  );
}

function iconStyle(size: number) {
  return { width: size, height: size, radius: Math.min(theme()?.cornerRadius ?? 24, size / 2) };
}

export function Icon(props: { name: SymbolName; size: number }) {
  const index = () => symbols[props.name];
  const inset = () => props.name === "controls" || props.name === "hub" ? Math.round(props.size * 0.2) : 0;
  const size = () => props.size - 2 * inset();
  return (
    <View class={props.name === "hub" ? "items-center justify-center bg-teal-200"
      : props.name === "controls" ? "items-center justify-center bg-sky-200" : "items-center justify-center"}
      style={inset() ? iconStyle(props.size) : { width: props.size, height: props.size }}>
      <View class="overflow-hidden" style={{ width: size(), height: size() }}>
        <Image src="symbols.png" class="absolute left-0 top-0" style={{
          width: size() * 8, height: size() * 4,
          translateX: -(index() % 8) * size(), translateY: -Math.floor(index() / 8) * size(),
        }} />
      </View>
    </View>
  );
}

export function AppIcon(props: { id: string; name: string; size: number }) {
  const icon = (): SymbolName | undefined => {
    const id = props.id.toLowerCase();
    if (id === "winnerboard-ink" || id === "dev.winnerboard.ink") return "ink";
    if (/terminal|alacritty|ghostty|kitty|konsole|wezterm|xterm|zellij/.test(id)) return "terminal";
    if (/nautilus|dolphin|thunar|files|nemo|pcmanfm/.test(id)) return "files";
    if (/firefox|chrome|chromium|epiphany|browser|brave/.test(id)) return "browser";
    if (/code|editor|zed|vim|kate/.test(id)) return "code";
    if (/player|vlc|mpv|videos|music/.test(id)) return "media";
    if (/mail|thunderbird|evolution/.test(id)) return "mail";
  };
  const texture = createMemo(() => {
    if (theme()?.symbolicIcons) return;
    const handle = appTexture(props.id);
    return handle === undefined ? undefined : { handle };
  });
  return (
    <Show when={texture()} fallback={
      <Show when={icon()} fallback={
        <View class="bg-indigo-600 items-center justify-center" style={iconStyle(props.size)}>
          <Text class="text-lg font-bold text-white">{Array.from(props.name.trim() || props.id || "W")[0].toUpperCase()}</Text>
        </View>
      }>
        {name => <Icon name={name()} size={props.size} />}
      </Show>
    }>
      {value => (
        <Image
          ref={node => createRenderEffect(() => getOps().setImage(node.id, value().handle))}
          style={{ width: props.size, height: props.size }}
        />
      )}
    </Show>
  );
}

export function TouchButton(props: { label: string; selected?: boolean; onPress: () => void }) {
  return (
    <View
      focusable
      onPress={props.onPress}
      style={touchStyle()}
      class={props.selected
        ? "px-3 items-center justify-center bg-teal-800 active:bg-teal-900"
        : desktop()?.settings.dark
        ? "px-3 items-center justify-center bg-slate-700 hover:bg-slate-600 active:bg-teal-800"
        : "px-3 items-center justify-center hover:bg-slate-100 active:bg-teal-100"}
    >
      <AccentFill selected={!!props.selected} />
      <Text class={props.selected || desktop()?.settings.dark ? "text-sm font-bold text-white" : "text-sm font-bold text-slate-800"}>
        {props.label}
      </Text>
    </View>
  );
}

export function SelectionMenu(props: {
  actions: Partial<Record<"copy" | "search" | "note" | "translate" | "explain" | "agent", () => void>>;
  onClose: () => void;
  width: number;
  height: number;
  selected?: number;
}) {
  const rows = createMemo(() => {
    const buttons = (["copy", "search", "note", "translate", "explain", "agent"] as const).flatMap(key => {
      const onPress = props.actions[key];
      return onPress ? [{ label: key[0].toUpperCase() + key.slice(1), onPress }] : [];
    });
    buttons.push({ label: "Close", onPress: props.onClose });
    const columns = Math.max(1, Math.floor(props.width / 88));
    return Array.from({ length: Math.ceil(buttons.length / columns) }, (_, row) =>
      buttons.slice(row * columns, (row + 1) * columns));
  });
  return (
    <View class="flex-col justify-center gap-3" style={{ width: props.width, height: props.height }}>
      <For each={rows()}>{(row, i) =>
        <View class="w-full flex-row">
          <For each={row}>{(button, j) =>
            <View style={{ width: Math.floor(props.width / row.length) }}>
              <TouchButton label={button.label} onPress={button.onPress}
                selected={props.selected === i() * rows()[0].length + j()} />
            </View>
          }</For>
        </View>
      }</For>
    </View>
  );
}
