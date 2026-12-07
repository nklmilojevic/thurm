// The notice list: what needs you, one notice per pane. One agent prompt reaches the page as
// several notices (the screen shows it, the hook adds its permission prompt, the agent's own
// notification follows), each newer than the last; only the newest is news. A notice that can
// be answered stays until its prompt is gone, so a later one without Approve / Deny can't hide it.

export type WebPermissionAction = "allow_once" | "allow_for_session" | "deny" | "deny_with_reason";

export type PendingPromptPayload = {
  pane: number;
  prompt: number;
  title: string;
  body: string;
  request?: string | null;
};

export type NoticePaneInfo = {
  id: number;
  alive?: boolean;
  agent?: {
    status?: string;
    name?: string;
    permission?: number | null;
    message?: string | null;
  } | null;
};

export type Notice = {
  pane: number;
  title: string;
  body: string;
  permission: number | null;
  request?: string | null;
  awaitingPaneInfo?: boolean;
  reasonOpen?: boolean;
  reasonDraft?: string;
  error?: string | null;
  busy?: boolean;
};

export const MAX_DENIAL_REASON_BYTES = 4096;

const textEncoder = new TextEncoder();

export function utf8ByteLength(value: string): number {
  return textEncoder.encode(value).length;
}

export function trimmedVerbatimRequest(request: string | null | undefined): string | null {
  if (typeof request !== "string") return null;
  const trimmed = request.trim();
  return trimmed.length > 0 ? trimmed : null;
}

export function hasVerbatimRequest(request: string | null | undefined): boolean {
  return trimmedVerbatimRequest(request) !== null;
}

/** Matches `thurmd::agents::sanitize_denial_reason` (`crates/thurm-daemon/src/agents.rs`). */
export function sanitizeDenialReason(raw: string): { ok: true; reason: string } | { ok: false; error: string } {
  const normalized = raw.replace(/\r\n/g, " ").replace(/[\r\n]/g, " ");
  if (/[\u0000-\u001f\u007f-\u009f]/.test(normalized)) {
    return { ok: false, error: "Denial reason cannot contain control characters." };
  }
  const trimmed = normalized.trim();
  if (!trimmed) {
    return { ok: false, error: "Enter a reason before sending." };
  }
  if (utf8ByteLength(trimmed) > MAX_DENIAL_REASON_BYTES) {
    return { ok: false, error: "Denial reason is too long (maximum 4096 bytes)." };
  }
  return { ok: true, reason: trimmed };
}

export type PermissionAnswerBuildResult =
  | { ok: true; request: Record<string, unknown> }
  | { ok: false; error: string };

/** Builds a permission answer payload, enforcing verbatim-only Allow and refusing silent downgrade. */
export function buildPermissionAnswerRequest(opts: {
  pane: number;
  prompt: number;
  action: WebPermissionAction;
  reason?: string;
  capPermissionActions: boolean;
  hasVerbatimRequest: boolean;
}): PermissionAnswerBuildResult {
  if ((opts.action === "allow_once" || opts.action === "allow_for_session") && !opts.hasVerbatimRequest) {
    return {
      ok: false,
      error: "Exact tool command unavailable — inspect pane before approving.",
    };
  }
  if ((opts.action === "allow_for_session" || opts.action === "deny_with_reason") && !opts.capPermissionActions) {
    return {
      ok: false,
      error: "This daemon does not support extended permission actions.",
    };
  }
  if (opts.action === "deny_with_reason") {
    const sanitized = sanitizeDenialReason(opts.reason ?? "");
    if (!sanitized.ok) return sanitized;
    return {
      ok: true,
      request: {
        AnswerPermissionWith: {
          pane: opts.pane,
          prompt: opts.prompt,
          action: { DenyWithReason: { reason: sanitized.reason } },
        },
      },
    };
  }
  if (opts.capPermissionActions) {
    const wireAction =
      opts.action === "allow_once"
        ? "AllowOnce"
        : opts.action === "allow_for_session"
          ? "AllowForSession"
          : "Deny";
    return {
      ok: true,
      request: {
        AnswerPermissionWith: {
          pane: opts.pane,
          prompt: opts.prompt,
          action: wireAction,
        },
      },
    };
  }
  return {
    ok: true,
    request: {
      AnswerPermission: {
        pane: opts.pane,
        prompt: opts.prompt,
        allow: opts.action === "allow_once",
      },
    },
  };
}

export type InterruptBuildResult =
  | { ok: true; request: { InterruptAgent: { pane: number } } }
  | { ok: false; error: string };

