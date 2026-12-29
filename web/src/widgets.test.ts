import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
  BLOCK_MAX_DOCK_NODES,
  BLOCK_MAX_NODES,
  WIDGET_MAX_ACTION_ARGS_BYTES,
  WIDGET_MAX_BADGES_PER_PANE,
  WIDGET_MAX_BADGES_PER_PLUGIN,
  WIDGET_MAX_BADGES_TOTAL,
  WIDGET_MAX_CODE_BYTES,
  WIDGET_MAX_DEPTH,
  WIDGET_MAX_DIFF_BYTES,
  WIDGET_MAX_DIFF_LINES,
  WIDGET_MAX_GLOBAL_BADGES,
  WIDGET_MAX_GLOBAL_PANELS,
  WIDGET_MAX_ICON_BYTES,
  WIDGET_MAX_ID_BYTES,
  WIDGET_MAX_INPUT_BYTES,
  WIDGET_MAX_LANG_BYTES,
  WIDGET_MAX_LIST_ITEMS,
  WIDGET_MAX_MARKDOWN_BYTES,
  WIDGET_MAX_NODES_PER_PANEL,
  WIDGET_MAX_PANELS_PER_PANE,
  WIDGET_MAX_PANELS_PER_PLUGIN,
  WIDGET_MAX_PANELS_TOTAL,
  WIDGET_MAX_PANEL_JSON_BYTES,
  WIDGET_MAX_SHORT_TEXT_BYTES,
  WIDGET_MAX_STATS,
  WIDGET_MAX_TABLE_COLUMNS,
  WIDGET_MAX_TABLE_ROWS,
  WIDGET_MAX_TABS,
  WIDGET_MAX_TITLE_BYTES,
  WIDGET_RATE_BURST,
  WIDGET_RATE_PER_SEC,
  WidgetClientStore,
  buildBlockEventRequest,
  buildBlockKeyRequest,
  buildPanelActionRequest,
  decodeBlockInfo,
  decodeWidgetsChangedNotice,
  decodeWidgetsSnapshot,
  panelSelectionKey,
  reconcilePluginInspectorTabs,
  renderBadgePill,
  renderPluginBlock,
  renderPluginPanel,
  renderSafeMarkdown,
  renderWidgetNode,
  sanitizeWidgetText,
  validateSafeWidgetUrl,
  widgetIconGlyph,
  type PanelActionInvoke,
  type PanelInfo,
} from "./widgets";

type MockNode = {
  id: string;
  nodeType: number;
  tagName?: string;
  className: string;
  textContent: string;
  title: string;
  href: string;
  target: string;
  rel: string;
  disabled: boolean;
  type: string;
  value: string;
  placeholder: string;
  tabIndex?: number;
  hidden: boolean;
  dataset: Record<string, string>;
  attributes: Record<string, string>;
  style: {
    props: Record<string, string>;
    width?: string;
    setProperty: (k: string, v: string) => void;
  };
  parentNode: MockNode | null;
  readonly nextSibling: MockNode | null;
  children: MockNode[];
  onclick: (() => void) | null;
  oninput: (() => void) | null;
  onkeydown: ((e: { key: string; preventDefault: () => void }) => void) | null;
  onsubmit: ((e: { preventDefault: () => void }) => void) | null;
  focus: () => void;
  remove: () => void;
  insertBefore: (newNode: MockNode, refNode: MockNode | null) => MockNode;
  setAttribute: (k: string, v: string) => void;
  append: (...nodes: Array<MockNode | string>) => void;
  replaceChildren: (...nodes: Array<MockNode | string>) => void;
};

function makeMockDocument() {
  const doc: {
    activeElement: MockNode | null;
    createElement: (tag: string) => MockNode;
    createTextNode: (text: string) => MockNode;
    createDocumentFragment: () => MockNode;
  } = {
    activeElement: null,
    createElement: (tag: string) => createNode(tag, 1),
    createTextNode: (text: string) => makeTextNode(text),
    createDocumentFragment: () => createNode("#fragment", 11),
  };

  const attachChild = (parent: MockNode, child: MockNode, index?: number) => {
    if (child.parentNode) {
      if (doc.activeElement === child) doc.activeElement = null;
      const oldIdx = child.parentNode.children.indexOf(child);
      if (oldIdx >= 0) child.parentNode.children.splice(oldIdx, 1);
    }
    child.parentNode = parent;
    if (index === undefined || index < 0 || index >= parent.children.length) {
      parent.children.push(child);
    } else {
      parent.children.splice(index, 0, child);
    }
  };

  const createNode = (tagName: string, nodeType = 1): MockNode => {
    const node: MockNode = {
      id: "",
      nodeType,
      tagName: tagName.toUpperCase(),
      className: "",
      textContent: "",
      title: "",
      href: "",
      target: "",
      rel: "",
      disabled: false,
      type: "",
      value: "",
      placeholder: "",
      hidden: false,
      dataset: {},
      attributes: {},
      style: {
        props: {},
        setProperty(k: string, v: string) {
          this.props[k] = v;
        },
      },
      parentNode: null,
      get nextSibling() {
        if (!this.parentNode) return null;
        const idx = this.parentNode.children.indexOf(this);
        return idx >= 0 && idx + 1 < this.parentNode.children.length
          ? this.parentNode.children[idx + 1]
          : null;
      },
      children: [],
      onclick: null,
      oninput: null,
      onkeydown: null,
      onsubmit: null,
      focus() {
        doc.activeElement = this;
      },
      remove() {
        if (!this.parentNode) return;
        if (doc.activeElement === this) doc.activeElement = null;
        const idx = this.parentNode.children.indexOf(this);
        if (idx >= 0) this.parentNode.children.splice(idx, 1);
        this.parentNode = null;
      },
      insertBefore(newNode: MockNode, refNode: MockNode | null) {
        if (refNode === null) {
          attachChild(this, newNode);
          return newNode;
        }
        const idx = this.children.indexOf(refNode);
        attachChild(this, newNode, idx >= 0 ? idx : undefined);
        return newNode;
      },
      setAttribute(k: string, v: string) {
        this.attributes[k] = v;
      },
      append(...items: Array<MockNode | string>) {
        for (const item of items) {
          if (typeof item === "string") {
            attachChild(this, makeTextNode(item));
          } else if (item.nodeType === 11) {
            const moved = [...item.children];
            item.children = [];
            for (const c of moved) {
              c.parentNode = null;
              attachChild(this, c);
            }
          } else {
            attachChild(this, item);
          }
        }
      },
      replaceChildren(...items: Array<MockNode | string>) {
        for (const c of this.children) {
          if (doc.activeElement === c) doc.activeElement = null;
          c.parentNode = null;
        }
        this.children = [];
        this.append(...items);
      },
    };
    return node;
  };

  const makeTextNode = (text: string): MockNode => ({
    ...createNode("#text", 3),
    tagName: undefined,
    textContent: text,
  });

  return doc;
}

