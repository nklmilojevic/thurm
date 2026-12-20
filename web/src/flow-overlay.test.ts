import { describe, expect, test } from "bun:test";
import {
  type FlowOverlayState,
  applyFlowStripPlacement,
  computeFlowStripPlacement,
  evaluateFlowRefresh,
  parseWebFlowPayload,
  pruneDismissedFlowSeqs,
  reconcileFlowCardElements,
  syncFlowOverlayState,
  type WebFlowCard,
} from "./flow-overlay";

type FakeEvent = {
  key?: string;
  stopPropagation(): void;
  preventDefault(): void;
};

type FakeEl = {
  tagName: string;
  dataset: Record<string, string>;
  attrs: Record<string, string>;
  style: Record<string, string>;
  textContent: string;
  title: string;
  type: string;
  hidden: boolean;
  clientHeight: number;
  children: FakeEl[];
  parent: FakeEl | null;
  parentElement: FakeEl | null;
  parentNode: FakeEl | null;
  listeners: Record<string, Array<(e: FakeEvent) => void>>;
  onkeydown: ((e: FakeEvent) => void) | null;
  setAttribute(k: string, v: string): void;
  getAttribute(k: string): string | undefined;
  contains(node: unknown): boolean;
  querySelector(sel: string): FakeEl | null;
  addEventListener(type: string, cb: (e: FakeEvent) => void): void;
  click(): void;
  focus(): void;
  append(...nodes: FakeEl[]): void;
  insertBefore(node: FakeEl, ref: FakeEl | null): FakeEl;
  replaceChildren(...nodes: FakeEl[]): void;
  remove(): void;
};

function installFakeDom() {
  const prevDocument = (globalThis as { document?: unknown }).document;
  const doc = {
    activeElement: null as FakeEl | null,
    createElement(tagName: string): FakeEl {
      const el: FakeEl = {
        tagName,
        dataset: {},
        attrs: {},
        style: {},
        textContent: "",
        title: "",
        type: "",
        hidden: false,
        clientHeight: 0,
        children: [],
        parent: null,
        parentElement: null,
        parentNode: null,
        listeners: {},
        onkeydown: null,
        setAttribute(k, v) {
          this.attrs[k] = v;
        },
        getAttribute(k) {
          return this.attrs[k];
        },
        contains(node) {
          if (node === this) return true;
          return this.children.some((c) => c.contains(node));
        },
        querySelector(sel) {
          const match = (node: FakeEl): boolean => {
            if (sel === "button") return node.tagName === "button";
            if (sel === "[data-flow-body]") return "data-flow-body" in node.attrs;
            if (sel === "[data-flow-open]") return "data-flow-open" in node.attrs;
            if (sel === "[data-flow-dismiss-all]") return "data-flow-dismiss-all" in node.attrs;
            if (sel === "[data-flow-compact]") return node.dataset.flowCompact === "1";
            if (sel === "[data-flow-drawer-list]") return "data-flow-drawer-list" in node.attrs;
            if (sel === "[data-flow-role='drawer-close']") return node.dataset.flowRole === "drawer-close";
            return false;
          };
          for (const child of this.children) {
            if (match(child)) return child;
            const nested = child.querySelector(sel);
            if (nested) return nested;
          }
          return null;
        },
        addEventListener(type, cb) {
          (this.listeners[type] ??= []).push(cb);
        },
        click() {
          const ev: FakeEvent = { stopPropagation() {}, preventDefault() {} };
          for (const cb of this.listeners.click ?? []) cb(ev);
        },
        focus() {
          doc.activeElement = this;
        },
        append(...nodes) {
          for (const n of nodes) this.insertBefore(n, null);
        },
        insertBefore(node, ref) {
          if (node.parent) {
            const idx = node.parent.children.indexOf(node);
            if (idx >= 0) node.parent.children.splice(idx, 1);
          }
          node.parent = this;
          node.parentElement = this;
          node.parentNode = this;
          const idx = ref ? this.children.indexOf(ref) : -1;
          if (idx >= 0) this.children.splice(idx, 0, node);
          else this.children.push(node);
          return node;
        },
        replaceChildren(...nodes) {
          for (const old of this.children) {
            old.parent = null;
            old.parentElement = null;
            old.parentNode = null;
          }
          this.children = [];
          this.append(...nodes);
        },
        remove() {
          if (!this.parent) return;
          const idx = this.parent.children.indexOf(this);
          if (idx >= 0) this.parent.children.splice(idx, 1);
          this.parent = null;
          this.parentElement = null;
          this.parentNode = null;
        },
      };
      return el;
    },
  };
  (globalThis as { document?: unknown }).document = doc;
  return {
    doc,
    restore() {
      (globalThis as { document?: unknown }).document = prevDocument;
    },
  };
}

