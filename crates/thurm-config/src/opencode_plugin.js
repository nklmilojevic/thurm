// thurm-opencode-plugin: 1
// Installed by `thurm hooks install --agent opencode`. Remove with `thurm hooks uninstall --agent opencode`.

import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const MAX_STDOUT = 64 * 1024;
const MAX_TRACKED = 2048;
const MAX_CHILDREN = 512;
const MAX_TOOL_TEXT = 16384;
const TRUNC_MARKER = "\n...[truncated]";
const MAX_TRANSCRIPT_FILES = 64;
const MAX_TRANSCRIPT_AGE_MS = 7 * 24 * 60 * 60 * 1000;

function addBounded(set, value, limit = MAX_TRACKED) {
  if (!value) return;
  if (set.size >= limit) {
    const first = set.values().next().value;
    if (first !== undefined) set.delete(first);
  }
  set.add(value);
}

function setBounded(map, key, value, limit = MAX_TRACKED) {
  if (!key) return;
  if (map.size >= limit && !map.has(key)) {
    const first = map.keys().next().value;
    if (first !== undefined) map.delete(first);
  }
  map.set(key, value);
}

function safeSessionId(id) {
  if (typeof id !== "string") return null;
  const s = id.trim();
  if (
    !s ||
    s === "." ||
    s === ".." ||
    s.includes("/") ||
    s.includes("\\") ||
    s.includes("..") ||
    s.includes("\0")
  ) {
    return null;
  }
  return s;
}

function stateRootDir() {
  const xdg = process.env.XDG_STATE_HOME;
  if (typeof xdg === "string" && xdg.trim()) {
    return path.resolve(xdg.trim());
  }
  return path.join(os.homedir(), ".local", "state");
}

function ensureStateDir() {
  try {
    const root = stateRootDir();
    fs.mkdirSync(root, { recursive: true, mode: 0o700 });
    const thurmDir = path.join(root, "thurm");
    const openCodeDir = path.join(thurmDir, "opencode");
    for (const dir of [thurmDir, openCodeDir]) {
      try {
        const st = fs.lstatSync(dir);
        if (st.isSymbolicLink() || !st.isDirectory()) return null;
      } catch (err) {
        if (err?.code !== "ENOENT") return null;
        fs.mkdirSync(dir, { mode: 0o700 });
        const st = fs.lstatSync(dir);
        if (st.isSymbolicLink() || !st.isDirectory()) return null;
      }
    }
    return openCodeDir;
  } catch {
    return null;
  }
}

function transcriptPathFor(sessionId) {
  const safe = safeSessionId(sessionId);
  if (!safe) return null;
  const root = stateRootDir();
  return path.join(root, "thurm", "opencode", `${safe}.jsonl`);
}

function appendRecord(sessionId, record) {
  const safe = safeSessionId(sessionId);
  if (!safe) return;
  const dir = ensureStateDir();
  if (!dir) return;
  const filePath = path.join(dir, `${safe}.jsonl`);
  let fd = -1;
  try {
    const flags =
      fs.constants.O_WRONLY |
      fs.constants.O_CREAT |
      fs.constants.O_APPEND |
      (fs.constants.O_NOFOLLOW || 0);
    fd = fs.openSync(filePath, flags, 0o600);
    const st = fs.fstatSync(fd);
    if (!st.isFile()) return;
    fs.writeSync(fd, `${JSON.stringify(record)}\n`, undefined, "utf8");
  } catch {
    // Never break OpenCode on transcript write errors.
  } finally {
    if (fd !== -1) {
      try {
        fs.closeSync(fd);
      } catch {}
    }
  }
}

function sliceBoundary(str, max) {
  let end = max;
  if (end > 0 && end < str.length) {
    const code = str.charCodeAt(end - 1);
    if (code >= 0xd800 && code <= 0xdbff) end -= 1;
  }
  return str.slice(0, end);
}

