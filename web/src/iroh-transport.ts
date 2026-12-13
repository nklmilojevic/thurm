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
  shutdown?(): Promise<void>;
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
 * callback (optionally returning a Promise that settles once the browser's LockManager finishes
 * releasing the lock) if acquired, or `null` if another tab already holds the identity.
 */
export type IdentityLockRelease = () => void | Promise<void>;
export type IdentityLockAcquirer = (lockName: string) => Promise<IdentityLockRelease | null>;

export const defaultAcquireIdentityLock: IdentityLockAcquirer = (lockName) => {
  const locks = (globalThis as { navigator?: { locks?: LockManager } }).navigator?.locks;
  if (!locks?.request) {
    // Environment without Web Locks API (e.g. non-secure context or older browser): proceed.
    return Promise.resolve(() => {});
  }
  return new Promise<IdentityLockRelease | null>((resolve) => {
    let settled = false;
    let requestDone!: Promise<void>;
    requestDone = locks
      .request(lockName, { ifAvailable: true }, (lock) => {
        if (!lock) {
          if (!settled) {
            settled = true;
            resolve(null);
          }
          return;
        }
        return new Promise<void>((releaseLock) => {
          if (!settled) {
            settled = true;
            resolve(() => {
              releaseLock();
              // In W3C Web Locks (Chromium/Firefox), resolving the callback's promise only queues
              // release asynchronously; the lock is guaranteed free once `locks.request()` settles.
              return requestDone;
            });
          } else {
            releaseLock();
          }
        });
      })
      .then(
        () => {},
        () => {
          // If Web Locks throws (e.g. opaque origin), allow connection rather than crashing.
          if (!settled) {
            settled = true;
            resolve(() => {});
          }
        },
      );
  });
};

const IROH_MAX_RELAY_URL_BYTES = 2048;
// Matches `is_unsafe_format_scalar` in `crates/thurm-config/src/iroh.rs`.
const UNSAFE_FORMAT_SCALAR_RE =
  /[\u0000-\u001f\u007f-\u009f\u00ad\u0600-\u0605\u061c\u06dd\u070f\u0890-\u0891\u08e2\u180e\u200b-\u200f\u2028-\u202e\u2060-\u2064\u2066-\u206f\ufeff\ufff9-\ufffb\u{110bd}\u{110cd}\u{13430}-\u{1343f}\u{1bca0}-\u{1bca3}\u{1d173}-\u{1d17a}\u{e0001}\u{e0020}-\u{e007f}]/u;

const defaultSamePageTeardowns = new Map<string, Promise<void>>();

/** Canonical dotted-quad IPv4 (`0-255` with no leading zeros), matching Rust `Ipv4Addr::from_str`. */
function isCanonicalIpv4(host: string): boolean {
  const parts = host.split(".");
  if (parts.length !== 4) return false;
  for (const part of parts) {
    if (!/^(?:0|[1-9][0-9]{0,2})$/.test(part)) return false;
    if (Number(part) > 255) return false;
  }
  return true;
}

/** RFC 4291 IPv6 literal (without zone ID), matching Rust `Ipv6Addr::from_str`. */
function isValidIpv6Literal(addr: string): boolean {
  if (!addr) return false;
  const halves = addr.split("::");
  if (halves.length > 2) return false;

  const parseSide = (side: string, allowEmbeddedIpv4: boolean): number | null => {
    if (!side) return 0;
    const segments = side.split(":");
    let groups = 0;
    for (let i = 0; i < segments.length; i++) {
      const seg = segments[i];
      if (!seg) return null;
      if (allowEmbeddedIpv4 && i === segments.length - 1 && seg.includes(".")) {
        if (!isCanonicalIpv4(seg)) return null;
        groups += 2;
      } else if (/^[0-9a-fA-F]{1,4}$/.test(seg)) {
        groups += 1;
      } else {
        return null;
      }
    }
    return groups;
  };

  if (halves.length === 1) {
    return parseSide(halves[0], true) === 8;
  }
  const left = parseSide(halves[0], false);
  const right = parseSide(halves[1], true);
  if (left === null || right === null) return false;
  return left + right <= 7;
}

