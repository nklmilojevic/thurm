// Direct browser-to-daemon Iroh QUIC transport (lazy-loaded WASM), URL fragment parser,
// browser Ed25519 identity storage, browser-wide tab lock, and pure-DOM authorization banner.
// Uses strictly document.createElement + textContent (zero innerHTML/outerHTML/insertAdjacentHTML).
import type { ConnDeps, TransportSocket } from "./conn";

export const IROH_ENDPOINT_ID_RE = /^[0-9a-f]{64}$/;
export const IROH_ZERO_ENDPOINT_ID_RE = /^0{64}$/;
export const IROH_SEED_STORAGE_KEY = "thurm.iroh.seed.v1";

const READY_CONNECTING = 0;
const READY_OPEN = 1;
const READY_CLOSED = 3;

export type IrohCloseKind =
  | "unauthorized"
  | "revoked"
  | "too_many_connections"
  | "tab_conflict"
  | "invalid"
  | "closed";

export type IrohTarget = {
  endpointId: string;
  relayUrl: string | null;
};

export type IrohHashParseResult =
  | { kind: "none" }
  | { kind: "valid"; target: IrohTarget }
  | { kind: "invalid"; error: string };

export interface IrohWebClientHandle {
  local_endpoint_id(): string;
  send(data: Uint8Array): void;
  close(): void;
  free(): void;
}

export interface IrohRuntime {
  derive_endpoint_id(seed: Uint8Array): string;
  IrohWebClient: {
    connect(
      seed: Uint8Array,
      remoteEndpointId: string,
      relayUrl: string | undefined,
      onMessage: (bytes: Uint8Array) => void,
      onClose: (kind: string, detail: string) => void,
    ): Promise<IrohWebClientHandle>;
  };
}

export type IrohBannerState =
  | { kind: "hidden" }
  | { kind: "invalid"; error: string }
  | {
      kind: "connecting" | "auth-required" | "tab-conflict" | "error";
      targetEndpointId: string;
      localEndpointId: string | null;
      detail: string;
    };

/**
 * Acquires an exclusive browser-wide lock for `lockName` without waiting. Returns a release
 * callback if acquired, or `null` if another tab already holds the identity.
 */
export type IdentityLockAcquirer = (lockName: string) => Promise<(() => void) | null>;

export const defaultAcquireIdentityLock: IdentityLockAcquirer = (lockName) => {
  const locks = (globalThis as { navigator?: { locks?: LockManager } }).navigator?.locks;
  if (!locks?.request) {
    // Environment without Web Locks API (e.g. non-secure context or older browser): proceed.
    return Promise.resolve(() => {});
  }
  return new Promise<(() => void) | null>((resolve) => {
    void locks
      .request(lockName, { ifAvailable: true }, (lock) => {
        if (!lock) {
          resolve(null);
          return;
        }
        return new Promise<void>((releaseLock) => {
          resolve(releaseLock);
        });
      })
      .catch(() => {
        // If Web Locks throws (e.g. opaque origin), allow connection rather than crashing.
        resolve(() => {});
      });
  });
};

/**
 * Validates an optional `https://` relay URL matching `thurm_config::validate_iroh_relay_url`:
 * HTTPS only, non-empty host, no embedded credentials, no query or fragment delimiters (including
 * bare trailing `?` or `#`), and no control/whitespace characters.
 */
export function validateIrohRelayUrl(raw: string): { ok: true; url: string } | { ok: false; error: string } {
  if (/[\u0000-\u001f\u007f]/.test(raw)) {
    return { ok: false, error: "relay URL must not contain control characters" };
  }
  const trimmed = raw.trim();
  if (!trimmed) {
    return { ok: false, error: "relay URL must not be empty" };
  }
  if (/\s/.test(trimmed)) {
    return { ok: false, error: "relay URL must not contain whitespace" };
  }
  if (trimmed.includes("?") || trimmed.includes("#")) {
    return { ok: false, error: "relay URL must not contain a query string or fragment" };
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return { ok: false, error: "relay URL is not a valid URL" };
  }
  if (parsed.protocol !== "https:") {
    return { ok: false, error: "relay URL must use https://" };
  }
  if (!parsed.hostname) {
    return { ok: false, error: "relay URL must include a hostname" };
  }
  if (parsed.username || parsed.password) {
    return { ok: false, error: "relay URL must not contain credentials" };
  }
  if (parsed.search || parsed.hash) {
    return { ok: false, error: "relay URL must not contain a query string or fragment" };
  }
  return { ok: true, url: trimmed };
}