export function buildInterruptRequest(pane: number, capAgentInterrupt: boolean): InterruptBuildResult {
  if (!capAgentInterrupt) {
    return { ok: false, error: "This daemon does not support interrupting agents." };
  }
  return { ok: true, request: { InterruptAgent: { pane } } };
}

export function isPaneAlive(info: NoticePaneInfo | undefined): boolean {
  return info ? info.alive !== false : false;
}

export function isStalePermissionError(message: string): boolean {
  const lower = message.toLowerCase();
  return lower.includes("no longer showing") || lower.includes("no such pane");
}

/** `notices` with `n` added, newest first. `pending` is the permission prompt the pane shows
 * now (its `PaneInfo`), if any. */
export function addNotice(notices: Notice[], n: Notice, pending: number | null): Notice[] {
  const kept = notices.find((x) => x.pane === n.pane && x.permission !== null && x.permission === pending);
  if (n.permission === null && kept) return notices;
  const existing = notices.find((x) => x.pane === n.pane);
  let next: Notice = n;
  if (n.permission !== null && existing && existing.permission === n.permission) {
    const mergedRequest = hasVerbatimRequest(n.request)
      ? n.request
      : hasVerbatimRequest(existing.request)
        ? existing.request
        : n.request;
    const confirmed = pending === n.permission || existing.awaitingPaneInfo === false;
    const { awaitingPaneInfo: _drop, ...existingRest } = existing;
    const { awaitingPaneInfo: _dropN, ...nRest } = n;
    next = {
      ...existingRest,
      ...nRest,
      ...(confirmed ? {} : { awaitingPaneInfo: true }),
      ...(mergedRequest !== undefined ? { request: mergedRequest } : {}),
    };
  } else if (n.permission !== null) {
    if (pending !== n.permission) {
      next = { ...n, awaitingPaneInfo: true };
    } else if (n.awaitingPaneInfo) {
      const { awaitingPaneInfo: _drop, ...rest } = n;
      next = rest;
    }
  }
  return [next, ...notices.filter((x) => x.pane !== n.pane)];
}

/** Merges a `GetPendingPrompt` response into `notices`, preserving existing UI state for the same prompt. */
export function applyPendingPrompt(notices: Notice[], prompt: PendingPromptPayload): Notice[] {
  const existing = notices.find((x) => x.pane === prompt.pane);
  if (existing && existing.permission === prompt.prompt) {
    const mergedRequest = hasVerbatimRequest(prompt.request)
      ? prompt.request
      : hasVerbatimRequest(existing.request)
        ? existing.request
        : (prompt.request ?? null);
    const updated: Notice = {
      ...existing,
      title: prompt.title || existing.title,
      body: prompt.body || existing.body,
      request: mergedRequest,
    };
    return notices.map((x) => (x === existing ? updated : x));
  }
  const fresh: Notice = {
    pane: prompt.pane,
    title: prompt.title,
    body: prompt.body,
    permission: prompt.prompt,
    request: prompt.request ?? null,
  };
  return [fresh, ...notices.filter((x) => x.pane !== prompt.pane)];
}

/** Withdraws non-permission notices for `pane` on `PaneRead` while retaining active permission notices. */
export function withdrawPaneReadNotices(
  notices: Notice[],
  pane: number,
  activePermission: number | null | undefined,
): Notice[] {
  return notices.filter((x) => {
    if (x.pane !== pane) return true;
    if (x.permission === null) return false;
    if (x.awaitingPaneInfo) return true;
    return activePermission !== null && activePermission !== undefined && x.permission === activePermission;
  });
}

/** Updates/withdraws permission notices for one pane when `PaneInfo` arrives. */
export function syncPanePermissionNotices(notices: Notice[], info: NoticePaneInfo): Notice[] {
  const activePerm = isPaneAlive(info) ? (info.agent?.permission ?? null) : null;
  const out: Notice[] = [];
  for (const x of notices) {
    if (x.pane !== info.id || x.permission === null) {
      out.push(x);
      continue;
    }
    if (activePerm !== null && x.permission === activePerm) {
      if (x.awaitingPaneInfo) {
        const { awaitingPaneInfo: _drop, ...rest } = x;
        out.push(rest);
      } else {
        out.push(x);
      }
    }
  }
  return out;
}

