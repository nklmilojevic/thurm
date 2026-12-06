import { describe, expect, test } from "bun:test";
import {
  MAX_DENIAL_REASON_BYTES,
  type Notice,
  type NoticePaneInfo,
  type WebPermissionAction,
  PendingPromptHydrationTracker,
  addNotice,
  applyPaneInfoToNotices,
  applyPendingPrompt,
  buildInterruptRequest,
  buildPermissionAnswerRequest,
  ensurePanePermissionNotice,
  hasVerbatimRequest,
  hydratePendingPrompt,
  isStalePermissionError,
  renderNoticeElement,
  sanitizeDenialReason,
  syncAllPanePermissionNotices,
  syncPanePermissionNotices,
  trimmedVerbatimRequest,
  withdrawExitedPaneNotices,
  withdrawPaneReadNotices,
} from "./notices";

const notice = (pane: number, body: string, permission: number | null = null): Notice => ({
  pane,
  title: "Claude Code",
  body,
  permission,
});

describe("notice list basics", () => {
  test("one agent prompt leaves one notice, the one with Approve and Deny", () => {
    // As the daemon sends them: the screen, then the hook's permission prompt, then the agent's
    // own notification, while the prompt (7) is still showing.
    let list = addNotice([], notice(1, "approve Bash: cargo test"), null);
    list = addNotice(list, notice(1, "approve Bash: cargo test", 7), 7);
    list = addNotice(list, notice(1, "Claude needs your permission"), 7);
    expect(list).toEqual([notice(1, "approve Bash: cargo test", 7)]);
  });

  test("a newer notice replaces the pane's older one", () => {
    let list = addNotice([], notice(1, "is waiting for your input"), null);
    list = addNotice(list, notice(1, "finished after 2m"), null);
    expect(list).toEqual([notice(1, "finished after 2m")]);
  });

  test("once its prompt is gone, a permission notice gives way", () => {
    // Answered on the Mac: the pane shows no prompt, and the turn ends.
    let list = addNotice([], notice(1, "approve Bash: ls", 7), 7);
    list = addNotice(list, notice(1, "finished after 5s"), null);
    expect(list).toEqual([notice(1, "finished after 5s")]);
  });

  test("a new permission prompt replaces the old one", () => {
    let list = addNotice([], notice(1, "approve Bash: ls", 7), 7);
    list = addNotice(list, notice(1, "approve Edit: main.rs", 8), 8);
    expect(list).toEqual([notice(1, "approve Edit: main.rs", 8)]);
  });

  test("other panes' notices stay, newest first", () => {
    let list = addNotice([], notice(1, "approve Bash: ls", 7), 7);
    list = addNotice(list, notice(2, "finished"), null);
    list = addNotice(list, notice(3, "Build done"), null);
    expect(list.map((n) => n.pane)).toEqual([3, 2, 1]);
  });
});