/**
 * Parses `#iroh=<64-lowercase-hex>[&relay=<https://...>]` strictly from the URL fragment so
 * endpoint IDs and custom relay URLs are never sent in HTTP requests to static hosts.
 *
 * Ignores `relay` (even malformed percent-encoding) unless `iroh` is explicitly present.
 */
export function parseIrohHash(hash: string): IrohHashParseResult {
  const raw = hash.startsWith("#") ? hash.slice(1) : hash;
  if (!raw) return { kind: "none" };

  let irohEncoded: string | null = null;
  let relayEncoded: string | null = null;
  for (const part of raw.split("&")) {
    if (!part) continue;
    const eq = part.indexOf("=");
    if (eq === -1) continue;
    const key = part.slice(0, eq);
    const val = part.slice(eq + 1);
    if (key === "iroh") irohEncoded = val;
    else if (key === "relay") relayEncoded = val;
  }

  // Only inspect or decode `relay` when `#iroh=` was actually requested.
  if (irohEncoded === null) {
    return { kind: "none" };
  }

  let irohParam: string;
  try {
    irohParam = decodeURIComponent(irohEncoded);
  } catch {
    return { kind: "invalid", error: "Invalid percent-encoding in #iroh parameter." };
  }

  const endpointId = irohParam.trim();
  if (!IROH_ENDPOINT_ID_RE.test(endpointId) || IROH_ZERO_ENDPOINT_ID_RE.test(endpointId)) {
    return {
      kind: "invalid",
      error: "Invalid #iroh endpoint ID (expected 64 non-zero lowercase hexadecimal characters).",
    };
  }

  let relayUrl: string | null = null;
  if (relayEncoded !== null) {
    let decodedRelay: string;
    try {
      decodedRelay = decodeURIComponent(relayEncoded);
    } catch {
      return { kind: "invalid", error: "Invalid percent-encoding in #relay parameter." };
    }
    const checked = validateIrohRelayUrl(decodedRelay);
    if (!checked.ok) {
      return { kind: "invalid", error: `Invalid #relay parameter: ${checked.error}.` };
    }
    relayUrl = checked.url;
  }
  return { kind: "valid", target: { endpointId, relayUrl } };
}

/** Returns true when switching from `prev` to `next` changes Iroh mode, target, or validity. */
export function irohBootstrapChanged(prev: IrohHashParseResult, next: IrohHashParseResult): boolean {
  if (prev.kind !== next.kind) return true;
  if (prev.kind === "valid" && next.kind === "valid") {
    return prev.target.endpointId !== next.target.endpointId || prev.target.relayUrl !== next.target.relayUrl;
  }
  if (prev.kind === "invalid" && next.kind === "invalid") {
    return prev.error !== next.error;
  }
  return false;
}

