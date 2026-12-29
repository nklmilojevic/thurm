// Ephemeral scoped share client state, URL fragment scrubbing, share banner, and live peer presence overlays.
// Uses strictly document.createElement + textContent (zero innerHTML/outerHTML/insertAdjacentHTML).

export type ShareScope = { pane: number } | { workspace: number };

export type ShareSessionState = {
  is_share: boolean;
  share_id?: string | null;
  peer_id: number;
  scope?: ShareScope | null;
  interactive: boolean;
  can_edit_layout: boolean;
  expires_at_ms?: number | null;
  control_requested: boolean;
};

export type PeerPresence = {
  peer_id: number;
  label: string;
  color_index: number;
  interactive: boolean;
  is_share: boolean;
  col?: number | null;
  row?: number | null;
};

export type ShareBootstrap = {
  isShare: boolean;
  shareId: string | null;
  secret: string | null;
};

export const SHARE_PATH_RE = /^\/s\/([A-Za-z0-9_-]{22})\/?$/;
export const SHARE_SECRET_RE = /^[A-Za-z0-9_-]{43}$/;
export const MAX_CONTROL_REASON_BYTES = 160;

export const PRESENCE_COLORS = [
  "#89b4fa",
  "#a6e3a1",
  "#f9e2af",
  "#fab387",
  "#cba6f7",
  "#f38ba8",
  "#94e2d5",
  "#74c7ec",
] as const;

export function defaultOwnerShareState(): ShareSessionState {
  return {
    is_share: false,
    share_id: null,
    peer_id: 0,
    scope: null,
    interactive: true,
    can_edit_layout: true,
    expires_at_ms: null,
    control_requested: false,
  };
}

export function isShareReadOnly(state: ShareSessionState): boolean {
  return state.is_share && !state.interactive;
}

/**
 * Parses `/s/<share_id>#<secret>` and scrubs `#<secret>` immediately via `history.replaceState`
 * before rendering or connecting. Keeps `secret` in memory only.
 */
export function parseShareUrl(
  loc: { pathname: string; search?: string; hash: string },
  hist?: { replaceState?: (data: unknown, unused: string, url?: string | URL | null) => void },
): ShareBootstrap {
  const m = SHARE_PATH_RE.exec(loc.pathname);
  if (!m) {
    return { isShare: false, shareId: null, secret: null };
  }
  const shareId = m[1];
  const rawHash = loc.hash.startsWith("#") ? loc.hash.slice(1) : loc.hash;
  if (loc.hash || hist?.replaceState) {
    try {
      hist?.replaceState?.(null, "", `${loc.pathname}${loc.search ?? ""}`);
    } catch {
      // Ignore if test/environment disallows replaceState.
    }
  }
  return {
    isShare: true,
    shareId,
    secret: SHARE_SECRET_RE.test(rawHash) ? rawHash : null,
  };
}

/** Builds the WebSocket URL for `/v1/connect`, attaching `?share_id=<id>` only (never the secret). */
export function buildWebSocketUrl(baseWsUrl: string, shareId: string | null): string {
  if (!shareId) return baseWsUrl;
  const sep = baseWsUrl.includes("?") ? "&" : "?";
  return `${baseWsUrl}${sep}share_id=${encodeURIComponent(shareId)}`;
}

/** Checks if a newer bundle was deployed, skipping in share mode or on non-OK HTTP responses (e.g. 403). */
export async function checkNewBundle(
  isShare: boolean,
  currentScriptSrc: string | null,
  fetchFn: (input: string, init?: RequestInit) => Promise<{ ok: boolean; text: () => Promise<string> }> = fetch,
): Promise<boolean> {
  if (isShare || !currentScriptSrc) return false;
  try {
    const res = await fetchFn("/", { cache: "no-store" });
    if (!res.ok) return false;
    const html = await res.text();
    return !html.includes(currentScriptSrc);
  } catch {
    return false;
  }
}

