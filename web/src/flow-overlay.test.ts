import { describe, expect, test } from "bun:test";
import {
  computeFlowStripPlacement,
  evaluateFlowRefresh,
  parseWebFlowPayload,
  pruneDismissedFlowSeqs,
  reconcileFlowCardElements,
  type WebFlowCard,
} from "./flow-overlay";

describe("flow overlay helpers", () => {
  test("preserves dismissed cards across alternate-screen sessions", () => {
    const dismissed = new Set<number>([1, 2]);
    // Entering alternate screen yields no visible primary cards: do not prune dismissals.
    pruneDismissedFlowSeqs(dismissed, [], true);
    expect(Array.from(dismissed)).toEqual([1, 2]);

    // Returning to primary screen with card 1 still live keeps 1 dismissed and prunes gone 2.
    pruneDismissedFlowSeqs(dismissed, [1, 3], false);
    expect(Array.from(dismissed)).toEqual([1]);
  });

  test("keeps strip clear of active cursor row and compacts in short panes", () => {
    // 24 rows * 16px = 384px, cursor on last row (row 23 -> y=368..384).
    const atBottom = computeFlowStripPlacement(24, 23 * 16, 16);
    expect(atBottom.edge).toBe("top");
    expect(atBottom.compact).toBe(false);
    expect(atBottom.offsetPx + atBottom.maxHeightPx).toBeLessThanOrEqual(23 * 16);

    // Cursor on top row (row 0 -> y=0..16): strip docks at bottom.
    const atTop = computeFlowStripPlacement(24, 0, 16);
    expect(atTop.edge).toBe("bottom");
    expect(atTop.compact).toBe(false);

    // Short 3-row pane (48px total), cursor on middle row (y=16..32): falls back to compact pill.
    const shortPane = computeFlowStripPlacement(3, 16, 16);
    expect(shortPane.compact).toBe(true);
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
    type FakeEl = {
      tagName: string;
      dataset: Record<string, string>;
      attrs: Record<string, string>;
      style: Record<string, string>;
      textContent: string;
      title: string;
      type: string;
      children: FakeEl[];
      parent: FakeEl | null;
      listeners: Record<string, Array<(e: { stopPropagation(): void }) => void>>;
      setAttribute(k: string, v: string): void;
      querySelector(sel: string): FakeEl | null;
      addEventListener(type: string, cb: (e: { stopPropagation(): void }) => void): void;
      append(...nodes: FakeEl[]): void;
      insertBefore(node: FakeEl, ref: FakeEl | null): FakeEl;
      remove(): void;
    };

    const makeEl = (tagName: string): FakeEl => {
      const el: FakeEl = {
        tagName,
        dataset: {},
        attrs: {},
        style: {},
        textContent: "",
        title: "",
        type: "",
        children: [],
        parent: null,
        listeners: {},
        setAttribute(k, v) {
          this.attrs[k] = v;
        },
        querySelector(sel) {
          if (sel === "[data-flow-body]") {
            return this.children.find((c) => "data-flow-body" in c.attrs) ?? null;
          }
          return null;
        },
        addEventListener(type, cb) {
          (this.listeners[type] ??= []).push(cb);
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
          const idx = ref ? this.children.indexOf(ref) : -1;
          if (idx >= 0) this.children.splice(idx, 0, node);
          else this.children.push(node);
          return node;
        },
        remove() {
          if (!this.parent) return;
          const idx = this.parent.children.indexOf(this);
          if (idx >= 0) this.parent.children.splice(idx, 1);
          this.parent = null;
        },
      };
      return el;
    };

    const prevDocument = (globalThis as { document?: unknown }).document;
    (globalThis as { document?: unknown }).document = { createElement: makeEl };
    try {
      const container = makeEl("div");
      const first: WebFlowCard[] = [
        { seq: 10, abs_row: 1, viewport_row: 1, text: "alpha" },
        { seq: 11, abs_row: 2, viewport_row: 2, text: "beta" },
      ];
      reconcileFlowCardElements(container as unknown as HTMLElement, first, "12px monospace", () => {});
      const card10 = container.children[0];
      const btn10 = card10.children[1];
      const card11 = container.children[1];

      // Refresh keeping seq 10, dropping 11, adding 12.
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
      (globalThis as { document?: unknown }).document = prevDocument;
    }
  });
});