/** Ensures an alive pane with an active `agent.permission` has a notice entry. */
export function ensurePanePermissionNotice(notices: Notice[], info: NoticePaneInfo): Notice[] {
  if (!isPaneAlive(info) || info.agent?.permission == null) return notices;
  const permId = info.agent.permission;
  if (notices.some((x) => x.pane === info.id && x.permission === permId)) return notices;
  return addNotice(
    notices,
    {
      pane: info.id,
      title: info.agent.name || "Agent",
      body: info.agent.message || "is waiting for your input",
      permission: permId,
      request: null,
    },
    permId,
  );
}

/** Reconciles all permission notices against a fresh `ListPanes` snapshot. */
export function syncAllPanePermissionNotices(
  notices: Notice[],
  infoMap: ReadonlyMap<number, NoticePaneInfo>,
): Notice[] {
  return notices.filter((x) => {
    if (x.permission === null) return true;
    const info = infoMap.get(x.pane);
    if (!isPaneAlive(info)) return false;
    return (info?.agent?.permission ?? null) === x.permission;
  });
}

/** Withdraws permission notices for an exited pane (`PaneExited`). */
export function withdrawExitedPaneNotices(notices: Notice[], pane: number): Notice[] {
  return notices.filter((x) => !(x.pane === pane && x.permission !== null));
}

/** Lightweight signature of rendered notice fields so unchanged `PaneInfo` ticks avoid rebuilding `#notices` DOM. */
export function noticesRenderSignature(notices: readonly Notice[]): string {
  return JSON.stringify(
    notices.map((n) => [
      n.pane,
      n.permission,
      n.title,
      n.body,
      n.request ?? null,
      Boolean(n.reasonOpen),
      n.reasonDraft ?? "",
      n.error ?? null,
      Boolean(n.busy),
    ]),
  );
}

/** Reconciles `notices` against a `PaneInfo` update and reports whether any rendered notice changed. */
export function applyPaneInfoToNotices(
  notices: Notice[],
  info: NoticePaneInfo,
): { notices: Notice[]; changed: boolean } {
  const next = ensurePanePermissionNotice(syncPanePermissionNotices(notices, info), info);
  return {
    notices: next,
    changed: noticesRenderSignature(next) !== noticesRenderSignature(notices),
  };
}

export const MAX_PENDING_PROMPT_HYDRATION_ATTEMPTS = 3;

export class PendingPromptHydrationTracker {
  private readonly inflight = new Map<number, number>();
  private readonly attempts = new Map<number, { promptId: number; count: number }>();

  begin(pane: number, promptId: number, maxAttempts = MAX_PENDING_PROMPT_HYDRATION_ATTEMPTS): boolean {
    if (this.inflight.get(pane) === promptId) return false;
    const prev = this.attempts.get(pane);
    const count = prev && prev.promptId === promptId ? prev.count : 0;
    if (count >= maxAttempts) return false;
    this.inflight.set(pane, promptId);
    this.attempts.set(pane, { promptId, count: count + 1 });
    return true;
  }

  finishSuccess(pane: number, promptId: number): void {
    if (this.inflight.get(pane) === promptId) {
      this.inflight.delete(pane);
    }
    const prev = this.attempts.get(pane);
    if (prev && prev.promptId === promptId) {
      this.attempts.set(pane, { promptId, count: MAX_PENDING_PROMPT_HYDRATION_ATTEMPTS });
    }
  }

  finishFailure(pane: number, promptId: number, errorMessage: string): void {
    if (this.inflight.get(pane) === promptId) {
      this.inflight.delete(pane);
    }
    if (isStalePermissionError(errorMessage)) {
      this.clearPane(pane);
      return;
    }
    if (errorMessage === "not connected" || errorMessage === "disconnected") {
      const prev = this.attempts.get(pane);
      if (prev && prev.promptId === promptId) {
        if (prev.count <= 1) this.attempts.delete(pane);
        else this.attempts.set(pane, { promptId, count: prev.count - 1 });
      }
    }
  }

  clearPane(pane: number): void {
    this.inflight.delete(pane);
    this.attempts.delete(pane);
  }

  clearAll(): void {
    this.inflight.clear();
    this.attempts.clear();
  }
}

export type HydratePendingPromptEnv = {
  capPendingPrompt: boolean;
  tracker: PendingPromptHydrationTracker;
  getEpoch: () => number;
  getNotices: () => Notice[];
  setNotices: (next: Notice[]) => void;
  getPaneInfo: (pane: number) => NoticePaneInfo | undefined;
  requestPendingPrompt: (pane: number) => Promise<{ PendingPrompt?: PendingPromptPayload | null }>;
  renderNotices: () => void;
};

