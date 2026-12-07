import { describe, expect, test } from "bun:test";
import {
  type PeerPresence,
  type ShareSessionState,
  buildWebSocketUrl,
  checkNewBundle,
  defaultOwnerShareState,
  formatShareCountdown,
  isShareReadOnly,
  parseShareUrl,
  renderPresenceOverlay,
  renderShareBanner,
  resolveOwnerShareState,
  sanitizeControlReasonInput,
  shouldVisibilityReconnect,
} from "./share";

class FakeElement {
  tagName: string;
  className = "";
  hidden = false;
  textContent = "";
  value = "";
  type = "";
  placeholder = "";
  maxLength = 0;
  disabled = false;
  style: Record<string, string> = {};
  attrs = new Map<string, string>();
  children: FakeElement[] = [];
  onclick: (() => void) | null = null;
  oninput: (() => void) | null = null;

  constructor(tag: string) {
    this.tagName = tag.toUpperCase();
  }
  setAttribute(k: string, v: string) {
    this.attrs.set(k, v);
  }
  append(...nodes: FakeElement[]) {
    this.children.push(...nodes);
  }
  replaceChildren(...nodes: FakeElement[]) {
    this.children = [...nodes];
  }
  findAll(predicate: (el: FakeElement) => boolean): FakeElement[] {
    const out: FakeElement[] = [];
    if (predicate(this)) out.push(this);
    for (const c of this.children) out.push(...c.findAll(predicate));
    return out;
  }
}

function withFakeDoc<T>(fn: () => T): T {
  const prevDoc = (globalThis as { document?: unknown }).document;
  (globalThis as { document?: unknown }).document = {
    createElement: (tag: string) => new FakeElement(tag),
  };
  try {
    return fn();
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
  }
}

describe("share URL parsing and fragment scrubbing", () => {
  test("parses /s/<share_id>#<secret> and scrubs #secret immediately via history.replaceState", () => {
    const shareId = "AbCdEf0123456789_-abcd";
    const secret = "0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE";
    const calls: Array<{ data: unknown; unused: string; url?: string | URL | null }> = [];
    const parsed = parseShareUrl(
      { pathname: `/s/${shareId}`, search: "?foo=1", hash: `#${secret}` },
      {
        replaceState: (data, unused, url) => calls.push({ data, unused, url }),
      },
    );
    expect(parsed).toEqual({ isShare: true, shareId, secret });
    expect(calls).toEqual([{ data: null, unused: "", url: `/s/${shareId}?foo=1` }]);
  });

  test("ignores non-share paths without calling replaceState", () => {
    let called = false;
    const parsed = parseShareUrl(
      { pathname: "/", hash: "#something" },
      { replaceState: () => { called = true; } },
    );
    expect(parsed).toEqual({ isShare: false, shareId: null, secret: null });
    expect(called).toBe(false);
  });

  test("rejects malformed share IDs", () => {
    const parsed = parseShareUrl({ pathname: "/s/too-short", hash: "#0123456789abcdefghijklmnopqrstuvwxyz_-ABCDE" });
    expect(parsed).toEqual({ isShare: false, shareId: null, secret: null });
  });

  test("rejects malformed share fragment secrets while still scrubbing the URL hash", () => {
    const shareId = "AbCdEf0123456789_-abcd";
    for (const badHash of ["", "#bad", "#too-short", `#${"a".repeat(44)}`, `#${"a".repeat(42)}!`]) {
      const calls: Array<{ url?: string | URL | null }> = [];
      const parsed = parseShareUrl(
        { pathname: `/s/${shareId}`, hash: badHash },
        { replaceState: (_data, _unused, url) => calls.push({ url }) },
      );
      expect(parsed).toEqual({ isShare: true, shareId, secret: null });
      expect(calls).toEqual([{ url: `/s/${shareId}` }]);
    }
  });

  test("buildWebSocketUrl appends share_id only and never secret", () => {
    expect(buildWebSocketUrl("wss://host.ts.net/v1/connect", null)).toBe("wss://host.ts.net/v1/connect");
    expect(buildWebSocketUrl("wss://host.ts.net/v1/connect", "AbCdEf0123456789_-abcd")).toBe(
      "wss://host.ts.net/v1/connect?share_id=AbCdEf0123456789_-abcd",
    );
  });
});

describe("checkNewBundle guards", () => {
  test("skips reload check in share mode and when response is not ok (e.g. 403)", async () => {
    let fetched = 0;
    const shareResult = await checkNewBundle(true, "/assets/app-123.js", async () => {
      fetched++;
      return { ok: true, text: async () => "<html></html>" };
    });
    expect(shareResult).toBe(false);
    expect(fetched).toBe(0);

    const forbiddenResult = await checkNewBundle(false, "/assets/app-123.js", async () => ({
      ok: false,
      text: async () => "forbidden",
    }));
    expect(forbiddenResult).toBe(false);

    const sameBundle = await checkNewBundle(false, "/assets/app-123.js", async () => ({
      ok: true,
      text: async () => '<script src="/assets/app-123.js"></script>',
    }));
    expect(sameBundle).toBe(false);

    const upgradedBundle = await checkNewBundle(false, "/assets/app-123.js", async () => ({
      ok: true,
      text: async () => '<script src="/assets/app-999.js"></script>',
    }));
    expect(upgradedBundle).toBe(true);
  });
});

