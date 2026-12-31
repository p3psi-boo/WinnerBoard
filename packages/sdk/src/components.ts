import { lstat, mkdir, mkdtemp, realpath, rename, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";

import { COMPONENT_SDK_VERSION, type ComponentManifest } from "./protocol";
export type { Component, ComponentEntry, ComponentManifest } from "./protocol";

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

function widgetText(value: unknown): boolean {
  return typeof value === "string" && Buffer.byteLength(value) <= 128 &&
    /\P{White_Space}/u.test(value) && !/[\p{Cc}\p{Cs}]/u.test(value);
}

export function validateComponent(value: unknown): asserts value is ComponentManifest {
  if (!fields(value, "id", "version", "minSdk", "maxSdk", "minWidth", "maxWidth", "inputs", "permissions", "entry")) {
    throw new TypeError("Invalid component fields");
  }
  const { id, version, minSdk, maxSdk, minWidth, maxWidth, inputs, permissions, entry } = value;
  if (typeof id !== "string" || !/^[a-z0-9][a-z0-9._-]{0,63}$/.test(id) || id === "trusted") {
    throw new TypeError("Invalid or reserved component id");
  }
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
  if (!Array.isArray(permissions) || permissions.length > 1 ||
      (permissions.length === 1 && permissions[0] !== "compute")) {
    throw new TypeError("Invalid component permissions");
  }
  if (fields(entry, "mount", "location", "title", "value", "program") && entry.mount === "widget") {
    if (!oneOf(entry.location, "home", "hub", "shelf", "notifications") ||
        !widgetText(entry.title) || !widgetText(entry.value)) {
      throw new TypeError("Invalid widget location or text");
    }
    if (permissions.length === 1) {
      if (typeof entry.program !== "string" || !/\P{White_Space}/u.test(entry.program) || /\p{Cs}/u.test(entry.program)) {
        throw new TypeError("Expected a non-empty compute widget program");
      }
      if (Buffer.byteLength(entry.program) > 4096) throw new RangeError("Widget program exceeds 4096 bytes");
    } else if ("program" in entry) {
      throw new TypeError("Widget program requires compute permission");
    }
    return;
  }
  if (permissions.length) throw new TypeError("Compute permission requires a widget");
  if (fields(entry, "mount", "columns", "gap") && entry.mount === "layout" &&
      integer(entry.columns, 1, 6) && integer(entry.gap, 0, 24)) return;
  if (fields(entry, "mount", "accent", "dark", "largeText", "reduceMotion", "highContrast", "fontFamily",
      "symbolicIcons", "cornerRadius", "touchSize", "springPercent", "motionCurve") && entry.mount === "theme" &&
      oneOf(entry.accent, "teal", "indigo", "amber") &&
      typeof entry.dark === "boolean" && typeof entry.largeText === "boolean" &&
      typeof entry.reduceMotion === "boolean" && typeof entry.highContrast === "boolean" &&
      (entry.fontFamily === undefined || oneOf(entry.fontFamily, "sans", "serif", "monospace")) &&
      (entry.symbolicIcons === undefined || typeof entry.symbolicIcons === "boolean") &&
      (entry.cornerRadius === undefined || integer(entry.cornerRadius, 0, 24)) &&
      (entry.touchSize === undefined || integer(entry.touchSize, 44, 48)) &&
      (entry.springPercent === undefined || integer(entry.springPercent, 75, 125)) &&
      (entry.motionCurve === undefined || entry.motionCurve === "smooth" || entry.motionCurve === "spring")) return;
  throw new TypeError("Invalid component entry");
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
  const meta = await lstat(path);
  if (!meta.isDirectory() || meta.uid !== process.geteuid?.() || (meta.mode & 0o077) !== 0 ||
      await realpath(path) !== path) {
    throw new Error("Expected a private, user-owned component directory without symlinks");
  }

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
