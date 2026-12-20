// Browser plain-text flow card overlay helpers (placement, alt-screen dismissal preservation,
// keyed DOM reconciliation, and attach-revision cache invalidation).

export type WebFlowCard = {
  seq: number;
  abs_row: number;
  viewport_row: number | null;
  text: string;
};

export type WebFlowPayload = {
  live_seqs: number[];
  cards: WebFlowCard[];
};

export type FlowOverlayState = {
  el: HTMLElement;
  flowOverlay?: HTMLElement;
  flowCards?: WebFlowCard[];
  flowLiveSeqs?: number[];
  flowRows?: number;
  flowCursorY?: number;
  flowCursorH?: number;
  flowCompact?: boolean;
  flowCompactExpanded?: boolean;
  lastFlowGen?: number;
  lastAttachRev?: number;
  dismissedFlowSeqs?: Set<number>;
};

export type FlowStripPlacement = {
  edge: "top" | "bottom";
  offsetPx: number;
  maxHeightPx: number;
  compact: boolean;
};

export function parseWebFlowPayload(raw: string | undefined | null): WebFlowPayload {
  if (!raw) return { live_seqs: [], cards: [] };
  const parsed = JSON.parse(raw) as Partial<WebFlowPayload> | WebFlowCard[];
  if (Array.isArray(parsed)) {
    return { live_seqs: parsed.map((c) => c.seq), cards: parsed };
  }
  return {
    live_seqs: Array.isArray(parsed.live_seqs) ? parsed.live_seqs : [],
    cards: Array.isArray(parsed.cards) ? parsed.cards : [],
  };
}

/**
 * Removes dismissed card IDs that are no longer live on the primary screen.
 * On the alternate screen, the daemon/terminal hides primary cards without deleting them,
 * so the dismissal set must be preserved until a primary-screen snapshot returns.
 */
export function pruneDismissedFlowSeqs(
  dismissed: Set<number>,
  liveSeqs: readonly number[],
  isAltScreen: boolean,
): void {
  if (isAltScreen) return;
  const live = new Set(liveSeqs);
  for (const seq of dismissed) {
    if (!live.has(seq)) dismissed.delete(seq);
  }
}

/**
 * Decides whether a pane frame must re-fetch flow cards and whether instance-local dismissals
 * should be cleared because a full Attach replaced the underlying terminal instance.
 */
export function evaluateFlowRefresh(
  prevAttachRev: number | undefined,
  prevFlowGen: number | undefined,
  attachRev: number,
  flowGen: number,
): { shouldRefresh: boolean; clearDismissals: boolean } {
  const clearDismissals = prevAttachRev !== undefined && prevAttachRev !== attachRev;
  const shouldRefresh = prevAttachRev !== attachRev || prevFlowGen !== flowGen;
  return { shouldRefresh, clearDismissals };
}

/**
 * Chooses a strip edge and height budget that never covers the active terminal cursor row.
 * Falls back to `compact: true` in short panes where neither side has enough room for a card.
 */
export function computeFlowStripPlacement(
  rows: number,
  cursorTopPx: number,
  cursorHeightPx: number,
): FlowStripPlacement {
  const rowH = Math.max(1, cursorHeightPx);
  const totalH = Math.max(rowH, rows * rowH);
  const margin = 8;
  const minStripH = 44;
  const clampedCursorTop = Math.max(0, Math.min(cursorTopPx, Math.max(0, totalH - rowH)));
  const cursorBottom = clampedCursorTop + rowH;
  const topSpace = Math.max(0, clampedCursorTop - margin);
  const bottomSpace = Math.max(0, totalH - cursorBottom - margin);
  const cap = Math.max(0, Math.floor(totalH * 0.45));

  if (bottomSpace >= minStripH && (bottomSpace >= topSpace || clampedCursorTop < totalH * 0.5)) {
    return {
      edge: "bottom",
      offsetPx: margin,
      maxHeightPx: Math.min(cap, bottomSpace),
      compact: false,
    };
  }
  if (topSpace >= minStripH) {
    return {
      edge: "top",
      offsetPx: margin,
      maxHeightPx: Math.min(cap, topSpace),
      compact: false,
    };
  }
  const edge: "top" | "bottom" = topSpace >= bottomSpace ? "top" : "bottom";
  const sideSpace = Math.max(topSpace, bottomSpace);
  return {
    edge,
    offsetPx: sideSpace >= 20 ? 4 : 2,
    maxHeightPx: Math.max(0, Math.min(cap, sideSpace)),
    compact: true,
  };
}

