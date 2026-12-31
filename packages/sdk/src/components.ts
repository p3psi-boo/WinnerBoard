import { lstat, mkdir, mkdtemp, realpath, rename, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";

import { COMPONENT_SDK_VERSION, type ComponentManifest } from "./protocol";
export type {
  Component, ComponentEntry, ComponentManifest, ComponentPermission, LayoutSlot, SlotEntry, SlotItem, WidgetButton, WidgetInput, WidgetOutput,
} from "./protocol";

function fields(value: unknown, ...keys: string[]): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value) &&
    Object.keys(value).every(key => keys.includes(key));
}

function integer(value: unknown, min: number, max: number): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= min && value <= max;
}

function oneOf(value: unknown, ...choices: string[]): boolean {
  return typeof value === "string" && choices.includes(value);
}

function widgetText(value: unknown, limit = 128): boolean {
  return typeof value === "string" && Buffer.byteLength(value) <= limit &&
    /\P{White_Space}/u.test(value) && !/[\p{Cc}\p{Cs}]/u.test(value);
}

function validMotion(entry: Record<string, unknown>): boolean {
  return (entry.springPercent === undefined || integer(entry.springPercent, 75, 125)) &&
    (entry.motionCurve === undefined || oneOf(entry.motionCurve, "smooth", "spring"));
}

function validateId(id: unknown): asserts id is string {
  if (typeof id !== "string" || !/^[a-z0-9][a-z0-9._-]{0,63}$/.test(id) || id === "trusted") {
    throw new TypeError("Invalid or reserved component id");
  }
}

export function validateComponent(value: unknown): asserts value is ComponentManifest {
  if (!fields(value, "id", "version", "minSdk", "maxSdk", "minWidth", "maxWidth", "inputs", "permissions", "entry")) {
    throw new TypeError("Invalid component fields");
  }
  const { id, version, minSdk, maxSdk, minWidth, maxWidth, inputs, permissions, entry } = value;
  validateId(id);
  if (!integer(version, 1, 0xffffffff) || !integer(minSdk, 0, COMPONENT_SDK_VERSION) ||
      !integer(maxSdk, COMPONENT_SDK_VERSION, 0xffff)) {
    throw new TypeError("Invalid component version or incompatible SDK range");
  }
  if (!integer(minWidth, 1, 0xffff) || !integer(maxWidth, minWidth, 0xffff)) {
    throw new TypeError("Invalid component width range");
  }
  if (!Array.isArray(inputs) || !inputs.length || inputs.length > 4 || new Set(inputs).size !== inputs.length ||
      !Array.from(inputs).every(input => oneOf(input, "pointer", "keyboard", "touch", "pen"))) {
    throw new TypeError("Invalid component inputs");
  }
  if (!Array.isArray(permissions) || permissions.length > 4 ||
      new Set(permissions).size !== permissions.length ||
      (permissions.length > 0 && permissions[0] !== "compute") ||
      !Array.from(permissions).every(p => oneOf(p, "compute", "network", "storage", "system"))) {
    throw new TypeError("Invalid component permissions");
  }
  if (fields(entry, "mount", "location", "title", "value", "program", "buttons") && entry.mount === "widget") {
    if (!oneOf(entry.location, "home", "hub", "shelf", "notifications") ||
        !widgetText(entry.title) || !widgetText(entry.value)) {
      throw new TypeError("Invalid widget location or text");
    }
    if (permissions.length) {
      if (typeof entry.program !== "string" || !/\P{White_Space}/u.test(entry.program) || /\p{Cs}/u.test(entry.program)) {
        throw new TypeError("Expected a non-empty compute widget program");
      }
      if (Buffer.byteLength(entry.program) > 4096) throw new RangeError("Widget program exceeds 4096 bytes");
    } else if ("program" in entry) {
      throw new TypeError("Widget program requires compute permission");
    }
    const { buttons = [] } = entry;
    if (!Array.isArray(buttons) || buttons.length > (entry.location === "shelf" ? 1 : 2) ||
        (buttons.length ? !permissions.length : permissions.includes("storage"))) {
      throw new TypeError("Invalid widget buttons");
    }
    const ids = new Set<string>();
    let network = false;
    let system = false;
    for (const button of buttons) {
      if (!fields(button, "id", "label", "effect") || typeof button.id !== "string" ||
          !/^[A-Za-z0-9_-]{1,32}$/.test(button.id) || ids.has(button.id) || !widgetText(button.label, 32) ||
          (button.effect !== undefined && !oneOf(button.effect, "update", "fetch", "mute", "unmute"))) {
        throw new TypeError("Invalid widget button");
      }
      ids.add(button.id);
      network ||= button.effect === "fetch";
      system ||= button.effect === "mute" || button.effect === "unmute";
    }
    if (network !== permissions.includes("network") || system !== permissions.includes("system")) {
      throw new TypeError("Widget effects must match permissions");
    }
    return;
  }
  if (permissions.length) throw new TypeError("Compute permission requires a widget");
  if (fields(entry, "mount", "location", "columns", "items") && entry.mount === "slot" &&
      oneOf(entry.location, "home", "shelf", "launcher", "overview", "hub", "controls", "notifications") &&
      integer(entry.columns, 1, 6) && Array.isArray(entry.items) && entry.items.length >= 1 && entry.items.length <= 12) {
    const seen = new Set<string>();
    for (const item of entry.items) {
      if (!(fields(item, "kind") && (oneOf(item.kind, "pinned", "running", "workspaces") ||
            (item.kind === "widgets" && oneOf(entry.location, "home", "shelf", "hub", "notifications")))) &&
          !(fields(item, "kind", "page") && item.kind === "page" &&
            oneOf(item.page, "home", "launcher", "overview", "desks", "hub", "controls", "notifications", "settings", "pen"))) {
        throw new TypeError("Invalid slot item");
      }
      const key = String(item.page ?? item.kind);
      if (seen.has(key)) throw new TypeError("Duplicate slot item");
      seen.add(key);
    }
    return;
  }
  if (fields(entry, "mount", "columns", "gap", "slots") && entry.mount === "layout" &&
      integer(entry.columns, 1, 6) && integer(entry.gap, 0, 24)) {
    const { slots = [] } = entry;
    if (!Array.isArray(slots) || slots.length > 16) throw new TypeError("Invalid layout slots");
    const rects: [number, number, number, number][] = [];
    for (const slot of slots) {
      if (!fields(slot, "rect", "springPercent", "motionCurve") || !validMotion(slot) ||
          !Array.isArray(slot.rect) || slot.rect.length !== 4) {
        throw new TypeError("Invalid layout slot");
      }
      const [x, y, w, h] = slot.rect;
      if (!integer(x, 0, 9999) || !integer(y, 0, 9999) ||
          !integer(w, 1, 10000 - x) || !integer(h, 1, 10000 - y) ||
          rects.some(([a, b, c, d]) => x < a + c && a < x + w && y < b + d && b < y + h)) {
        throw new TypeError("Invalid or overlapping layout rectangle");
      }
      rects.push([x, y, w, h]);
    }
    return;
  }
  if (fields(entry, "mount", "accent", "dark", "largeText", "reduceMotion", "highContrast", "fontFamily",
      "symbolicIcons", "cornerRadius", "touchSize", "springPercent", "motionCurve") && entry.mount === "theme" &&
      (oneOf(entry.accent, "teal", "indigo", "amber") || (Array.isArray(entry.accent) &&
        entry.accent.length === 3 && Array.from(entry.accent).every(channel => integer(channel, 0, 255)))) &&
      typeof entry.dark === "boolean" && typeof entry.largeText === "boolean" &&
      typeof entry.reduceMotion === "boolean" && typeof entry.highContrast === "boolean" &&
      (entry.fontFamily === undefined || oneOf(entry.fontFamily, "sans", "serif", "monospace")) &&
      (entry.symbolicIcons === undefined || typeof entry.symbolicIcons === "boolean") &&
      (entry.cornerRadius === undefined || integer(entry.cornerRadius, 0, 24)) &&
      (entry.touchSize === undefined || integer(entry.touchSize, 44, 48)) &&
      validMotion(entry)) return;
  throw new TypeError("Invalid component entry");
}

