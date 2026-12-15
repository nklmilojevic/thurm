import { describe, expect, spyOn, test } from "bun:test";
import {
  AGENT_MEDIA_MAX_BYTES,
  ChatPaneController,
  DEFAULT_PROMPT_TIMEOUT_MS,
  MAX_CHAT_ITEMS,
  MediaBlobCache,
  PaneChatStream,
  activityHeadline,
  buildTimelineEntries,
  classifyComposerKeydown,
  escapeHtml,
  extractImageReferences,
  formatTurnSummary,
  groupDisplayItems,
  isAgentChatSupported,
  isAllowedLocalImageSource,
  matchAttachmentForMarkdown,
  normalizeAllowedMime,
  normalizePromptText,
  normalizeSafePosixPath,
  parseInlineTokens,
  sanitizeMediaRef,
  scanMarkdownImages,
  shouldCollapseUserPrompt,
  splitMarkdownBlocks,
  unwrapAgentStreamEvent,
  unwrapAgentStreamResponse,
  type AgentItem,
  type AgentMediaChunk,
  type AgentMediaRef,
} from "./chat";

type StubEl = {
  tagName: string;
  className: string;
  dataset: Record<string, string>;
  style: Record<string, string>;
  children: StubEl[];
  childNodes: Array<StubEl | string>;
  attributes: Record<string, string>;
  hidden: boolean;
  disabled: boolean;
  open: boolean;
  isConnected: boolean;
  src: string;
  alt: string;
  title: string;
  loading: string;
  href: string;
  download: string;
  rows: number;
  tabIndex: number;
  placeholder: string;
  value: string;
  scrollHeight: number;
  scrollTop: number;
  clientHeight: number;
  draggable: boolean;
  returnValue: string;
  replaceChildrenCount: number;
  textContentWrites: number;
  onclick: (() => void) | null;
  setAttribute: (k: string, v: string) => void;
  addEventListener: () => void;
  removeEventListener: () => void;
  append: (...nodes: Array<StubEl | string>) => void;
  replaceChildren: (...nodes: Array<StubEl | string>) => void;
  remove: () => void;
  showModal: () => void;
  close: () => void;
  focus: () => void;
  setSelectionRange: () => void;
  getBoundingClientRect: () => { left: number; right: number; top: number; bottom: number };
  classList: { toggle: () => void; add: () => void; remove: () => void };
  textContent: string;
};

function makeStubEl(tag: string): StubEl {
  const el: StubEl = {
    tagName: tag.toUpperCase(),
    className: "",
    dataset: {},
    style: {},
    children: [],
    childNodes: [],
    attributes: {},
    hidden: false,
    disabled: false,
    open: false,
    isConnected: true,
    src: "",
    alt: "",
    title: "",
    loading: "",
    href: "",
    download: "",
    rows: 1,
    tabIndex: 0,
    placeholder: "",
    value: "",
    scrollHeight: 0,
    scrollTop: 0,
    clientHeight: 0,
    draggable: false,
    returnValue: "",
    replaceChildrenCount: 0,
    textContentWrites: 0,
    onclick: null,
    setAttribute: (k, v) => {
      el.attributes[k] = v;
    },
    addEventListener: () => {},
    removeEventListener: () => {},
    append: (...nodes) => {
      for (const n of nodes) {
        el.childNodes.push(n);
        if (typeof n !== "string") el.children.push(n);
      }
    },
    replaceChildren: (...nodes) => {
      el.replaceChildrenCount++;
      el.children = [];
      el.childNodes = [];
      for (const n of nodes) {
        el.childNodes.push(n);
        if (typeof n !== "string") el.children.push(n);
      }
    },
    remove: () => {
      el.isConnected = false;
    },
    showModal: () => {
      el.open = true;
    },
    close: () => {
      el.open = false;
    },
    focus: () => {},
    setSelectionRange: () => {},
    getBoundingClientRect: () => ({ left: 0, right: 0, top: 0, bottom: 0 }),
    classList: { toggle: () => {}, add: () => {}, remove: () => {} },
    get textContent() {
      return el.childNodes.map((n) => (typeof n === "string" ? n : n.textContent)).join("");
    },
    set textContent(v: string) {
      el.textContentWrites++;
      el.children = [];
      el.childNodes = v ? [v] : [];
    },
  };
  return el;
}

function findByClass(node: StubEl, cls: string): StubEl | null {
  if (node.className.split(/\s+/).includes(cls)) return node;
  for (const c of node.children) {
    const hit = findByClass(c, cls);
    if (hit) return hit;
  }
  return null;
}

function countClass(node: StubEl, cls: string): number {
  let n = node.className.split(/\s+/).includes(cls) ? 1 : 0;
  for (const c of node.children) n += countClass(c, cls);
  return n;
}

function collectImgs(node: StubEl, out: StubEl[] = []): StubEl[] {
  if (node.tagName === "IMG") out.push(node);
  for (const child of node.children) collectImgs(child, out);
  return out;
}

type DomStubCtx = {
  rafQueue: Map<number, () => void>;
  flushRaf: () => void;
};

async function withDomStub<T>(
  fn: (ctx: DomStubCtx) => T | Promise<T>,
  opts: { fakeRaf?: boolean } = {},
): Promise<T> {
  const g = globalThis as {
    document?: unknown;
    HTMLDialogElement?: unknown;
    requestAnimationFrame?: unknown;
    cancelAnimationFrame?: unknown;
  };
  const prevDoc = g.document;
  const prevDlg = g.HTMLDialogElement;
  const prevRaf = g.requestAnimationFrame;
  const prevCancelRaf = g.cancelAnimationFrame;

  let nextRafId = 1;
  const rafQueue = new Map<number, () => void>();
  const flushRaf = () => {
    const cbs = [...rafQueue.entries()];
    rafQueue.clear();
    for (const [, cb] of cbs) cb();
  };

  g.document = {
    createElement: (tag: string) => makeStubEl(tag),
    createTextNode: (t: string) => t,
    body: makeStubEl("body"),
  };
  g.HTMLDialogElement = { prototype: { closedBy: true } };
  if (opts.fakeRaf) {
    g.requestAnimationFrame = (cb: () => void) => {
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    };
    g.cancelAnimationFrame = (id: number) => {
      rafQueue.delete(id);
    };
  }

  try {
    return await fn({ rafQueue, flushRaf });
  } finally {
    if (prevDoc === undefined) delete g.document;
    else g.document = prevDoc;
    if (prevDlg === undefined) delete g.HTMLDialogElement;
    else g.HTMLDialogElement = prevDlg;
    if (opts.fakeRaf) {
      if (prevRaf === undefined) delete g.requestAnimationFrame;
      else g.requestAnimationFrame = prevRaf;
      if (prevCancelRaf === undefined) delete g.cancelAnimationFrame;
      else g.cancelAnimationFrame = prevCancelRaf;
    }
  }
}