export async function hydratePendingPrompt(
  pane: number,
  promptId: number,
  env: HydratePendingPromptEnv,
): Promise<void> {
  if (!env.capPendingPrompt) return;
  if (env.getNotices().some((x) => x.pane === pane && x.permission === promptId && hasVerbatimRequest(x.request))) {
    return;
  }
  if (!env.tracker.begin(pane, promptId)) return;
  const epoch = env.getEpoch();
  try {
    const r = await env.requestPendingPrompt(pane);
    if (env.getEpoch() !== epoch) return;
    env.tracker.finishSuccess(pane, promptId);
    const cur = env.getPaneInfo(pane);
    if (!isPaneAlive(cur) || (cur?.agent?.permission ?? null) !== promptId) return;
    const pending = (r?.PendingPrompt ?? null) as PendingPromptPayload | null;
    if (!pending) {
      const prev = env.getNotices();
      const next = prev.filter((x) => !(x.pane === pane && x.permission === promptId));
      if (next.length !== prev.length) {
        env.setNotices(next);
        env.renderNotices();
      }
      return;
    }
    if (pending.prompt !== promptId) return;
    const prev = env.getNotices();
    const next = applyPendingPrompt(prev, pending);
    env.setNotices(next);
    if (noticesRenderSignature(next) !== noticesRenderSignature(prev)) {
      env.renderNotices();
    }
  } catch (err) {
    if (env.getEpoch() !== epoch) return;
    const message = err instanceof Error ? err.message : String(err);
    env.tracker.finishFailure(pane, promptId, message);
    if (isStalePermissionError(message)) {
      const prev = env.getNotices();
      const next = prev.filter((x) => !(x.pane === pane && x.permission === promptId));
      if (next.length !== prev.length) {
        env.setNotices(next);
        env.renderNotices();
      }
    }
  }
}

export function isolateControlEvents(el: HTMLElement): void {
  const stop = (e: Event) => e.stopPropagation();
  el.addEventListener("click", stop);
  el.addEventListener("pointerdown", stop);
  el.addEventListener("keydown", stop);
}

export type NoticeRenderOptions = {
  capPermissionActions: boolean;
  onFocusPane: (pane: number) => void;
  onAnswer: (notice: Notice, action: WebPermissionAction, reason?: string) => void;
  onToggleReason: (notice: Notice, open: boolean) => void;
  onReasonDraftChange?: (notice: Notice, draft: string) => void;
  onValidationError?: (notice: Notice, error: string | null) => void;
  readOnly?: boolean;
};