function clip(value, max = MAX_TOOL_TEXT) {
  if (value === null || value === undefined) return null;
  if (typeof value === "string") {
    return value.length > max ? `${sliceBoundary(value, max)}${TRUNC_MARKER}` : value;
  }
  if (typeof value === "number" || typeof value === "boolean") {
    return value;
  }
  try {
    const json = JSON.stringify(value);
    if (typeof json !== "string") return null;
    if (json.length <= max) return value;
    return `${sliceBoundary(json, max)}${TRUNC_MARKER}`;
  } catch {
    return "[unserializable]";
  }
}

function pruneTranscripts(activeSessionId) {
  const dir = ensureStateDir();
  if (!dir) return;
  const activeSafe = safeSessionId(activeSessionId);
  const activeName = activeSafe ? `${activeSafe}.jsonl` : null;
  let names;
  try {
    names = fs.readdirSync(dir);
  } catch {
    return;
  }
  const now = Date.now();
  const kept = [];
  for (const name of names) {
    if (!name.endsWith(".jsonl") || name === activeName) continue;
    const fullPath = path.join(dir, name);
    try {
      const st = fs.lstatSync(fullPath);
      if (st.isSymbolicLink() || !st.isFile()) continue;
      if (now - st.mtimeMs > MAX_TRANSCRIPT_AGE_MS) {
        try {
          fs.unlinkSync(fullPath);
        } catch {}
        continue;
      }
      kept.push({ fullPath, mtimeMs: st.mtimeMs });
    } catch {
      // Ignore vanished or unreadable entries.
    }
  }
  const maxOthers = activeName ? MAX_TRANSCRIPT_FILES - 1 : MAX_TRANSCRIPT_FILES;
  if (kept.length <= maxOthers) return;
  kept.sort((a, b) => b.mtimeMs - a.mtimeMs);
  for (const entry of kept.slice(maxOthers)) {
    try {
      fs.unlinkSync(entry.fullPath);
    } catch {}
  }
}

function formatError(err) {
  if (!err) return "";
  if (typeof err === "string") return err.trim();
  const msg =
    err?.data?.message ||
    err?.message ||
    (typeof err?.name === "string" ? err.name : "");
  if (typeof msg === "string" && msg.trim()) return msg.trim();
  try {
    return JSON.stringify(err);
  } catch {
    return "";
  }
}

function formatPermission(props) {
  if (!props || typeof props !== "object") return "";
  if (typeof props.title === "string" && props.title.trim()) {
    return props.title.trim();
  }
  const perm =
    typeof props.permission === "string" && props.permission.trim()
      ? props.permission.trim()
      : typeof props.type === "string" && props.type.trim()
        ? props.type.trim()
        : "";
  const pat = Array.isArray(props.patterns)
    ? props.patterns.find((p) => typeof p === "string" && p.trim())
    : undefined;
  const metaCmd =
    typeof props.metadata?.command === "string" && props.metadata.command.trim()
      ? props.metadata.command.trim()
      : typeof props.metadata?.filePath === "string" && props.metadata.filePath.trim()
        ? props.metadata.filePath.trim()
        : "";
  const detail = pat || metaCmd;
  if (perm && detail) return `${perm}: ${detail}`;
  return perm || detail;
}