describe("agent chat support & media policy", () => {
  test("requires agent-stream capability and supported agent", () => {
    expect(isAgentChatSupported(undefined, ["agent-stream"])).toBe(false);
    expect(isAgentChatSupported({ id: 1, title: "zsh", agent: null }, ["agent-stream"])).toBe(false);
    expect(
      isAgentChatSupported({ id: 1, title: "Claude", agent: { status: "Idle", name: "Claude", kind: "claude" } }, []),
    ).toBe(false);
    expect(
      isAgentChatSupported(
        { id: 1, title: "Claude", agent: { status: "Working", name: "Claude", kind: "claude" } },
        ["agent-stream"],
      ),
    ).toBe(true);
    expect(
      isAgentChatSupported(
        { id: 1, title: "Unknown", agent: { status: "Idle", name: "Custom", kind: "unknown-tool" } },
        ["agent-stream"],
      ),
    ).toBe(false);
  });

  test("strictly allowlists raster MIMEs and rejects SVG and remote URLs", () => {
    expect(normalizeAllowedMime("image/png")).toBe("image/png");
    expect(normalizeAllowedMime("IMAGE/JPEG; charset=binary")).toBe("image/jpeg");
    expect(normalizeAllowedMime("image/webp")).toBe("image/webp");
    expect(normalizeAllowedMime("image/gif")).toBe("image/gif");
    expect(normalizeAllowedMime("image/heic")).toBe("image/heic");
    expect(normalizeAllowedMime("image/svg+xml")).toBeNull();
    expect(normalizeAllowedMime("text/html")).toBeNull();

    expect(isAllowedLocalImageSource("/tmp/shot.png")).toBe(true);
    expect(isAllowedLocalImageSource("./assets/diagram.JPG?v=1#top")).toBe(true);
    expect(isAllowedLocalImageSource("file:///Users/test/pic.webp")).toBe(true);

    expect(isAllowedLocalImageSource("/tmp/vector.svg")).toBe(false);
    expect(isAllowedLocalImageSource("/tmp/vector.SVGZ")).toBe(false);
    expect(isAllowedLocalImageSource("https://evil.example/tracker.png")).toBe(false);
    expect(isAllowedLocalImageSource("http://evil.example/tracker.png")).toBe(false);
    expect(isAllowedLocalImageSource("data:image/svg+xml,<svg/>")).toBe(false);
    expect(isAllowedLocalImageSource("data:image/png;base64,AAAA")).toBe(false);
    expect(isAllowedLocalImageSource("javascript:alert(1)//.png")).toBe(false);
    expect(isAllowedLocalImageSource("file://")).toBe(false);
    expect(isAllowedLocalImageSource("/tmp/a.png\n")).toBe(false);
  });

  test("sanitizeMediaRef drops SVG, oversized, and malformed refs", () => {
    const validId = "a".repeat(64);
    expect(
      sanitizeMediaRef({
        Inline: { id: validId, mime: "image/png", byte_len: 1024, width: 100, height: 50, alt: "ok" },
      }),
    ).toEqual({
      Inline: { id: validId, mime: "image/png", byte_len: 1024, width: 100, height: 50, alt: "ok" },
    });
    expect(
      sanitizeMediaRef({
        Inline: { id: validId, mime: "image/svg+xml", byte_len: 128 },
      }),
    ).toBeNull();
    expect(
      sanitizeMediaRef({
        Inline: { id: validId, mime: "image/png", byte_len: AGENT_MEDIA_MAX_BYTES + 1 },
      }),
    ).toBeNull();
    expect(
      sanitizeMediaRef({
        Path: { id: validId, path: "https://example.com/a.png", mime: "image/png" },
      }),
    ).toBeNull();
    expect(
      sanitizeMediaRef({
        Path: { id: validId, path: "/tmp/icon.svg" },
      }),
    ).toBeNull();
    expect(
      sanitizeMediaRef({
        Path: { id: "../bad", path: "/tmp/ok.png" },
      }),
    ).toBeNull();
  });
});

describe("markdown parsing & XSS defense", () => {
  test("escapes HTML metacharacters", () => {
    expect(escapeHtml(`<script>alert("xss"&'1')</script>`)).toBe(
      "&lt;script&gt;alert(&quot;xss&quot;&amp;&#39;1&#39;)&lt;/script&gt;",
    );
  });

  test("blocks javascript/data/vbscript links and leaves raw HTML as plain text", () => {
    const tokens = parseInlineTokens(
      `Click [safe](https://thurm.sh/docs) or [xss](javascript:alert(1)) and <img src=x onerror=alert(1)>`,
    );
    expect(tokens).toEqual([
      { kind: "text", text: "Click " },
      { kind: "link", label: "safe", url: "https://thurm.sh/docs" },
      { kind: "text", text: " or xss (javascript:alert(1)) and <img src=x onerror=alert(1)>" },
    ]);
  });

  test("scans markdown images while ignoring inline code and unsafe URLs", () => {
    const md = [
      "Look at `![ignored](inside.png)` and ![ok](./img/out.png) and ![svg](bad.svg)",
      "and ![remote](https://example.com/pixel.png)",
    ].join("\n");
    const imgs = scanMarkdownImages(md);
    expect(imgs.map((m) => ({ alt: m.alt, source: m.source }))).toEqual([{ alt: "ok", source: "./img/out.png" }]);

    const refs = extractImageReferences("[Image: /tmp/shot.jpg]\n![a](https://x/y.png)\n/tmp/b.webp");
    expect(refs).toEqual([
      { alt: null, source: "/tmp/shot.jpg" },
      { alt: null, source: "/tmp/b.webp" },
    ]);
  });

  test("splits headings, fenced code, GFM tables, lists, blockquotes, and raster images", () => {
    const md = [
      "# Heading",
      "",
      "| Col A | Col B |",
      "| :--- | ---: |",
      "| one | 2 |",
      "",
      "- [x] Done",
      "- [ ] Todo",
      "",
      "> Quoted line",
      "",
      "```ts",
      "const x = 1;",
      "```",
      "",
      "![diagram](assets/arch.png)",
    ].join("\n");
    const blocks = splitMarkdownBlocks(md);
    expect(blocks).toEqual([
      { kind: "heading", level: 1, text: "Heading" },
      {
        kind: "table",
        headers: ["Col A", "Col B"],
        alignments: ["left", "right"],
        rows: [["one", "2"]],
      },
      {
        kind: "list",
        ordered: false,
        items: [
          { indent: 0, ordered: false, checked: true, text: "Done" },
          { indent: 0, ordered: false, checked: false, text: "Todo" },
        ],
      },
      { kind: "blockquote", blocks: [{ kind: "prose", text: "Quoted line" }] },
      { kind: "code", language: "ts", body: "const x = 1;" },
      { kind: "image", alt: "diagram", source: "assets/arch.png" },
    ]);
  });
});

