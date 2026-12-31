import { createConnection } from "node:net";
import {
  AGENT_PERMISSIONS, PROTOCOL_VERSION, type AgentAction, type AgentPermission, type AgentSnapshot, type Command,
} from "./protocol";

export type { AgentAction, AgentPermission, AgentSnapshot, Scope } from "./protocol";

function id(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xffffffff;
}

function fields(value: unknown, ...keys: string[]): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value) &&
    Object.keys(value).every(key => keys.includes(key));
}

function commandId(value: unknown): value is string {
  return typeof value === "string" && /^[A-Za-z0-9._-]{1,64}$/.test(value);
}

function validText(value: unknown, limit: number): value is string {
  return typeof value === "string" && Buffer.byteLength(value) <= limit &&
    /\P{White_Space}/u.test(value) && !/[\p{Cc}\p{Cs}]/u.test(value);
}

function requiredPermission(action: unknown): AgentPermission | false {
  if (!fields(action, "activateWorkspace", "focusWindow", "createDisplay", "agentTask", "agentCommands", "agentPrompt") ||
      Object.keys(action).length !== 1) return false;
  const { activateWorkspace, focusWindow, createDisplay, agentTask, agentCommands, agentPrompt } = action;
  if (Array.isArray(agentCommands)) {
    if (agentCommands.length > 12) return false;
    const ids = new Set<string>();
    for (const entry of agentCommands) {
      if (!Array.isArray(entry) || entry.length !== 2) return false;
      const [key, title] = entry;
      if (!commandId(key) || ids.has(key) || !validText(title, 96)) return false;
      ids.add(key);
    }
    return "commands";
  }
  if (id(activateWorkspace)) return "desks";
  if (id(focusWindow)) return "windows";
  if (fields(createDisplay, "workspace", "size")) {
    const { workspace, size } = createDisplay;
    return id(workspace) && Array.isArray(size) && size.length === 2 &&
      id(size[0]) && size[0] >= 320 && size[0] <= 4096 &&
      id(size[1]) && size[1] >= 240 && size[1] <= 4096 && "display";
  }
  if (fields(agentPrompt, "id", "prompt")) {
    return id(agentPrompt.id) && agentPrompt.id > 0 && validText(agentPrompt.prompt, 192) && "tasks";
  }
  if (!fields(agentTask, "name", "status", "progress")) return false;
  const { name, status, progress } = agentTask;
  return validText(name, 64) && validText(status, 128) &&
    (progress === null || (id(progress) && progress <= 100)) && "tasks";
}

function validPermissions(value: unknown): value is AgentPermission[] {
  return Array.isArray(value) && value.length > 0 && value.length <= AGENT_PERMISSIONS.length &&
    value.every(grant => AGENT_PERMISSIONS.includes(grant)) && new Set(value).size === value.length;
}

function validFrame(frame: unknown, previous: AgentSnapshot | null): frame is AgentSnapshot & {
  invoke?: string;
  selection?: string;
  decision?: { id: number; approved: boolean };
} {
  if (!fields(frame, "version", "sequence", "scope", "permissions", "status", "desks", "windows", "invoke", "decision", "selection")) return false;
  const { version, sequence, scope, permissions, status, desks, windows, invoke, decision, selection } = frame;
  let allowed: readonly AgentPermission[];
  if (previous) {
    if (permissions !== undefined) return false;
    allowed = previous.permissions;
    frame.permissions = allowed;
  } else {
    if (!validPermissions(permissions)) return false;
    allowed = permissions;
  }
  for (const key of ["status", "desks", "windows"] as const) {
    if (previous && frame[key] === undefined) continue;
    if (allowed.includes(key) !== (frame[key] !== undefined)) return false;
  }
  const events = Number(invoke !== undefined) + Number(decision !== undefined) + Number(selection !== undefined);
  if (events) {
    if (events !== 1 || !previous || status !== undefined || desks !== undefined || windows !== undefined) return false;
    if (invoke !== undefined) {
      if (!allowed.includes("commands") || !commandId(invoke)) return false;
    } else if (selection !== undefined) {
      if (!allowed.includes("selection") || typeof selection !== "string" || !selection.trim() ||
          Buffer.byteLength(selection) > 4096 || /[\p{Cc}\p{Cs}\u202a-\u202e\u2066-\u2069]/u.test(selection.replaceAll("\n", ""))) return false;
    } else if (!allowed.includes("tasks") || !fields(decision, "id", "approved") ||
        !id(decision.id) || decision.id === 0 || typeof decision.approved !== "boolean") return false;
  }
  return version === PROTOCOL_VERSION && sequence === (previous?.sequence ?? 0) + 1 && Number.isSafeInteger(sequence) &&
    fields(scope, "session", "display", "seat") && id(scope.session) && id(scope.display) && id(scope.seat) &&
    (!previous || (scope.session === previous.scope.session && scope.display === previous.scope.display &&
      scope.seat === previous.scope.seat)) &&
    (status === undefined || (fields(status, "battery", "charging", "connection") &&
      (status.battery === null || (id(status.battery) && status.battery <= 100)) &&
      typeof status.charging === "boolean" && (status.connection === null || typeof status.connection === "string"))) &&
    (desks === undefined || (Array.isArray(desks) && desks.every(desk =>
      fields(desk, "id", "name", "active") && id(desk.id) && typeof desk.name === "string" && typeof desk.active === "boolean"))) &&
    (windows === undefined || (Array.isArray(windows) && windows.every(window =>
      fields(window, "id", "title") && id(window.id) && typeof window.title === "string")));
}