describe("verbatim request & denial reason sanitization", () => {
  test("trimmedVerbatimRequest rejects null, undefined, empty, and whitespace-only strings", () => {
    expect(trimmedVerbatimRequest(undefined)).toBeNull();
    expect(trimmedVerbatimRequest(null)).toBeNull();
    expect(trimmedVerbatimRequest("")).toBeNull();
    expect(trimmedVerbatimRequest("   \n\t  ")).toBeNull();
    expect(hasVerbatimRequest("   \n  ")).toBe(false);

    expect(trimmedVerbatimRequest("  Bash: git status  \n")).toBe("Bash: git status");
    expect(hasVerbatimRequest("  Bash: git status  \n")).toBe(true);
  });

  test("sanitizeDenialReason normalizes CR/LF, trims, rejects C0+C1 controls, and enforces 4096 UTF-8 bytes", () => {
    expect(sanitizeDenialReason("  line1\r\nline2\nline3\r  ")).toEqual({
      ok: true,
      reason: "line1 line2 line3",
    });

    expect(sanitizeDenialReason("").ok).toBe(false);
    expect(sanitizeDenialReason("   \r\n\t ").ok).toBe(false);
    // \t is C0 0x09 -> rejected by char::is_control()
    expect(sanitizeDenialReason("use\trg").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u0000null").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u0007bell").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u001besc").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u007fdel").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u0080c1").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u0085nel").ok).toBe(false);
    expect(sanitizeDenialReason("bad\u009fapc").ok).toBe(false);

    // 4096 UTF-8 bytes boundary with 4-byte emoji ("😀" = 4 bytes)
    const exactAscii = "a".repeat(MAX_DENIAL_REASON_BYTES);
    expect(sanitizeDenialReason(exactAscii)).toEqual({ ok: true, reason: exactAscii });
    expect(sanitizeDenialReason("a".repeat(MAX_DENIAL_REASON_BYTES + 1)).ok).toBe(false);

    const exactEmoji = "😀".repeat(MAX_DENIAL_REASON_BYTES / 4);
    expect(sanitizeDenialReason(exactEmoji)).toEqual({ ok: true, reason: exactEmoji });
    expect(sanitizeDenialReason(`${exactEmoji}x`).ok).toBe(false);
  });
});

describe("permission & interrupt request builders", () => {
  test("verbatim-only Allow guard blocks AllowOnce and AllowForSession without verbatim request", () => {
    expect(
      buildPermissionAnswerRequest({
        pane: 5,
        prompt: 11,
        action: "allow_once",
        capPermissionActions: true,
        hasVerbatimRequest: false,
      }).ok,
    ).toBe(false);

    expect(
      buildPermissionAnswerRequest({
        pane: 5,
        prompt: 11,
        action: "allow_for_session",
        capPermissionActions: true,
        hasVerbatimRequest: false,
      }).ok,
    ).toBe(false);

    // Deny and DenyWithReason stay allowed even without verbatim request.
    expect(
      buildPermissionAnswerRequest({
        pane: 5,
        prompt: 11,
        action: "deny",
        capPermissionActions: true,
        hasVerbatimRequest: false,
      }),
    ).toEqual({
      ok: true,
      request: { AnswerPermissionWith: { pane: 5, prompt: 11, action: "Deny" } },
    });

    expect(
      buildPermissionAnswerRequest({
        pane: 5,
        prompt: 11,
        action: "deny_with_reason",
        reason: "use\nrg",
        capPermissionActions: true,
        hasVerbatimRequest: false,
      }),
    ).toEqual({
      ok: true,
      request: {
        AnswerPermissionWith: {
          pane: 5,
          prompt: 11,
          action: { DenyWithReason: { reason: "use rg" } },
        },
      },
    });
  });

  test("refuses silent downgrade of AllowForSession and DenyWithReason when capPermissionActions is false", () => {
    expect(
      buildPermissionAnswerRequest({
        pane: 3,
        prompt: 9,
        action: "allow_for_session",
        capPermissionActions: false,
        hasVerbatimRequest: true,
      }).ok,
    ).toBe(false);

    expect(
      buildPermissionAnswerRequest({
        pane: 3,
        prompt: 9,
        action: "deny_with_reason",
        reason: "no",
        capPermissionActions: false,
        hasVerbatimRequest: true,
      }).ok,
    ).toBe(false);

    // Legacy fallback works only for plain allow_once (with verbatim) and deny.
    expect(
      buildPermissionAnswerRequest({
        pane: 3,
        prompt: 9,
        action: "allow_once",
        capPermissionActions: false,
        hasVerbatimRequest: true,
      }),
    ).toEqual({
      ok: true,
      request: { AnswerPermission: { pane: 3, prompt: 9, allow: true } },
    });

    expect(
      buildPermissionAnswerRequest({
        pane: 3,
        prompt: 9,
        action: "deny",
        capPermissionActions: false,
        hasVerbatimRequest: false,
      }),
    ).toEqual({
      ok: true,
      request: { AnswerPermission: { pane: 3, prompt: 9, allow: false } },
    });
  });

  test("buildInterruptRequest enforces capAgentInterrupt", () => {
    expect(buildInterruptRequest(7, false).ok).toBe(false);
    expect(buildInterruptRequest(7, true)).toEqual({
      ok: true,
      request: { InterruptAgent: { pane: 7 } },
    });
  });
});