describe("V1/V2 transcript grouping & collapsible prompts", () => {
  test("groups V1 and V2 items, pairs tool runs, and computes turn summaries", () => {
    const validId = "c".repeat(64);
    const items: AgentItem[] = [
      {
        seq: 1,
        timestamp_ms: 1000,
        kind: { User: { text: "Check screenshot" } },
        attachments: [{ Inline: { id: validId, mime: "image/png", byte_len: 100, alt: "shot" } } as AgentMediaRef],
      },
      { seq: 2, timestamp_ms: 1100, kind: { Thinking: { text: "Reading file" } } },
      {
        seq: 3,
        timestamp_ms: 1200,
        kind: { ToolCall: { call_id: "c1", name: "read", summary: "/repo/src/main.ts", is_diff: false } },
      },
      {
        seq: 4,
        timestamp_ms: 1300,
        kind: { ToolResult: { call_id: "c1", output: "ok", is_error: false, truncated: false } },
      },
      {
        seq: 5,
        timestamp_ms: 1400,
        kind: {
          ToolCall: {
            call_id: "c2",
            name: "edit",
            summary: "/repo/src/chat.ts",
            detail: "-old\n+new",
            is_diff: true,
          },
        },
      },
      {
        seq: 6,
        timestamp_ms: 1500,
        kind: { ToolResult: { call_id: "c2", output: "edited", is_error: false, truncated: false } },
      },
      { seq: 7, timestamp_ms: 5200, kind: { Assistant: { text: "Updated chat.ts." } } },
    ];

    const entries = buildTimelineEntries(items);
    const display = groupDisplayItems(entries, "/repo", "/repo");
    expect(display).toHaveLength(3);
    expect(display[0].kind).toBe("user");
    if (display[0].kind === "user") {
      expect(display[0].attachments).toHaveLength(1);
    }
    expect(display[1].kind).toBe("activity");
    if (display[1].kind === "activity") {
      expect(display[1].steps).toHaveLength(3);
      expect(activityHeadline(display[1], false, "/repo", "/repo")).toBe("1 read · 1 edit");
    }
    expect(display[2].kind).toBe("assistant");
    if (display[2].kind === "assistant") {
      expect(display[2].summary).toEqual({
        stepCount: 3,
        elapsedMs: 4200,
        editedFiles: ["src/chat.ts"],
      });
      expect(formatTurnSummary(display[2].summary!)).toBe("3 steps · 4s · 1 file");
    }
  });

  test("unwraps V1 and V2 responses/events and merges deltas in PaneChatStream", () => {
    const snap = unwrapAgentStreamResponse({
      AgentStreamV2: {
        pane: 5,
        supported: true,
        agent_kind: "claude",
        session_id: "s1",
        items: [{ seq: 1, kind: { User: { text: "hi" } }, attachments: [] }],
        has_more: true,
        total_items: 2,
      },
    });
    expect(snap?.pane).toBe(5);
    const delta = unwrapAgentStreamEvent({
      AgentStream: {
        pane: 5,
        supported: true,
        reset: false,
        items: [{ seq: 2, kind: { Assistant: { text: "hello" } } }],
        has_more: true,
        total_items: 2,
      },
    });
    expect(delta?.pane).toBe(5);

    const stream = new PaneChatStream(5);
    stream.applySnapshot(snap!);
    stream.applyDelta(delta!);
    expect(stream.items.map((i) => i.seq)).toEqual([1, 2]);
  });

  test("preserves newly prepended older items when exceeding MAX_CHAT_ITEMS", () => {
    const mkItems = (from: number, to: number): AgentItem[] =>
      Array.from({ length: to - from + 1 }, (_, idx) => ({
        seq: from + idx,
        kind: { Assistant: { text: `msg ${from + idx}` } },
      }));

    const stream = new PaneChatStream(5);
    stream.applySnapshot({
      pane: 5,
      supported: true,
      items: mkItems(61, 60 + MAX_CHAT_ITEMS),
      has_more: true,
      total_items: 60 + MAX_CHAT_ITEMS,
    });
    expect(stream.items).toHaveLength(MAX_CHAT_ITEMS);
    expect(stream.items[0].seq).toBe(61);

    // Prepending 60 older items (seq 1..60) must keep seq 1..60 at the head instead of dropping them.
    stream.applySnapshot(
      {
        pane: 5,
        supported: true,
        items: mkItems(1, 60),
        has_more: false,
        total_items: 60 + MAX_CHAT_ITEMS,
      },
      true,
    );
    expect(stream.items).toHaveLength(MAX_CHAT_ITEMS);
    expect(stream.items[0].seq).toBe(1);
    expect(stream.items[59].seq).toBe(60);
    expect(stream.items[stream.items.length - 1].seq).toBe(MAX_CHAT_ITEMS);
    expect(stream.hasMore).toBe(false);

    // Live delta exceeding MAX_CHAT_ITEMS trims from the front and sets hasMore = true.
    stream.applyDelta({
      pane: 5,
      supported: true,
      reset: false,
      items: mkItems(MAX_CHAT_ITEMS + 1, MAX_CHAT_ITEMS + 5),
      has_more: false,
      total_items: MAX_CHAT_ITEMS + 5,
    });
    expect(stream.items).toHaveLength(MAX_CHAT_ITEMS);
    expect(stream.items[0].seq).toBe(6);
    expect(stream.items[stream.items.length - 1].seq).toBe(MAX_CHAT_ITEMS + 5);
    expect(stream.hasMore).toBe(true);
  });

  test("collapses long pastes over 8 lines or 600 chars", () => {
    expect(shouldCollapseUserPrompt("short\nprompt").collapsed).toBe(false);
    const tenLines = Array.from({ length: 10 }, (_, i) => `line ${i + 1}`).join("\n");
    const c = shouldCollapseUserPrompt(tenLines);
    expect(c.collapsed).toBe(true);
    expect(c.totalLines).toBe(10);
    expect(c.preview.split("\n")).toHaveLength(6);

    const longSingle = "a".repeat(650);
    expect(shouldCollapseUserPrompt(longSingle).collapsed).toBe(true);
  });
});

