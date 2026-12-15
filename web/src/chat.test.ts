import { describe, expect, test } from "bun:test";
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
    type StubEl = {
      tagName: string;
      className: string;
      dataset: Record<string, string>;
      style: Record<string, string>;
      children: StubEl[];
      attributes: Record<string, string>;
      hidden: boolean;
      disabled: boolean;
      open: boolean;
      isConnected: boolean;
      src: string;
      alt: string;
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
      _text: string;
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

    const makeEl = (tag: string): StubEl => {
      const el: StubEl = {
        tagName: tag.toUpperCase(),
        className: "",
        dataset: {},
        style: {},
        children: [],
        attributes: {},
        hidden: false,
        disabled: false,
        open: false,
        isConnected: true,
        src: "",
        alt: "",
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
        _text: "",
        setAttribute: (k, v) => {
          el.attributes[k] = v;
        },
        addEventListener: () => {},
        removeEventListener: () => {},
        append: (...nodes) => {
          for (const n of nodes) {
            if (typeof n !== "string") el.children.push(n);
          }
        },
        replaceChildren: (...nodes) => {
          el.children = [];
          for (const n of nodes) {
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
          return el._text;
        },
        set textContent(v: string) {
          el._text = v;
        },
      };
      return el;
    };

    const collectImgs = (node: StubEl, out: StubEl[] = []): StubEl[] => {
      if (node.tagName === "IMG") out.push(node);
      for (const child of node.children) collectImgs(child, out);
      return out;
    };

    const prevDoc = (globalThis as { document?: unknown }).document;
    const prevDlg = (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
    (globalThis as { document?: unknown }).document = {
      createElement: (tag: string) => makeEl(tag),
      createTextNode: (t: string) => t,
      body: makeEl("body"),
    };
    (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = { prototype: { closedBy: true } };

    try {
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
      expect(collectImgs(ctrl.root as unknown as StubEl).map((i) => i.src)).toEqual([]);

      await new Promise((r) => setTimeout(r, 0));

      expect(mediaReads).toEqual([id1, id1]);
      expect(collectImgs(ctrl.root as unknown as StubEl).map((i) => i.src)).toEqual(["blob:test/3"]);

      ctrl.dispose(false);
    } finally {
      if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
      else (globalThis as { document?: unknown }).document = prevDoc;
      if (prevDlg === undefined) delete (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
      else (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = prevDlg;
    }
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
    type StubEl = {
      tagName: string;
      className: string;
      dataset: Record<string, string>;
      style: Record<string, string>;
      children: StubEl[];
      attributes: Record<string, string>;
      hidden: boolean;
      disabled: boolean;
      open: boolean;
      isConnected: boolean;
      src: string;
      alt: string;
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
      _text: string;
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

    const makeEl = (tag: string): StubEl => {
      const el: StubEl = {
        tagName: tag.toUpperCase(),
        className: "",
        dataset: {},
        style: {},
        children: [],
        attributes: {},
        hidden: false,
        disabled: false,
        open: false,
        isConnected: true,
        src: "",
        alt: "",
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
        _text: "",
        setAttribute: (k, v) => {
          el.attributes[k] = v;
        },
        addEventListener: () => {},
        removeEventListener: () => {},
        append: (...nodes) => {
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
        },
        replaceChildren: (...nodes) => {
          el.children = [];
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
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
          return el._text;
        },
        set textContent(v: string) {
          el._text = v;
        },
      };
      return el;
    };

    const countClass = (node: StubEl, cls: string): number => {
      let n = node.className.split(/\s+/).includes(cls) ? 1 : 0;
      for (const c of node.children) n += countClass(c, cls);
      return n;
    };

    const prevDoc = (globalThis as { document?: unknown }).document;
    const prevDlg = (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
    (globalThis as { document?: unknown }).document = {
      createElement: (tag: string) => makeEl(tag),
      createTextNode: (t: string) => t,
      body: makeEl("body"),
    };
    (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = { prototype: { closedBy: true } };

    try {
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
    } finally {
      if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
      else (globalThis as { document?: unknown }).document = prevDoc;
      if (prevDlg === undefined) delete (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
      else (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = prevDlg;
    }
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

    type StubEl = {
      tagName: string;
      className: string;
      dataset: Record<string, string>;
      style: Record<string, string>;
      children: StubEl[];
      attributes: Record<string, string>;
      hidden: boolean;
      disabled: boolean;
      open: boolean;
      isConnected: boolean;
      rows: number;
      tabIndex: number;
      placeholder: string;
      value: string;
      scrollHeight: number;
      scrollTop: number;
      clientHeight: number;
      draggable: boolean;
      returnValue: string;
      _text: string;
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

    const makeEl = (tag: string): StubEl => {
      const el: StubEl = {
        tagName: tag.toUpperCase(),
        className: "",
        dataset: {},
        style: {},
        children: [],
        attributes: {},
        hidden: false,
        disabled: false,
        open: false,
        isConnected: true,
        rows: 1,
        tabIndex: 0,
        placeholder: "",
        value: "",
        scrollHeight: 0,
        scrollTop: 0,
        clientHeight: 0,
        draggable: false,
        returnValue: "",
        _text: "",
        onclick: null,
        setAttribute: (k, v) => {
          el.attributes[k] = v;
        },
        addEventListener: () => {},
        removeEventListener: () => {},
        append: (...nodes) => {
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
        },
        replaceChildren: (...nodes) => {
          el.children = [];
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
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
          return el._text;
        },
        set textContent(v: string) {
          el._text = v;
        },
      };
      return el;
    };

    const findByClass = (node: StubEl, cls: string): StubEl | null => {
      if (node.className.split(/\s+/).includes(cls)) return node;
      for (const c of node.children) {
        const hit = findByClass(c, cls);
        if (hit) return hit;
      }
      return null;
    };

    const prevDoc = (globalThis as { document?: unknown }).document;
    const prevDlg = (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
    (globalThis as { document?: unknown }).document = {
      createElement: (tag: string) => makeEl(tag),
      createTextNode: (t: string) => t,
      body: makeEl("body"),
    };
    (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = { prototype: { closedBy: true } };

    try {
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
    } finally {
      if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
      else (globalThis as { document?: unknown }).document = prevDoc;
      if (prevDlg === undefined) delete (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
      else (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = prevDlg;
    }
  });
});

describe("chat performance optimizations", () => {
  test("PaneChatStream.mergeItems fast path handles monotonic appends, tail updates, out-of-order inserts, and cap trims", () => {
    const stream = new PaneChatStream(3);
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

    // In-place tail update preserves order without duplicating.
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

    // Out-of-order insert falls back to sorting and maintains index integrity.
    stream.applyDelta({
      pane: 3,
      supported: true,
      reset: false,
      items: [{ seq: 15.5, kind: { Assistant: { text: "inserted" } } }],
      has_more: false,
      total_items: 21,
    });
    expect(stream.items[15].seq).toBe(15.5);

    // Updating an item after out-of-order sort still hits the right index.
    stream.applyDelta({
      pane: 3,
      supported: true,
      reset: false,
      items: [{ seq: 15.5, kind: { Assistant: { text: "inserted v2" } } }],
      has_more: false,
      total_items: 21,
    });
    expect(stream.items[15].kind).toEqual({ Assistant: { text: "inserted v2" } });
  });

  test("parseInlineTokens handles pathological unclosed delimiters in linear time with exact output", () => {
    const unclosedBold = "**".repeat(4000) + "tail";
    const unclosedStar = "*a\n".repeat(4000) + "*tail";
    const unclosedTicks = "`".repeat(4000);
    const unclosedLinks = "[a](".repeat(3000) + ")";
    const unclosedStrike = "~~".repeat(4000) + "tail";

    const start = performance.now();
    expect(parseInlineTokens("**unclosed bold")).toEqual([{ kind: "text", text: "**unclosed bold" }]);
    expect(parseInlineTokens("~~unclosed strike")).toEqual([{ kind: "text", text: "~~unclosed strike" }]);
    expect(parseInlineTokens("``bar`")).toEqual([
      { kind: "text", text: "`" },
      { kind: "code", text: "bar" },
    ]);
    expect(parseInlineTokens("[a](( [b](https://thurm.sh)")).toEqual([
      { kind: "text", text: "[a](( " },
      { kind: "link", label: "b", url: "https://thurm.sh/" },
    ]);
    expect(parseInlineTokens(unclosedBold).length).toBeGreaterThan(0);
    expect(parseInlineTokens(unclosedStar).length).toBeGreaterThan(0);
    expect(parseInlineTokens(unclosedTicks)).toEqual([{ kind: "text", text: unclosedTicks }]);
    expect(parseInlineTokens(unclosedLinks).length).toBeGreaterThan(0);
    expect(parseInlineTokens(unclosedStrike).length).toBeGreaterThan(0);
    const elapsedMs = performance.now() - start;
    // O(L) finishes in a few milliseconds; O(L^2) would take seconds.
    expect(elapsedMs).toBeLessThan(500);
  });

  test("ChatPaneController coalesces rAF renders, skips unchanged updatePaneInfo, and patches incrementally", () => {
    type StubEl = {
      tagName: string;
      className: string;
      dataset: Record<string, string>;
      style: Record<string, string>;
      children: StubEl[];
      attributes: Record<string, string>;
      hidden: boolean;
      disabled: boolean;
      open: boolean;
      isConnected: boolean;
      rows: number;
      tabIndex: number;
      placeholder: string;
      value: string;
      scrollHeight: number;
      scrollTop: number;
      clientHeight: number;
      draggable: boolean;
      returnValue: string;
      _text: string;
      replaceChildrenCount: number;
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

    const makeEl = (tag: string): StubEl => {
      const el: StubEl = {
        tagName: tag.toUpperCase(),
        className: "",
        dataset: {},
        style: {},
        children: [],
        attributes: {},
        hidden: false,
        disabled: false,
        open: false,
        isConnected: true,
        rows: 1,
        tabIndex: 0,
        placeholder: "",
        value: "",
        scrollHeight: 0,
        scrollTop: 0,
        clientHeight: 0,
        draggable: false,
        returnValue: "",
        _text: "",
        replaceChildrenCount: 0,
        setAttribute: (k, v) => {
          el.attributes[k] = v;
        },
        addEventListener: () => {},
        removeEventListener: () => {},
        append: (...nodes) => {
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
        },
        replaceChildren: (...nodes) => {
          el.replaceChildrenCount++;
          el.children = [];
          for (const n of nodes) if (typeof n !== "string") el.children.push(n);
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
          return el._text;
        },
        set textContent(v: string) {
          el._text = v;
        },
      };
      return el;
    };

    const findByClass = (node: StubEl, cls: string): StubEl | null => {
      if (node.className.split(/\s+/).includes(cls)) return node;
      for (const c of node.children) {
        const hit = findByClass(c, cls);
        if (hit) return hit;
      }
      return null;
    };

    const prevDoc = (globalThis as { document?: unknown }).document;
    const prevDlg = (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
    const prevRaf = (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame;
    const prevCancelRaf = (globalThis as { cancelAnimationFrame?: unknown }).cancelAnimationFrame;

    let nextRafId = 1;
    const rafQueue = new Map<number, () => void>();
    const flushRaf = () => {
      const cbs = [...rafQueue.entries()];
      rafQueue.clear();
      for (const [, cb] of cbs) cb();
    };

    (globalThis as { document?: unknown }).document = {
      createElement: (tag: string) => makeEl(tag),
      createTextNode: (t: string) => t,
      body: makeEl("body"),
    };
    (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = { prototype: { closedBy: true } };
    (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame = (cb: () => void) => {
      const id = nextRafId++;
      rafQueue.set(id, cb);
      return id;
    };
    (globalThis as { cancelAnimationFrame?: unknown }).cancelAnimationFrame = (id: number) => {
      rafQueue.delete(id);
    };

    try {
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
        agent: { status: "Working", name: "Claude", kind: "claude" },
      });
      expect(rafQueue.size).toBe(1);
      flushRaf();

      // Repeated updatePaneInfo with identical chat-relevant fields must NOT schedule another render!
      ctrl.updatePaneInfo({
        id: 4,
        title: "Claude",
        cwd: "/repo",
        agent: { status: "Working", name: "Claude", kind: "claude" },
      });
      expect(rafQueue.size).toBe(0);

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
      const colReplacesBeforeStream = col.replaceChildrenCount;

      // Burst of 20 streaming deltas coalesces into 1 rAF, never clears col, and keeps userEl untouched!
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
    } finally {
      if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
      else (globalThis as { document?: unknown }).document = prevDoc;
      if (prevDlg === undefined) delete (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement;
      else (globalThis as { HTMLDialogElement?: unknown }).HTMLDialogElement = prevDlg;
      if (prevRaf === undefined) delete (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame;
      else (globalThis as { requestAnimationFrame?: unknown }).requestAnimationFrame = prevRaf;
      if (prevCancelRaf === undefined) delete (globalThis as { cancelAnimationFrame?: unknown }).cancelAnimationFrame;
      else (globalThis as { cancelAnimationFrame?: unknown }).cancelAnimationFrame = prevCancelRaf;
    }
  });
});