export function renderNoticeElement(n: Notice, opts: NoticeRenderOptions): HTMLElement {
  const el = document.createElement("div");
  el.className = "notice";
  el.dataset.pane = String(n.pane);

  const title = document.createElement("div");
  title.className = "title";
  title.textContent = n.title;

  const body = document.createElement("div");
  body.className = "body";
  body.textContent = n.body;

  el.append(title, body);

  const errId = `notice-err-${n.pane}`;

  if (n.permission !== null) {
    const verbatim = trimmedVerbatimRequest(n.request);
    const hasVerbatim = verbatim !== null;

    if (hasVerbatim) {
      const pre = document.createElement("pre");
      pre.className = "notice-request";
      pre.textContent = verbatim;
      isolateControlEvents(pre);
      el.append(pre);
    } else {
      const missing = document.createElement("div");
      missing.className = "notice-request-missing";
      missing.textContent = "Exact tool command unavailable — inspect pane before approving";
      el.append(missing);
    }

    if (opts.readOnly) {
      const roNote = document.createElement("div");
      roNote.className = "notice-readonly-note";
      roNote.textContent = "Read-only share — approval disabled";
      el.append(roNote);
    } else {
      const actions = document.createElement("div");
      actions.className = "actions";
      isolateControlEvents(actions);

    const allowOnceBtn = document.createElement("button");
    allowOnceBtn.type = "button";
    allowOnceBtn.className = "allow";
    allowOnceBtn.textContent = "Allow once";
    allowOnceBtn.disabled = !hasVerbatim || Boolean(n.busy);
    allowOnceBtn.title = hasVerbatim
      ? "Allow this tool call once"
      : "Exact tool command unavailable — inspect pane before approving";
    isolateControlEvents(allowOnceBtn);
    allowOnceBtn.onclick = (e) => {
      e.stopPropagation();
      opts.onAnswer(n, "allow_once");
    };
    actions.append(allowOnceBtn);

    if (opts.capPermissionActions) {
      const allowSessionBtn = document.createElement("button");
      allowSessionBtn.type = "button";
      allowSessionBtn.className = "allow-session";
      allowSessionBtn.textContent = "Allow for session";
      allowSessionBtn.disabled = !hasVerbatim || Boolean(n.busy);
      allowSessionBtn.title = hasVerbatim
        ? "Allow this tool for the rest of the session"
        : "Exact tool command unavailable — inspect pane before approving";
      isolateControlEvents(allowSessionBtn);
      allowSessionBtn.onclick = (e) => {
        e.stopPropagation();
        opts.onAnswer(n, "allow_for_session");
      };
      actions.append(allowSessionBtn);
    }

    const denyBtn = document.createElement("button");
    denyBtn.type = "button";
    denyBtn.className = "deny";
    denyBtn.textContent = "Deny";
    denyBtn.disabled = Boolean(n.busy);
    isolateControlEvents(denyBtn);
    denyBtn.onclick = (e) => {
      e.stopPropagation();
      opts.onAnswer(n, "deny");
    };
    actions.append(denyBtn);

    if (opts.capPermissionActions) {
      const reasonToggleBtn = document.createElement("button");
      reasonToggleBtn.type = "button";
      reasonToggleBtn.className = "deny-reason";
      reasonToggleBtn.textContent = "Deny with reason";
      reasonToggleBtn.disabled = Boolean(n.busy);
      reasonToggleBtn.setAttribute("aria-expanded", String(Boolean(n.reasonOpen)));
      isolateControlEvents(reasonToggleBtn);
      reasonToggleBtn.onclick = (e) => {
        e.stopPropagation();
        opts.onToggleReason(n, !n.reasonOpen);
      };
      actions.append(reasonToggleBtn);
    }

      el.append(actions);

      if (opts.capPermissionActions && n.reasonOpen) {
        const form = document.createElement("form");
        form.className = "notice-reason-form";
        isolateControlEvents(form);

        const inputId = `notice-reason-${n.pane}`;
        const label = document.createElement("label");
        label.className = "visually-hidden";
        label.setAttribute("for", inputId);
        label.textContent = "Denial reason";

        const input = document.createElement("input");
        input.id = inputId;
        input.name = "reason";
        input.type = "text";
        input.className = "notice-reason-input";
        input.dataset.pane = String(n.pane);
        input.placeholder = "Tell the agent why…";
        input.setAttribute("enterkeyhint", "send");
        input.value = n.reasonDraft ?? "";
        input.disabled = Boolean(n.busy);
        if (n.error) {
          input.setAttribute("aria-invalid", "true");
          input.setAttribute("aria-describedby", errId);
        }
        isolateControlEvents(input);
        input.addEventListener("input", () => {
          n.reasonDraft = input.value;
          opts.onReasonDraftChange?.(n, input.value);
          if (n.error) {
            opts.onValidationError?.(n, null);
          }
        });
        input.addEventListener("keydown", (e: KeyboardEvent) => {
          e.stopPropagation();
          if (e.key === "Escape") {
            e.preventDefault();
            opts.onToggleReason(n, false);
          } else if (e.key === "Enter" && (e.isComposing || e.keyCode === 229)) {
            e.preventDefault();
          }
        });

        const sendBtn = document.createElement("button");
        sendBtn.type = "submit";
        sendBtn.className = "deny";
        sendBtn.textContent = "Send";
        sendBtn.disabled = Boolean(n.busy);
        isolateControlEvents(sendBtn);

        const cancelBtn = document.createElement("button");
        cancelBtn.type = "button";
        cancelBtn.className = "notice-reason-cancel";
        cancelBtn.textContent = "Cancel";
        cancelBtn.disabled = Boolean(n.busy);
        isolateControlEvents(cancelBtn);
        cancelBtn.onclick = (e) => {
          e.stopPropagation();
          opts.onToggleReason(n, false);
        };

        form.onsubmit = (e) => {
          e.preventDefault();
          e.stopPropagation();
          const check = sanitizeDenialReason(input.value);
          if (!check.ok) {
            opts.onValidationError?.(n, check.error);
            input.focus();
            return;
          }
          opts.onAnswer(n, "deny_with_reason", check.reason);
        };

        form.append(label, input, sendBtn, cancelBtn);
        el.append(form);
      }
    }
  }

  if (n.error) {
    const err = document.createElement("div");
    err.id = errId;
    err.className = "error";
    err.setAttribute("role", "alert");
    err.textContent = n.error;
    el.append(err);
  }

  el.onclick = () => opts.onFocusPane(n.pane);
  return el;
}