describe("MediaBlobCache chunk assembly & Blob URL lifecycle", () => {
  test("assembles multi-chunk Uint8Array into Blob URL and revokes on eviction/pane close", async () => {
    const created: Array<{ url: string; blob: Blob }> = [];
    const revoked: string[] = [];
    let nextId = 1;
    const cache = new MediaBlobCache(
      {
        createObjectURL: (blob) => {
          const url = `blob:test/${nextId++}`;
          created.push({ url, blob });
          return url;
        },
        revokeObjectURL: (url) => {
          revoked.push(url);
        },
      },
      2,
      1024,
    );

    const id1 = "a".repeat(64);
    const id2 = "b".repeat(64);
    const id3 = "c".repeat(64);

    const entry1 = await cache.load(7, id1, async (_pane, _id, offset): Promise<AgentMediaChunk> => {
      if (offset === 0) {
        return { mime: "image/png", data: [137, 80, 78, 71], total_bytes: 6, eof: false };
      }
      return { mime: "image/png", data: [13, 10], total_bytes: 6, eof: true };
    });
    expect(entry1.url).toBe("blob:test/1");
    expect(entry1.bytes).toBe(6);
    expect(created[0].blob.type).toBe("image/png");
    expect(new Uint8Array(await created[0].blob.arrayBuffer())).toEqual(new Uint8Array([137, 80, 78, 71, 13, 10]));

    // Disallowed MIME is rejected before creating a Blob URL.
    await expect(
      cache.load(7, id2, async () => ({ mime: "image/svg+xml", data: [60, 115, 118, 103, 62], total_bytes: 5, eof: true })),
    ).rejects.toThrow("disallowed media mime");

    // Load two more entries so LRU maxEntries=2 evicts id1 and revokes blob:test/1.
    await cache.load(7, id2, async () => ({ mime: "image/jpeg", data: [255, 216, 255], total_bytes: 3, eof: true }));
    await cache.load(8, id3, async () => ({ mime: "image/webp", data: [82, 73, 70, 70], total_bytes: 4, eof: true }));
    expect(revoked).toEqual(["blob:test/1"]);

    // Pane close revokes only pane 7's URLs.
    cache.revokePane(7);
    expect(revoked).toEqual(["blob:test/1", "blob:test/2"]);
    expect(cache.size).toBe(1);

    // Full disconnect revokes remaining URLs.
    cache.revokeAll();
    expect(revoked).toEqual(["blob:test/1", "blob:test/2", "blob:test/3"]);
    expect(cache.size).toBe(0);
    expect(cache.bytes).toBe(0);
  });

  test("ChatPaneController drops stale URLs after LRU eviction and re-fetches via ReadAgentMedia", async () => {
    await withDomStub(
      async ({ flushRaf }) => {
        let nextBlob = 1;
        const revoked: string[] = [];
        const cache = new MediaBlobCache(
          {
            createObjectURL: () => `blob:test/${nextBlob++}`,
            revokeObjectURL: (url) => revoked.push(url),
          },
          1,
          1024 * 1024,
        );

        const id1 = "d".repeat(64);
        const id2 = "e".repeat(64);
        const mediaReads: string[] = [];

        const ctrl = new ChatPaneController({
          pane: 7,
          transport: {
            capabilities: () => ["agent-stream", "agent-media"],
            request: async (rawReq: unknown) => {
              const req = rawReq as Record<string, Record<string, unknown>>;
              if (req.SubscribeAgentV2) {
                return {
                  AgentStreamV2: {
                    pane: 7,
                    supported: true,
                    agent_kind: "claude",
                    session_id: "s1",
                    items: [
                      {
                        seq: 1,
                        kind: { User: { text: "see image" } },
                        attachments: [{ Inline: { id: id1, mime: "image/png", byte_len: 4, alt: "shot" } }],
                      },
                    ],
                    has_more: false,
                    total_items: 1,
                  },
                };
              }
              if (req.ReadAgentMedia) {
                const id = String(req.ReadAgentMedia.id);
                mediaReads.push(id);
                return {
                  AgentMediaChunk: { mime: "image/png", data: [137, 80, 78, 71], total_bytes: 4, eof: true },
                };
              }
              return {};
            },
          },
          mediaCache: cache,
          onToggleTerminal: () => {},
          onFocusPane: () => {},
        });

        await ctrl.subscribe();
        await new Promise((r) => setTimeout(r, 0));
        flushRaf();

        expect(mediaReads).toEqual([id1]);
        expect(collectImgs(ctrl.root as unknown as StubEl).map((i) => i.src)).toEqual(["blob:test/1"]);

        // Loading another entry into the maxEntries=1 cache evicts and revokes blob:test/1.
        await cache.load(9, id2, async () => ({
          mime: "image/png",
          data: [137, 80, 78, 71],
          total_bytes: 4,
          eof: true,
        }));
        expect(revoked).toEqual(["blob:test/1"]);

        // Re-rendering after eviction must NOT reuse revoked blob:test/1; it must re-fetch id1.
        ctrl.applyDelta({
          pane: 7,
          supported: true,
          reset: false,
          items: [{ seq: 2, kind: { Assistant: { text: "done" } } }],
          has_more: false,
          total_items: 2,
        });
        flushRaf();
        expect(collectImgs(ctrl.root as unknown as StubEl).map((i) => i.src)).toEqual([]);

        await new Promise((r) => setTimeout(r, 0));
        flushRaf();

        expect(mediaReads).toEqual([id1, id1]);
        expect(collectImgs(ctrl.root as unknown as StubEl).map((i) => i.src)).toEqual(["blob:test/3"]);

        ctrl.dispose(false);
      },
      { fakeRaf: true },
    );
  });
});

describe("composer key handling", () => {
  test("Enter sends, Shift+Enter inserts newline, IME and autocomplete guard Enter", () => {
    expect(classifyComposerKeydown({ key: "Enter", shiftKey: false }, false)).toBe("send");
    expect(classifyComposerKeydown({ key: "Enter", shiftKey: true }, false)).toBe("newline");
    expect(classifyComposerKeydown({ key: "Enter", shiftKey: false, isComposing: true }, false)).toBe("passthrough");
    expect(classifyComposerKeydown({ key: "Enter", shiftKey: false, keyCode: 229 }, false)).toBe("passthrough");
    expect(classifyComposerKeydown({ key: "Enter", shiftKey: false }, true)).toBe("autocomplete");
  });
});

describe("assistant markdown image matching", () => {
  test("renderAssistantTurn matches relative markdown image to resolved V2 Path attachment", async () => {
    await withDomStub(async () => {
      const cache = new MediaBlobCache({
        createObjectURL: () => "blob:chart/1",
        revokeObjectURL: () => {},
      });
      const id = "f".repeat(64);
      await cache.load(5, id, async () => ({
        mime: "image/webp",
        data: [0x52, 0x49, 0x46, 0x46],
        total_bytes: 4,
        eof: true,
      }));

      const ctrl = new ChatPaneController({
        pane: 5,
        transport: { request: async () => ({}), capabilities: () => ["agent-stream", "agent-media"] },
        mediaCache: cache,
        onToggleTerminal: () => {},
        onFocusPane: () => {},
      });

      ctrl.applyDelta({
        pane: 5,
        supported: true,
        reset: true,
        has_more: false,
        total_items: 1,
        items: [
          {
            seq: 1,
            kind: { Assistant: { text: "See:\n![Chart](./assets/chart.webp)" } },
            attachments: [
              { Path: { id, path: "/repo/assets/chart.webp", cwd: "/repo", mime: "image/webp", alt: "Chart" } },
            ],
          },
        ],
      });

      expect(countClass(ctrl.root as unknown as StubEl, "chat-media-fallback")).toBe(0);
      expect(countClass(ctrl.root as unknown as StubEl, "chat-media-img")).toBe(1);
      ctrl.dispose(false);
    });
  });

  test("matchAttachmentForMarkdown normalizes ./ and file:// while rejecting .. traversal", () => {
    const id = "f".repeat(64);
    const att: AgentMediaRef = {
      Path: { id, path: "/repo/assets/chart.webp", cwd: "/repo", mime: "image/webp", alt: "Chart" },
    };

    expect(normalizeSafePosixPath("./assets/./chart.webp")).toEqual({ abs: false, path: "assets/chart.webp" });
    expect(normalizeSafePosixPath("file:///repo/assets/chart.webp")).toEqual({
      abs: true,
      path: "/repo/assets/chart.webp",
    });
    expect(normalizeSafePosixPath("../assets/chart.webp")).toBeNull();
    expect(normalizeSafePosixPath("assets/../../etc/passwd.png")).toBeNull();

    expect(matchAttachmentForMarkdown("./assets/chart.webp", [att])).toEqual(att);
    expect(matchAttachmentForMarkdown("file:///repo/assets/chart.webp", [att])).toEqual(att);
    expect(matchAttachmentForMarkdown("../repo/assets/chart.webp", [att])).toBeNull();
    expect(matchAttachmentForMarkdown("assets/../assets/chart.webp", [att])).toBeNull();
  });
});