describe("permission notice lifecycle & PaneRead invariant", () => {
  test("preserves cached verbatim request for same (pane, permission) across subsequent updates without request", () => {
    let list = addNotice(
      [],
      {
        pane: 1,
        title: "Claude Code",
        body: "Needs permission",
        permission: 42,
        request: "Bash: cargo test",
        reasonOpen: true,
        reasonDraft: "draft",
      },
      42,
    );

    // Follow-up Notify omits request or sets request=null for the same prompt ID.
    list = addNotice(
      list,
      {
        pane: 1,
        title: "Claude Code",
        body: "AI summary",
        permission: 42,
        request: null,
      },
      42,
    );
    expect(list).toHaveLength(1);
    expect(list[0].request).toBe("Bash: cargo test");
    expect(list[0].reasonOpen).toBe(true);
    expect(list[0].reasonDraft).toBe("draft");

    // GetPendingPrompt with null request also must not clobber existing verbatim request.
    list = applyPendingPrompt(list, {
      pane: 1,
      prompt: 42,
      title: "Claude Code",
      body: "Summary",
      request: null,
    });
    expect(list[0].request).toBe("Bash: cargo test");

    // A new prompt ID replaces cleanly and clears stale request.
    list = addNotice(
      list,
      {
        pane: 1,
        title: "Claude Code",
        body: "Next prompt",
        permission: 43,
        request: null,
      },
      43,
    );
    expect(list).toHaveLength(1);
    expect(list[0].permission).toBe(43);
    expect(list[0].request).toBeNull();
  });

  test("PaneRead withdraws non-permission notices while retaining active permission notices", () => {
    let list: Notice[] = [
      { pane: 1, title: "Claude", body: "Needs permission", permission: 7, request: "Bash: ls" },
      { pane: 2, title: "Codex", body: "Finished turn", permission: null },
      { pane: 3, title: "Claude", body: "Stale permission", permission: 9, request: "Edit: a.rs" },
    ];

    // Pane 1 is focused/typed in (PaneRead), while prompt 7 is still active in infos.
    list = withdrawPaneReadNotices(list, 1, 7);
    expect(list.map((n) => n.pane)).toEqual([1, 2, 3]);

    // Pane 2 has non-permission notice -> withdrawn on PaneRead.
    list = withdrawPaneReadNotices(list, 2, null);
    expect(list.map((n) => n.pane)).toEqual([1, 3]);

    // Pane 3's prompt is no longer active -> withdrawn on PaneRead.
    list = withdrawPaneReadNotices(list, 3, null);
    expect(list.map((n) => n.pane)).toEqual([1]);
  });

  test("PaneRead before PaneInfo preserves NotifyPrompt verbatim request and PaneInfo confirms/restores it", () => {
    // 1. NotifyPrompt arrives while infos still has permission: null.
    let list = addNotice(
      [],
      {
        pane: 7,
        title: "Claude",
        body: "Needs permission",
        permission: 42,
        request: "Bash: rm -rf /tmp/test",
      },
      null,
    );
    expect(list).toHaveLength(1);
    expect(list[0].awaitingPaneInfo).toBe(true);

    // 2. PaneRead arrives before PaneInfo sets agent.permission -> must NOT purge NotifyPrompt!
    list = withdrawPaneReadNotices(list, 7, null);
    expect(list).toHaveLength(1);
    expect(list[0].permission).toBe(42);
    expect(list[0].request).toBe("Bash: rm -rf /tmp/test");

    // 3. PaneInfo(permission: 42) confirms notice and clears awaitingPaneInfo.
    const pane42 = { id: 7, alive: true, agent: { name: "Claude", permission: 42 } };
    list = syncPanePermissionNotices(list, pane42);
    list = ensurePanePermissionNotice(list, pane42);
    expect(list).toHaveLength(1);
    expect(list[0].request).toBe("Bash: rm -rf /tmp/test");
    expect(list[0].awaitingPaneInfo).toBeUndefined();

    // 4. Subsequent PaneInfo(permission: null) withdraws it, and PaneInfo(permission: 43) ensures new notice.
    list = syncPanePermissionNotices(list, { id: 7, alive: true, agent: { permission: null } });
    expect(list).toHaveLength(0);
    list = ensurePanePermissionNotice(list, {
      id: 7,
      alive: true,
      agent: { name: "Claude", message: "Needs approval", permission: 43 },
    });
    expect(list).toHaveLength(1);
    expect(list[0].permission).toBe(43);
  });

  test("withdraws permission notices strictly on PaneInfo (cleared/changed/!alive), PaneClosed, PaneExited", () => {
    const initial: Notice[] = [
      { pane: 1, title: "Claude", body: "perm 7", permission: 7, request: "Bash: ls" },
      { pane: 2, title: "Claude", body: "done", permission: null },
    ];

    // Matching PaneInfo retains permission notice.
    expect(
      syncPanePermissionNotices(initial, { id: 1, alive: true, agent: { permission: 7 } }).map((n) => n.pane),
    ).toEqual([1, 2]);

    // Changed permission ID withdraws old permission notice.
    expect(
      syncPanePermissionNotices(initial, { id: 1, alive: true, agent: { permission: 8 } }).map((n) => n.pane),
    ).toEqual([2]);

    // Cleared permission ID withdraws permission notice while keeping non-permission notices.
    expect(
      syncPanePermissionNotices(initial, { id: 1, alive: true, agent: { permission: null } }).map((n) => n.pane),
    ).toEqual([2]);
    expect(
      syncPanePermissionNotices(initial, { id: 2, alive: true, agent: { permission: null } }).map((n) => n.pane),
    ).toEqual([1, 2]);

    // !alive withdraws permission notice.
    expect(
      syncPanePermissionNotices(initial, { id: 1, alive: false, agent: { permission: 7 } }).map((n) => n.pane),
    ).toEqual([2]);

    // PaneExited withdraws permission notice.
    expect(withdrawExitedPaneNotices(initial, 1).map((n) => n.pane)).toEqual([2]);

    // syncAllPanePermissionNotices drops panes missing from ListPanes or with !alive/changed ID.
    const map = new Map([
      [1, { id: 1, alive: true, agent: { permission: 7 } }],
      [2, { id: 2, alive: true, agent: { permission: null } }],
    ]);
    expect(syncAllPanePermissionNotices(initial, map).map((n) => n.pane)).toEqual([1, 2]);
    map.set(1, { id: 1, alive: true, agent: { permission: null } });
    expect(syncAllPanePermissionNotices(initial, map).map((n) => n.pane)).toEqual([2]);
  });

  test("isStalePermissionError detects daemon stale prompt errors", () => {
    expect(isStalePermissionError("that permission prompt is no longer showing")).toBe(true);
    expect(isStalePermissionError("no such pane: 7")).toBe(true);
    expect(isStalePermissionError("pane input belongs to an attached terminal")).toBe(false);
  });
});

