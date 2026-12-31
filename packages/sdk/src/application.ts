import {
  closeSync, constants, fstatSync, mkdirSync, openSync, readSync, renameSync, unlinkSync, writeFileSync,
} from "node:fs";
import { normalize } from "node:path";

export type JsonValue = null | boolean | number | string | readonly JsonValue[] | { readonly [key: string]: JsonValue };

export interface RecoveryData {
  readonly document?: string;
  readonly state?: JsonValue;
}

const limit = 64 * 1024;

function identifier(value: string) {
  if (typeof value !== "string" || !/^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}$/.test(value)) {
    throw new TypeError("Invalid application or window identifier");
  }
}

function json(value: unknown): value is JsonValue {
  if (value === null || typeof value === "boolean" || typeof value === "string") return true;
  if (typeof value !== "object") return Number.isFinite(value);
  if (Array.isArray(value)) return value.every(json);
  return (Object.getPrototypeOf(value) === Object.prototype || Object.getPrototypeOf(value) === null) &&
    Object.values(value).every(json);
}

function data(value: unknown): asserts value is RecoveryData {
  if (!value || typeof value !== "object" || Array.isArray(value) || "toJSON" in value ||
      Object.keys(value).some(key => key !== "document" && key !== "state") ||
      ("state" in value && !json(value.state))) throw new TypeError("Invalid recovery data");
  if (!("document" in value)) return;
  const path = value.document;
  if (typeof path !== "string" || /[\p{Cc}\p{Cs}]/u.test(path)) throw new TypeError("Invalid document");
  if (path.startsWith("/")) return;
  if (!/^https?:\/\//i.test(path)) throw new TypeError("Expected an absolute path or HTTP(S) URL");
  const url = new URL(path);
  if (url.username || url.password) throw new TypeError("Unexpected URL credentials");
}

function directory(appId: string, create: boolean) {
  const { XDG_STATE_HOME, HOME } = process.env;
  const root = XDG_STATE_HOME?.startsWith("/") ? XDG_STATE_HOME : HOME?.startsWith("/") ? `${HOME}/.local/state` : null;
  if (!root) throw new Error("Missing state directory");
  const flags = constants.O_DIRECTORY | constants.O_NOFOLLOW | constants.O_RDONLY;
  let fd = openSync("/", flags);
  try {
    // Pin each parent while opening its child, even if a directory is renamed.
    for (const name of [...normalize(root).split("/").filter(Boolean), `winnerboard-${appId}`]) {
      const path = `/proc/self/fd/${fd}/${name}`;
      if (create) {
        try {
          mkdirSync(path, 0o700);
        } catch (error) {
          if (!(error instanceof Error && "code" in error && error.code === "EEXIST")) throw error;
        }
      }
      const child = openSync(path, flags);
      closeSync(fd);
      fd = child;
    }
    const stat = fstatSync(fd);
    if (stat.uid !== process.getuid?.() || (stat.mode & 0o777) !== 0o700) throw new Error("Unsafe application directory");
    return fd;
  } catch (error) {
    closeSync(fd);
    if (!create && error instanceof Error && "code" in error && error.code === "ENOENT") return null;
    throw error;
  }
}

function read(path: string, appId: string, windowName: string): RecoveryData | null {
  let fd;
  try {
    fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT") return null;
    throw error;
  }
  try {
    const stat = fstatSync(fd);
    if (!stat.isFile() || stat.size > limit || stat.uid !== process.getuid?.() ||
        (stat.mode & 0o777) !== 0o600 || stat.nlink !== 1) throw new Error("Unsafe recovery file");
    const bytes = Buffer.alloc(stat.size + 1);
    if (readSync(fd, bytes) !== stat.size) throw new Error("Incomplete recovery file");
    const record: unknown = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes.subarray(0, stat.size)));
    if (!record || typeof record !== "object" || Object.keys(record).length !== 4 ||
        !("version" in record) || record.version !== 1 || !("appId" in record) || record.appId !== appId ||
        !("windowName" in record) || record.windowName !== windowName || !("data" in record)) {
      throw new Error("Invalid or unsupported recovery record");
    }
    data(record.data);
    return record.data;
  } finally {
    closeSync(fd);
  }
}

export function applicationRecovery(appId: string) {
  identifier(appId);

  function access(windowName: string, operation: "restore" | "clear" | Buffer) {
    identifier(windowName);
    const fd = directory(appId, Buffer.isBuffer(operation));
    if (fd === null) return null;
    try {
      const path = `/proc/self/fd/${fd}/${windowName}.json`;
      const current = read(path, appId, windowName);
      if (operation === "restore") return current;
      if (operation === "clear") {
        if (current) unlinkSync(path);
      } else {
        const temp = `${path}.${crypto.randomUUID()}`;
        const file = openSync(temp, "wx", 0o600);
        try {
          try {
            writeFileSync(file, operation);
          } finally {
            closeSync(file);
          }
          renameSync(temp, path);
        } catch (error) {
          unlinkSync(temp);
          throw error;
        }
      }
      return null;
    } finally {
      closeSync(fd);
    }
  }

  return {
    save(windowName: string, value: RecoveryData) {
      data(value);
      const bytes = Buffer.from(JSON.stringify({ version: 1, appId, windowName, data: value }));
      if (bytes.length > limit) throw new RangeError("Recovery record too large");
      access(windowName, bytes);
    },
    restore(windowName: string) {
      return access(windowName, "restore");
    },
    clear(windowName: string) {
      access(windowName, "clear");
    },
  };
}