function bytesToHex(bytes: Uint8Array): string {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

function hexToSeed(hex: string): Uint8Array | null {
  if (!IROH_ENDPOINT_ID_RE.test(hex)) return null;
  const out = new Uint8Array(32);
  let nonZero = false;
  for (let i = 0; i < 32; i++) {
    const byte = Number.parseInt(hex.slice(i * 2, i * 2 + 2), 16);
    out[i] = byte;
    if (byte !== 0) nonZero = true;
  }
  return nonZero ? out : null;
}

function defaultBrowserStorage(): Pick<Storage, "getItem" | "setItem"> | null {
  try {
    return typeof globalThis.localStorage !== "undefined" ? globalThis.localStorage : null;
  } catch {
    return null;
  }
}

/**
 * Loads the browser's persistent 32-byte Ed25519 Iroh seed from `storage`, generating and storing
 * a fresh random non-zero seed on first Iroh use. Never touches storage unless called, and safely
 * falls back to an in-memory seed when `localStorage` itself throws `SecurityError`.
 */
export function loadOrCreateBrowserSeed(
  storage?: Pick<Storage, "getItem" | "setItem"> | null,
  fillRandom: (buf: Uint8Array) => Uint8Array = (buf) => crypto.getRandomValues(buf),
): Uint8Array {
  const resolvedStorage = storage === undefined ? defaultBrowserStorage() : storage;
  try {
    const existing = resolvedStorage?.getItem(IROH_SEED_STORAGE_KEY);
    if (existing) {
      const decoded = hexToSeed(existing.trim());
      if (decoded) return decoded;
    }
  } catch {
    // Storage disabled or restricted; fall back to an ephemeral per-tab seed.
  }

  const seed = new Uint8Array(32);
  for (let attempt = 0; attempt < 8; attempt++) {
    fillRandom(seed);
    if (seed.some((b) => b !== 0)) break;
  }
  if (!seed.some((b) => b !== 0)) {
    throw new Error("crypto.getRandomValues produced an all-zero seed");
  }
  try {
    resolvedStorage?.setItem(IROH_SEED_STORAGE_KEY, bytesToHex(seed));
  } catch {
    // Storage quota or private browsing; keep in memory for this session.
  }
  return seed;
}

function posixSingleQuote(value: string): string {
  return `'${value.replace(/'/g, "'\\''")}'`;
}

/** Derives a distinct, valid device label per browser EndpointId so revoking one never revokes another. */
export function defaultBrowserLabel(endpointId: string): string {
  const cleanId = endpointId.trim().toLowerCase();
  const suffix = IROH_ENDPOINT_ID_RE.test(cleanId) ? cleanId.slice(0, 8) : "web";
  return `browser-${suffix}`;
}

/**
 * Formats a shell-safe `thurm iroh authorize` command for the daemon host with `--` and POSIX
 * single-quoting around the device label.
 */
export function formatAuthorizeCommand(endpointId: string, label?: string): string {
  const cleanId = endpointId.trim();
  const cleanLabel = (label ?? defaultBrowserLabel(cleanId)).replace(/[\u0000-\u001f\u007f]/g, "").trim() ||
    defaultBrowserLabel(cleanId);
  return `thurm iroh authorize -- ${posixSingleQuote(cleanLabel)} ${cleanId}`;
}

export function classifyIrohCloseKind(kind: string): { code: number; authRequired: boolean; tabConflict: boolean } {
  if (kind === "unauthorized" || kind === "revoked") {
    return { code: 4403, authRequired: true, tabConflict: false };
  }
  if (kind === "tab_conflict") {
    return { code: 4409, authRequired: false, tabConflict: true };
  }
  return { code: 1006, authRequired: false, tabConflict: false };
}

function extractStructuredError(err: unknown): { kind: string; message: string } {
  if (err && typeof err === "object") {
    const rec = err as { kind?: unknown; message?: unknown };
    if (typeof rec.kind === "string" && typeof rec.message === "string") {
      return { kind: rec.kind, message: rec.message };
    }
  }
  return {
    kind: "closed",
    message: err instanceof Error ? err.message : String(err),
  };
}

export type IrohSocketOptions = {
  target: IrohTarget;
  seed: Uint8Array;
  loadRuntime: () => Promise<IrohRuntime>;
  acquireIdentityLock?: IdentityLockAcquirer;
  onLocalEndpointId?: (endpointId: string) => void;
  onAuthRequired?: (reason: string) => void;
  onTabConflict?: (reason: string) => void;
};

/**
 * Adapts the lazy-loaded `thurm-web-iroh` WASM QUIC bidirectional stream to `Conn`'s
 * `TransportSocket` interface so the entire terminal protocol runs identically to WebSockets.
 */
export class IrohTransportSocket implements TransportSocket {
  readyState = READY_CONNECTING;
  binaryType = "arraybuffer";
  onopen: ((ev: Event) => unknown) | null = null;
  onmessage: ((ev: MessageEvent) => unknown) | null = null;
  onclose: ((ev: CloseEvent) => unknown) | null = null;

  private client: IrohWebClientHandle | null = null;
  private releaseLock: (() => void) | null = null;
  private closed = false;

  constructor(private readonly opts: IrohSocketOptions) {
    void this.start();
  }

  private async start() {
    try {
      const runtime = await this.opts.loadRuntime();
      if (this.closed) return;

      const localId = runtime.derive_endpoint_id(this.opts.seed);
      this.opts.onLocalEndpointId?.(localId);

      // Coordinate browser-wide ownership of this persisted EndpointId so a second tab cannot
      // silently evict the first tab's active relay registration.
      const acquireLock = this.opts.acquireIdentityLock ?? defaultAcquireIdentityLock;
      const release = await acquireLock(`thurm-iroh-identity-${localId}`);
      if (this.closed) {
        release?.();
        return;
      }
      if (!release) {
        const msg = "Another tab is already using this browser's Iroh identity. Close the other tab and click Retry.";
        this.opts.onTabConflict?.(msg);
        this.finishClose(4409, msg);
        return;
      }
      this.releaseLock = release;

      const handle = await runtime.IrohWebClient.connect(
        this.opts.seed,
        this.opts.target.endpointId,
        this.opts.target.relayUrl ?? undefined,
        (chunk: Uint8Array) => {
          if (this.closed || this.readyState !== READY_OPEN) return;
          // Copy out of WASM linear memory so byteOffset is always 0 and growth cannot detach it.
          const copy = new Uint8Array(chunk.byteLength);
          copy.set(chunk);
          this.onmessage?.({ data: copy.buffer } as MessageEvent);
        },
        (kind: string, detail: string) => {
          const { code, authRequired } = classifyIrohCloseKind(kind);
          if (authRequired) {
            this.opts.onAuthRequired?.(detail);
          }
          this.finishClose(code, detail);
        },
      );

      if (this.closed) {
        try {
          handle.close();
        } finally {
          handle.free();
        }
        return;
      }

      this.client = handle;
      this.readyState = READY_OPEN;
      this.onopen?.({} as Event);
    } catch (err) {
      const { kind, message } = extractStructuredError(err);
      const { code, authRequired } = classifyIrohCloseKind(kind);
      if (authRequired) {
        this.opts.onAuthRequired?.(message);
      }
      this.finishClose(code, message);
    }
  }

  send(data: Uint8Array<ArrayBuffer>): void {
    if (this.closed || this.readyState !== READY_OPEN || !this.client) return;
    try {
      this.client.send(data);
    } catch (err) {
      // Never drop a frame mid-stream (would corrupt length-prefixed framing): mark closed
      // synchronously and defer `onclose` via microtask so `Conn.pump()` / `Conn.request()` finish.
      const { message } = extractStructuredError(err);
      this.finishClose(1006, message);
    }
  }

  close(code = 1000, reason = ""): void {
    this.finishClose(code, reason);
  }

  private finishClose(code: number, reason: string): void {
    if (this.closed) return;
    this.closed = true;
    this.readyState = READY_CLOSED;
    const release = this.releaseLock;
    this.releaseLock = null;
    const handle = this.client;
    this.client = null;
    if (handle) {
      try {
        handle.close();
      } finally {
        handle.free();
      }
    }
    release?.();
    // Deliver `onclose` asynchronously (matching native WebSocket) so synchronous callers like
    // `Conn.pump()` and `Conn.request()` finish before `Conn.onclose` frees the WASM session.
    queueMicrotask(() => {
      this.onclose?.({ code, reason } as CloseEvent);
    });
  }
}

/** Creates a dynamic ESM loader for the build-emitted `assets/iroh-<hash>.js` chunk. */
export function createModuleIrohLoader(moduleUrl: string): () => Promise<IrohRuntime> {
  let cached: Promise<IrohRuntime> | null = null;
  return () => {
    if (!moduleUrl) {
      return Promise.reject(new Error("this web bundle was built without the Iroh browser transport"));
    }
    if (!cached) {
      cached = (import(/* @vite-ignore */ moduleUrl) as Promise<{ loadIrohRuntime: () => Promise<IrohRuntime> }>)
        .then((mod) => mod.loadIrohRuntime())
        .catch((err) => {
          cached = null;
          throw err;
        });
    }
    return cached;
  };
}

export function createIrohConnDeps(
  baseDeps: ConnDeps,
  opts: IrohSocketOptions,
): ConnDeps {
  return {
    ...baseDeps,
    url: () => `iroh://${opts.target.endpointId}`,
    socket: () => new IrohTransportSocket(opts),
  };
}

/** Returns concise live-region text announcing Iroh status changes to assistive technologies. */
export function formatIrohLiveAnnouncement(state: IrohBannerState): string {
  switch (state.kind) {
    case "hidden":
      return "";
    case "invalid":
      return `Iroh link error: ${state.error}`;
    case "connecting":
      return state.detail || "Connecting over Iroh.";
    case "auth-required":
      return "Iroh authorization required. Copy the authorize command from the banner and run it on the host.";
    case "tab-conflict":
      return state.detail || "Another browser tab is already using this Iroh identity.";
    case "error":
      return `Iroh connection error: ${state.detail || "disconnected."}`;
  }
}

/** Renders the `#iroh-banner` status/authorization bar using strictly safe DOM APIs. */
export function renderIrohBanner(
  el: HTMLElement | null,
  state: IrohBannerState,
  handlers: {
    onCopyCommand?: (command: string) => void;
    onRetry?: () => void;
    liveRegionEl?: HTMLElement | null;
  },
): void {
  if (handlers.liveRegionEl) {
    const announcement = formatIrohLiveAnnouncement(state);
    if (handlers.liveRegionEl.textContent !== announcement) {
      handlers.liveRegionEl.textContent = announcement;
    }
  }
  if (!el) return;
  if (state.kind === "hidden") {
    el.hidden = true;
    el.replaceChildren();
    return;
  }

  el.hidden = false;
  el.replaceChildren();

  const badge = document.createElement("span");
  badge.className = "iroh-badge";
  badge.textContent = "Iroh P2P";
  el.append(badge);

  if (state.kind === "invalid") {
    const err = document.createElement("span");
    err.className = "iroh-banner-error";
    err.textContent = state.error;
    el.append(err);
    return;
  }

  const msg = document.createElement("span");
  msg.className = state.kind === "connecting" ? "iroh-banner-msg" : "iroh-banner-error";
  if (state.kind === "auth-required") {
    msg.textContent = "Authorize this browser on the host:";
  } else if (state.kind === "tab-conflict") {
    msg.textContent = state.detail;
  } else if (state.kind === "connecting") {
    msg.textContent = state.detail || `Connecting to ${state.targetEndpointId.slice(0, 12)}…`;
  } else {
    msg.textContent = state.detail || "Iroh connection closed.";
  }
  el.append(msg);

  if (state.localEndpointId && state.kind !== "tab-conflict") {
    const cmdText = formatAuthorizeCommand(state.localEndpointId);
    const code = document.createElement("code");
    code.className = "iroh-auth-cmd";
    code.textContent = cmdText;
    el.append(code);

    if (handlers.onCopyCommand) {
      const copyBtn = document.createElement("button");
      copyBtn.type = "button";
      copyBtn.className = "iroh-banner-btn";
      copyBtn.textContent = "Copy command";
      copyBtn.onclick = () => handlers.onCopyCommand?.(cmdText);
      el.append(copyBtn);
    }
  }

  if ((state.kind === "auth-required" || state.kind === "tab-conflict" || state.kind === "error") && handlers.onRetry) {
    const retryBtn = document.createElement("button");
    retryBtn.type = "button";
    retryBtn.className = "iroh-banner-btn iroh-banner-btn-primary";
    retryBtn.textContent = "Retry";
    retryBtn.onclick = () => handlers.onRetry?.();
    el.append(retryBtn);
  }
}