function withMockDocument<T>(fn: (doc: ReturnType<typeof makeMockDocument>) => T): T {
  const prev = (globalThis as { document?: unknown }).document;
  const doc = makeMockDocument();
  (globalThis as { document?: unknown }).document = doc;
  try {
    return fn(doc);
  } finally {
    if (prev === undefined) {
      delete (globalThis as { document?: unknown }).document;
    } else {
      (globalThis as { document?: unknown }).document = prev;
    }
  }
}

function collectTags(node: MockNode, out: string[] = []): string[] {
  if (node.tagName) out.push(node.tagName);
  for (const c of node.children) collectTags(c, out);
  return out;
}

function collectNodesByTag(node: MockNode, tag: string, out: MockNode[] = []): MockNode[] {
  if (node.tagName === tag.toUpperCase()) out.push(node);
  for (const c of node.children) collectNodesByTag(c, tag, out);
  return out;
}

function collectText(node: MockNode): string {
  if (node.nodeType === 3) return node.textContent;
  if (node.children.length === 0) return node.textContent;
  return node.children.map(collectText).join("");
}

const contract = JSON.parse(
  readFileSync(new URL("../../crates/thurm-proto/tests/widget_contract.json", import.meta.url), "utf8"),
) as Record<string, any>;

describe("widget_contract.json parity & forward compatibility", () => {

  test("bounds constants match widget_contract.json", () => {
    expect(contract.bounds).toEqual({
      max_id_bytes: WIDGET_MAX_ID_BYTES,
      max_title_bytes: WIDGET_MAX_TITLE_BYTES,
      max_short_text_bytes: WIDGET_MAX_SHORT_TEXT_BYTES,
      max_markdown_bytes: WIDGET_MAX_MARKDOWN_BYTES,
      max_icon_bytes: WIDGET_MAX_ICON_BYTES,
      max_panel_json_bytes: WIDGET_MAX_PANEL_JSON_BYTES,
      max_action_args_bytes: WIDGET_MAX_ACTION_ARGS_BYTES,
      max_badges_per_plugin: WIDGET_MAX_BADGES_PER_PLUGIN,
      max_badges_per_pane: WIDGET_MAX_BADGES_PER_PANE,
      max_global_badges: WIDGET_MAX_GLOBAL_BADGES,
      max_badges_total: WIDGET_MAX_BADGES_TOTAL,
      max_panels_per_plugin: WIDGET_MAX_PANELS_PER_PLUGIN,
      max_panels_per_pane: WIDGET_MAX_PANELS_PER_PANE,
      max_global_panels: WIDGET_MAX_GLOBAL_PANELS,
      max_panels_total: WIDGET_MAX_PANELS_TOTAL,
      max_nodes_per_panel: WIDGET_MAX_NODES_PER_PANEL,
      max_depth: WIDGET_MAX_DEPTH,
      max_list_items: WIDGET_MAX_LIST_ITEMS,
      rate_burst: WIDGET_RATE_BURST,
      rate_per_sec: WIDGET_RATE_PER_SEC,
    });
  });

  test("decodes canonical snapshot and partitions pane/global badges & panels", () => {
    const snap = decodeWidgetsSnapshot(contract.snapshot);
    expect(snap.seq).toBe(42);
    expect(snap.badges).toHaveLength(3);
    expect(snap.panels).toHaveLength(2);

    const store = new WidgetClientStore();
    store.applySnapshot(snap);

    expect(store.globalBadges().map((b) => b.id)).toEqual(["build-warn"]);
    expect(store.badgesForPane(4, "sidebar").map((b) => b.id)).toEqual(["git-dirty", "tests-ok"]);
    expect(store.badgesForPane(4, "header").map((b) => b.id)).toEqual(["git-dirty"]);
    expect(store.panelsForPane(4).map((p) => p.id)).toEqual(["global-notes", "pulse"]);
    expect(store.panelsForPane(99).map((p) => p.id)).toEqual(["global-notes"]);

    const notice = decodeWidgetsChangedNotice(contract.notice_widgets_changed);
    expect(notice).toEqual({
      kind: "all",
      seq: 42,
      pane: 4,
      plugin: "plugin:workspace-pulse",
    });

    const invoke = contract.action_invoke as PanelActionInvoke;
    expect(buildPanelActionRequest(invoke)).toEqual({
      Ext: {
        method: "ui.panel.action",
        params: JSON.stringify({
          plugin: "plugin:workspace-pulse",
          panel_id: "pulse",
          button_id: "add-todo",
          pane: 4,
        }),
      },
    });
  });

  test("decodes forward_compat unknown node kinds and unknown fields gracefully", () => {
    const snap = decodeWidgetsSnapshot(contract.forward_compat);
    expect(snap.seq).toBe(99);
    expect(snap.badges[0]).toMatchObject({
      plugin: "plugin:future",
      id: "min-badge",
      text: "ok",
      tone: "neutral",
      target: "both",
      order: 0,
    });
    expect(snap.panels[0].nodes).toEqual([
      { kind: "unknown" },
      { kind: "text", text: "known sibling", tone: "neutral", style: "body", multiline: false },
    ]);

    withMockDocument(() => {
      const container = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(container as unknown as HTMLElement, snap.panels[0], { onAction: () => {} });
      expect(collectText(container)).toContain("known sibling");
    });
  });

  test("maps unknown enum variants to safe defaults without failing snapshot decode", () => {
    const snap = decodeWidgetsSnapshot(contract.forward_compat_unknown_enums);
    expect(snap.seq).toBe(100);
    expect(snap.badges[0].tone).toBe("neutral");
    expect(snap.badges[0].target).toBe("both");
    expect(snap.panels[0].nodes).toEqual([
      { kind: "text", text: "hi", tone: "neutral", style: "body", multiline: false },
      {
        kind: "progress",
        value: 0.5,
        max: 1.0,
        label: null,
        sublabel: null,
        style: "ring",
        tone: "neutral",
      },
      {
        kind: "button",
        id: "b1",
        label: "Click",
        icon: null,
        style: "secondary",
        disabled: false,
        action: null,
        args: null,
      },
    ]);
  });
});