describe("flow overlay helpers", () => {
  test("preserves dismissed cards across alternate-screen sessions", () => {
    const dismissed = new Set<number>([1, 2]);
    pruneDismissedFlowSeqs(dismissed, [], true);
    expect(Array.from(dismissed)).toEqual([1, 2]);

    pruneDismissedFlowSeqs(dismissed, [1, 3], false);
    expect(Array.from(dismissed)).toEqual([1]);
  });

  test("keeps strip clear of active cursor row and compacts in short panes", () => {
    // 24 rows * 16px = 384px, cursor on last row (row 23 -> y=368..384).
    const atBottom = computeFlowStripPlacement(24, 23 * 16, 16);
    expect(atBottom.edge).toBe("top");
    expect(atBottom.compact).toBe(false);
    expect(atBottom.outside).toBe(false);
    expect(atBottom.offsetPx + atBottom.maxHeightPx).toBeLessThanOrEqual(23 * 16);

    // Cursor on top row (row 0 -> y=0..16): strip docks at bottom.
    const atTop = computeFlowStripPlacement(24, 0, 16);
    expect(atTop.edge).toBe("bottom");
    expect(atTop.compact).toBe(false);
    expect(atTop.outside).toBe(false);

    // Short 3-row pane (48px total), cursor on middle row (y=16..32): falls back to compact pill.
    const shortPane = computeFlowStripPlacement(3, 16, 16);
    expect(shortPane.compact).toBe(true);
    expect(shortPane.outside).toBe(true);
  });

  test("docks against visible pane height when remote grid is clipped and handles offscreen cursor", () => {
    // 240px visible host showing clipped 384px grid (24 rows * 16px), cursor at y=96px (96..112).
    const clipped = computeFlowStripPlacement(24, 96, 16, 240);
    expect(clipped.edge).toBe("bottom");
    expect(clipped.compact).toBe(false);
    expect(clipped.outside).toBe(false);
    // Strip must fit cleanly below y=112 within the 240px visible pane height.
    expect(240 - clipped.offsetPx - clipped.maxHeightPx).toBeGreaterThanOrEqual(112);

    // Cursor clipped below the visible pane: full visible height above cursor is available.
    const below = computeFlowStripPlacement(24, 300, 16, 240);
    expect(below.edge).toBe("top");
    expect(below.compact).toBe(false);
    expect(below.maxHeightPx).toBe(108);

    // Cursor clipped above the visible pane: full visible height below cursor is available.
    const above = computeFlowStripPlacement(24, -40, 16, 240);
    expect(above.edge).toBe("bottom");
    expect(above.compact).toBe(false);
    expect(above.maxHeightPx).toBe(108);
  });

  test("honors zero height budget and moves compact pill outside a one-row pane", () => {
    const dom = installFakeDom();
    try {
      const paneEl = dom.doc.createElement("div");
      paneEl.clientHeight = 16;
      const outsideBar = dom.doc.createElement("div");
      outsideBar.hidden = true;
      const drawer = dom.doc.createElement("div");
      drawer.hidden = true;

      const v: FlowOverlayState = {
        paneId: 7,
        el: paneEl as unknown as HTMLElement,
      };
      const cards: WebFlowCard[] = [{ seq: 1, abs_row: 0, viewport_row: 0, text: "only-row" }];

      // Without outsideBar, applyFlowStripPlacement still enforces maxHeight: "0px", never "none".
      syncFlowOverlayState(v, 1, [1], cards, false, 0, 16, "12px monospace", {});
      expect(v.flowOverlay).toBeDefined();
      expect((v.flowOverlay as unknown as FakeEl).style.maxHeight).toBe("0px");

      // With outsideBar, pill moves outside the terminal grid so nothing covers row 0.
      const placement = applyFlowStripPlacement(v, 1, 0, 16);
      expect(placement.maxHeightPx).toBe(0);
      expect(placement.outside).toBe(true);

      syncFlowOverlayState(v, 1, [1], cards, false, 0, 16, "12px monospace", {
        outsideBar: outsideBar as unknown as HTMLElement,
        drawer: drawer as unknown as HTMLElement,
      });
      expect(v.flowOverlay).toBeUndefined();
      expect(paneEl.children.length).toBe(0);
      expect(outsideBar.hidden).toBe(false);
      expect(outsideBar.children.length).toBe(1);
    } finally {
      dom.restore();
    }
  });

  test("compact pill opens scrollable drawer outside grid and dismisses current visible cards", () => {
    const dom = installFakeDom();
    try {
      const paneEl = dom.doc.createElement("div");
      paneEl.clientHeight = 48; // 3 rows * 16px, compact + outside
      const outsideBar = dom.doc.createElement("div");
      outsideBar.hidden = true;
      const drawer = dom.doc.createElement("div");
      drawer.hidden = true;
      const hosts = {
        outsideBar: outsideBar as unknown as HTMLElement,
        drawer: drawer as unknown as HTMLElement,
      };
      const v: FlowOverlayState = {
        paneId: 3,
        el: paneEl as unknown as HTMLElement,
      };
      const cardA: WebFlowCard = { seq: 1, abs_row: 0, viewport_row: 0, text: "alpha" };
      const cardB: WebFlowCard = { seq: 2, abs_row: 1, viewport_row: 1, text: "beta" };

      syncFlowOverlayState(v, 3, [1], [cardA], false, 16, 16, "12px monospace", hosts);
      const pill = outsideBar.children[0];
      const openBtn = pill.querySelector("[data-flow-open]")!;
      const dismissBtn = pill.querySelector("[data-flow-dismiss-all]")!;
      expect(openBtn.tagName).toBe("button");
      expect(openBtn.textContent).toBe("1 card");

      // Open drawer from compact pill, verify card content and Escape close restoring focus.
      openBtn.click();
      expect(drawer.hidden).toBe(false);
      expect(drawer.querySelector("[data-flow-body]")?.textContent).toBe("alpha");
      expect(dom.doc.activeElement?.dataset.flowRole).toBe("drawer-close");
      drawer.onkeydown?.({ key: "Escape", stopPropagation() {}, preventDefault() {} });
      expect(drawer.hidden).toBe(true);
      expect(dom.doc.activeElement).toBe(openBtn);

      // Replace A with B at the same count (1 card); pill and listener stay mounted.
      syncFlowOverlayState(v, 3, [1, 2], [cardB], false, 16, 16, "12px monospace", hosts);
      expect(outsideBar.children[0]).toBe(pill);
      expect(pill.querySelector("[data-flow-dismiss-all]")).toBe(dismissBtn);
      dismissBtn.click();
      // Must dismiss B (currently represented by pill), NOT A!
      expect(v.dismissedFlowSeqs?.has(2)).toBe(true);
      expect(v.dismissedFlowSeqs?.has(1)).toBe(false);
    } finally {
      dom.restore();
    }
  });

  test("preserves keyboard focus across full-to-compact and compact-to-full transitions", () => {
    const dom = installFakeDom();
    try {
      const paneEl = dom.doc.createElement("div");
      paneEl.clientHeight = 240;
      const outsideBar = dom.doc.createElement("div");
      outsideBar.hidden = true;
      const drawer = dom.doc.createElement("div");
      drawer.hidden = true;
      const hosts = {
        outsideBar: outsideBar as unknown as HTMLElement,
        drawer: drawer as unknown as HTMLElement,
      };
      const v: FlowOverlayState = {
        paneId: 4,
        el: paneEl as unknown as HTMLElement,
      };
      const cards: WebFlowCard[] = [
        { seq: 10, abs_row: 0, viewport_row: 0, text: "first" },
        { seq: 11, abs_row: 1, viewport_row: 1, text: "second" },
      ];

      // Full mode: focus card 10's dismiss button.
      syncFlowOverlayState(v, 15, [10, 11], cards, false, 0, 16, "12px monospace", hosts);
      const card10Btn = (v.flowOverlay as unknown as FakeEl).children[0].querySelector("button")!;
      card10Btn.focus();
      expect(dom.doc.activeElement).toBe(card10Btn);

      // Collapse to compact (shrink pane height to 48px): focus moves to compact pill's open button.
      paneEl.clientHeight = 48;
      syncFlowOverlayState(v, 3, [10, 11], cards, false, 16, 16, "12px monospace", hosts);
      expect(v.flowCompact).toBe(true);
      expect(dom.doc.activeElement?.getAttribute("data-flow-open")).toBe("1");

      // Expand back to full (grow pane height back to 240px): focus returns to card 10's button.
      paneEl.clientHeight = 240;
      syncFlowOverlayState(v, 15, [10, 11], cards, false, 0, 16, "12px monospace", hosts);
      expect(v.flowCompact).toBe(false);
      const restoredCard10Btn = (v.flowOverlay as unknown as FakeEl).children[0].querySelector("button")!;
      expect(dom.doc.activeElement).toBe(restoredCard10Btn);
    } finally {
      dom.restore();
    }
  });

  test("full-size dismiss callback uses latest snapshot so newly added card stays visible", () => {
    const dom = installFakeDom();
    try {
      const paneEl = dom.doc.createElement("div");
      paneEl.clientHeight = 240;
      const v: FlowOverlayState = {
        paneId: 5,
        el: paneEl as unknown as HTMLElement,
      };
      const cardA: WebFlowCard = { seq: 1, abs_row: 0, viewport_row: 0, text: "A" };
      const cardB: WebFlowCard = { seq: 2, abs_row: 1, viewport_row: 1, text: "B" };

      syncFlowOverlayState(v, 15, [1], [cardA], false, 0, 16, "12px monospace", {});
      const btnA = (v.flowOverlay as unknown as FakeEl).children[0].querySelector("button")!;

      // Add B while keeping A's button element mounted via keyed reconciliation.
      syncFlowOverlayState(v, 15, [1, 2], [cardA, cardB], false, 0, 16, "12px monospace", {});
      expect((v.flowOverlay as unknown as FakeEl).children[0].querySelector("button")).toBe(btnA);

      // Dismiss A using its original retained button; B must remain visible!
      btnA.click();
      const remaining = (v.flowOverlay as unknown as FakeEl).children;
      expect(remaining.length).toBe(1);
      expect(remaining[0].dataset.flowSeq).toBe("2");
      expect(remaining[0].querySelector("[data-flow-body]")?.textContent).toBe("B");
    } finally {
      dom.restore();
    }
  });

  test("refreshes and clears dismissals when attach_rev changes even with same flow_generation", () => {
    expect(evaluateFlowRefresh(undefined, undefined, 1, 1)).toEqual({
      shouldRefresh: true,
      clearDismissals: false,
    });
    expect(evaluateFlowRefresh(1, 1, 1, 1)).toEqual({
      shouldRefresh: false,
      clearDismissals: false,
    });
    expect(evaluateFlowRefresh(1, 1, 2, 1)).toEqual({
      shouldRefresh: true,
      clearDismissals: true,
    });
  });

  test("parses viewport payload with live_seqs separate from visible cards", () => {
    const payload = parseWebFlowPayload(
      JSON.stringify({
        live_seqs: [1, 2, 3],
        cards: [{ seq: 3, abs_row: 40, viewport_row: 2, text: "visible" }],
      }),
    );
    expect(payload.live_seqs).toEqual([1, 2, 3]);
    expect(payload.cards.length).toBe(1);
    expect(payload.cards[0].text).toBe("visible");
  });

  test("reconciles card elements by seq without replacing unchanged button nodes", () => {
    const dom = installFakeDom();
    try {
      const container = dom.doc.createElement("div");
      const first: WebFlowCard[] = [
        { seq: 10, abs_row: 1, viewport_row: 1, text: "alpha" },
        { seq: 11, abs_row: 2, viewport_row: 2, text: "beta" },
      ];
      reconcileFlowCardElements(container as unknown as HTMLElement, first, "12px monospace", () => {});
      const card10 = container.children[0];
      const btn10 = card10.children[1];
      const card11 = container.children[1];

      const second: WebFlowCard[] = [
        { seq: 10, abs_row: 1, viewport_row: 1, text: "alpha" },
        { seq: 12, abs_row: 3, viewport_row: 3, text: "gamma" },
      ];
      reconcileFlowCardElements(container as unknown as HTMLElement, second, "12px monospace", () => {});
      expect(container.children.length).toBe(2);
      expect(container.children[0]).toBe(card10);
      expect(container.children[0].children[1]).toBe(btn10);
      expect(card11.parent).toBeNull();
      expect(container.children[1].dataset.flowSeq).toBe("12");
    } finally {
      dom.restore();
    }
  });
});