async function privateDirectory(path: string) {
  const meta = await lstat(path);
  if (!meta.isDirectory() || meta.uid !== process.geteuid?.() || (meta.mode & 0o077) !== 0 ||
      await realpath(path) !== path) {
    throw new Error("Expected a private, user-owned component directory without symlinks");
  }
}

/** Withdraw the package, retaining the user's trust, private state and version floor. */
export async function uninstallComponent(directory: string, id: string): Promise<void> {
  validateId(id);
  const path = resolve(directory);
  await privateDirectory(path);
  await rm(join(path, `${id}.sig`), { force: true });
  await rm(join(path, `${id}.json`), { force: true });
}

export async function publishComponent(directory: string, component: ComponentManifest, key: CryptoKey): Promise<void> {
  if (key.type !== "private" || key.extractable || key.algorithm.name !== "Ed25519" || !key.usages.includes("sign")) {
    throw new TypeError("Expected a non-extractable Ed25519 signing key");
  }

  const json = JSON.stringify(component);
  const bytes = new TextEncoder().encode(json);
  if (bytes.length > 8192) throw new RangeError("Component exceeds 8192 bytes");
  const manifest: unknown = JSON.parse(json);
  validateComponent(manifest);
  const { id } = manifest;
  const signature = new Uint8Array(await crypto.subtle.sign("Ed25519", key, bytes));

  const path = resolve(directory);
  await mkdir(path, { recursive: true, mode: 0o700 });
  await privateDirectory(path);

  const staging = await mkdtemp(join(path, ".publish-"));
  try {
    await writeFile(join(staging, "json"), bytes, { flag: "wx", mode: 0o600 });
    await writeFile(join(staging, "sig"), signature, { flag: "wx", mode: 0o600 });
    await rename(join(staging, "json"), join(path, `${id}.json`));
    await rename(join(staging, "sig"), join(path, `${id}.sig`));
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}