describe("store caps, sorting & action invocations", () => {
  test("enforces 4-badge pane cap and 8-badge global cap without cross-displacement", () => {
    const badges = [
      ...Array.from({ length: 6 }, (_, i) => ({
        plugin: "plugin:p",
        id: `pane-b${i}`,
        pane: 7,
        text: `P${i}`,
        order: 6 - i,
      })),
      ...Array.from({ length: 10 }, (_, i) => ({
        plugin: "plugin:g",
        id: `global-b${i}`,
        pane: null,
        text: `G${i}`,
        order: 10 - i,
      })),
    ];

    const store = new WidgetClientStore();
    store.applySnapshot(decodeWidgetsSnapshot({ seq: 5, badges, panels: [] }));

    const paneBadges = store.badgesForPane(7, "sidebar");
    expect(paneBadges).toHaveLength(WIDGET_MAX_BADGES_PER_PANE);
    expect(paneBadges.map((b) => b.id)).toEqual(["pane-b5", "pane-b4", "pane-b3", "pane-b2"]);

    const tabBadges = store.badgesForTab([7, 8], "sidebar");
    expect(tabBadges).toHaveLength(WIDGET_MAX_BADGES_PER_PANE);

    const globals = store.globalBadges();
    expect(globals).toHaveLength(WIDGET_MAX_GLOBAL_BADGES);
    expect(globals.map((b) => b.id)).toEqual([
      "global-b9",
      "global-b8",
      "global-b7",
      "global-b6",
      "global-b5",
      "global-b4",
      "global-b3",
      "global-b2",
    ]);

    store.clear();
    expect(store.allBadges()).toHaveLength(0);
    expect(store.allPanels()).toHaveLength(0);
  });

  test("global panels omit pane in ui.panel.action requests and disabled buttons do not fire", () => {
    const panel: PanelInfo = {
      plugin: "plugin:notes",
      id: "global-notes",
      pane: null,
      title: "Notes",
      icon: null,
      order: 0,
      updated_seq: 1,
      nodes: [
        {
          kind: "button",
          id: "run",
          label: "Run",
          icon: "play.fill",
          style: "primary",
          disabled: false,
          action: "notes.sync",
          args: null,
        },
        {
          kind: "button",
          id: "locked",
          label: "Locked",
          icon: null,
          style: "destructive",
          disabled: true,
          action: null,
          args: null,
        },
      ],
    };

    expect(panelSelectionKey(panel)).toBe("plugin:notes\0global-notes\0global");

    const fired: PanelActionInvoke[] = [];
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(root as unknown as HTMLElement, panel, {
        onAction: (invoke) => fired.push(invoke),
      });
      const buttons = collectNodesByTag(root, "button");
      expect(buttons).toHaveLength(2);
      buttons[0].onclick?.();
      buttons[1].onclick?.();
    });

    expect(fired).toEqual([
      { plugin: "plugin:notes", panel_id: "global-notes", button_id: "run", pane: null },
    ]);
    expect(buildPanelActionRequest(fired[0])).toEqual({
      Ext: {
        method: "ui.panel.action",
        params: JSON.stringify({
          plugin: "plugin:notes",
          panel_id: "global-notes",
          button_id: "run",
        }),
      },
    });
  });
});