describe("presence and banner safe DOM rendering (XSS inertness)", () => {
  test("renders peer labels strictly via textContent so HTML/XSS payloads remain inert", () => {
    withFakeDoc(() => {
      const xss = '<img src=x onerror="alert(1)"><script>evil()</script>';
      const container = new FakeElement("div");
      const peers: PeerPresence[] = [
        { peer_id: 1, label: "owner", color_index: 0, interactive: true, is_share: false, col: 1, row: 1 },
        { peer_id: 2, label: xss, color_index: 3, interactive: false, is_share: true, col: 4, row: 2 },
      ];
      renderPresenceOverlay(container as unknown as HTMLElement, peers, {
        selfPeerId: 1,
        cellW: 8,
        cellH: 16,
        maxCols: 80,
        maxRows: 24,
      });
      expect(container.hidden).toBe(false);
      // Owner (selfPeerId) was filtered out; only peer 2 rendered.
      const names = container.findAll((el) => el.className === "presence-name");
      expect(names.length).toBe(1);
      expect(names[0].textContent).toBe(xss);
      expect(names[0].children.length).toBe(0);

      const tags = container.findAll((el) => el.className === "presence-cursor-tag");
      expect(tags.length).toBe(1);
      expect(tags[0].textContent).toBe(xss);
      expect(tags[0].children.length).toBe(0);

      const cursors = container.findAll((el) => el.className === "presence-cursor");
      expect(cursors[0].style.left).toBe("32px");
      expect(cursors[0].style.top).toBe("32px");
    });
  });

  test("renderShareBanner shows countdown, read-only badge, and Request Keyboard Control button", () => {
    withFakeDoc(() => {
      const container = new FakeElement("div");
      const state: ShareSessionState = {
        is_share: true,
        share_id: "AbCdEf0123456789_-abcd",
        peer_id: 5,
        scope: { pane: 3 },
        interactive: false,
        can_edit_layout: false,
        expires_at_ms: 100_000 + 90_000,
        control_requested: false,
      };
      expect(isShareReadOnly(state)).toBe(true);
      expect(isShareReadOnly(defaultOwnerShareState())).toBe(false);

      let requestedReason: string | undefined;
      renderShareBanner(container as unknown as HTMLElement, state, {
        nowMs: 100_000,
        onRequestControl: (reason) => {
          requestedReason = reason;
        },
      });
      expect(container.hidden).toBe(false);
      expect(container.findAll((e) => e.className.includes("share-mode-readonly"))[0].textContent).toBe("Read-Only");
      expect(container.findAll((e) => e.className === "share-ttl")[0].textContent).toBe("Expires in 1m 30s");

      const reasonInput = container.findAll((e) => e.className === "share-reason-input")[0];
      reasonInput.value = "  need\r\nto type\x1b[31m  ";
      const btn = container.findAll((e) => e.className === "share-request-control-btn")[0];
      btn.onclick?.();
      expect(requestedReason).toBe("need to type[31m");

      // Pending state hides the request button and shows waiting status.
      renderShareBanner(container as unknown as HTMLElement, { ...state, control_requested: true }, { nowMs: 100_000 });
      expect(container.findAll((e) => e.className === "share-request-control-btn").length).toBe(0);
      expect(container.findAll((e) => e.className === "share-control-pending")[0].textContent).toContain("waiting for host");
    });
  });

  test("formatShareCountdown and sanitizeControlReasonInput handle edge cases", () => {
    expect(formatShareCountdown(1000, 2000)).toBe("Expired");
    expect(formatShareCountdown(10_000 + 3665_000, 10_000)).toBe("1h 01m");
    expect(sanitizeControlReasonInput("\x00\u{202E}\n   ")).toBeUndefined();
    expect(sanitizeControlReasonInput("a".repeat(200))!.length).toBe(160);
  });

  test("shouldVisibilityReconnect blocks terminal/stopped/open/hidden reconnects", () => {
    expect(
      shouldVisibilityReconnect({ visibilityState: "visible", open: false, stopped: false, shareTerminalError: false }),
    ).toBe(true);
    expect(
      shouldVisibilityReconnect({ visibilityState: "visible", open: false, stopped: true, shareTerminalError: false }),
    ).toBe(false);
    expect(
      shouldVisibilityReconnect({ visibilityState: "visible", open: false, stopped: false, shareTerminalError: true }),
    ).toBe(false);
    expect(
      shouldVisibilityReconnect({ visibilityState: "visible", open: true, stopped: false, shareTerminalError: false }),
    ).toBe(false);
    expect(
      shouldVisibilityReconnect({ visibilityState: "hidden", open: false, stopped: false, shareTerminalError: false }),
    ).toBe(false);
  });

  test("resolveOwnerShareState fetches owner peer_id via ShareStatus and falls back safely", async () => {
    let calls = 0;
    const withoutCap = await resolveOwnerShareState(false, async () => {
      calls++;
      return { ShareSession: { ...defaultOwnerShareState(), peer_id: 42 } };
    });
    expect(calls).toBe(0);
    expect(withoutCap.peer_id).toBe(0);

    const withCap = await resolveOwnerShareState(true, async () => {
      calls++;
      return {
        ShareSession: {
          ...defaultOwnerShareState(),
          peer_id: 42,
          can_edit_layout: true,
        },
      };
    });
    expect(calls).toBe(1);
    expect(withCap.peer_id).toBe(42);
    expect(withCap.is_share).toBe(false);

    const onError = await resolveOwnerShareState(true, async () => {
      throw new Error("unsupported");
    });
    expect(onError).toEqual(defaultOwnerShareState());
  });
});