export function formatShareCountdown(expiresAtMs: number | null | undefined, nowMs = Date.now()): string {
  if (expiresAtMs == null || !Number.isFinite(expiresAtMs)) return "";
  const totalSecs = Math.max(0, Math.floor((expiresAtMs - nowMs) / 1000));
  if (totalSecs === 0) return "Expired";
  const hours = Math.floor(totalSecs / 3600);
  const mins = Math.floor((totalSecs % 3600) / 60);
  const secs = totalSecs % 60;
  if (hours > 0) {
    return `${hours}h ${String(mins).padStart(2, "0")}m`;
  }
  if (mins > 0) {
    return `${mins}m ${String(secs).padStart(2, "0")}s`;
  }
  return `${secs}s`;
}

export function sanitizeControlReasonInput(raw: string): string | undefined {
  const normalized = raw.replace(/\r\n?/g, " ").replace(/\n/g, " ");
  // Strip C0/C1 control chars and format/bidi scalars.
  let cleaned = "";
  for (const ch of normalized) {
    const cp = ch.codePointAt(0) ?? 0;
    if (
      cp < 0x20 ||
      (cp >= 0x7f && cp <= 0x9f) ||
      (cp >= 0x0600 && cp <= 0x0605) ||
      cp === 0x061c ||
      (cp >= 0x200b && cp <= 0x200f) ||
      (cp >= 0x2028 && cp <= 0x202e) ||
      (cp >= 0x2060 && cp <= 0x206f) ||
      cp === 0xfeff
    ) {
      continue;
    }
    cleaned += ch;
  }
  const trimmed = cleaned.trim();
  if (!trimmed) return undefined;
  const enc = new TextEncoder();
  if (enc.encode(trimmed).length <= MAX_CONTROL_REASON_BYTES) return trimmed;
  let out = "";
  let bytes = 0;
  for (const ch of trimmed) {
    const b = enc.encode(ch).length;
    if (bytes + b > MAX_CONTROL_REASON_BYTES) break;
    out += ch;
    bytes += b;
  }
  return out.trim() || undefined;
}

export function renderShareBanner(
  container: HTMLElement,
  state: ShareSessionState,
  opts: {
    nowMs?: number;
    requesting?: boolean;
    error?: string | null;
    reasonDraft?: string;
    onReasonChange?: (val: string) => void;
    onRequestControl?: (reason?: string) => void;
  } = {},
) {
  if (!state.is_share) {
    container.hidden = true;
    container.replaceChildren();
    return;
  }
  container.hidden = false;
  container.replaceChildren();

  const scopeBadge = document.createElement("span");
  scopeBadge.className = "share-badge share-scope-badge";
  scopeBadge.textContent =
    state.scope && "workspace" in state.scope ? "Shared Workspace" : "Shared Pane";

  const modeBadge = document.createElement("span");
  modeBadge.className = `share-badge ${state.interactive ? "share-mode-interactive" : "share-mode-readonly"}`;
  modeBadge.textContent = state.interactive ? "Interactive" : "Read-Only";

  container.append(scopeBadge, modeBadge);

  const ttlText = formatShareCountdown(state.expires_at_ms, opts.nowMs);
  if (ttlText) {
    const ttlEl = document.createElement("span");
    ttlEl.className = "share-ttl";
    ttlEl.textContent = ttlText === "Expired" ? "Expired" : `Expires in ${ttlText}`;
    container.append(ttlEl);
  }

  if (!state.interactive) {
    if (state.control_requested) {
      const pending = document.createElement("span");
      pending.className = "share-control-pending";
      pending.textContent = "Control requested — waiting for host…";
      container.append(pending);
    } else if (opts.onRequestControl) {
      const controls = document.createElement("div");
      controls.className = "share-control-actions";

      const reasonInput = document.createElement("input");
      reasonInput.type = "text";
      reasonInput.className = "share-reason-input";
      reasonInput.placeholder = "Reason (optional)";
      reasonInput.setAttribute("aria-label", "Reason for keyboard control request");
      reasonInput.maxLength = MAX_CONTROL_REASON_BYTES;
      reasonInput.value = opts.reasonDraft ?? "";
      reasonInput.disabled = Boolean(opts.requesting);
      reasonInput.oninput = () => opts.onReasonChange?.(reasonInput.value);

      const reqBtn = document.createElement("button");
      reqBtn.type = "button";
      reqBtn.className = "share-request-control-btn";
      reqBtn.textContent = opts.requesting ? "Requesting…" : "Request Keyboard Control";
      reqBtn.disabled = Boolean(opts.requesting);
      reqBtn.onclick = () => {
        opts.onRequestControl?.(sanitizeControlReasonInput(reasonInput.value));
      };

      controls.append(reasonInput, reqBtn);
      container.append(controls);
    }
  }

  if (opts.error) {
    const errEl = document.createElement("span");
    errEl.className = "share-banner-error";
    errEl.setAttribute("role", "alert");
    errEl.textContent = opts.error;
    container.append(errEl);
  }
}