describe("notice DOM rendering & focus isolation (stopPropagation)", () => {
  type Listener = (e: StubEvent) => void;
  type StubEvent = {
    type: string;
    key?: string;
    isComposing?: boolean;
    keyCode?: number;
    propagationStopped: boolean;
    defaultPrevented: boolean;
    stopPropagation: () => void;
    preventDefault: () => void;
  };
  type StubEl = {
    tagName: string;
    id: string;
    name: string;
    type: string;
    className: string;
    dataset: Record<string, string>;
    attributes: Record<string, string>;
    children: StubEl[];
    parent: StubEl | null;
    disabled: boolean;
    value: string;
    placeholder: string;
    title: string;
    textContent: string;
    listeners: Record<string, Listener[]>;
    onclick: ((e: StubEvent) => void) | null;
    onsubmit: ((e: StubEvent) => void) | null;
    focused: boolean;
    setAttribute: (k: string, v: string) => void;
    addEventListener: (type: string, fn: Listener) => void;
    append: (...nodes: Array<StubEl | string>) => void;
    focus: () => void;
    dispatch: (type: string, extra?: Partial<StubEvent>) => StubEvent;
  };

  const makeEvent = (type: string, extra: Partial<StubEvent> = {}): StubEvent => {
    const ev: StubEvent = {
      type,
      propagationStopped: false,
      defaultPrevented: false,
      stopPropagation: () => {
        ev.propagationStopped = true;
      },
      preventDefault: () => {
        ev.defaultPrevented = true;
      },
      ...extra,
    };
    return ev;
  };

  const makeEl = (tag: string): StubEl => {
    const el: StubEl = {
      tagName: tag.toUpperCase(),
      id: "",
      name: "",
      type: "",
      className: "",
      dataset: {},
      attributes: {},
      children: [],
      parent: null,
      disabled: false,
      value: "",
      placeholder: "",
      title: "",
      textContent: "",
      listeners: {},
      onclick: null,
      onsubmit: null,
      focused: false,
      setAttribute: (k, v) => {
        el.attributes[k] = v;
      },
      addEventListener: (type, fn) => {
        (el.listeners[type] ??= []).push(fn);
      },
      append: (...nodes) => {
        for (const n of nodes) {
          if (typeof n !== "string") {
            n.parent = el;
            el.children.push(n);
          }
        }
      },
      focus: () => {
        el.focused = true;
      },
      dispatch: (type, extra = {}) => {
        const ev = makeEvent(type, extra);
        let cur: StubEl | null = el;
        while (cur) {
          for (const fn of cur.listeners[type] ?? []) fn(ev);
          if (type === "click") cur.onclick?.(ev);
          if (type === "submit") cur.onsubmit?.(ev);
          if (ev.propagationStopped) break;
          cur = cur.parent;
        }
        return ev;
      },
    };
    return el;
  };

  const findAll = (root: StubEl, pred: (el: StubEl) => boolean, out: StubEl[] = []): StubEl[] => {
    if (pred(root)) out.push(root);
    for (const c of root.children) findAll(c, pred, out);
    return out;
  };

  const withStubDocument = (fn: () => void) => {
    const prevDoc = (globalThis as { document?: unknown }).document;
    (globalThis as { document?: unknown }).document = {
      createElement: (tag: string) => makeEl(tag),
      createTextNode: (t: string) => t,
    };
    try {
      fn();
    } finally {
      if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
      else (globalThis as { document?: unknown }).document = prevDoc;
    }
  };

  test("disables Allow buttons when verbatim request is missing and omits extended buttons on legacy daemons", () => {
    withStubDocument(() => {
      const cardNoVerbatim = renderNoticeElement(
        { pane: 1, title: "Claude", body: "Needs input", permission: 7, request: null },
        {
          capPermissionActions: true,
          onFocusPane: () => {},
          onAnswer: () => {},
          onToggleReason: () => {},
        },
      ) as unknown as StubEl;

      const btns = findAll(cardNoVerbatim, (e) => e.tagName === "BUTTON");
      const allowOnce = btns.find((b) => b.className === "allow")!;
      const allowSession = btns.find((b) => b.className === "allow-session")!;
      const deny = btns.find((b) => b.className === "deny")!;
      const denyReason = btns.find((b) => b.className === "deny-reason")!;

      expect(allowOnce.disabled).toBe(true);
      expect(allowSession.disabled).toBe(true);
      expect(deny.disabled).toBe(false);
      expect(denyReason.disabled).toBe(false);
      expect(findAll(cardNoVerbatim, (e) => e.className === "notice-request-missing")).toHaveLength(1);
      expect(findAll(cardNoVerbatim, (e) => e.className === "notice-request")).toHaveLength(0);

      // Legacy daemon without capPermissionActions omits Allow for session & Deny with reason.
      const legacyCard = renderNoticeElement(
        { pane: 1, title: "Claude", body: "Needs input", permission: 7, request: "Bash: ls" },
        {
          capPermissionActions: false,
          onFocusPane: () => {},
          onAnswer: () => {},
          onToggleReason: () => {},
        },
      ) as unknown as StubEl;
      const legacyBtns = findAll(legacyCard, (e) => e.tagName === "BUTTON");
      expect(legacyBtns.map((b) => b.className)).toEqual(["allow", "deny"]);
      expect(legacyBtns[0].disabled).toBe(false);
    });
  });

  test("inline Deny with reason form isolates focus (stopPropagation), validates, and handles Escape/IME", () => {
    withStubDocument(() => {
      let focusedPaneCalls = 0;
      const answers: Array<{ action: WebPermissionAction; reason?: string }> = [];
      const toggles: boolean[] = [];
      const validationErrors: Array<string | null> = [];

      const n: Notice = {
        pane: 4,
        title: "Claude Code",
        body: "Needs permission",
        permission: 99,
        request: "Bash: rm -rf /tmp/x",
        reasonOpen: true,
        reasonDraft: "",
      };

      const card = renderNoticeElement(n, {
        capPermissionActions: true,
        onFocusPane: () => {
          focusedPaneCalls++;
        },
        onAnswer: (_notice, action, reason) => {
          answers.push({ action, reason });
        },
        onToggleReason: (_notice, open) => {
          toggles.push(open);
        },
        onValidationError: (_notice, err) => {
          validationErrors.push(err);
        },
      }) as unknown as StubEl;

      const form = findAll(card, (e) => e.tagName === "FORM")[0];
      const input = findAll(card, (e) => e.tagName === "INPUT")[0];
      const sendBtn = findAll(form, (e) => e.type === "submit")[0];
      const cancelBtn = findAll(form, (e) => e.className === "notice-reason-cancel")[0];
      const allowBtn = findAll(card, (e) => e.className === "allow")[0];
      const pre = findAll(card, (e) => e.className === "notice-request")[0];

      // Interacting with pre, buttons, form, input must NEVER bubble to card.onclick (focusPane).
      pre.dispatch("pointerdown");
      pre.dispatch("click");
      input.dispatch("pointerdown");
      input.dispatch("click");
      input.dispatch("keydown", { key: "a" });
      form.dispatch("click");
      sendBtn.dispatch("pointerdown");
      cancelBtn.dispatch("pointerdown");
      allowBtn.dispatch("click");
      expect(focusedPaneCalls).toBe(0);
      expect(answers).toEqual([{ action: "allow_once", reason: undefined }]);

      // IME composition Enter must be ignored cleanly.
      const imeEv = input.dispatch("keydown", { key: "Enter", isComposing: true });
      expect(imeEv.defaultPrevented).toBe(true);
      expect(imeEv.propagationStopped).toBe(true);

      // Escape closes the inline reason form without bubbling.
      const escEv = input.dispatch("keydown", { key: "Escape" });
      expect(escEv.defaultPrevented).toBe(true);
      expect(escEv.propagationStopped).toBe(true);
      expect(toggles).toEqual([false]);

      // Invalid submission (empty or C0 control char) fails inline and keeps focus on input.
      input.value = "bad\u001b";
      form.dispatch("submit");
      expect(validationErrors).toEqual(["Denial reason cannot contain control characters."]);
      expect(input.focused).toBe(true);
      expect(answers).toHaveLength(1);

      // Valid submission normalizes newlines and passes sanitized reason.
      input.value = "  use\nrg instead  ";
      form.dispatch("submit");
      expect(answers).toEqual([
        { action: "allow_once", reason: undefined },
        { action: "deny_with_reason", reason: "use rg instead" },
      ]);
      expect(focusedPaneCalls).toBe(0);

      // Clicking Cancel stops propagation and toggles closed.
      cancelBtn.dispatch("click");
      expect(toggles).toEqual([false, false]);
      expect(focusedPaneCalls).toBe(0);

      // Clicking the card body outside controls DOES focus the pane.
      card.dispatch("click");
      expect(focusedPaneCalls).toBe(1);
    });
  });
});