/** Matches `is_whatwg_ipv4_number_label` in `crates/thurm-config/src/iroh.rs`. */
function isWhatwgIpv4NumberLabel(label: string): boolean {
  if (!label) return false;
  if (/^[0-9]+$/.test(label)) return true;
  if (label.startsWith("0x") || label.startsWith("0X")) {
    return /^[0-9a-fA-F]*$/.test(label.slice(2));
  }
  return false;
}

/**
 * Validates an optional `https://` relay URL in strict parity with
 * `thurm_config::validate_iroh_relay_url`: HTTPS only, 1..=2048 UTF-8 bytes, no whitespace/control/
 * format scalars, no backslashes, no raw `?` or `#`, no `@` or `%` in authority, port 1..=65535,
 * and strict canonical IPv4/IPv6 or ASCII DNS hostname (no underscores, non-ASCII, `xn--`, or
 * numeric/hex final labels).
 */
export function validateIrohRelayUrl(raw: string): { ok: true; url: string } | { ok: false; error: string } {
  if (!raw || new TextEncoder().encode(raw).length > IROH_MAX_RELAY_URL_BYTES) {
    return { ok: false, error: `relay URL must be 1..=${IROH_MAX_RELAY_URL_BYTES} bytes` };
  }
  if (/\s/.test(raw) || UNSAFE_FORMAT_SCALAR_RE.test(raw)) {
    return { ok: false, error: "relay URL must not contain whitespace, control, or format characters" };
  }
  if (raw.includes("\\")) {
    return { ok: false, error: "relay URL must not contain backslashes" };
  }
  if (raw.includes("?") || raw.includes("#")) {
    return { ok: false, error: "relay URL must not contain a query string or fragment" };
  }
  const schemeSep = raw.indexOf("://");
  if (schemeSep === -1 || raw.slice(0, schemeSep).toLowerCase() !== "https") {
    return { ok: false, error: "relay URL must use https://" };
  }
  const after = raw.slice(schemeSep + 3);
  const slashIdx = after.indexOf("/");
  const authority = slashIdx === -1 ? after : after.slice(0, slashIdx);
  if (!authority) {
    return { ok: false, error: "relay URL must include a hostname" };
  }
  if (authority.includes("@")) {
    return { ok: false, error: "relay URL must not contain credentials" };
  }
  if (authority.includes("%")) {
    return { ok: false, error: "relay URL host contains invalid characters" };
  }

  let host: string;
  let portStr: string | null = null;
  if (authority.startsWith("[")) {
    const closeBracket = authority.indexOf("]");
    if (closeBracket === -1) {
      return { ok: false, error: "relay URL has unclosed IPv6 bracket" };
    }
    const ipv6 = authority.slice(1, closeBracket);
    if (!isValidIpv6Literal(ipv6)) {
      return { ok: false, error: "relay URL has an invalid IPv6 host" };
    }
    const rest = authority.slice(closeBracket + 1);
    if (rest) {
      if (!rest.startsWith(":")) {
        return { ok: false, error: "relay URL has invalid characters after IPv6 host" };
      }
      portStr = rest.slice(1);
    }
    host = ipv6;
  } else {
    if (authority.includes("[") || authority.includes("]")) {
      return { ok: false, error: "relay URL host has stray brackets" };
    }
    const firstColon = authority.indexOf(":");
    if (firstColon !== -1) {
      const rest = authority.slice(firstColon + 1);
      if (rest.includes(":")) {
        return { ok: false, error: "relay URL host has invalid port separator" };
      }
      host = authority.slice(0, firstColon);
      portStr = rest;
    } else {
      host = authority;
    }
  }

  if (portStr !== null) {
    const portNum = /^[0-9]+$/.test(portStr) ? Number(portStr) : 0;
    if (!portStr || !Number.isSafeInteger(portNum) || portNum < 1 || portNum > 65535) {
      return { ok: false, error: "relay URL port must be 1..=65535" };
    }
  }
  if (!host) {
    return { ok: false, error: "relay URL must include a non-empty host" };
  }
  if (!authority.startsWith("[") && !isCanonicalIpv4(host)) {
    const trimmedHost = host.endsWith(".") ? host.slice(0, -1) : host;
    if (!trimmedHost || trimmedHost.length > 253) {
      return { ok: false, error: "relay URL has an invalid hostname" };
    }
    const labels = trimmedHost.split(".");
    let lastLabel = "";
    for (const label of labels) {
      if (
        !label ||
        label.length > 63 ||
        label.startsWith("-") ||
        label.endsWith("-") ||
        !/^[A-Za-z0-9-]+$/.test(label)
      ) {
        return { ok: false, error: "relay URL has an invalid hostname" };
      }
      if (label.length >= 4 && label.slice(0, 4).toLowerCase() === "xn--") {
        return { ok: false, error: "relay URL hostname must not contain punycode xn-- labels" };
      }
      lastLabel = label;
    }
    if (isWhatwgIpv4NumberLabel(lastLabel)) {
      return { ok: false, error: "relay URL has an invalid IPv4 or numeric-TLD host" };
    }
  }

  let parsed: URL;
  try {
    parsed = new URL(raw);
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
  return { ok: true, url: `https://${after}` };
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

  if (UNSAFE_FORMAT_SCALAR_RE.test(irohParam)) {
    return {
      kind: "invalid",
      error: "Invalid #iroh endpoint ID (must not contain control or format characters).",
    };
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

/**
 * Derives a unique, collision-free device label using the full 64-hex EndpointId (72 chars,
 * within `validate_device_name`'s 128-char limit) so revoking one browser never revokes another.
 */
export function defaultBrowserLabel(endpointId: string): string {
  const cleanId = endpointId.trim().toLowerCase();
  return IROH_ENDPOINT_ID_RE.test(cleanId) ? `browser-${cleanId}` : "browser-web";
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
  /**
   * Optional same-page teardown registry keyed by Web Lock name so replacement sockets in the
   * same page await a closing socket's endpoint shutdown and lock release before requesting the
   * nonblocking Web Lock. Defaults to a page-wide map shared across `createIrohConnDeps`.
   */
  samePageTeardowns?: Map<string, Promise<void>>;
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
  private lockKey: string | null = null;
  private releaseLock: IdentityLockRelease | null = null;
  private teardownPromise: Promise<void> | null = null;
  private resolveTeardown: (() => void) | null = null;
  private acquireInFlight = false;
  private connectInFlight = false;
  private closed = false;

  constructor(private readonly opts: IrohSocketOptions) {
    void this.start();
  }

  private get samePageTeardowns(): Map<string, Promise<void>> {
    return this.opts.samePageTeardowns ?? defaultSamePageTeardowns;
  }

  private registerTeardownBarrier(): void {
    if (!this.lockKey || this.teardownPromise) return;
    const key = this.lockKey;
    let resolve!: () => void;
    const promise = new Promise<void>((r) => {
      resolve = r;
    });
    this.teardownPromise = promise;
    this.resolveTeardown = () => {
      this.resolveTeardown = null;
      if (this.samePageTeardowns.get(key) === promise) {
        this.samePageTeardowns.delete(key);
      }
      resolve();
    };
    this.samePageTeardowns.set(key, promise);
  }

  private releaseLockAndCompleteTeardown(release: IdentityLockRelease | null): void {
    let released: void | Promise<void>;
    try {
      released = release?.();
    } catch {
      this.resolveTeardown?.();
      return;
    }
    if (released && typeof (released as PromiseLike<void>).then === "function") {
      void Promise.resolve(released)
        .catch(() => {})
        .finally(() => {
          this.resolveTeardown?.();
        });
    } else {
      this.resolveTeardown?.();
    }
  }

  private async start() {
    try {
      const runtime = await this.opts.loadRuntime();
      if (this.closed) return;

      const localId = runtime.derive_endpoint_id(this.opts.seed);
      this.opts.onLocalEndpointId?.(localId);

      // Wait for any previous socket in this page that is still tearing down this identity
      // (pending lock acquire, pending dial, `Endpoint::close()`, and lock release) before
      // requesting the nonblocking Web Lock. Genuine conflicts with other tabs still fail
      // immediately with 4409.
      const lockKey = `thurm-iroh-identity-${localId}`;
      while (true) {
        const pending = this.samePageTeardowns.get(lockKey);
        if (!pending) break;
        await pending;
        if (this.closed) return;
      }

      // Coordinate browser-wide ownership of this persisted EndpointId so a second tab cannot
      // silently evict the first tab's active relay registration.
      const acquireLock = this.opts.acquireIdentityLock ?? defaultAcquireIdentityLock;
      this.lockKey = lockKey;
      this.acquireInFlight = true;
      let release: IdentityLockRelease | null;
      try {
        release = await acquireLock(lockKey);
      } finally {
        this.acquireInFlight = false;
      }
      if (this.closed) {
        this.releaseLockAndCompleteTeardown(release);
        return;
      }
      if (!release) {
        this.lockKey = null;
        const msg = "Another tab is already using this browser's Iroh identity. Close the other tab and click Retry.";
        this.opts.onTabConflict?.(msg);
        this.finishClose(4409, msg);
        return;
      }
      this.releaseLock = release;

      this.connectInFlight = true;
      let handle: IrohWebClientHandle;
      try {
        handle = await runtime.IrohWebClient.connect(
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
      } finally {
        this.connectInFlight = false;
      }

      if (this.closed) {
        const releaseLate = this.releaseLock;
        this.releaseLock = null;
        this.teardownHandleAndReleaseLock(handle, releaseLate);
        return;
      }

      this.client = handle;
      this.readyState = READY_OPEN;
      this.onopen?.({} as Event);
    } catch (err) {
      if (this.closed) {
        const releaseErr = this.releaseLock;
        this.releaseLock = null;
        this.releaseLockAndCompleteTeardown(releaseErr);
        return;
      }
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

  private teardownHandleAndReleaseLock(
    handle: IrohWebClientHandle | null,
    release: IdentityLockRelease | null,
  ): void {
    if (!handle) {
      this.releaseLockAndCompleteTeardown(release);
      return;
    }
    const done = handle.shutdown
      ? handle.shutdown()
      : Promise.resolve().then(() => {
          handle.close();
        });
    void done
      .catch(() => {})
      .finally(() => {
        try {
          handle.free();
        } finally {
          this.releaseLockAndCompleteTeardown(release);
        }
      });
  }

  private finishClose(code: number, reason: string): void {
    if (this.closed) return;
    this.closed = true;
    this.readyState = READY_CLOSED;
    const handle = this.client;
    this.client = null;
    // Keep the identity lock held until `handle.shutdown()` finishes tearing down the relay
    // endpoint so a second tab cannot register while the first endpoint is still closing.
    // Register a same-page teardown barrier synchronously so a Retry / replacement socket in
    // this tab awaits our pending dial, shutdown, and lock release instead of hitting 4409.
    if (handle) {
      this.registerTeardownBarrier();
      const release = this.releaseLock;
      this.releaseLock = null;
      this.teardownHandleAndReleaseLock(handle, release);
    } else if (this.connectInFlight || this.acquireInFlight) {
      this.registerTeardownBarrier();
    } else if (this.releaseLock) {
      this.registerTeardownBarrier();
      const r = this.releaseLock;
      this.releaseLock = null;
      this.releaseLockAndCompleteTeardown(r);
    } else {
      this.resolveTeardown?.();
    }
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
