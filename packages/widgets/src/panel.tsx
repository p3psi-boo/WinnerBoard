import { For, createEffect, createMemo, onCleanup, type JSX } from "solid-js";
import { getOps } from "@pocketjs/framework/host";
import { View } from "@pocketjs/framework/solid/components";
import { FACES } from "@pocketjs/framework/ui";
import { listOffset, setList } from "@winnerboard/sdk";

export interface Area {
  left: number;
  top: number;
  width: number;
  height: number;
}

export function Rows<T>(props: Area & {
  items: readonly T[];
  row: number;
  render: (item: T) => JSX.Element;
}) {
  const start = createMemo(() => Math.max(0, Math.floor(listOffset() / props.row) - 1));
  const visible = createMemo(() => props.items.slice(start(), start() + Math.ceil(props.height / props.row) + 2));
  createEffect(() => setList(props.top, props.height, Math.max(0, props.items.length * props.row - props.height), -1, props.left, props.width));
  onCleanup(() => setList(0, 0, 0, 0, 0, 0));
  return (
    <View class="w-full overflow-hidden" style={{ height: props.height }}>
      <View class="w-full flex-col" style={{ height: visible().length * props.row, translateY: start() * props.row - listOffset() }}>
        <For each={visible()}>
          {item => <View class="w-full justify-center" style={{ height: props.row }}>{props.render(item)}</View>}
        </For>
      </View>
    </View>
  );
}

// PocketJS bakes separate atlases for each size and weight.
const textSlots = {
  "text-xs": FACES.body.slot, "text-sm": 1, "text-base": 2, "text-lg": 3,
  "text-sm font-bold": FACES.title.slot, "text-base font-bold": 9, "text-lg font-bold": 10,
};

export function clip(text: string, width: number, face: keyof typeof textSlots = "text-sm font-bold") {
  const line = text.replace(/[\r\n\t]+/g, " ");
  const ops = getOps();
  const slot = textSlots[face];
  if (ops.measureText(line, slot) <= width) return line;
  if (ops.measureText("...", slot) > width) return "";
  const chars = Array.from(line);
  let start = 0;
  let end = chars.length;
  while (end - start > 1) {
    const mid = Math.floor((start + end) / 2);
    if (ops.measureText(chars.slice(0, mid).join("") + "...", slot) <= width) start = mid;
    else end = mid;
  }
  return chars.slice(0, start).join("") + "...";
}

export function nextIndex(key: string, current: number, count: number, columns = 1) {
  if (!count) return 0;
  switch (key) {
    case "ArrowDown": return current + columns < count ? current + columns : current % columns;
    case "ArrowUp": return current >= columns ? current - columns : current + Math.floor((count - 1 - current) / columns) * columns;
    case "ArrowRight":
    case "Tab": return (current + 1) % count;
    case "ArrowLeft":
    case "Backtab": return (current - 1 + count) % count;
    default: return current;
  }
}

export function reveal(area: Area, header: number, row: number, count: number, index: number) {
  const height = area.height - header;
  const offset = Math.min(index * row, Math.max(listOffset(), (index + 1) * row - height));
  setList(area.top + header, height, Math.max(0, count * row - height), offset, area.left, area.width);
}