describe("PendingPromptHydrationTracker & unchanged PaneInfo render stability", () => {
  test("retries transient GetPendingPrompt errors up to 3 attempts and resets on prompt change or disconnect", async () => {
    const tracker = new PendingPromptHydrationTracker();
    let epoch = 1;
    let notices: Notice[] = [
      { pane: 7, title: "Claude", body: "Needs permission", permission: 42, request: null },
    ];
    let info: NoticePaneInfo = { id: 7, alive: true, agent: { name: "Claude", permission: 42 } };
    let renderCalls = 0;
    let rpcCalls = 0;
    let outcome: "fail-transient" | "fail-disconnected" | "ok" = "fail-disconnected";

    const runHydrate = () =>
      hydratePendingPrompt(7, 42, {
        capPendingPrompt: true,
        tracker,
        getEpoch: () => epoch,
        getNotices: () => notices,
        setNotices: (next) => {
          notices = next;
        },
        getPaneInfo: () => info,
        requestPendingPrompt: async () => {
          rpcCalls++;
          if (outcome === "fail-disconnected") throw new Error("not connected");
          if (outcome === "fail-transient") throw new Error("request timed out");
          return {
            PendingPrompt: {
              pane: 7,
              prompt: info.agent!.permission!,
              title: "Claude",
              body: "Needs Bash",
              request: "Bash: cargo test",
            },
          };
        },
        renderNotices: () => {
          renderCalls++;
        },
      });

    // "not connected" clears inflight without consuming retry budget.
    await runHydrate();
    expect(rpcCalls).toBe(1);

    // Transient RPC failures retry up to 3 attempts, then succeed on attempt #3.
    outcome = "fail-transient";
    await runHydrate();
    await runHydrate();
    expect(rpcCalls).toBe(3);

    outcome = "ok";
    await runHydrate();
    expect(rpcCalls).toBe(4);
    expect(notices[0].request).toBe("Bash: cargo test");
    expect(renderCalls).toBe(1);

    // Exhausting all 3 transient attempts stops further retries for the same prompt ID.
    notices = [{ pane: 7, title: "Claude", body: "Needs permission", permission: 43, request: null }];
    info = { id: 7, alive: true, agent: { name: "Claude", permission: 43 } };
    for (let i = 0; i < 5; i++) {
      await hydratePendingPrompt(7, 43, {
        capPendingPrompt: true,
        tracker,
        getEpoch: () => epoch,
        getNotices: () => notices,
        setNotices: (next) => {
          notices = next;
        },
        getPaneInfo: () => info,
        requestPendingPrompt: async () => {
          rpcCalls++;
          throw new Error("rpc timeout");
        },
        renderNotices: () => {
          renderCalls++;
        },
      });
    }
    expect(rpcCalls).toBe(7); // 4 prior + 3 bounded attempts for prompt 43

    // Disconnect (clearAll) / prompt change resets retry budget.
    tracker.clearAll();
    epoch++;
    await hydratePendingPrompt(7, 43, {
      capPendingPrompt: true,
      tracker,
      getEpoch: () => epoch,
      getNotices: () => notices,
      setNotices: (next) => {
        notices = next;
      },
      getPaneInfo: () => info,
      requestPendingPrompt: async () => {
        rpcCalls++;
        return {
          PendingPrompt: { pane: 7, prompt: 43, title: "Claude", body: "Needs Bash", request: "Bash: ls" },
        };
      },
      renderNotices: () => {
        renderCalls++;
      },
    });
    expect(rpcCalls).toBe(8);
    expect(notices[0].request).toBe("Bash: ls");
  });

  test("unchanged PaneInfo does not rebuild #notices DOM buttons", () => {
    let notices = addNotice(
      [],
      {
        pane: 5,
        title: "Claude",
        body: "Needs permission",
        permission: 99,
        request: "Bash: git status",
      },
      null,
    );

    const prevDocument = (globalThis as { document?: unknown }).document;
    const makeEl = (tagName: string) => {
      const el: any = {
        tagName: tagName.toUpperCase(),
        className: "",
        dataset: {},
        children: [],
        parent: null,
        setAttribute: () => {},
        addEventListener: () => {},
        append: (...nodes: any[]) => {
          for (const n of nodes) {
            if (typeof n !== "string") {
              n.parent = el;
              el.children.push(n);
            }
          }
        },
        replaceChildren: (...nodes: any[]) => {
          for (const c of el.children) c.parent = null;
          el.children = [];
          el.append(...nodes);
        },
      };
      return el;
    };
    (globalThis as { document?: unknown }).document = { createElement: makeEl };

    try {
      const container = makeEl("div");
      let renderCount = 0;
      const renderIntoContainer = () => {
        renderCount++;
        const cards = notices.map((n) =>
          renderNoticeElement(n, {
            capPermissionActions: true,
            onFocusPane: () => {},
            onAnswer: () => {},
            onToggleReason: () => {},
          }),
        );
        container.replaceChildren(...cards);
      };

      renderIntoContainer();
      const findAllowBtn = (node: any): any => {
        if (node.className === "allow") return node;
        for (const c of node.children ?? []) {
          const found = findAllowBtn(c);
          if (found) return found;
        }
        return null;
      };
      const initialAllowBtn = findAllowBtn(container);
      expect(initialAllowBtn).not.toBeNull();
      expect(renderCount).toBe(1);

      // 1. First PaneInfo confirms permission 99 (clears internal awaitingPaneInfo) -> must NOT rebuild DOM!
      const res1 = applyPaneInfoToNotices(notices, { id: 5, alive: true, agent: { name: "Claude", permission: 99 } });
      notices = res1.notices;
      expect(res1.changed).toBe(false);
      if (res1.changed) renderIntoContainer();

      // 2. Repeated PaneInfo ticks for same or unrelated panes -> must NOT detach/recreate allow button!
      const res2 = applyPaneInfoToNotices(notices, { id: 5, alive: true, agent: { name: "Claude", permission: 99 } });
      notices = res2.notices;
      if (res2.changed) renderIntoContainer();

      const res3 = applyPaneInfoToNotices(notices, { id: 6, alive: true, agent: { name: "Codex", permission: null } });
      notices = res3.notices;
      if (res3.changed) renderIntoContainer();

      expect(renderCount).toBe(1);
      expect(findAllowBtn(container)).toBe(initialAllowBtn);

      // 3. Clearing permission on pane 5 DOES change notices and triggers re-render.
      const res4 = applyPaneInfoToNotices(notices, { id: 5, alive: true, agent: { name: "Claude", permission: null } });
      notices = res4.notices;
      expect(res4.changed).toBe(true);
      if (res4.changed) renderIntoContainer();
      expect(renderCount).toBe(2);
      expect(container.children).toHaveLength(0);
    } finally {
      if (prevDocument === undefined) {
        delete (globalThis as { document?: unknown }).document;
      } else {
        (globalThis as { document?: unknown }).document = prevDocument;
      }
    }
  });
});