describe("prompt submission timeout & newline normalization", () => {
  test("submitPrompt sends valid timeout_ms (10_000) and normalizes CR/CRLF to LF", async () => {
    expect(DEFAULT_PROMPT_TIMEOUT_MS).toBe(10_000);
    expect(normalizePromptText("a\r\nb\rc")).toBe("a\nb\nc");

    await withDomStub(async () => {
      const requests: unknown[] = [];
      const cache = new MediaBlobCache({ createObjectURL: () => "blob:1", revokeObjectURL: () => {} });
      const ctrl = new ChatPaneController({
        pane: 12,
        transport: {
          request: async (payload) => {
            requests.push(payload);
            return { AgentPrompt: "Submitted" };
          },
          capabilities: () => ["agent-stream"],
        },
        mediaCache: cache,
        onToggleTerminal: () => {},
        onFocusPane: () => {},
      });

      const root = ctrl.root as unknown as StubEl;
      const textarea = findByClass(root, "chat-input")!;
      const sendBtn = findByClass(root, "chat-send-btn")!;
      textarea.value = "  hello\r\nworld\rline3  ";
      sendBtn.onclick?.();
      await new Promise((r) => setTimeout(r, 0));

      expect(requests).toEqual([
        {
          AgentPrompt: {
            pane: 12,
            text: "hello\nworld\nline3",
            wait: false,
            timeout_ms: 10_000,
          },
        },
      ]);
      const sent = (requests[0] as { AgentPrompt: { timeout_ms: number } }).AgentPrompt;
      expect(sent.timeout_ms).toBeGreaterThanOrEqual(1);
      expect(sent.timeout_ms).toBeLessThanOrEqual(86_400_000);

      ctrl.dispose(false);
    });
  });
});