describe("strictly text-only DOM, XSS defense & scalar sanitization", () => {
  test("widgets.ts and main.ts never use innerHTML/outerHTML/insertAdjacentHTML/document.write", () => {
    const widgetsSrc = readFileSync(new URL("./widgets.ts", import.meta.url), "utf8");
    const mainSrc = readFileSync(new URL("./main.ts", import.meta.url), "utf8");
    for (const src of [widgetsSrc, mainSrc]) {
      expect(src).not.toMatch(/\b(innerHTML|outerHTML|insertAdjacentHTML|document\.write)\b/);
    }
  });

  test("XSS payloads in badges, panels, KV, lists, and markdown render strictly as inert text", () => {
    const snap = decodeWidgetsSnapshot({
      seq: 1,
      badges: [
        {
          plugin: "plugin:xss",
          id: "b1",
          pane: 1,
          text: "<img src=x onerror=alert(1)>",
          tooltip: "<script>alert(1)</script>",
        },
      ],
      panels: [
        {
          plugin: "plugin:xss",
          id: "p1",
          pane: 1,
          title: "<script>alert(1)</script>",
          nodes: [
            { kind: "text", text: "<img src=x onerror=alert(1)>" },
            { kind: "key_value", key: "<b>k</b>", value: "<svg onload=alert(1)>" },
            {
              kind: "list",
              title: "<iframe src=x>",
              items: [{ title: "<img src=x onerror=alert(1)>", subtitle: "<script>2</script>", badge: "<s>x</s>" }],
            },
            {
              kind: "markdown",
              text: [
                "# <script>alert(1)</script>",
                "- <img src=x onerror=alert(1)>",
                "- [bad1](javascript:alert(1))",
                "- [bad2](data:text/html,<script>alert(1)</script>)",
                "- [bad3](vbscript:msgbox(1))",
                "- [bad4](file:///etc/passwd)",
                "- [bad5](https://user:pass@example.com/)",
                "- [good](HTTPS://example.com/docs?q=1)",
              ].join("\n"),
            },
          ],
        },
      ],
    });

    withMockDocument(() => {
      const pill = renderBadgePill(snap.badges[0]) as unknown as MockNode;
      const pillTags = collectTags(pill);
      expect(pillTags).not.toContain("IMG");
      expect(pillTags).not.toContain("SCRIPT");
      expect(collectText(pill)).toBe("<img src=x onerror=alert(1)>");
      expect(pill.title).toBe("<script>alert(1)</script>");

      const container = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(container as unknown as HTMLElement, snap.panels[0], { onAction: () => {} });
      const tags = collectTags(container);
      expect(tags).not.toContain("IMG");
      expect(tags).not.toContain("SCRIPT");
      expect(tags).not.toContain("SVG");
      expect(tags).not.toContain("IFRAME");

      const links = collectNodesByTag(container, "a");
      expect(links).toHaveLength(1);
      expect(links[0].href).toBe("https://example.com/docs?q=1");
      expect(links[0].target).toBe("_blank");
      expect(links[0].rel).toBe("noopener noreferrer");
      expect(links[0].textContent).toBe("good");

      const fullText = collectText(container);
      expect(fullText).toContain("[bad1](javascript:alert(1))");
      expect(fullText).toContain("[bad2](data:text/html,<script>alert(1)</script>)");
      expect(fullText).toContain("[bad3](vbscript:msgbox(1))");
      expect(fullText).toContain("[bad4](file:///etc/passwd)");
      expect(fullText).toContain("[bad5](https://user:pass@example.com/)");
    });

    expect(validateSafeWidgetUrl("javascript:alert(1)")).toBeNull();
    expect(validateSafeWidgetUrl("data:text/html,1")).toBeNull();
    expect(validateSafeWidgetUrl("vbscript:1")).toBeNull();
    expect(validateSafeWidgetUrl("file:///etc/hosts")).toBeNull();
    expect(validateSafeWidgetUrl("https://example.com/ok")).toBe("https://example.com/ok");
  });

  test("strips forbidden control, C1, U+2028/U+2029, and bidi scalars including grapheme-prefix tricks", () => {
    expect(sanitizeWidgetText("a\u0000b\u0007c\u007fd\u0085e\u2028f\u2029g", false)).toBe("abcdefg");
    expect(sanitizeWidgetText("safe\u202Eevil\u2066x\u061Cy\u200Ez\u200Fw", false)).toBe("safeevilxyzw");
    // Prepend/Extend grapheme prefix tricks (\u0600, \u0301) cannot smuggle \u202E past scalar filter.
    expect(sanitizeWidgetText("\u0600\u202Eabc\u0301\u202E", false)).toBe("\u0600abc\u0301");

    // Multiline permits \n and \t while stripping \r, \0, U+2028, and bidi controls.
    expect(sanitizeWidgetText("line1\n\tline2\r\0\u2028\u202E", true)).toBe("line1\n\tline2");
    expect(sanitizeWidgetText("line1\n\tline2", false)).toBe("line1line2");
  });

  test("markdown parser preserves snake_case identifiers and builds semantic elements safely", () => {
    withMockDocument(() => {
      const frag = renderSafeMarkdown(
        "### Status\n- `widget_contract_json` is *ready* and **tested**\n- See [docs](https://example.com)",
      ) as unknown as MockNode;
      expect(collectNodesByTag(frag, "h3")).toHaveLength(1);
      expect(collectNodesByTag(frag, "ul")).toHaveLength(1);
      expect(collectNodesByTag(frag, "li")).toHaveLength(2);
      expect(collectNodesByTag(frag, "code")).toHaveLength(1);
      expect(collectNodesByTag(frag, "em")).toHaveLength(1);
      expect(collectNodesByTag(frag, "strong")).toHaveLength(1);
      expect(collectNodesByTag(frag, "a")).toHaveLength(1);
    });
  });

  test("enforces depth <= 6, node <= 128, list items <= 64, and progress bounds on decode/render", () => {
    let deep: Record<string, unknown> = { kind: "text", text: "depth 7" };
    for (let i = 0; i < 6; i++) {
      deep = { kind: "section", children: [deep] };
    }
    const snap = decodeWidgetsSnapshot({
      seq: 1,
      badges: [],
      panels: [
        {
          plugin: "plugin:bounds",
          id: "p1",
          title: "Bounds",
          nodes: [
            deep,
            { kind: "progress", value: -5, max: 0, style: "bar" },
            { kind: "progress", value: Number.NaN, max: 10, style: "ring" },
            {
              kind: "list",
              items: Array.from({ length: 80 }, (_, i) => ({ title: `item-${i}` })),
            },
          ],
        },
      ],
    });

    const panel = snap.panels[0];
    // Depth-7 leaf was dropped at depth 7 (> 6)
    let cursor: any = panel.nodes[0];
    for (let i = 0; i < 5; i++) {
      expect(cursor.kind).toBe("section");
      cursor = cursor.children[0];
    }
    expect(cursor.kind).toBe("section");
    expect(cursor.children).toEqual([]);

    expect(panel.nodes[1]).toMatchObject({ kind: "progress", value: 0, max: 1.0, style: "bar" });
    expect(panel.nodes[2]).toMatchObject({ kind: "progress", value: 0, max: 10, style: "ring" });
    expect((panel.nodes[3] as any).items).toHaveLength(WIDGET_MAX_LIST_ITEMS);

    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      expect(
        renderWidgetNode(
          { kind: "text", text: "too deep", tone: "neutral", style: "body", multiline: false },
          panel,
          { onAction: () => {} },
          WIDGET_MAX_DEPTH + 1,
        ),
      ).toBeNull();
      renderPluginPanel(root as unknown as HTMLElement, panel, { onAction: () => {} });
      expect(collectNodesByTag(root, "li")).toHaveLength(WIDGET_MAX_LIST_ITEMS);
    });
  });

  test("renders full contract panel node types, empty list fallback, busy/error states, and CSS classes", () => {
    const snap = decodeWidgetsSnapshot(contract.snapshot);
    const pulsePanel = snap.panels.find((p) => p.id === "pulse")!;
    const emptyPanel = snap.panels.find((p) => p.id === "global-notes")!;
    const invoked: PanelActionInvoke[] = [];

    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(root as unknown as HTMLElement, pulsePanel, {
        busyButtonIds: new Set(["refresh"]),
        errorMessage: "Rate limited",
        onAction: (inv) => invoked.push(inv),
      });

      const text = collectText(root);
      expect(text).toContain("Workspace Pulse");
      expect(text).toContain("Pane 4");
      expect(text).toContain("Rate limited");
      expect(text).toContain("75%");
      expect(text).toContain("3 of 5");
      expect(text).toContain("Review widget contract");
      expect(text).toContain("Line 1\n\tLine 2");

      const progressBars = collectNodesByTag(root, "div").filter(
        (n) => n.attributes.role === "progressbar",
      );
      expect(progressBars).toHaveLength(2);
      expect(progressBars[0].style.props["--widget-progress"]).toBe("75%");
      expect(progressBars[1].children[0].style.width).toBe("60%");

      const btns = collectNodesByTag(root, "button");
      expect(btns).toHaveLength(3);
      expect(btns[0].disabled).toBe(false);
      expect(btns[1].disabled).toBe(true); // busy
      expect(btns[2].disabled).toBe(true); // disabled
      btns[0].onclick?.();
      btns[1].onclick?.();
      expect(invoked).toEqual([
        { plugin: "plugin:workspace-pulse", panel_id: "pulse", button_id: "add-todo", pane: 4 },
      ]);

      // Empty list & empty panel
      const emptyRoot = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(emptyRoot as unknown as HTMLElement, emptyPanel, { onAction: () => {} });
      expect(collectText(emptyRoot)).toContain("Global");
      expect(collectText(emptyRoot)).toContain("No items to display.");

      const emptyListRoot = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(
        emptyListRoot as unknown as HTMLElement,
        {
          ...emptyPanel,
          nodes: [{ kind: "list", title: "Items", items: [], empty_text: "Nothing queued" }],
        },
        { onAction: () => {} },
      );
      expect(collectText(emptyListRoot)).toContain("Nothing queued");
    });

    const css = readFileSync(new URL("./style.css", import.meta.url), "utf8");
    for (const selector of [
      ".widget-global-badges",
      ".tab-widget-badges",
      ".pane-widget-badges",
      ".widget-badge-pill",
      ".widget-panel-head",
      ".widget-progress-ring",
      ".widget-progress-fill",
      ".widget-btn",
      ".widget-md-link",
    ]) {
      expect(css).toContain(selector);
    }
  });

  test("renderSafeMarkdown terminates cleanly on bare list markers and bare headings", () => {
    withMockDocument(() => {
      for (const sample of ["- ", "*  ", "a\n- ", "a\n* ", "# ", "a\n# "]) {
        const frag = renderSafeMarkdown(sample) as unknown as MockNode;
        expect(collectNodesByTag(frag, "p").length).toBeGreaterThanOrEqual(1);
        expect(collectNodesByTag(frag, "ul")).toHaveLength(0);
        expect(collectText(frag)).toContain(sample.includes("a") ? "a" : sample[0]);
      }
    });
  });

  test("reconcilePluginInspectorTabs reuses tab buttons in place and preserves focus across refreshes", () => {
    withMockDocument((doc) => {
      const strip = doc.createElement("div");
      const tasksTab = doc.createElement("button");
      tasksTab.id = "inspector-tab-tasks";
      const diffTab = doc.createElement("button");
      diffTab.id = "inspector-tab-diff";
      const closeBtn = doc.createElement("button");
      closeBtn.id = "inspector-close";
      strip.append(tasksTab, diffTab, closeBtn);

      const tabButtons = new Map<string, HTMLButtonElement>();
      const makePanel = (id: string, title: string, icon: string | null = null): PanelInfo => ({
        plugin: "plugin:demo",
        id,
        pane: 4,
        title,
        icon,
        order: 0,
        nodes: [],
        updated_seq: 1,
      });

      const p1 = makePanel("alpha", "Alpha", "doc.text");
      const p2 = makePanel("beta", "Beta");
      const k1 = panelSelectionKey(p1);
      const k2 = panelSelectionKey(p2);

      // Initial render with [alpha, beta]
      const r1 = reconcilePluginInspectorTabs({
        tabsStrip: strip as unknown as HTMLElement,
        closeBtn: closeBtn as unknown as HTMLElement,
        tabButtons,
        panels: [p1, p2],
        inspectorTab: "plugin",
        activeKey: k1,
        onSelectPanel: () => {},
      });
      expect(r1.activeTabId).toBe("inspector-tab-plugin-0");
      expect(strip.children.map((c) => c.id)).toEqual([
        "inspector-tab-tasks",
        "inspector-tab-diff",
        "inspector-tab-plugin-0",
        "inspector-tab-plugin-1",
        "inspector-close",
      ]);

      const btnAlpha = tabButtons.get(k1)! as unknown as MockNode;
      const btnBeta = tabButtons.get(k2)! as unknown as MockNode;
      btnAlpha.focus();
      expect(doc.activeElement).toBe(btnAlpha);

      // Refresh with updated title/icon + selection change + new sibling inserted before closeBtn
      const p1Updated = makePanel("alpha", "Alpha v2", "checkmark.circle");
      const p3 = makePanel("gamma", "Gamma");
      const k3 = panelSelectionKey(p3);
      const r2 = reconcilePluginInspectorTabs({
        tabsStrip: strip as unknown as HTMLElement,
        closeBtn: closeBtn as unknown as HTMLElement,
        tabButtons,
        panels: [p3, p1Updated, p2],
        inspectorTab: "plugin",
        activeKey: k2,
        onSelectPanel: () => {},
      });

      // Exact button instances preserved and focus remains on btnAlpha
      expect(tabButtons.get(k1) as unknown as MockNode).toBe(btnAlpha);
      expect(tabButtons.get(k2) as unknown as MockNode).toBe(btnBeta);
      expect(doc.activeElement).toBe(btnAlpha);
      expect(btnAlpha.title).toBe("Alpha v2");
      expect(collectText(btnAlpha)).toContain("Alpha v2");
      expect(btnAlpha.attributes["aria-selected"]).toBe("false");
      expect(btnBeta.attributes["aria-selected"]).toBe("true");
      expect(r2.activeTabId).toBe("inspector-tab-plugin-2");
      expect(strip.children[strip.children.length - 1]).toBe(closeBtn);
      expect(tabButtons.has(k3)).toBe(true);

      // Remove gamma and beta: alpha remains same instance & focused before closeBtn
      reconcilePluginInspectorTabs({
        tabsStrip: strip as unknown as HTMLElement,
        closeBtn: closeBtn as unknown as HTMLElement,
        tabButtons,
        panels: [p1Updated],
        inspectorTab: "plugin",
        activeKey: k1,
        onSelectPanel: () => {},
      });
      expect(tabButtons.get(k1) as unknown as MockNode).toBe(btnAlpha);
      expect(tabButtons.has(k2)).toBe(false);
      expect(tabButtons.has(k3)).toBe(false);
      expect(doc.activeElement).toBe(btnAlpha);
      expect(strip.children.map((c) => c.id)).toEqual([
        "inspector-tab-tasks",
        "inspector-tab-diff",
        "inspector-tab-plugin-0",
        "inspector-close",
      ]);
    });
  });

  test("decodes and renders extended widget nodes and plugin blocks safely", () => {
    const ext = contract as unknown as {
      extended_nodes: unknown[];
      block_sample: unknown;
    };
    const block = decodeBlockInfo(ext.block_sample);
    expect(block).not.toBeNull();
    expect(block!.id).toBe("blk-1");
    expect(block!.dock).toHaveLength(1);

    const req = buildBlockEventRequest({
      id: "blk-1",
      kind: "tab",
      control_id: "view-tabs",
      tab_id: "diff",
    });
    expect(req.Ext.method).toBe("blocks.event");
    expect(JSON.parse(req.Ext.params)).toEqual({
      id: "blk-1",
      kind: "tab",
      control_id: "view-tabs",
      tab_id: "diff",
    });
    const kreq = buildBlockKeyRequest("blk-1", "Enter", ["shift"]);
    expect(kreq.Ext.method).toBe("blocks.key");
    expect(JSON.parse(kreq.Ext.params)).toEqual({
      id: "blk-1",
      key: "Enter",
      modifiers: ["shift"],
    });

    const decodedExt = decodeBlockInfo({
      id: "blk-ext",
      plugin: "plugin:dashboard",
      kind: "overview",
      title: "Extended",
      nodes: ext.extended_nodes,
      dock: [{ kind: "button", id: "ok", label: "OK" }],
    });
    expect(decodedExt).not.toBeNull();
    expect(decodedExt!.nodes.map((n) => n.kind)).toEqual([
      "tabs",
      "stats",
      "badge",
      "input",
      "table",
      "code",
      "diff",
    ]);

    const events: unknown[] = [];
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, decodedExt!, {
        onAction: () => {},
        onBlockEvent: (ev) => events.push(ev),
      });
      const text = collectText(root);
      expect(text).toContain("Overview");
      expect(text).toContain("Open PRs");
      expect(text).toContain("CI green");
      expect(text).toContain("healthy");
      expect(text).toContain("println!");
      expect(text).toContain("+let x = 2;");

      const tabs = collectNodesByTag(root, "button").filter((b) => b.attributes.role === "tab");
      expect(tabs).toHaveLength(2);
      tabs[1].onclick?.();
      expect(events).toEqual([
        { id: "blk-ext", kind: "tab", control_id: "view-tabs", tab_id: "diff" },
      ]);

      // Dock button routes consistently via onBlockEvent.
      const dockBtns = collectNodesByTag(root, "button").filter((b) => b.dataset.buttonId === "ok");
      expect(dockBtns).toHaveLength(1);
      dockBtns[0].onclick?.();
      expect(events).toContainEqual({ id: "blk-ext", kind: "button", control_id: "ok" });
    });
  });

  test("extended bounds constants match widget_contract.json", () => {
    expect(contract.extended_bounds).toMatchObject({
      max_table_columns: WIDGET_MAX_TABLE_COLUMNS,
      max_table_rows: WIDGET_MAX_TABLE_ROWS,
      max_code_bytes: WIDGET_MAX_CODE_BYTES,
      max_diff_bytes: WIDGET_MAX_DIFF_BYTES,
      max_tabs: WIDGET_MAX_TABS,
      max_stats: WIDGET_MAX_STATS,
      max_input_bytes: WIDGET_MAX_INPUT_BYTES,
      max_lang_bytes: WIDGET_MAX_LANG_BYTES,
      block_max_nodes: BLOCK_MAX_NODES,
      block_max_dock_nodes: BLOCK_MAX_DOCK_NODES,
    });
  });

  test("display-only inspector panels omit interactive affordances for tabs, input, table, and list", () => {
    const panel: PanelInfo = {
      plugin: "plugin:readonly",
      id: "ro-panel",
      pane: 1,
      title: "Readonly",
      icon: null,
      order: 0,
      updated_seq: 1,
      nodes: [
        {
          kind: "tabs",
          id: "t1",
          active: "a",
          tabs: [
            { id: "a", label: "Tab A", icon: null, badge: null },
            { id: "b", label: "Tab B", icon: null, badge: null },
          ],
        },
        {
          kind: "input",
          id: "q",
          value: "hello",
          placeholder: "Search...",
          submit_label: "Go",
        },
        {
          kind: "table",
          id: "tbl-1",
          selectable: true,
          selected_row: "r1",
          empty_text: null,
          columns: [{ id: "c1", label: "Col", align: "left", width_weight: null }],
          rows: [{ id: "r1", cells: ["val"], tone: "accent" }],
        },
        {
          kind: "list",
          title: "Items",
          empty_text: null,
          items: [{ id: "li-1", title: "One", subtitle: null, badge: null, icon: null, tone: "neutral" }],
        },
      ],
    };

    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginPanel(root as unknown as HTMLElement, panel, { onAction: () => {} });
      expect(collectNodesByTag(root, "button")).toHaveLength(0);
      expect(collectNodesByTag(root, "input")).toHaveLength(0);
      expect(collectNodesByTag(root, "form")).toHaveLength(0);
      const tabSpans = collectNodesByTag(root, "span").filter((s) => s.className.includes("widget-tab"));
      expect(tabSpans.length).toBeGreaterThanOrEqual(2);
      expect(tabSpans.every((s) => s.className.includes("readonly") && s.onclick === null)).toBe(true);
      const trs = collectNodesByTag(root, "tr").filter((tr) => tr.dataset.rowId === "r1");
      expect(trs).toHaveLength(1);
      expect(trs[0].className).not.toContain("selectable");
      expect(trs[0].tabIndex).toBeUndefined();
      expect(trs[0].onclick).toBeNull();
      const lis = collectNodesByTag(root, "li");
      expect(lis).toHaveLength(1);
      expect(lis[0].className).not.toContain("selectable");
      expect(lis[0].tabIndex).toBeUndefined();
      expect(lis[0].onclick).toBeNull();
    });
  });

  test("plugin block dispatches list_select, keyboard table_select with control_id, column weights, and stat icons", () => {
    const decoded = decodeBlockInfo({
      id: "blk-interactive",
      plugin: "plugin:dash",
      kind: "dash",
      title: "Dash",
      nodes: [
        {
          kind: "list",
          title: "PRs",
          items: [{ id: "pr-42", title: "Fix bug" }],
        },
        {
          kind: "table",
          id: "services",
          selectable: true,
          selected_row: "svc-1",
          columns: [
            { id: "name", label: "Name", align: "left", width_weight: 2 },
            { id: "cpu", label: "CPU", align: "right", width_weight: 1 },
            { id: "mem", label: "Mem", align: "center", width_weight: 1 },
          ],
          rows: [
            { id: "svc-1", cells: ["api", "12%", "1G"], tone: "success" },
            { id: "svc-2", cells: ["worker", "88%", "4G"], tone: "warning" },
          ],
        },
        {
          kind: "table",
          columns: [
            { id: "a", label: "A", align: "left", width_weight: 1e308 },
            { id: "b", label: "B", align: "right", width_weight: 1e308 },
          ],
          rows: [{ cells: ["x", "y"] }],
        },
        {
          kind: "stats",
          items: [
            { label: "Open PRs", value: "4", delta: "+1", tone: "accent", icon: "git-pull-request" },
            { label: "Throughput", value: "98/s", delta: "-2", tone: "danger", icon: "chart.bar" },
          ],
        },
      ],
      dock: [],
    });
    expect(decoded).not.toBeNull();
    expect(widgetIconGlyph("git-pull-request")).not.toBeNull();
    expect(widgetIconGlyph("chart.bar")).not.toBeNull();

    const events: unknown[] = [];
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, decoded!, {
        onAction: () => {},
        onBlockEvent: (ev) => events.push(ev),
      });

      const li = collectNodesByTag(root, "li")[0];
      expect(li.className).toContain("selectable");
      expect(li.tabIndex).toBe(0);
      expect(li.attributes.role).toBe("button");
      li.onclick?.();
      let prevented = false;
      li.onkeydown?.({ key: "Enter", preventDefault: () => { prevented = true; } });
      expect(prevented).toBe(true);

      const tables = collectNodesByTag(root, "table");
      expect(tables).toHaveLength(2);
      expect(tables[0].className).toContain("weighted");
      const cols0 = collectNodesByTag(tables[0], "col");
      expect(cols0.map((c) => c.style.width)).toEqual(["50.00%", "25.00%", "25.00%"]);
      const cols1 = collectNodesByTag(tables[1], "col");
      expect(cols1.map((c) => c.style.width)).toEqual(["50.00%", "50.00%"]);

      const svcRows = collectNodesByTag(tables[0], "tr").filter((tr) => tr.dataset.rowId);
      expect(svcRows).toHaveLength(2);
      expect(svcRows[0].className).toContain("selected");
      expect(svcRows[0].className).toContain("selectable");
      expect(svcRows[0].attributes["aria-selected"]).toBe("true");
      expect(svcRows[1].attributes["aria-selected"]).toBe("false");
      expect(svcRows[1].tabIndex).toBe(0);
      expect(svcRows[1].attributes.role).toBe("button");
      svcRows[0].onclick?.();
      let rowPrevented = false;
      svcRows[1].onkeydown?.({ key: " ", preventDefault: () => { rowPrevented = true; } });
      expect(rowPrevented).toBe(true);

      const statIcons = collectNodesByTag(root, "span").filter((s) =>
        s.className.includes("widget-stat-icon"),
      );
      expect(statIcons).toHaveLength(2);
      expect(statIcons[0].textContent).toBe(widgetIconGlyph("git-pull-request")!);
      expect(statIcons[1].textContent).toBe(widgetIconGlyph("chart.bar")!);
    });

    expect(events).toEqual([
      { id: "blk-interactive", kind: "list_select", row_id: "pr-42" },
      { id: "blk-interactive", kind: "list_select", row_id: "pr-42" },
      { id: "blk-interactive", kind: "table_select", control_id: "services", row_id: "svc-1" },
      { id: "blk-interactive", kind: "table_select", control_id: "services", row_id: "svc-2" },
    ]);

    const css = readFileSync(new URL("./style.css", import.meta.url), "utf8");
    for (const selector of [
      ".widget-table.weighted",
      ".widget-table th.align-center",
      ".widget-table td.align-right",
      ".widget-table tr.tone-accent",
      ".widget-table tr.tone-success",
      ".widget-table tr.tone-warning",
      ".widget-table tr.tone-danger",
      ".widget-stat-icon",
      ".widget-stat-delta.tone-accent",
      ".widget-stat-delta.tone-danger",
      ".widget-diff-truncated",
    ]) {
      expect(css).toContain(selector);
    }
  });

  test("caps diff DOM lines with truncation notice and classifies +++/--- inside hunks accurately", () => {
    const hunkDiff = [
      "diff --git a/a.rs b/a.rs",
      "--- a/a.rs",
      "+++ b/a.rs",
      "@@ -1,2 +1,2 @@",
      "---old comment",
      "+++i;",
      "diff --git a/b.rs b/b.rs",
      "--- a/b.rs",
      "+++ b/b.rs",
    ].join("\n");

    const hugeDiff = Array.from({ length: WIDGET_MAX_DIFF_LINES + 25 }, (_, i) => `+line ${i}`).join("\n");

    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(
        root as unknown as HTMLElement,
        decodeBlockInfo({
          id: "blk-diff",
          plugin: "plugin:git",
          kind: "diff",
          title: "Diff",
          nodes: [
            { kind: "diff", path: "multi", text: hunkDiff },
            { kind: "diff", path: "huge", text: hugeDiff },
          ],
          dock: [],
        })!,
        { onAction: () => {}, onBlockEvent: () => {} },
      );

      const diffBoxes = collectNodesByTag(root, "div").filter((d) => d.className === "widget-diff");
      expect(diffBoxes).toHaveLength(2);
      const lines = diffBoxes[0].children.filter((c) => c.className.startsWith("widget-diff-line"));
      expect(lines[1].className).toBe("widget-diff-line"); // --- a/a.rs header
      expect(lines[2].className).toBe("widget-diff-line"); // +++ b/a.rs header
      expect(lines[3].className).toBe("widget-diff-line hunk");
      expect(lines[4].className).toBe("widget-diff-line del"); // ---old comment inside hunk
      expect(lines[5].className).toBe("widget-diff-line add"); // +++i; inside hunk
      expect(lines[7].className).toBe("widget-diff-line"); // --- a/b.rs header
      expect(lines[8].className).toBe("widget-diff-line"); // +++ b/b.rs header

      const hugeLines = diffBoxes[1].children.filter((c) => c.className.startsWith("widget-diff-line"));
      expect(hugeLines).toHaveLength(WIDGET_MAX_DIFF_LINES);
      const trunc = diffBoxes[1].children.find((c) => c.className === "widget-diff-truncated");
      expect(trunc?.textContent).toContain("25 more lines truncated");
    });
  });

  test("preserves input drafts across block refreshes, clears on submit, and sets persistent aria-label", () => {
    const makeBlock = (value: string) =>
      decodeBlockInfo({
        id: "blk-form",
        plugin: "plugin:form",
        kind: "form",
        title: "Form",
        nodes: [
          {
            kind: "input",
            id: "filter",
            value,
            placeholder: "Filter items...",
            submit_label: "Apply",
          },
        ],
        dock: [],
      })!;

    const events: unknown[] = [];
    withMockDocument(() => {
      const container = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(container as unknown as HTMLElement, makeBlock("initial"), {
        onAction: () => {},
        onBlockEvent: (ev) => events.push(ev),
      });

      const input1 = collectNodesByTag(container, "input")[0];
      expect(input1.value).toBe("initial");
      expect(input1.attributes["aria-label"]).toBe("Filter items...");
      input1.value = "unsaved draft";
      input1.oninput?.();

      // Re-render on refresh with server value: draft must survive.
      renderPluginBlock(container as unknown as HTMLElement, makeBlock("initial"), {
        onAction: () => {},
        onBlockEvent: (ev) => events.push(ev),
      });
      const input2 = collectNodesByTag(container, "input")[0];
      expect(input2.value).toBe("unsaved draft");

      // Submit clears the draft so the next refresh applies the server's value.
      const form2 = collectNodesByTag(container, "form")[0];
      let prevented = false;
      form2.onsubmit?.({ preventDefault: () => { prevented = true; } });
      expect(prevented).toBe(true);
      expect(events).toEqual([
        { id: "blk-form", kind: "input", control_id: "filter", value: "unsaved draft" },
      ]);

      renderPluginBlock(container as unknown as HTMLElement, makeBlock("server-reset"), {
        onAction: () => {},
        onBlockEvent: (ev) => events.push(ev),
      });
      const input3 = collectNodesByTag(container, "input")[0];
      expect(input3.value).toBe("server-reset");
    });
  });

  test("rejects code.lang class injection, renders start_line, and honors block maxNodes > 128", () => {
    const decoded = decodeBlockInfo({
      id: "blk-sec",
      plugin: "plugin:sec",
      kind: "viewer",
      title: "Viewer",
      nodes: [
        { kind: "code", text: "line1\nline2", lang: "rust evil-class", start_line: 10 },
        { kind: "code", text: "ok1\nok2", lang: "rust", start_line: 42 },
        {
          kind: "list",
          title: "L1",
          items: Array.from({ length: 60 }, (_, i) => ({ title: `a-${i}` })),
        },
        {
          kind: "list",
          title: "L2",
          items: Array.from({ length: 60 }, (_, i) => ({ title: `b-${i}` })),
        },
        {
          kind: "list",
          title: "L3",
          items: Array.from({ length: 40 }, (_, i) => ({ title: `c-${i}` })),
        },
      ],
      dock: [],
    });
    expect(decoded).not.toBeNull();
    expect(decoded!.nodes[0].kind).toBe("code");
    if (decoded!.nodes[0].kind === "code") {
      expect(decoded!.nodes[0].lang).toBeNull();
    }
    expect(decoded!.nodes[1].kind).toBe("code");
    if (decoded!.nodes[1].kind === "code") {
      expect(decoded!.nodes[1].lang).toBe("rust");
    }

    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, decoded!, {
        onAction: () => {},
        onBlockEvent: () => {},
      });
      const codeEls = collectNodesByTag(root, "code");
      expect(codeEls).toHaveLength(2);
      expect(codeEls[0].className).toBe("");
      expect(codeEls[1].className).toBe("lang-rust");
      const text = collectText(root);
      expect(text).toContain("42");
      expect(text).toContain("43");
      // Total list items = 160 (> 128 panel limit), must all render under BLOCK_MAX_NODES=512.
      const listItems = collectNodesByTag(root, "li");
      expect(listItems).toHaveLength(160);
    });
  });

  test("renderPluginBlock disables buttons and blocks clicks when readOnly", () => {
    const decoded = decodeBlockInfo({
      id: "blk-ro",
      plugin: "plugin:p",
      kind: "k",
      title: "RO",
      init_failed: true,
      init_error: "boom",
      nodes: [{ kind: "button", id: "go", label: "Run" }],
      dock: [],
      updated_seq: 3,
    });
    expect(decoded?.init_failed).toBe(true);
    expect(decoded?.init_error).toBe("boom");
    let clicked = 0;
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, decoded!, {
        readOnly: true,
        onAction: () => {
          clicked++;
        },
      });
      const buttons = collectNodesByTag(root, "button");
      expect(buttons).toHaveLength(1);
      expect(buttons[0].disabled).toBe(true);
      buttons[0].onclick?.();
      expect(clicked).toBe(0);
    });
  });

  test("renderPluginBlock shows accessible init failure message even when nodes are empty", () => {
    const failed = decodeBlockInfo({
      id: "blk-err",
      plugin: "plugin:p",
      kind: "k",
      title: "Broken",
      init_failed: true,
      init_error: "missing token",
      nodes: [],
      dock: [],
      updated_seq: 4,
    });
    expect(failed?.init_failed).toBe(true);
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, failed!, {
        readOnly: true,
        onAction: () => {},
      });
      const body = root.children[0];
      const alert = body.children.find((c) => c.className === "widget-block-error");
      expect(alert).toBeDefined();
      expect(alert?.attributes.role).toBe("alert");
      expect(alert?.textContent).toBe("missing token");
    });

    const fallback = decodeBlockInfo({
      id: "blk-err-2",
      plugin: "plugin:p",
      kind: "k",
      title: "Broken 2",
      init_failed: true,
      nodes: [],
      dock: [],
      updated_seq: 5,
    });
    withMockDocument(() => {
      const root = document.createElement("div") as unknown as MockNode;
      renderPluginBlock(root as unknown as HTMLElement, fallback!, {
        readOnly: true,
        onAction: () => {},
      });
      const alert = root.children[0].children.find((c) => c.className === "widget-block-error");
      expect(alert?.textContent).toBe("Block failed to initialize.");
    });
  });
});
