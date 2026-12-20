// Browser plain-text flow card overlay helpers (placement, alt-screen dismissal preservation,
// keyed DOM reconciliation, compact out-of-grid fallback, drawer view, focus preservation, and
// attach-revision cache invalidation).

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
  paneId?: number;
  el: HTMLElement;
  flowOverlay?: HTMLElement;
  flowOutsidePill?: HTMLElement;
  flowCards?: WebFlowCard[];
  flowLiveSeqs?: number[];
  flowRows?: number;
  flowCursorY?: number;
  flowCursorH?: number;
  flowCompact?: boolean;
  flowOutside?: boolean;
  flowCompactExpanded?: boolean;
  lastFocusedFlowSeq?: number;
  lastFlowGen?: number;
  lastAttachRev?: number;
  dismissedFlowSeqs?: Set<number>;
};

export type FlowStripPlacement = {
  edge: "top" | "bottom";
  offsetPx: number;
  maxHeightPx: number;
  compact: boolean;
  outside: boolean;
};

export const FLOW_MAX_VISIBLE_CARDS = 8;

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
 * Selects the viewport-visible, non-dismissed flow card tail using the same filters for
 * rendering, compact counts, and dismiss actions.
 */
export function getVisibleFlowCards(
  cards: readonly WebFlowCard[],
  dismissed: ReadonlySet<number>,
  rows: number,
): WebFlowCard[] {
  const visible = cards.filter(
    (c) =>
      !dismissed.has(c.seq) &&
      c.viewport_row !== null &&
      c.viewport_row >= 0 &&
      c.viewport_row < rows,
  );
  return visible.slice(-FLOW_MAX_VISIBLE_CARDS);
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

function getVisiblePaneHeight(el: HTMLElement): number | undefined {
  const h = el.clientHeight;
  return typeof h === "number" && Number.isFinite(h) && h > 0 ? h : undefined;
}

/**
 * Chooses a strip edge and height budget against the visible pane height so the strip never
 * covers the active terminal cursor row. Falls back to `compact: true` in short panes, and
 * `outside: true` when neither side can fit even a compact pill without covering the row.
 */
export function computeFlowStripPlacement(
  rows: number,
  cursorTopPx: number,
  cursorHeightPx: number,
  visibleHeightPx?: number,
): FlowStripPlacement {
  const rowH = Math.max(1, cursorHeightPx);
  const gridH = Math.max(rowH, rows * rowH);
  const totalH =
    visibleHeightPx !== undefined && Number.isFinite(visibleHeightPx) && visibleHeightPx > 0
      ? visibleHeightPx
      : gridH;
  const margin = 8;
  const minStripH = 44;
  const minPillH = 22;
  const cursorBottom = cursorTopPx + rowH;
  const cap = Math.max(0, Math.floor(totalH * 0.45));

  let topSpace: number;
  let bottomSpace: number;
  if (cursorTopPx >= totalH) {
    topSpace = Math.max(0, totalH - margin * 2);
    bottomSpace = 0;
  } else if (cursorBottom <= 0) {
    topSpace = 0;
    bottomSpace = Math.max(0, totalH - margin * 2);
  } else {
    topSpace = Math.max(0, Math.min(cursorTopPx, totalH) - margin);
    bottomSpace = Math.max(0, totalH - Math.max(0, cursorBottom) - margin);
  }

  if (bottomSpace >= minStripH && (bottomSpace >= topSpace || cursorTopPx < totalH * 0.5)) {
    return {
      edge: "bottom",
      offsetPx: margin,
      maxHeightPx: Math.min(cap, bottomSpace),
      compact: false,
      outside: false,
    };
  }
  if (topSpace >= minStripH) {
    return {
      edge: "top",
      offsetPx: margin,
      maxHeightPx: Math.min(cap, topSpace),
      compact: false,
      outside: false,
    };
  }
  const edge: "top" | "bottom" = topSpace >= bottomSpace ? "top" : "bottom";
  const sideSpace = Math.max(topSpace, bottomSpace);
  const outside = sideSpace < minPillH;
  return {
    edge,
    offsetPx: sideSpace >= 20 ? 4 : 2,
    maxHeightPx: Math.max(0, Math.min(cap, sideSpace)),
    compact: true,
    outside,
  };
}

/**
 * Applies strip positioning styles from the latest cursor geometry and visible pane height
 * without re-fetching cards. Honors a zero height budget as `0px`, never `"none"`.
 */
export function applyFlowStripPlacement(
  v: FlowOverlayState,
  rows: number,
  cursorTopPx: number,
  cursorHeightPx: number,
  visibleHeightPx?: number,
): FlowStripPlacement {
  v.flowRows = rows;
  v.flowCursorY = cursorTopPx;
  v.flowCursorH = cursorHeightPx;
  const resolvedVisibleH = visibleHeightPx ?? getVisiblePaneHeight(v.el);
  const placement = computeFlowStripPlacement(rows, cursorTopPx, cursorHeightPx, resolvedVisibleH);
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
  } else {
    container.style.left = "8px";
    container.style.right = "8px";
  }
  if (placement.outside || placement.maxHeightPx === 0) {
    container.style.maxHeight = "0px";
  } else {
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
      btn.setAttribute("aria-label", "Dismiss card");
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

export type FlowSyncHosts = {
  outsideBar?: HTMLElement | null;
  drawer?: HTMLElement | null;
};

type FocusSnapshot = {
  kind: "none" | "open" | "dismiss-all" | "card" | "drawer-close" | "drawer-dismiss-all";
  seq?: number;
};

function isWithin(root: HTMLElement | undefined | null, node: unknown): boolean {
  if (!root || !node) return false;
  if (typeof root.contains === "function") return root.contains(node as Node);
  let cur = node as { parentNode?: unknown; parent?: unknown } | null;
  while (cur) {
    if (cur === (root as unknown)) return true;
    cur = (cur.parentNode ?? cur.parent ?? null) as { parentNode?: unknown; parent?: unknown } | null;
  }
  return false;
}

function captureFocusSnapshot(
  v: FlowOverlayState,
  active: Element | null | undefined,
  drawer: HTMLElement | null | undefined,
): FocusSnapshot {
  if (!active) return { kind: "none" };
  const activeEl = active as HTMLElement;
  const drawerMatches =
    drawer &&
    (v.paneId === undefined || drawer.dataset?.flowDrawerPane === String(v.paneId)) &&
    isWithin(drawer, activeEl);
  if (
    !isWithin(v.flowOverlay, activeEl) &&
    !isWithin(v.flowOutsidePill, activeEl) &&
    !drawerMatches
  ) {
    return { kind: "none" };
  }
  const role = activeEl.dataset?.flowRole;
  if (role === "open") return { kind: "open" };
  if (role === "dismiss-all") return { kind: "dismiss-all" };
  if (role === "drawer-close") return { kind: "drawer-close" };
  if (role === "drawer-dismiss-all") return { kind: "drawer-dismiss-all" };
  let cur: HTMLElement | null = activeEl;
  while (cur) {
    const rawSeq = cur.dataset?.flowSeq;
    if (rawSeq !== undefined) {
      const seq = Number(rawSeq);
      if (Number.isFinite(seq)) return { kind: "card", seq };
    }
    cur = (cur.parentElement ?? null) as HTMLElement | null;
  }
  return { kind: "open" };
}

function focusEl(el: HTMLElement | null | undefined): boolean {
  if (!el || typeof el.focus !== "function") return false;
  el.focus();
  return true;
}

function syncOutsideBarVisibility(bar: HTMLElement | null | undefined): void {
  if (!bar) return;
  bar.hidden = bar.children.length === 0;
}

function closeDrawerIfOwned(
  v: FlowOverlayState,
  drawer: HTMLElement | null | undefined,
): void {
  if (!drawer) return;
  if (v.paneId !== undefined && drawer.dataset?.flowDrawerPane !== String(v.paneId)) {
    return;
  }
  drawer.replaceChildren();
  drawer.hidden = true;
  delete drawer.dataset.flowDrawerPane;
}

/**
 * Hides a pane's rendered flow UI (including any out-of-grid pill and drawer) without pruning
 * its dismissal set.
 */
export function hideFlowOverlay(v: FlowOverlayState, hosts: FlowSyncHosts = {}): void {
  v.flowOverlay?.remove();
  v.flowOverlay = undefined;
  v.flowOutsidePill?.remove();
  v.flowOutsidePill = undefined;
  v.flowCompact = undefined;
  v.flowOutside = undefined;
  closeDrawerIfOwned(v, hosts.drawer);
  syncOutsideBarVisibility(hosts.outsideBar);
}

function buildCompactPill(
  v: FlowOverlayState,
  label: string,
  fontSpec: string,
  onToggleOpen: () => void,
  onDismissAll: () => void,
): HTMLElement {
  const pill = document.createElement("div");
  pill.dataset.flowCompact = "1";
  if (v.paneId !== undefined) pill.dataset.flowPane = String(v.paneId);
  Object.assign(pill.style, {
    display: "inline-flex",
    alignItems: "center",
    gap: "6px",
    padding: "2px 6px",
    borderRadius: "999px",
    border: "1px solid var(--border, rgba(128,128,128,0.35))",
    background: "var(--surface, var(--bg, #18181b))",
    color: "var(--fg, inherit)",
    font: fontSpec,
    whiteSpace: "nowrap",
  });
  const openBtn = document.createElement("button");
  openBtn.type = "button";
  openBtn.dataset.flowRole = "open";
  openBtn.setAttribute("data-flow-open", "1");
  openBtn.textContent = label;
  openBtn.title = "Open flow cards";
  openBtn.setAttribute("aria-label", `Open ${label}`);
  openBtn.setAttribute("aria-expanded", String(Boolean(v.flowCompactExpanded)));
  Object.assign(openBtn.style, {
    border: "none",
    background: "transparent",
    color: "inherit",
    cursor: "pointer",
    font: "inherit",
    padding: "0 2px",
  });
  openBtn.addEventListener("click", (e) => {
    e.stopPropagation();
    onToggleOpen();
  });
  const dismissAll = document.createElement("button");
  dismissAll.type = "button";
  dismissAll.dataset.flowRole = "dismiss-all";
  dismissAll.setAttribute("data-flow-dismiss-all", "1");
  dismissAll.textContent = "×";
  dismissAll.title = "Dismiss cards";
  dismissAll.setAttribute("aria-label", "Dismiss cards");
  Object.assign(dismissAll.style, {
    border: "none",
    background: "transparent",
    color: "inherit",
    opacity: "0.75",
    cursor: "pointer",
    fontSize: "12px",
    lineHeight: "1",
    padding: "0 2px",
  });
  dismissAll.addEventListener("click", (e) => {
    e.stopPropagation();
    onDismissAll();
  });
  pill.append(openBtn, dismissAll);
  return pill;
}

function updateCompactPill(
  pill: HTMLElement,
  label: string,
  fontSpec: string,
  expanded: boolean,
): void {
  pill.style.font = fontSpec;
  const openBtn = pill.querySelector("[data-flow-open]");
  if (openBtn) {
    if (openBtn.textContent !== label) openBtn.textContent = label;
    openBtn.setAttribute("aria-label", `Open ${label}`);
    openBtn.setAttribute("aria-expanded", String(expanded));
  }
}

function syncFlowDrawerContent(
  v: FlowOverlayState,
  drawer: HTMLElement,
  visibleTail: readonly WebFlowCard[],
  fontSpec: string,
  onClose: () => void,
  onDismissOne: (seq: number) => void,
  onDismissAll: () => void,
): void {
  const paneKey = v.paneId !== undefined ? String(v.paneId) : "0";
  let list: HTMLElement | null;
  if (drawer.dataset.flowDrawerPane !== paneKey) {
    drawer.dataset.flowDrawerPane = paneKey;
    const header = document.createElement("div");
    Object.assign(header.style, {
      display: "flex",
      alignItems: "center",
      gap: "8px",
      font: fontSpec,
    });
    const title = document.createElement("span");
    title.textContent = v.paneId !== undefined ? `Flow cards · Pane ${v.paneId}` : "Flow cards";
    title.style.fontWeight = "600";
    title.style.flex = "1";
    const dismissAllBtn = document.createElement("button");
    dismissAllBtn.type = "button";
    dismissAllBtn.dataset.flowRole = "drawer-dismiss-all";
    dismissAllBtn.textContent = "Dismiss all";
    dismissAllBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      onDismissAll();
    });
    const closeBtn = document.createElement("button");
    closeBtn.type = "button";
    closeBtn.dataset.flowRole = "drawer-close";
    closeBtn.textContent = "Close";
    closeBtn.setAttribute("aria-label", "Close flow cards");
    closeBtn.addEventListener("click", (e) => {
      e.stopPropagation();
      onClose();
    });
    header.append(title, dismissAllBtn, closeBtn);
    list = document.createElement("div");
    list.setAttribute("data-flow-drawer-list", "");
    Object.assign(list.style, {
      display: "flex",
      flexDirection: "column",
      gap: "4px",
    });
    drawer.onkeydown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.stopPropagation();
        e.preventDefault();
        onClose();
      }
    };
    drawer.replaceChildren(header, list);
  } else {
    list = drawer.querySelector("[data-flow-drawer-list]");
  }
  drawer.hidden = false;
  if (list) {
    reconcileFlowCardElements(list, visibleTail, fontSpec, onDismissOne);
  }
}