/**
 * Applies strip positioning styles from the latest cursor geometry without re-fetching cards.
 */
export function applyFlowStripPlacement(
  v: FlowOverlayState,
  rows: number,
  cursorTopPx: number,
  cursorHeightPx: number,
): FlowStripPlacement {
  v.flowRows = rows;
  v.flowCursorY = cursorTopPx;
  v.flowCursorH = cursorHeightPx;
  const placement = computeFlowStripPlacement(rows, cursorTopPx, cursorHeightPx);
  const container = v.flowOverlay;
  if (!container) return placement;

  if (placement.edge === "top") {
    container.style.top = `${placement.offsetPx}px`;
    container.style.bottom = "auto";
  } else {
    container.style.bottom = `${placement.offsetPx}px`;
    container.style.top = "auto";
  }
  if (placement.compact) {
    container.style.left = "auto";
    container.style.right = "8px";
    container.style.maxHeight = placement.maxHeightPx > 0 ? `${placement.maxHeightPx}px` : "none";
  } else {
    container.style.left = "8px";
    container.style.right = "8px";
    container.style.maxHeight = `${placement.maxHeightPx}px`;
  }
  return placement;
}

/**
 * Reconciles rendered flow card elements by `seq` so unchanged visible cards (and any focused
 * dismiss button inside them) stay mounted in the DOM without losing keyboard focus.
 */
export function reconcileFlowCardElements(
  container: HTMLElement,
  cards: readonly WebFlowCard[],
  fontSpec: string,
  onDismiss: (seq: number) => void,
): void {
  const existing = new Map<number, HTMLElement>();
  for (const child of Array.from(container.children)) {
    const el = child as HTMLElement;
    const rawSeq = el.dataset?.flowSeq;
    if (rawSeq !== undefined) {
      const seq = Number(rawSeq);
      if (Number.isFinite(seq)) existing.set(seq, el);
    }
  }

  const desired: HTMLElement[] = [];
  const keep = new Set<number>();
  for (const card of cards) {
    keep.add(card.seq);
    let el = existing.get(card.seq);
    if (el) {
      const pre = el.querySelector("[data-flow-body]");
      if (pre && pre.textContent !== card.text) {
        pre.textContent = card.text;
      }
      el.style.font = fontSpec;
    } else {
      el = document.createElement("div");
      el.dataset.flowSeq = String(card.seq);
      Object.assign(el.style, {
        display: "flex",
        alignItems: "flex-start",
        gap: "8px",
        padding: "6px 8px",
        borderRadius: "6px",
        border: "1px solid var(--border, rgba(128,128,128,0.35))",
        background: "var(--surface, var(--bg, #18181b))",
        color: "var(--fg, inherit)",
        font: fontSpec,
        whiteSpace: "pre-wrap",
        wordBreak: "break-word",
      });
      const pre = document.createElement("div");
      pre.setAttribute("data-flow-body", "");
      pre.style.flex = "1";
      pre.textContent = card.text;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.textContent = "×";
      btn.title = "Dismiss card";
      Object.assign(btn.style, {
        border: "none",
        background: "transparent",
        color: "inherit",
        opacity: "0.7",
        cursor: "pointer",
        fontSize: "14px",
        lineHeight: "1",
        padding: "0 2px",
      });
      btn.addEventListener("click", (e) => {
        e.stopPropagation();
        onDismiss(card.seq);
      });
      el.append(pre, btn);
    }
    desired.push(el);
  }

  for (const [seq, el] of existing) {
    if (!keep.has(seq)) el.remove();
  }

  // Insert/move only nodes that are out of position so already-ordered focused nodes never detach.
  for (let i = 0; i < desired.length; i++) {
    const node = desired[i];
    const current = container.children[i] as HTMLElement | undefined;
    if (current !== node) {
      container.insertBefore(node, current ?? null);
    }
  }
}