export function presenceColor(colorIndex: number): string {
  const idx = Math.abs(Math.trunc(colorIndex)) % PRESENCE_COLORS.length;
  return PRESENCE_COLORS[idx] ?? PRESENCE_COLORS[0];
}

export function renderPresenceOverlay(
  container: HTMLElement,
  peers: PeerPresence[],
  opts: {
    selfPeerId?: number | null;
    cellW: number;
    cellH: number;
    maxCols?: number;
    maxRows?: number;
  },
) {
  const visible = peers.filter((p) => opts.selfPeerId == null || p.peer_id !== opts.selfPeerId);
  if (visible.length === 0) {
    container.replaceChildren();
    container.hidden = true;
    return;
  }
  container.hidden = false;
  container.replaceChildren();

  const pills = document.createElement("div");
  pills.className = "presence-pills";
  for (const peer of visible) {
    const color = presenceColor(peer.color_index);
    const pill = document.createElement("span");
    pill.className = "presence-pill";
    const dot = document.createElement("span");
    dot.className = "presence-dot";
    dot.style.backgroundColor = color;
    const name = document.createElement("span");
    name.className = "presence-name";
    name.textContent = peer.label;
    const mode = document.createElement("span");
    mode.className = "presence-mode";
    mode.textContent = peer.interactive ? "RW" : "RO";
    pill.append(dot, name, mode);
    pills.append(pill);
  }
  container.append(pills);

  if (opts.cellW > 0 && opts.cellH > 0) {
    for (const peer of visible) {
      if (typeof peer.col !== "number" || typeof peer.row !== "number") continue;
      if (!Number.isFinite(peer.col) || !Number.isFinite(peer.row)) continue;
      const col =
        opts.maxCols && opts.maxCols > 0
          ? Math.min(Math.max(0, Math.floor(peer.col)), opts.maxCols - 1)
          : Math.max(0, Math.floor(peer.col));
      const row =
        opts.maxRows && opts.maxRows > 0
          ? Math.min(Math.max(0, Math.floor(peer.row)), opts.maxRows - 1)
          : Math.max(0, Math.floor(peer.row));
      const color = presenceColor(peer.color_index);
      const cursor = document.createElement("div");
      cursor.className = "presence-cursor";
      cursor.style.left = `${Math.round(col * opts.cellW)}px`;
      cursor.style.top = `${Math.round(row * opts.cellH)}px`;
      cursor.style.height = `${Math.max(2, Math.round(opts.cellH))}px`;
      cursor.style.borderColor = color;

      const tag = document.createElement("span");
      tag.className = "presence-cursor-tag";
      tag.style.backgroundColor = color;
      tag.textContent = peer.label;

      cursor.append(tag);
      container.append(cursor);
    }
  }
}

export function shouldVisibilityReconnect(params: {
  visibilityState: string;
  open: boolean;
  stopped: boolean;
  shareTerminalError: boolean;
}): boolean {
  return params.visibilityState === "visible" && !params.open && !params.stopped && !params.shareTerminalError;
}

export async function resolveOwnerShareState(
  capShare: boolean,
  requestShareStatus: () => Promise<{ ShareSession?: ShareSessionState }>,
): Promise<ShareSessionState> {
  if (!capShare) return defaultOwnerShareState();
  try {
    const statusRes = await requestShareStatus();
    if (statusRes?.ShareSession) return statusRes.ShareSession;
  } catch {
    // Fall back when the daemon or test mock does not implement ShareStatus.
  }
  return defaultOwnerShareState();
}