describe("chat performance optimizations", () => {
  test("PaneChatStream.mergeItems fast path handles monotonic appends, tail updates, out-of-order inserts, and cap trims", () => {
    const stream = new PaneChatStream(3);
    const sortSpy = spyOn(stream.items, "sort");
    try {
      for (let seq = 1; seq <= 20; seq++) {
        stream.applyDelta({
          pane: 3,
          supported: true,
          reset: false,
          items: [{ seq, kind: { Assistant: { text: `turn ${seq}` } } }],
          has_more: false,
          total_items: seq,
        });
      }
      expect(stream.items.map((i) => i.seq)).toEqual(Array.from({ length: 20 }, (_, i) => i + 1));
      expect(sortSpy).not.toHaveBeenCalled();

      // In-place tail update preserves order without duplicating or sorting.
      stream.applyDelta({
        pane: 3,
        supported: true,
        reset: false,
        items: [{ seq: 20, kind: { Assistant: { text: "turn 20 updated" } } }],
        has_more: false,
        total_items: 20,
      });
      expect(stream.items).toHaveLength(20);
      expect(stream.items[19].kind).toEqual({ Assistant: { text: "turn 20 updated" } });
      expect(sortSpy).not.toHaveBeenCalled();

      // Out-of-order insert falls back to sorting once and maintains index integrity.
      stream.applyDelta({
        pane: 3,
        supported: true,
        reset: false,
        items: [{ seq: 15.5, kind: { Assistant: { text: "inserted" } } }],
        has_more: false,
        total_items: 21,
      });
      expect(stream.items[15].seq).toBe(15.5);
      expect(sortSpy).toHaveBeenCalledTimes(1);

      // Updating an item after out-of-order sort hits the right index without sorting again.
      stream.applyDelta({
        pane: 3,
        supported: true,
        reset: false,
        items: [{ seq: 15.5, kind: { Assistant: { text: "inserted v2" } } }],
        has_more: false,
        total_items: 21,
      });
      expect(stream.items[15].kind).toEqual({ Assistant: { text: "inserted v2" } });
      expect(sortSpy).toHaveBeenCalledTimes(1);
    } finally {
      sortSpy.mockRestore();
    }

    // Monotonically append past MAX_CHAT_ITEMS (1500): trims oldest items and sets hasMore.
    const finalSeq = MAX_CHAT_ITEMS + 10;
    for (let seq = 21; seq <= finalSeq; seq++) {
      stream.applyDelta({
        pane: 3,
        supported: true,
        reset: false,
        items: [{ seq, kind: { Assistant: { text: `turn ${seq}` } } }],
        has_more: false,
        total_items: seq + 1,
      });
    }
    expect(stream.items).toHaveLength(MAX_CHAT_ITEMS);
    expect(stream.hasMore).toBe(true);
    const headSeq = stream.items[0].seq;
    const tailSeq = stream.items[MAX_CHAT_ITEMS - 1].seq;
    expect(headSeq).toBe(12);
    expect(tailSeq).toBe(finalSeq);

    // Updating surviving head and tail seqs after trimming replaces in place without duplicating.
    stream.applyDelta({
      pane: 3,
      supported: true,
      reset: false,
      items: [
        { seq: headSeq, kind: { Assistant: { text: "head updated" } } },
        { seq: tailSeq, kind: { Assistant: { text: "tail updated" } } },
      ],
      has_more: true,
      total_items: finalSeq + 1,
    });
    expect(stream.items).toHaveLength(MAX_CHAT_ITEMS);
    expect(stream.items[0].seq).toBe(headSeq);
    expect(stream.items[0].kind).toEqual({ Assistant: { text: "head updated" } });
    expect(stream.items[MAX_CHAT_ITEMS - 1].seq).toBe(tailSeq);
    expect(stream.items[MAX_CHAT_ITEMS - 1].kind).toEqual({ Assistant: { text: "tail updated" } });
  });

  test("parseInlineTokens handles pathological unclosed delimiters in linear time with exact output", () => {
    const n = 10_000;
    const unclosedBold = "**".repeat(n) + "tail";
    const unclosedStar = "*a\n".repeat(n) + "*tail";
    const unclosedTicks = "`".repeat(n);
    const unclosedLinks = "[a](".repeat(n) + ")";
    const unclosedStrike = "~~".repeat(n) + "tail";
    const longTicksWithTrailing = "`".repeat(n) + "a".repeat(n) + "`";
    const unclosedBrackets = "[".repeat(n) + "tail";
    const unclosedBracketsWithLink = "[".repeat(n) + " [ok](https://thurm.sh)";

    const start = performance.now();
    expect(parseInlineTokens("**unclosed bold")).toEqual([{ kind: "text", text: "**unclosed bold" }]);
    expect(parseInlineTokens("~~unclosed strike")).toEqual([{ kind: "text", text: "~~unclosed strike" }]);
    expect(parseInlineTokens("``bar`")).toEqual([
      { kind: "text", text: "`" },
      { kind: "code", text: "bar" },
    ]);
    expect(parseInlineTokens("```foo``")).toEqual([
      { kind: "text", text: "`" },
      { kind: "code", text: "foo" },
    ]);
    expect(parseInlineTokens("[a](( [b](https://thurm.sh)")).toEqual([
      { kind: "text", text: "[a](( " },
      { kind: "link", label: "b", url: "https://thurm.sh/" },
    ]);
    expect(parseInlineTokens(unclosedBold)).toEqual([{ kind: "text", text: unclosedBold }]);
    expect(parseInlineTokens(unclosedStar)).toEqual([{ kind: "text", text: unclosedStar }]);
    expect(parseInlineTokens(unclosedTicks)).toEqual([{ kind: "text", text: unclosedTicks }]);
    expect(parseInlineTokens(unclosedLinks)).toEqual([{ kind: "text", text: unclosedLinks }]);
    expect(parseInlineTokens(unclosedStrike)).toEqual([{ kind: "text", text: unclosedStrike }]);
    expect(parseInlineTokens(longTicksWithTrailing)).toEqual([
      { kind: "text", text: "`".repeat(n - 1) },
      { kind: "code", text: "a".repeat(n) },
    ]);
    expect(parseInlineTokens(unclosedBrackets)).toEqual([{ kind: "text", text: unclosedBrackets }]);
    expect(parseInlineTokens(unclosedBracketsWithLink)).toEqual([
      { kind: "link", label: "[".repeat(n - 1) + " [ok", url: "https://thurm.sh/" },
    ]);
    const elapsedMs = performance.now() - start;
    // Generous ceiling to avoid CI flakiness; O(L^2) on n=10_000 takes many seconds.
    expect(elapsedMs).toBeLessThan(2000);
  });

  test("ChatPaneController coalesces rAF renders, skips unchanged updatePaneInfo, and patches incrementally", async () => {
    await withDomStub(
      ({ rafQueue, flushRaf }) => {
        const cache = new MediaBlobCache({ createObjectURL: () => "blob:1", revokeObjectURL: () => {} });
        const ctrl = new ChatPaneController({
          pane: 4,
          transport: { request: async () => ({}), capabilities: () => ["agent-stream"] },
          mediaCache: cache,
          onToggleTerminal: () => {},
          onFocusPane: () => {},
        });

        const root = ctrl.root as unknown as StubEl;
        const col = findByClass(root, "chat-column")!;

        // Initial updatePaneInfo schedules 1 rAF render.
        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo",
          git: { root: "/repo", branch: "main" },
          agent: { status: "Working", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();

        // Repeated updatePaneInfo with identical chat-relevant fields must NOT schedule another render.
        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo",
          git: { root: "/repo", branch: "main" },
          agent: { status: "Working", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(0);

        // Transitioning agent.status from Working -> Idle schedules a render.
        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo",
          git: { root: "/repo", branch: "main" },
          agent: { status: "Idle", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();

        // Changing cwd or git.root also schedules a render.
        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo/sub",
          git: { root: "/repo", branch: "main" },
          agent: { status: "Idle", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();

        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo/sub",
          git: { root: "/other", branch: "main" },
          agent: { status: "Idle", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();

        ctrl.updatePaneInfo({
          id: 4,
          title: "Claude",
          cwd: "/repo/sub",
          git: { root: "/other", branch: "main" },
          agent: { status: "Working", name: "Claude", kind: "claude" },
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();

        // First turn arrives (transitions empty -> non-empty).
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: false,
          total_items: 2,
          items: [
            { seq: 1, kind: { User: { text: "Explain X" } } },
            { seq: 2, kind: { Assistant: { text: "Part 1" } } },
          ],
        });
        expect(rafQueue.size).toBe(1);
        flushRaf();
        expect(col.children).toHaveLength(2);
        const userEl = col.children[0];
        const assistantEl = col.children[1];
        expect(assistantEl.textContent).toBe("Part 1");
        const colReplacesBeforeStream = col.replaceChildrenCount;

        // Burst of 20 streaming deltas coalesces into 1 rAF, never clears col, and keeps userEl untouched.
        for (let i = 2; i <= 21; i++) {
          ctrl.applyDelta({
            pane: 4,
            supported: true,
            reset: false,
            has_more: false,
            total_items: 2,
            items: [{ seq: 2, kind: { Assistant: { text: `Part ${i}` } } }],
          });
        }
        expect(rafQueue.size).toBe(1);
        flushRaf();
        expect(col.replaceChildrenCount).toBe(colReplacesBeforeStream);
        expect(col.children[0]).toBe(userEl);
        expect(col.children[1]).toBe(assistantEl);
        expect(assistantEl.textContent).toBe("Part 21");
        expect(userEl.replaceChildrenCount).toBe(1); // Never re-populated!
        expect(assistantEl.replaceChildrenCount).toBe(2); // Patched once for all 20 coalesced deltas!

        // Appending a new turn uses append() without clearing col or touching earlier turns.
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: false,
          total_items: 3,
          items: [{ seq: 3, kind: { User: { text: "Follow-up" } } }],
        });
        flushRaf();
        expect(col.children).toHaveLength(3);
        expect(col.replaceChildrenCount).toBe(colReplacesBeforeStream);
        expect(col.children[0]).toBe(userEl);
        expect(col.children[1]).toBe(assistantEl);
        const followUpEl = col.children[2];

        // Header change (has_more: false -> true) enters prevByKey reconciliation and reuses existing turn elements.
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: true,
          total_items: 10,
          items: [],
        });
        flushRaf();
        expect(col.replaceChildrenCount).toBe(colReplacesBeforeStream + 1);
        expect(col.children).toHaveLength(4);
        expect(col.children[0].className).toBe("chat-load-older");
        const olderBtn = col.children[0];
        const olderWritesAfterCreate = olderBtn.textContentWrites;
        expect(col.children[1]).toBe(userEl);
        expect(col.children[2]).toBe(assistantEl);
        expect(col.children[3]).toBe(followUpEl);
        expect(userEl.replaceChildrenCount).toBe(1);
        expect(assistantEl.replaceChildrenCount).toBe(2);

        // Unchanged streaming delta must not rewrite textContent on the existing Load older button.
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: true,
          total_items: 10,
          items: [{ seq: 2, kind: { Assistant: { text: "Part 22" } } }],
        });
        flushRaf();
        expect(olderBtn.textContentWrites).toBe(olderWritesAfterCreate);
        expect(assistantEl.textContent).toBe("Part 22");

        // Removing the header again still reuses the exact same turn elements via prevByKey.
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: false,
          total_items: 3,
          items: [],
        });
        flushRaf();
        expect(col.replaceChildrenCount).toBe(colReplacesBeforeStream + 2);
        expect(col.children).toEqual([userEl, assistantEl, followUpEl]);
        expect(userEl.replaceChildrenCount).toBe(1);
        expect(assistantEl.replaceChildrenCount).toBe(3);

        // Disposing cancels any queued rAF.
        ctrl.applyDelta({
          pane: 4,
          supported: true,
          reset: false,
          has_more: false,
          total_items: 4,
          items: [{ seq: 4, kind: { Assistant: { text: "pending" } } }],
        });
        expect(rafQueue.size).toBe(1);
        ctrl.dispose(false);
        expect(rafQueue.size).toBe(0);
      },
      { fakeRaf: true },
    );
  });

  test("turn snapshots detect attachment alt changes and comma-containing edited filename splits", async () => {
    await withDomStub(
      async ({ flushRaf }) => {
        let nextBlob = 0;
        const cache = new MediaBlobCache({
          createObjectURL: () => `blob:${++nextBlob}`,
          revokeObjectURL: () => {},
        });
        const imgId = "a".repeat(64);
        await cache.load(5, imgId, async () => ({
          mime: "image/png",
          total_bytes: 3,
          data: [1, 2, 3],
          eof: true,
        }));

        const ctrl = new ChatPaneController({
          pane: 5,
          transport: { request: async () => ({}), capabilities: () => ["agent-stream", "agent-media"] },
          mediaCache: cache,
          onToggleTerminal: () => {},
          onFocusPane: () => {},
        });
        const root = ctrl.root as unknown as StubEl;
        const col = findByClass(root, "chat-column")!;

        // 1. Attachment metadata change: same seq, text, and cached media ID, but updated alt text.
        ctrl.applyDelta({
          pane: 5,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 1,
          items: [
            {
              seq: 1,
              kind: { User: { text: "see image" } },
              attachments: [{ Inline: { id: imgId, mime: "image/png", byte_len: 3, alt: "before caption" } }],
            },
          ],
        });
        flushRaf();
        expect(findByClass(col, "chat-media-btn")?.title).toBe("before caption");
        expect(findByClass(col, "chat-media-img")?.alt).toBe("before caption");

        ctrl.applyDelta({
          pane: 5,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 1,
          items: [
            {
              seq: 1,
              kind: { User: { text: "see image" } },
              attachments: [{ Inline: { id: imgId, mime: "image/png", byte_len: 3, alt: "after caption" } }],
            },
          ],
        });
        flushRaf();
        expect(findByClass(col, "chat-media-btn")?.title).toBe("after caption");
        expect(findByClass(col, "chat-media-img")?.alt).toBe("after caption");

        // 2. Summary footer: one comma-containing filename ("a,b") vs two filenames ("a", "b")
        // with equal step count (2) and equal elapsed time (4s).
        ctrl.applyDelta({
          pane: 5,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 4,
          items: [
            { seq: 1, timestamp_ms: 1000, kind: { User: { text: "edit" } } },
            { seq: 2, timestamp_ms: 2000, kind: { ToolCall: { call_id: "c1", name: "edit", summary: "a,b", is_diff: true } } },
            { seq: 3, timestamp_ms: 3000, kind: { ToolCall: { call_id: "c2", name: "edit", summary: "a,b", is_diff: true } } },
            { seq: 4, timestamp_ms: 5000, kind: { Assistant: { text: "done" } } },
          ],
        });
        flushRaf();
        expect(findByClass(col, "chat-turn-footer")?.textContent).toBe("2 steps · 4s · 1 file");

        ctrl.applyDelta({
          pane: 5,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 4,
          items: [
            { seq: 1, timestamp_ms: 1000, kind: { User: { text: "edit" } } },
            { seq: 2, timestamp_ms: 2000, kind: { ToolCall: { call_id: "c1", name: "edit", summary: "a", is_diff: true } } },
            { seq: 3, timestamp_ms: 3000, kind: { ToolCall: { call_id: "c2", name: "edit", summary: "b", is_diff: true } } },
            { seq: 4, timestamp_ms: 5000, kind: { Assistant: { text: "done" } } },
          ],
        });
        flushRaf();
        expect(findByClass(col, "chat-turn-footer")?.textContent).toBe("2 steps · 4s · 2 files");

        ctrl.dispose(false);
      },
      { fakeRaf: true },
    );
  });

  test("media evicted before the queued rAF shows a Reload control instead of staying on Loading", async () => {
    await withDomStub(
      async ({ flushRaf }) => {
        let nextBlob = 0;
        // Cache holds at most 1 entry so completing the second load evicts the first.
        const cache = new MediaBlobCache(
          {
            createObjectURL: () => `blob:${++nextBlob}`,
            revokeObjectURL: () => {},
          },
          1,
          1024,
        );
        const idA = "a".repeat(64);
        const idB = "b".repeat(64);
        const fetchedIds: string[] = [];
        const resolvers = new Map<string, () => void>();

        const ctrl = new ChatPaneController({
          pane: 6,
          transport: {
            request: async (payload) => {
              const req = payload as { ReadAgentMedia?: { id: string } };
              const id = req.ReadAgentMedia?.id ?? "";
              fetchedIds.push(id);
              await new Promise<void>((resolve) => resolvers.set(id, resolve));
              return {
                AgentMediaChunk: {
                  mime: "image/png",
                  total_bytes: 4,
                  data: [1, 2, 3, 4],
                  eof: true,
                },
              };
            },
            capabilities: () => ["agent-stream", "agent-media"],
          },
          mediaCache: cache,
          onToggleTerminal: () => {},
          onFocusPane: () => {},
        });
        const root = ctrl.root as unknown as StubEl;
        const col = findByClass(root, "chat-column")!;

        ctrl.applyDelta({
          pane: 6,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 2,
          items: [
            {
              seq: 1,
              kind: { User: { text: "first" } },
              attachments: [{ Inline: { id: idA, mime: "image/png", byte_len: 4, alt: "img-a" } }],
            },
            {
              seq: 2,
              kind: { User: { text: "second" } },
              attachments: [{ Inline: { id: idB, mime: "image/png", byte_len: 4, alt: "img-b" } }],
            },
          ],
        });
        // First render displays loading skeletons and starts both fetches.
        flushRaf();
        expect(countClass(col.children[0], "chat-media-skeleton")).toBe(1);
        expect(countClass(col.children[1], "chat-media-skeleton")).toBe(1);
        expect(fetchedIds).toEqual([idA, idB]);

        // Finish both loads BEFORE flushing the queued rAF: B evicts A from the 1-entry cache.
        resolvers.get(idA)!();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        resolvers.get(idB)!();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();

        // Flush the queued frame: A was evicted so it must show Reload (no skeleton, no refetch loop).
        flushRaf();
        expect(countClass(col.children[0], "chat-media-skeleton")).toBe(0);
        const reloadBtn = findByClass(col.children[0], "chat-media-reload");
        expect(reloadBtn).not.toBeNull();
        expect(reloadBtn!.textContent).toBe("Reload");
        expect(findByClass(col.children[1], "chat-media-img")?.alt).toBe("img-b");
        expect(fetchedIds).toEqual([idA, idB]);

        // Clicking Reload retries fetching A on demand; completing it evicts B into Reload without looping.
        reloadBtn!.onclick?.();
        expect(fetchedIds).toEqual([idA, idB, idA]);
        expect(countClass(col.children[0], "chat-media-skeleton")).toBe(1);
        resolvers.get(idA)!();
        await Promise.resolve();
        await Promise.resolve();
        await Promise.resolve();
        flushRaf();
        expect(findByClass(col.children[0], "chat-media-img")?.alt).toBe("img-a");
        expect(findByClass(col.children[1], "chat-media-reload")?.textContent).toBe("Reload");
        expect(fetchedIds).toEqual([idA, idB, idA]);

        ctrl.dispose(false);
      },
      { fakeRaf: true },
    );
  });

  test("obsolete media eviction tracking is pruned after transcript reset and trim, and unsubscribed on dispose", async () => {
    await withDomStub(
      async ({ flushRaf }) => {
        let nextBlob = 0;
        const cache = new MediaBlobCache(
          {
            createObjectURL: () => `blob:${++nextBlob}`,
            revokeObjectURL: () => {},
          },
          1,
          1024,
        );
        let unsubscribedCount = 0;
        const origOnEvict = cache.onEvict.bind(cache);
        spyOn(cache, "onEvict").mockImplementation((listener) => {
          const unsub = origOnEvict(listener);
          return () => {
            unsubscribedCount++;
            unsub();
          };
        });

        const idA = "1".repeat(64);
        const idB = "2".repeat(64);
        const idC = "3".repeat(64);
        const fetchedIds: string[] = [];
        const resolvers = new Map<string, Array<() => void>>();

        const resolveNext = async (id: string) => {
          const queue = resolvers.get(id);
          const fn = queue?.shift();
          expect(fn).toBeDefined();
          fn!();
          await new Promise((r) => setTimeout(r, 0));
        };

        const ctrl = new ChatPaneController({
          pane: 8,
          transport: {
            request: async (payload) => {
              const req = payload as { ReadAgentMedia?: { id: string } };
              const id = req.ReadAgentMedia?.id ?? "";
              fetchedIds.push(id);
              await new Promise<void>((resolve) => {
                const q = resolvers.get(id) ?? [];
                q.push(resolve);
                resolvers.set(id, q);
              });
              return {
                AgentMediaChunk: { mime: "image/png", total_bytes: 4, data: [1, 2, 3, 4], eof: true },
              };
            },
            capabilities: () => ["agent-stream", "agent-media"],
          },
          mediaCache: cache,
          onToggleTerminal: () => {},
          onFocusPane: () => {},
        });
        const root = ctrl.root as unknown as StubEl;
        const col = findByClass(root, "chat-column")!;

        // 1. Reset pruning: load A then B so B evicts A into Reload before first paint.
        ctrl.applyDelta({
          pane: 8,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 2,
          items: [
            {
              seq: 1,
              kind: { User: { text: "first" } },
              attachments: [{ Inline: { id: idA, mime: "image/png", byte_len: 4, alt: "img-a" } }],
            },
            {
              seq: 2,
              kind: { User: { text: "second" } },
              attachments: [{ Inline: { id: idB, mime: "image/png", byte_len: 4, alt: "img-b" } }],
            },
          ],
        });
        flushRaf();
        await resolveNext(idA);
        await resolveNext(idB);
        flushRaf();
        expect(findByClass(col.children[0], "chat-media-reload")?.textContent).toBe("Reload");
        expect(findByClass(col.children[1], "chat-media-img")?.alt).toBe("img-b");

        // Reset the transcript so neither A nor B is referenced, then evict B from cache via C.
        ctrl.applyDelta({
          pane: 8,
          supported: true,
          reset: true,
          has_more: false,
          total_items: 1,
          items: [{ seq: 10, kind: { User: { text: "reset" } } }],
        });
        flushRaf();
        expect(ctrl.stream.hasMediaId(idA)).toBe(false);
        expect(ctrl.stream.hasMediaId(idB)).toBe(false);
        await cache.load(8, idC, async () => ({
          mime: "image/png",
          total_bytes: 4,
          data: [1, 2, 3, 4],
          eof: true,
        }));

        // Re-introducing A and B after reset must fetch both fresh (neither stuck in stale Reload).
        fetchedIds.length = 0;
        ctrl.applyDelta({
          pane: 8,
          supported: true,
          reset: false,
          has_more: false,
          total_items: 3,
          items: [
            {
              seq: 11,
              kind: { User: { text: "a again" } },
              attachments: [{ Inline: { id: idA, mime: "image/png", byte_len: 4, alt: "img-a" } }],
            },
            {
              seq: 12,
              kind: { User: { text: "b again" } },
              attachments: [{ Inline: { id: idB, mime: "image/png", byte_len: 4, alt: "img-b" } }],
            },
          ],
        });
        flushRaf();
        expect(fetchedIds).toEqual([idA, idB]);
        expect(countClass(col, "chat-media-reload")).toBe(0);

        // Complete A then B so A is evicted into Reload again before trimming.
        await resolveNext(idA);
        await resolveNext(idB);
        flushRaf();
        expect(findByClass(col, "chat-media-reload")?.textContent).toBe("Reload");

        // 2. Trim pruning: push MAX_CHAT_ITEMS text items so turns 11 and 12 are trimmed out.
        const filler: AgentItem[] = [];
        for (let i = 0; i < MAX_CHAT_ITEMS; i++) {
          filler.push({ seq: 20 + i, kind: { User: { text: `msg-${i}` } } });
        }
        ctrl.applyDelta({
          pane: 8,
          supported: true,
          reset: false,
          has_more: true,
          total_items: 20 + MAX_CHAT_ITEMS,
          items: filler,
        });
        flushRaf();
        expect(ctrl.stream.hasMediaId(idA)).toBe(false);
        expect(ctrl.stream.hasMediaId(idB)).toBe(false);

        // Appending A again after trim must fetch it fresh instead of showing stale Reload.
        fetchedIds.length = 0;
        ctrl.applyDelta({
          pane: 8,
          supported: true,
          reset: false,
          has_more: true,
          total_items: 21 + MAX_CHAT_ITEMS,
          items: [
            {
              seq: 20 + MAX_CHAT_ITEMS,
              kind: { User: { text: "reappear" } },
              attachments: [{ Inline: { id: idA, mime: "image/png", byte_len: 4, alt: "img-a" } }],
            },
          ],
        });
        flushRaf();
        expect(fetchedIds).toEqual([idA]);
        expect(countClass(col, "chat-media-reload")).toBe(0);
        await resolveNext(idA);
        flushRaf();
        expect(findByClass(col, "chat-media-img")?.alt).toBe("img-a");

        // 3. Dispose unsubscribes from MediaBlobCache eviction notifications.
        expect(unsubscribedCount).toBe(0);
        ctrl.dispose(false);
        expect(unsubscribedCount).toBe(1);
      },
      { fakeRaf: true },
    );
  });
});