export const ThurmPlugin = async (_ctx) => {
  if (!process.env.THURM_PANE_ID) return {};

  const bin = process.env.THURM_BIN_DIR
    ? path.join(process.env.THURM_BIN_DIR, "thurm")
    : "thurm";

  let sessionContext = "";
  let startPromise = null;
  let startGeneration = 0;
  let rootSessionId = null;
  let lastTitle = null;
  let working = false;
  let chain = Promise.resolve();

  const childSessions = new Set();
  const messageRoles = new Map();
  const pendingParts = new Map();
  const flushedParts = new Set();
  const emittedToolCalls = new Set();
  const emittedToolResults = new Set();
  const emittedErrors = new Set();

  function runHook(event, payload, timeoutMs = 5000) {
    return new Promise((resolve) => {
      let settled = false;
      const done = (out) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(out);
      };

      let child;
      try {
        child = spawn(bin, ["agent-hook", "opencode", event], {
          stdio: ["pipe", "pipe", "ignore"],
        });
      } catch {
        done("");
        return;
      }

      const timer = setTimeout(() => {
        try {
          child.kill();
        } catch {}
        done("");
      }, timeoutMs);
      timer.unref?.();

      const chunks = [];
      let bytes = 0;
      child.stdout?.on("data", (chunk) => {
        if (bytes >= MAX_STDOUT) return;
        const slice = chunk.subarray(0, MAX_STDOUT - bytes);
        chunks.push(slice);
        bytes += slice.length;
      });
      child.on("error", () => done(""));
      child.on("close", () => done(Buffer.concat(chunks).toString("utf8")));

      try {
        child.stdin?.on("error", () => {});
        child.stdin?.end(JSON.stringify(payload));
      } catch {}
    });
  }

  function enqueue(event, payload, timeoutMs) {
    const next = chain.then(() => runHook(event, payload, timeoutMs));
    chain = next.then(
      () => {},
      () => {},
    );
    return next;
  }

  function sessionPayload(sid, extra = {}) {
    const id = safeSessionId(sid ?? rootSessionId);
    const transcript = id ? transcriptPathFor(id) : null;
    const out = { ...extra };
    if (id) out.session_id = id;
    if (transcript) out.transcript_path = transcript;
    return out;
  }

  function rememberChild(id) {
    addBounded(childSessions, id, MAX_CHILDREN);
  }

  function isAcceptedSession(sid) {
    if (!sid || childSessions.has(sid)) return false;
    if (!rootSessionId) {
      rootSessionId = sid;
      return true;
    }
    return sid === rootSessionId;
  }

  function flushPart(partId) {
    const entry = pendingParts.get(partId);
    if (!entry) return;
    pendingParts.delete(partId);
    if (flushedParts.has(partId)) return;
    const text = typeof entry.text === "string" ? entry.text : "";
    if (!text.trim()) return;
    addBounded(flushedParts, partId);
    const role = messageRoles.get(entry.messageID)?.role || "assistant";
    appendRecord(entry.sid, {
      type: "opencode.part",
      sessionID: entry.sid,
      messageID: entry.messageID || null,
      partID: partId,
      role,
      partType: entry.partType,
      text,
      timestamp: entry.timestamp,
    });
  }

  function flushMessageParts(messageID) {
    if (!messageID) return;
    for (const [partId, entry] of [...pendingParts.entries()]) {
      if (entry.messageID === messageID) {
        flushPart(partId);
      }
    }
  }

  function flushSessionParts(sid) {
    if (!sid) return;
    for (const [partId, entry] of [...pendingParts.entries()]) {
      if (entry.sid === sid) {
        flushPart(partId);
      }
    }
  }

  async function ensureSessionStarted(sid) {
    if (sid && !rootSessionId && !childSessions.has(sid)) {
      rootSessionId = sid;
    }
    if (startPromise) return startPromise;
    const gen = ++startGeneration;
    startPromise = (async () => {
      const out = await enqueue(
        "session-start",
        sessionPayload(sid ?? rootSessionId),
      );
      const trimmed = out.trim();
      if (trimmed && gen === startGeneration) {
        sessionContext = trimmed;
      }
    })();
    return startPromise;
  }

  return {
    "experimental.chat.system.transform": async (input, output) => {
      const sid = input?.sessionID || null;
      if (
        sid &&
        (childSessions.has(sid) || (rootSessionId && sid !== rootSessionId))
      ) {
        return;
      }
      await ensureSessionStarted(sid);
      if (sessionContext && Array.isArray(output?.system)) {
        output.system.push(sessionContext);
      }
    },

    "chat.message": async (input, output) => {
      const sid = input?.sessionID || output?.message?.sessionID || rootSessionId;
      if (!isAcceptedSession(sid)) return;

      if (output?.message?.id) {
        setBounded(messageRoles, output.message.id, {
          role: "user",
          created: output.message.time?.created,
        });
      }

      let prompt = "";
      if (Array.isArray(output?.parts)) {
        prompt = output.parts
          .filter((p) => p?.type === "text" && typeof p.text === "string")
          .map((p) => p.text)
          .join("\n")
          .trim();
      }
      if (!prompt && typeof input?.prompt === "string") {
        prompt = input.prompt.trim();
      }

      working = true;
      void enqueue(
        "prompt-submit",
        sessionPayload(sid, prompt ? { prompt } : {}),
      );
    },

    event: async (input) => {
      const event = input?.event;
      if (!event || typeof event !== "object") return;
      const props =
        event.properties && typeof event.properties === "object"
          ? event.properties
          : {};

      switch (event.type) {
        case "session.created": {
          const info = props.info;
          if (!info || typeof info !== "object" || !info.id) return;
          if (info.parentID) {
            rememberChild(info.id);
            return;
          }
          if (rootSessionId && rootSessionId !== info.id) {
            flushSessionParts(rootSessionId);
            startGeneration += 1;
            startPromise = null;
            sessionContext = "";
            lastTitle = null;
            working = false;
          }
          rootSessionId = info.id;
          pruneTranscripts(info.id);
          await ensureSessionStarted(info.id);
          break;
        }

        case "session.updated": {
          const info = props.info;
          if (!info || typeof info !== "object" || !info.id) return;
          if (info.parentID) {
            rememberChild(info.id);
            return;
          }
          if (!isAcceptedSession(info.id)) return;
          if (
            typeof info.title === "string" &&
            info.title.trim() &&
            info.title !== lastTitle
          ) {
            lastTitle = info.title;
            appendRecord(info.id, {
              type: "ai-title",
              aiTitle: info.title,
            });
            void enqueue(
              "session-title",
              sessionPayload(info.id, { message: info.title }),
            );
          }
          break;
        }

        case "session.status": {
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          const statusType = props.status?.type;
          if (statusType === "busy") {
            if (!working) {
              working = true;
              void enqueue("prompt-submit", sessionPayload(sid));
            }
          } else if (statusType === "idle") {
            flushSessionParts(sid);
            if (working) {
              working = false;
              void enqueue("stop", sessionPayload(sid));
            }
          }
          break;
        }

        case "session.idle": {
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          flushSessionParts(sid);
          if (working) {
            working = false;
            void enqueue("stop", sessionPayload(sid));
          }
          break;
        }

        case "session.error": {
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          flushSessionParts(sid);
          const errText = formatError(props.error);
          if (errText) {
            appendRecord(sid, {
              type: "opencode.notice",
              sessionID: sid,
              text: errText,
              isError: true,
              timestamp: Date.now(),
            });
          }
          working = false;
          void enqueue(
            "notification",
            sessionPayload(sid, errText ? { message: errText } : {}),
          );
          break;
        }

        case "permission.asked":
        case "permission.updated": {
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          const message = formatPermission(props);
          void enqueue(
            "permission-prompt",
            sessionPayload(sid, message ? { message } : {}),
          );
          break;
        }

        case "permission.replied": {
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          void enqueue(
            working ? "tool-complete" : "idle",
            sessionPayload(sid),
          );
          break;
        }

        case "message.updated": {
          const info = props.info;
          if (!info || typeof info !== "object" || !info.id) return;
          const sid = info.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          setBounded(messageRoles, info.id, {
            role: typeof info.role === "string" ? info.role : "assistant",
            created: info.time?.created,
          });
          if (info.role === "user" || info.time?.completed || info.error) {
            flushMessageParts(info.id);
          }
          if (info.error && !emittedErrors.has(info.id)) {
            addBounded(emittedErrors, info.id);
            const errText = formatError(info.error);
            if (errText) {
              appendRecord(sid, {
                type: "opencode.notice",
                sessionID: sid,
                messageID: info.id,
                text: errText,
                isError: true,
                timestamp: Date.now(),
              });
            }
          }
          break;
        }

        case "message.part.delta": {
          const partId = props.partID;
          if (
            !partId ||
            props.field !== "text" ||
            typeof props.delta !== "string"
          ) {
            return;
          }
          const sid = props.sessionID || rootSessionId;
          if (!isAcceptedSession(sid) || flushedParts.has(partId)) return;
          const messageID = props.messageID || "";
          if (messageID) {
            for (const [pid, entry] of [...pendingParts.entries()]) {
              if (entry.messageID === messageID && pid !== partId) {
                flushPart(pid);
              }
            }
          }
          const prev = pendingParts.get(partId);
          setBounded(pendingParts, partId, {
            id: partId,
            sid,
            messageID: prev?.messageID || messageID,
            partType: prev?.partType || "text",
            text: (prev?.text || "") + props.delta,
            timestamp: Date.now(),
          });
          break;
        }

        case "message.part.updated": {
          const part = props.part;
          if (!part || typeof part !== "object" || !part.id) return;
          const sid = part.sessionID || rootSessionId;
          if (!isAcceptedSession(sid)) return;
          if (part.type === "tool") {
            const callKey = part.callID || part.id;
            const status = part.state?.status;
            if (
              (status === "running" ||
                status === "completed" ||
                status === "error") &&
              !emittedToolCalls.has(callKey)
            ) {
              if (part.messageID) flushMessageParts(part.messageID);
              addBounded(emittedToolCalls, callKey);
              appendRecord(sid, {
                type: "opencode.tool_call",
                sessionID: sid,
                messageID: part.messageID ?? null,
                partID: part.id,
                callID: callKey,
                tool: part.tool ?? "tool",
                input: clip(part.state?.input),
                timestamp: part.state?.time?.start ?? Date.now(),
              });
            }
            if (
              (status === "completed" || status === "error") &&
              !emittedToolResults.has(callKey)
            ) {
              addBounded(emittedToolResults, callKey);
              appendRecord(sid, {
                type: "opencode.tool_result",
                sessionID: sid,
                messageID: part.messageID ?? null,
                partID: part.id,
                callID: callKey,
                tool: part.tool ?? "tool",
                status,
                title: part.state?.title ?? null,
                output: clip(part.state?.output),
                error: clip(part.state?.error),
                isError: status === "error",
                timestamp: part.state?.time?.end ?? Date.now(),
              });
            }
          } else if (
            (part.type === "text" || part.type === "reasoning") &&
            !flushedParts.has(part.id)
          ) {
            if (part.messageID) {
              for (const [pid, entry] of [...pendingParts.entries()]) {
                if (entry.messageID === part.messageID && pid !== part.id) {
                  flushPart(pid);
                }
              }
            }
            const prev = pendingParts.get(part.id);
            const text =
              typeof part.text === "string" &&
              (part.text.length > 0 ||
                (typeof props.delta !== "string" && !prev?.text))
                ? part.text
                : typeof props.delta === "string"
                  ? (prev?.text || "") + props.delta
                  : prev?.text || "";
            setBounded(pendingParts, part.id, {
              id: part.id,
              sid,
              messageID: part.messageID || "",
              partType: part.type,
              text,
              timestamp: part.time?.end ?? part.time?.start ?? Date.now(),
            });
            const role = part.messageID
              ? messageRoles.get(part.messageID)?.role
              : undefined;
            if (part.time?.end || role === "user") {
              flushPart(part.id);
            }
          }
          break;
        }
      }
    },
  };
};

export default ThurmPlugin;