export function connectAgent(socketName: string) {
  const runtime = process.env.XDG_RUNTIME_DIR;
  if (!runtime?.startsWith("/") || typeof socketName !== "string" ||
      socketName === "." || socketName === ".." || !/^[A-Za-z0-9_.-]+$/.test(socketName)) {
    throw new TypeError("Expected an absolute XDG_RUNTIME_DIR and a socket filename");
  }
  const path = `${runtime}/${socketName}`;
  if (Buffer.byteLength(path) >= 108) throw new RangeError("Unix socket path too long");
  const socket = createConnection({ path });
  const listeners = new Set<(snapshot: AgentSnapshot | null) => void>();
  const taskNames = new Set<string>();
  const commandListeners = new Set<(id: string) => void>();
  const decisionListeners = new Set<(id: number, approved: boolean) => void>();
  const selectionListeners = new Set<(text: string) => void>();
  let lastPrompt = 0;
  let pending = false;
  const line = Buffer.alloc(65536);
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let length = 0;
  let current: AgentSnapshot | null = null;
  let closed = false;

  function close() {
    if (closed) return;
    closed = true;
    current = null;
    length = 0;
    line.fill(0);
    socket.destroy();
    taskNames.clear();
    commandListeners.clear();
    decisionListeners.clear();
    selectionListeners.clear();
    pending = false;
    for (const listener of listeners) listener(null);
    listeners.clear();
  }

  socket.on("error", close).on("end", close).on("close", close);
  socket.on("data", (chunk: Buffer) => {
    let start = 0;
    while (!closed && start < chunk.length) {
      const newline = chunk.indexOf(10, start);
      const end = newline < 0 ? chunk.length : newline;
      if (length + end - start >= line.length) return close();
      length += chunk.copy(line, length, start, end);
      if (newline < 0) return;
      let frame: unknown;
      try {
        frame = JSON.parse(decoder.decode(line.subarray(0, length)));
      } catch {
        return close();
      }
      if (!validFrame(frame, current)) return close();
      if (frame.selection !== undefined) line.fill(0, 0, length);
      length = 0;
      start = newline + 1;
      const { invoke, decision, selection, ...snapshot } = frame;
      current = { ...current, ...snapshot };
      if (selection !== undefined) {
        for (const listener of [...selectionListeners]) {
          if (selectionListeners.has(listener)) listener(selection);
        }
        continue;
      }
      if (decision !== undefined) {
        if (!pending || decision.id !== lastPrompt) return close();
        pending = false;
        for (const listener of [...decisionListeners]) {
          if (decisionListeners.has(listener)) listener(decision.id, decision.approved);
        }
        continue;
      }
      if (invoke !== undefined) {
        for (const listener of [...commandListeners]) {
          if (commandListeners.has(listener)) listener(invoke);
        }
        continue;
      }
      for (const listener of [...listeners]) {
        if (listeners.has(listener)) listener(structuredClone(current));
      }
    }
  });

  return {
    onSelection(listener: (text: string) => void) {
      if (!closed) selectionListeners.add(listener);
      return () => selectionListeners.delete(listener);
    },
    onDecision(listener: (id: number, approved: boolean) => void) {
      if (!closed) decisionListeners.add(listener);
      return () => decisionListeners.delete(listener);
    },
    onCommand(listener: (id: string) => void) {
      if (!closed) commandListeners.add(listener);
      return () => commandListeners.delete(listener);
    },
    subscribe(listener: (snapshot: AgentSnapshot | null) => void) {
      if (!closed) listeners.add(listener);
      listener(structuredClone(current));
      return () => listeners.delete(listener);
    },
    send(action: AgentAction) {
      if (!current || !socket.writable || socket.writableNeedDrain) return false;
      const command = JSON.stringify({ version: PROTOCOL_VERSION, scope: current.scope, action } satisfies Command<AgentAction>);
      const payload = JSON.parse(command).action;
      const permission = requiredPermission(payload);
      if (!permission) throw new TypeError("Invalid agent action");
      if (!current.permissions.includes(permission) || socket.writableLength + Buffer.byteLength(command) + 1 > 65536) return false;
      if (payload.agentPrompt) {
        if (pending || payload.agentPrompt.id <= lastPrompt) return false;
        lastPrompt = payload.agentPrompt.id;
        pending = true;
      } else if (permission === "tasks") {
        const name = payload.agentTask.name;
        if (taskNames.size >= 16 && !taskNames.has(name)) return false;
        taskNames.add(name);
      }
      socket.write(command + "\n");
      return true;
    },
    close,
  };
}