/**
 * Synchronizes a pane's plain-text flow overlay across full-strip, in-pane compact pill, and
 * out-of-grid compact pill + scrollable drawer modes while keeping listeners fresh and focus
 * preserved across transitions.
 */
export function syncFlowOverlayState(
  v: FlowOverlayState,
  rows: number,
  liveSeqs: number[],
  cards: WebFlowCard[],
  isAltScreen: boolean,
  cursorY: number,
  cursorH: number,
  fontSpec: string,
  hosts: FlowSyncHosts = {},
): void {
  const dismissed = v.dismissedFlowSeqs ?? (v.dismissedFlowSeqs = new Set());
  const focusSnap = captureFocusSnapshot(v, document.activeElement, hosts.drawer);
  if (focusSnap.kind === "card" && focusSnap.seq !== undefined) {
    v.lastFocusedFlowSeq = focusSnap.seq;
  }

  v.flowRows = rows;
  v.flowCursorY = cursorY;
  v.flowCursorH = cursorH;
  v.flowLiveSeqs = liveSeqs;
  v.flowCards = cards;

  if (isAltScreen) {
    // Hide primary-screen overlay without pruning dismissals while in the alternate screen.
    hideFlowOverlay(v, hosts);
    return;
  }

  pruneDismissedFlowSeqs(dismissed, liveSeqs, false);
  const visibleTail = getVisibleFlowCards(cards, dismissed, rows);
  if (!visibleTail.length) {
    v.flowCompactExpanded = false;
    v.lastFocusedFlowSeq = undefined;
    hideFlowOverlay(v, hosts);
    return;
  }

  const resolvedVisibleH = getVisiblePaneHeight(v.el);
  const placement = computeFlowStripPlacement(rows, cursorY, cursorH, resolvedVisibleH);

  const rerenderFromCurrentState = () => {
    syncFlowOverlayState(
      v,
      v.flowRows ?? rows,
      v.flowLiveSeqs ?? [],
      v.flowCards ?? [],
      false,
      v.flowCursorY ?? cursorY,
      v.flowCursorH ?? cursorH,
      fontSpec,
      hosts,
    );
  };

  const dismissOne = (seq: number) => {
    const curDismissed = v.dismissedFlowSeqs ?? (v.dismissedFlowSeqs = new Set());
    curDismissed.add(seq);
    rerenderFromCurrentState();
  };

  const dismissCurrentVisible = () => {
    const curRows = v.flowRows ?? 0;
    const curCards = v.flowCards ?? [];
    const curDismissed = v.dismissedFlowSeqs ?? (v.dismissedFlowSeqs = new Set());
    const curVisible = getVisibleFlowCards(curCards, curDismissed, curRows);
    for (const c of curVisible) curDismissed.add(c.seq);
    v.flowCompactExpanded = false;
    v.lastFocusedFlowSeq = undefined;
    rerenderFromCurrentState();
  };

  const toggleCompactDrawer = () => {
    v.flowCompactExpanded = !v.flowCompactExpanded;
    rerenderFromCurrentState();
    if (v.flowCompactExpanded && hosts.drawer && !hosts.drawer.hidden) {
      focusEl(hosts.drawer.querySelector<HTMLElement>("[data-flow-role='drawer-close']"));
    } else {
      const pill = v.flowOutside ? v.flowOutsidePill : v.flowOverlay?.querySelector<HTMLElement>("[data-flow-compact]");
      focusEl(pill?.querySelector<HTMLElement>("[data-flow-open]"));
    }
  };

  const closeCompactDrawer = () => {
    v.flowCompactExpanded = false;
    rerenderFromCurrentState();
    const pill = v.flowOutside ? v.flowOutsidePill : v.flowOverlay?.querySelector<HTMLElement>("[data-flow-compact]");
    focusEl(pill?.querySelector<HTMLElement>("[data-flow-open]"));
  };

  const label = visibleTail.length === 1 ? "1 card" : `${visibleTail.length} cards`;
  const useOutside = placement.compact && placement.outside && Boolean(hosts.outsideBar);

  if (placement.compact) {
    let activePill: HTMLElement;
    if (useOutside && hosts.outsideBar) {
      // Remove any in-pane overlay so nothing covers the terminal row.
      v.flowOverlay?.remove();
      v.flowOverlay = undefined;
      let pill = v.flowOutsidePill;
      if (!pill || pill.parentElement !== hosts.outsideBar) {
        pill?.remove();
        pill = buildCompactPill(v, label, fontSpec, toggleCompactDrawer, dismissCurrentVisible);
        hosts.outsideBar.append(pill);
        v.flowOutsidePill = pill;
      } else {
        updateCompactPill(pill, label, fontSpec, Boolean(v.flowCompactExpanded));
      }
      syncOutsideBarVisibility(hosts.outsideBar);
      activePill = pill;
    } else {
      v.flowOutsidePill?.remove();
      v.flowOutsidePill = undefined;
      syncOutsideBarVisibility(hosts.outsideBar);
      let container = v.flowOverlay;
      if (!container) {
        container = document.createElement("div");
        container.className = "flow-card-strip";
        Object.assign(container.style, {
          position: "absolute",
          left: "auto",
          right: "8px",
          bottom: "4px",
          maxHeight: "0px",
          overflowY: "auto",
          display: "flex",
          flexDirection: "column",
          gap: "4px",
          zIndex: "1",
          pointerEvents: "auto",
        });
        v.el.append(container);
        v.flowOverlay = container;
      }
      let pill = container.querySelector<HTMLElement>("[data-flow-compact]");
      if (v.flowCompact !== true || v.flowOutside === true || !pill) {
        pill = buildCompactPill(v, label, fontSpec, toggleCompactDrawer, dismissCurrentVisible);
        container.replaceChildren(pill);
      } else {
        updateCompactPill(pill, label, fontSpec, Boolean(v.flowCompactExpanded));
      }
      activePill = pill;
    }

    v.flowCompact = true;
    v.flowOutside = useOutside;
    if (v.flowOverlay) {
      applyFlowStripPlacement(v, rows, cursorY, cursorH, resolvedVisibleH);
    }

    if (v.flowCompactExpanded && hosts.drawer) {
      syncFlowDrawerContent(
        v,
        hosts.drawer,
        visibleTail,
        fontSpec,
        closeCompactDrawer,
        dismissOne,
        dismissCurrentVisible,
      );
    } else {
      closeDrawerIfOwned(v, hosts.drawer);
    }

    // Restore focus when collapsing from full mode or moving the pill in/out of the grid.
    if (focusSnap.kind === "card" && !v.flowCompactExpanded) {
      focusEl(activePill.querySelector<HTMLElement>("[data-flow-open]"));
    } else if (focusSnap.kind === "open") {
      focusEl(activePill.querySelector<HTMLElement>("[data-flow-open]"));
    } else if (focusSnap.kind === "dismiss-all") {
      focusEl(activePill.querySelector<HTMLElement>("[data-flow-dismiss-all]"));
    }
    return;
  }

  // Full in-pane strip mode.
  v.flowOutsidePill?.remove();
  v.flowOutsidePill = undefined;
  v.flowCompactExpanded = false;
  closeDrawerIfOwned(v, hosts.drawer);
  syncOutsideBarVisibility(hosts.outsideBar);

  let container = v.flowOverlay;
  if (!container) {
    container = document.createElement("div");
    container.className = "flow-card-strip";
    Object.assign(container.style, {
      position: "absolute",
      left: "8px",
      right: "8px",
      bottom: "8px",
      maxHeight: "45%",
      overflowY: "auto",
      display: "flex",
      flexDirection: "column",
      gap: "4px",
      zIndex: "1",
      pointerEvents: "auto",
    });
    v.el.append(container);
    v.flowOverlay = container;
  }
  const wasCompactOrOutside = v.flowCompact === true || v.flowOutside === true;
  if (v.flowCompact === true) {
    container.replaceChildren();
  }
  v.flowCompact = false;
  v.flowOutside = false;
  reconcileFlowCardElements(container, visibleTail, fontSpec, dismissOne);
  applyFlowStripPlacement(v, rows, cursorY, cursorH, resolvedVisibleH);

  // Restore focus onto the matching card button when expanding back from compact mode.
  if (
    wasCompactOrOutside &&
    (focusSnap.kind === "open" ||
      focusSnap.kind === "dismiss-all" ||
      focusSnap.kind === "drawer-close" ||
      focusSnap.kind === "drawer-dismiss-all" ||
      focusSnap.kind === "card")
  ) {
    const targetSeq = v.lastFocusedFlowSeq;
    const match =
      targetSeq !== undefined
        ? Array.from(container.children).find(
            (el) => (el as HTMLElement).dataset?.flowSeq === String(targetSeq),
          )
        : container.children[container.children.length - 1];
    const fallback = match ?? container.children[0];
    focusEl((fallback as HTMLElement | undefined)?.querySelector<HTMLElement>("button"));
  }
}
