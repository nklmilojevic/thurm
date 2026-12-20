// The daemon's saved layout (thurm_proto::Layout, JSON) as the page shows it: tabs, and where
// each of a tab's panes goes, plus immutable layout mutations for interactive cockpit editing.

export type SplitDir = "right" | "down" | "left" | "up";

export type LayoutNode =
  | { type: "pane"; id: number; host?: string }
  | { type: "browser"; id: string; url: string; title?: string; host?: string; pane?: number }
  | {
      type: "plugin_block";
      id: string;
      plugin: string;
      kind: string;
      title?: string;
      icon?: string;
      host?: string;
      pane?: number;
    }
  | { type: "split"; dir: SplitDir; ratio: number; first: LayoutNode; second: LayoutNode };

export type Tab = {
  workspace: string;
  title?: string;
  root: LayoutNode;
  focused: number;
  zoomed?: number | null;
};

export type Rect = { x: number; y: number; w: number; h: number };

export type Divider = {
  dir: SplitDir;
  horizontal: boolean;
  rect: Rect;
  ratio: number;
  dividerPos: number;
  path: number[];
  anchorPane: number;
};

export type RawFloatingPane = {
  id: number;
  host?: string | null;
  frame: [number, number, number, number];
  [k: string]: unknown;
};

export type RawFloatingPluginBlock = {
  id: string;
  plugin: string;
  kind: string;
  title?: string;
  icon?: string;
  host?: string;
  pane?: number;
  frame: [number, number, number, number];
  [k: string]: unknown;
};

export type RawTabLayout = {
  title?: string | null;
  root: LayoutNode;
  focused: number;
  zoomed?: number | null;
  handoff?: string | null;
  wall?: unknown[] | null;
  floating?: RawFloatingPane[];
  floating_hidden?: boolean;
  pinned?: boolean;
  muted?: boolean;
  unread?: boolean;
  floating_browsers?: unknown[];
  focused_browser?: string | null;
  zoomed_browser?: string | null;
  floating_plugin_blocks?: RawFloatingPluginBlock[];
  focused_plugin_block?: string | null;
  zoomed_plugin_block?: string | null;
  [k: string]: unknown;
};

export type RawWindowLayout = {
  frame?: [number, number, number, number] | null;
  tabs: RawTabLayout[];
  selected_tab: number;
  fullscreen?: boolean;
  workspace: number;
  [k: string]: unknown;
};

export type RawWorkspace = {
  id: number;
  name: string;
  last_active?: number;
  tabs: RawTabLayout[];
  selected_tab?: number;
  host?: string | null;
  [k: string]: unknown;
};

export type RawLayout = {
  windows: RawWindowLayout[];
  workspaces: RawWorkspace[];
  quick?: RawTabLayout | null;
  [k: string]: unknown;
};

export type PlacedPluginBlock = {
  node: Extract<LayoutNode, { type: "plugin_block" }>;
  rect: Rect;
};

export type BlockRef = {
  id: string;
  host?: string;
};

export type PanePlacement =
  | {
      kind: "split";
      siblingId: number;
      dir: SplitDir;
      ratio: number;
      wasFirst: boolean;
      workspaceId?: number;
      title?: string | null;
    }
  | {
      kind: "split_block";
      siblingBlockId: string;
      siblingBlockHost?: string;
      /** All plugin block leaves in the sibling subtree so undo wraps the whole subtree. */
      siblingBlocks?: BlockRef[];
      /** Structural fingerprint of the entire sibling subtree (including browsers/remote panes). */
      siblingSubtree?: string;
      dir: SplitDir;
      ratio: number;
      wasFirst: boolean;
      workspaceId?: number;
      title?: string | null;
    }
  | {
      kind: "tab";
      workspaceId?: number;
      tabIndex: number;
      title?: string | null;
    };

export function clampRatio(ratio: number): number {
  if (!Number.isFinite(ratio)) return 0.5;
  return Math.min(0.95, Math.max(0.05, ratio));
}

export function cloneLayout(layout: RawLayout): RawLayout {
  return JSON.parse(JSON.stringify(layout)) as RawLayout;
}

/** Every tab of every window and workspace, and the quick terminal's, each once. */
export function tabsOf(layout: any): Tab[] {
  const names = new Map<number, string>();
  for (const w of layout.workspaces ?? []) names.set(w.id, w.name || "Workspace");
  const out: Tab[] = [];
  const seen = new Set<string>();
  const add = (workspace: string, t: any) => {
    const key = JSON.stringify(t.root);
    if (seen.has(key)) return;
    seen.add(key);
    out.push({
      workspace,
      title: t.title ?? undefined,
      root: t.root,
      focused: t.focused,
      ...(typeof t.zoomed === "number" ? { zoomed: t.zoomed } : {}),
    });
  };
  for (const w of layout.windows ?? []) for (const t of w.tabs ?? []) add(names.get(w.workspace) ?? "Window", t);
  for (const w of layout.workspaces ?? []) for (const t of w.tabs ?? []) add(w.name || "Workspace", t);
  if (layout.quick) add("Quick Terminal", layout.quick);
  return out.filter((t) => leaves(t.root).length > 0 || pluginBlockRefs(t.root).length > 0);
}

function normBlockHost(host?: string | null): string | undefined {
  return host ? host : undefined;
}

export function canonicalBlockHost(host?: string | null): string | undefined {
  return !host || host === "local" ? undefined : host;
}

function blockRefKey(ref: BlockRef): string {
  return `${normBlockHost(ref.host) ?? ""}\0${ref.id}`;
}

export function pluginBlockRefs(n: LayoutNode): BlockRef[] {
  if (n.type === "plugin_block") {
    const host = normBlockHost(n.host);
    return host ? [{ id: n.id, host }] : [{ id: n.id }];
  }
  if (n.type === "pane" || n.type === "browser") return [];
  return [...pluginBlockRefs(n.first), ...pluginBlockRefs(n.second)];
}

/** This daemon's panes in a split tree (a remote host's are someone else's). */
export function leaves(n: LayoutNode): number[] {
  if (n.type === "pane") return n.host ? [] : [n.id];
  if (n.type === "browser" || n.type === "plugin_block") return [];
  return [...leaves(n.first), ...leaves(n.second)];
}

export function containsLocalPane(n: LayoutNode, paneId: number): boolean {
  if (n.type === "pane") return !n.host && n.id === paneId;
  if (n.type === "browser" || n.type === "plugin_block") return false;
  return containsLocalPane(n.first, paneId) || containsLocalPane(n.second, paneId);
}

export function containsPluginBlock(n: LayoutNode, blockId: string, host?: string | null): boolean {
  const wantHost = normBlockHost(host);
  if (n.type === "plugin_block") return n.id === blockId && normBlockHost(n.host) === wantHost;
  if (n.type === "pane" || n.type === "browser") return false;
  return containsPluginBlock(n.first, blockId, wantHost) || containsPluginBlock(n.second, blockId, wantHost);
}

function firstPluginBlock(n: LayoutNode): BlockRef | undefined {
  if (n.type === "plugin_block") {
    const host = normBlockHost(n.host);
    return host ? { id: n.id, host } : { id: n.id };
  }
  if (n.type === "pane" || n.type === "browser") return undefined;
  return firstPluginBlock(n.first) ?? firstPluginBlock(n.second);
}

/**
 * Where each pane of a split tree goes in `r`; a remote host's panes go to `remote`. When
 * `pluginBlocks` is supplied, `plugin_block` leaves are reported there instead of `remote` so
 * callers can mount plugin block views rather than remote-pane placeholders. As in the Mac app
 * (SplitView's `init(layout:)`): `ratio` is `first`'s share, and `left`/`up` put `second` on the
 * left/top, `first` on the right/bottom.
 */
export function place(
  n: LayoutNode,
  r: Rect,
  out: Map<number, Rect>,
  remote: Rect[],
  pluginBlocks?: PlacedPluginBlock[],
) {
  if (n.type === "pane") {
    if (n.host) remote.push(r);
    else out.set(n.id, r);
    return;
  }
  if (n.type === "plugin_block") {
    if (pluginBlocks) pluginBlocks.push({ node: n, rect: r });
    else remote.push(r);
    return;
  }
  if (n.type === "browser") {
    remote.push(r);
    return;
  }
  const horizontal = n.dir === "right" || n.dir === "left";
  const firstShare = clampRatio(n.ratio);
  const before = n.dir === "left" || n.dir === "up" ? n.second : n.first;
  const after = before === n.first ? n.second : n.first;
  const share = before === n.first ? firstShare : 1 - firstShare;
  const [a, b] = horizontal
    ? [
        { ...r, w: Math.round(r.w * share) },
        { ...r, x: r.x + Math.round(r.w * share), w: r.w - Math.round(r.w * share) },
      ]
    : [
        { ...r, h: Math.round(r.h * share) },
        { ...r, y: r.y + Math.round(r.h * share), h: r.h - Math.round(r.h * share) },
      ];
  place(before, a, out, remote, pluginBlocks);
  place(after, b, out, remote, pluginBlocks);
}

/** Computes interactive divider descriptors matching `place` geometry. */
export function dividersOf(n: LayoutNode, r: Rect, path: number[] = [], out: Divider[] = []): Divider[] {
  if (n.type !== "split") return out;
  const horizontal = n.dir === "right" || n.dir === "left";
  const firstShare = clampRatio(n.ratio);
  const before = n.dir === "left" || n.dir === "up" ? n.second : n.first;
  const after = before === n.first ? n.second : n.first;
  const beforeIsFirst = before === n.first;
  const share = beforeIsFirst ? firstShare : 1 - firstShare;
  const offset = horizontal ? Math.round(r.w * share) : Math.round(r.h * share);
  const dividerPos = horizontal ? r.x + offset : r.y + offset;
  const anchorPane = leaves(n)[0] ?? 0;
  if (anchorPane > 0) {
    out.push({
      dir: n.dir,
      horizontal,
      rect: r,
      ratio: firstShare,
      dividerPos,
      path: [...path],
      anchorPane,
    });
  }
  const [a, b] = horizontal
    ? [
        { ...r, w: offset },
        { ...r, x: r.x + offset, w: r.w - offset },
      ]
    : [
        { ...r, h: offset },
        { ...r, y: r.y + offset, h: r.h - offset },
      ];
  dividersOf(before, a, [...path, beforeIsFirst ? 0 : 1], out);
  dividersOf(after, b, [...path, beforeIsFirst ? 1 : 0], out);
  return out;
}

/** Computes clamped `first` ratio from pointer coordinates inside a split container for all 4 SplitDirs. */
export function dividerRatioFromPointer(dir: SplitDir, container: Rect, pointerX: number, pointerY: number): number {
  const horizontal = dir === "right" || dir === "left";
  const span = horizontal ? container.w : container.h;
  if (span <= 0) return 0.5;
  const rawPos = horizontal ? pointerX - container.x : pointerY - container.y;
  const share = rawPos / span;
  const firstRatio = dir === "left" || dir === "up" ? 1 - share : share;
  return clampRatio(firstRatio);
}

/** Builds a clean RawLayout from a flat list of pane IDs when the daemon has no saved layout. */
export function synthesizeLayout(paneIds: number[], focusedPane?: number | null): RawLayout {
  const unique = [...new Set(paneIds)];
  if (unique.length === 0) {
    return { windows: [], workspaces: [], quick: null };
  }
  const tabs: RawTabLayout[] = unique.map((id) => ({
    root: { type: "pane", id },
    focused: id,
  }));
  const selectedIdx = focusedPane != null ? Math.max(0, unique.indexOf(focusedPane)) : 0;
  return {
    windows: [
      {
        tabs,
        selected_tab: selectedIdx,
        fullscreen: false,
        workspace: 1,
      },
    ],
    workspaces: [
      {
        id: 1,
        name: "Workspace",
        last_active: 0,
        tabs: [],
        selected_tab: 0,
      },
    ],
    quick: null,
  };
}

function splitNode(
  node: LayoutNode,
  targetPane: number,
  newPane: number,
  dir: SplitDir,
  ratio: number,
): { node: LayoutNode; changed: boolean } {
  if (node.type === "pane") {
    if (!node.host && node.id === targetPane) {
      return {
        node: {
          type: "split",
          dir,
          ratio: clampRatio(ratio),
          first: node,
          second: { type: "pane", id: newPane },
        },
        changed: true,
      };
    }
    return { node, changed: false };
  }
  if (node.type === "browser" || node.type === "plugin_block") return { node, changed: false };
  const left = splitNode(node.first, targetPane, newPane, dir, ratio);
  if (left.changed) {
    return { node: { ...node, first: left.node }, changed: true };
  }
  const right = splitNode(node.second, targetPane, newPane, dir, ratio);
  if (right.changed) {
    return { node: { ...node, second: right.node }, changed: true };
  }
  return { node, changed: false };
}

function removeNode(node: LayoutNode, targetPane: number): LayoutNode | null {
  if (node.type === "pane") {
    return !node.host && node.id === targetPane ? null : node;
  }
  if (node.type === "browser" || node.type === "plugin_block") return node;
  const first = removeNode(node.first, targetPane);
  const second = removeNode(node.second, targetPane);
  if (first && second) return { ...node, first, second };
  return first ?? second;
}

function resizeNodeAtPath(node: LayoutNode, path: number[], ratio: number): { node: LayoutNode; changed: boolean } {
  if (node.type !== "split") return { node, changed: false };
  if (path.length === 0) {
    return { node: { ...node, ratio: clampRatio(ratio) }, changed: true };
  }
  const [head, ...rest] = path;
  if (head === 0) {
    const first = resizeNodeAtPath(node.first, rest, ratio);
    return first.changed ? { node: { ...node, first: first.node }, changed: true } : { node, changed: false };
  }
  if (head === 1) {
    const second = resizeNodeAtPath(node.second, rest, ratio);
    return second.changed ? { node: { ...node, second: second.node }, changed: true } : { node, changed: false };
  }
  return { node, changed: false };
}

function mapTabs(layout: RawLayout, fn: (tab: RawTabLayout) => RawTabLayout | null): RawLayout {
  const next = cloneLayout(layout);
  const windows: RawWindowLayout[] = [];
  for (const w of next.windows ?? []) {
    const tabs: RawTabLayout[] = [];
    for (const t of w.tabs ?? []) {
      const updated = fn(t);
      if (updated) tabs.push(updated);
    }
    if (tabs.length > 0) {
      w.tabs = tabs;
      w.selected_tab = Math.min(w.selected_tab ?? 0, tabs.length - 1);
      windows.push(w);
    }
  }
  next.windows = windows;
  const shown = new Set(windows.map((w) => w.workspace));
  const workspaces: RawWorkspace[] = [];
  for (const ws of next.workspaces ?? []) {
    const tabs: RawTabLayout[] = [];
    for (const t of ws.tabs ?? []) {
      const updated = fn(t);
      if (updated) tabs.push(updated);
    }
    ws.tabs = tabs;
    ws.selected_tab = tabs.length > 0 ? Math.min(ws.selected_tab ?? 0, tabs.length - 1) : 0;
    if (tabs.length > 0 || shown.has(ws.id) || ws.host) {
      workspaces.push(ws);
    }
  }
  next.workspaces = workspaces;
  if (next.quick) {
    next.quick = fn(next.quick);
  }
  return next;
}

export function splitPane(
  layout: RawLayout,
  targetPane: number,
  newPane: number,
  dir: SplitDir,
  ratio = 0.5,
): RawLayout {
  let done = false;
  return mapTabs(layout, (tab) => {
    if (done) return tab;
    const res = splitNode(tab.root, targetPane, newPane, dir, ratio);
    if (!res.changed) return tab;
    done = true;
    tab.root = res.node;
    tab.focused = newPane;
    tab.zoomed = null;
    if (tab.focused_plugin_block !== undefined) tab.focused_plugin_block = null;
    if (tab.zoomed_plugin_block !== undefined) tab.zoomed_plugin_block = null;
    return tab;
  });
}

export function removePane(layout: RawLayout, targetPane: number): RawLayout {
  return mapTabs(layout, (tab) => {
    const hadFloating = Boolean(tab.floating?.some((f) => !f.host && f.id === targetPane));
    if (tab.floating) {
      tab.floating = tab.floating.filter((f) => f.host || f.id !== targetPane);
    }
    const hadTiled = containsLocalPane(tab.root, targetPane);
    if (!hadTiled && !hadFloating) return tab;

    const nextRoot = removeNode(tab.root, targetPane);
    if (!nextRoot) {
      if (tab.floating && tab.floating.length > 0) {
        const promoted = tab.floating.pop()!;
        tab.root = promoted.host ? { type: "pane", id: promoted.id, host: promoted.host } : { type: "pane", id: promoted.id };
      } else if (tab.floating_browsers && tab.floating_browsers.length > 0) {
        const b = tab.floating_browsers.pop() as { id: string; url: string; title?: string; host?: string; pane?: number };
        tab.root = { type: "browser", id: b.id, url: b.url, title: b.title, host: b.host, pane: b.pane };
      } else if (tab.floating_plugin_blocks && tab.floating_plugin_blocks.length > 0) {
        const pb = tab.floating_plugin_blocks.pop()!;
        tab.root = {
          type: "plugin_block",
          id: pb.id,
          plugin: pb.plugin,
          kind: pb.kind,
          ...(pb.title !== undefined ? { title: pb.title } : {}),
          ...(pb.icon !== undefined ? { icon: pb.icon } : {}),
          ...(pb.host !== undefined ? { host: pb.host } : {}),
          ...(pb.pane !== undefined ? { pane: pb.pane } : {}),
        };
      } else {
        return null;
      }
    } else {
      tab.root = nextRoot;
    }

    const tiled = leaves(tab.root);
    if (!tiled.includes(tab.focused) && !tab.floating?.some((f) => !f.host && f.id === tab.focused)) {
      tab.focused = tiled[0] ?? tab.floating?.find((f) => !f.host)?.id ?? 0;
    }
    if (tab.zoomed === targetPane || (typeof tab.zoomed === "number" && (!tiled.includes(tab.zoomed) || tiled.length <= 1))) {
      tab.zoomed = null;
    }
    if (
      (!tab.floating || tab.floating.length === 0) &&
      (!tab.floating_browsers || tab.floating_browsers.length === 0) &&
      (!tab.floating_plugin_blocks || tab.floating_plugin_blocks.length === 0)
    ) {
      tab.floating_hidden = false;
    }
    return tab;
  });
}

export function addTab(
  layout: RawLayout,
  paneId: number,
  opts?: { title?: string | null; afterPane?: number; workspaceId?: number; index?: number },
): RawLayout {
  const next = cloneLayout(layout);
  if (!Array.isArray(next.windows)) next.windows = [];
  if (!Array.isArray(next.workspaces)) next.workspaces = [];
  const newTab: RawTabLayout = {
    root: { type: "pane", id: paneId },
    focused: paneId,
    ...(opts?.title ? { title: opts.title } : {}),
  };

  if (opts?.afterPane !== undefined) {
    for (const w of next.windows) {
      const idx = w.tabs.findIndex((t) => containsLocalPane(t.root, opts.afterPane!));
      if (idx >= 0) {
        w.tabs.splice(idx + 1, 0, newTab);
        w.selected_tab = idx + 1;
        return next;
      }
    }
    for (const ws of next.workspaces) {
      if (ws.host) continue;
      const idx = ws.tabs.findIndex((t) => containsLocalPane(t.root, opts.afterPane!));
      if (idx >= 0) {
        ws.tabs.splice(idx + 1, 0, newTab);
        ws.selected_tab = idx + 1;
        return next;
      }
    }
  }

  if (opts?.workspaceId !== undefined) {
    const win = next.windows.find((w) => w.workspace === opts.workspaceId);
    if (win) {
      const pos = opts.index !== undefined ? Math.min(Math.max(0, opts.index), win.tabs.length) : win.tabs.length;
      win.tabs.splice(pos, 0, newTab);
      win.selected_tab = pos;
      return next;
    }
    const ws = next.workspaces.find((w) => w.id === opts.workspaceId && !w.host);
    if (ws) {
      const pos = opts.index !== undefined ? Math.min(Math.max(0, opts.index), ws.tabs.length) : ws.tabs.length;
      ws.tabs.splice(pos, 0, newTab);
      ws.selected_tab = pos;
      return next;
    }
  }

  if (next.windows.length > 0) {
    const win = next.windows[0];
    const pos = opts?.index !== undefined ? Math.min(Math.max(0, opts.index), win.tabs.length) : win.tabs.length;
    win.tabs.splice(pos, 0, newTab);
    win.selected_tab = pos;
    return next;
  }

  const localWs = next.workspaces.find((w) => !w.host);
  if (localWs) {
    const pos = opts?.index !== undefined ? Math.min(Math.max(0, opts.index), localWs.tabs.length) : localWs.tabs.length;
    localWs.tabs.splice(pos, 0, newTab);
    localWs.selected_tab = pos;
    return next;
  }

  const wsId = opts?.workspaceId ?? 1;
  next.windows.push({
    workspace: wsId,
    selected_tab: 0,
    fullscreen: false,
    tabs: [newTab],
  });
  if (!next.workspaces.some((w) => w.id === wsId)) {
    next.workspaces.push({
      id: wsId,
      name: "Workspace",
      last_active: 0,
      tabs: [],
      selected_tab: 0,
    });
  }
  return next;
}

export function zoomPane(layout: RawLayout, paneId: number | null, tabPane?: number): RawLayout {
  return mapTabs(layout, (tab) => {
    const target = paneId ?? tabPane;
    if (target === undefined) {
      if (paneId === null) tab.zoomed = null;
      return tab;
    }
    if (!containsLocalPane(tab.root, target)) return tab;
    if (paneId === null || tab.zoomed === paneId) {
      tab.zoomed = null;
    } else {
      tab.zoomed = paneId;
      tab.focused = paneId;
      if (tab.focused_plugin_block !== undefined) tab.focused_plugin_block = null;
      if (tab.zoomed_plugin_block !== undefined) tab.zoomed_plugin_block = null;
    }
    return tab;
  });
}

export function resizeDivider(
  layout: RawLayout,
  targetPane: number,
  splitPath: number[],
  ratio: number,
): RawLayout {
  let done = false;
  return mapTabs(layout, (tab) => {
    if (done || !containsLocalPane(tab.root, targetPane)) return tab;
    const res = resizeNodeAtPath(tab.root, splitPath, ratio);
    if (res.changed) {
      done = true;
      tab.root = res.node;
    }
    return tab;
  });
}

type SplitSiblingMatch =
  | { kind: "split"; siblingId: number; dir: SplitDir; ratio: number; wasFirst: boolean }
  | {
      kind: "split_block";
      siblingBlockId: string;
      siblingBlockHost?: string;
      siblingBlocks: BlockRef[];
      siblingSubtree: string;
      dir: SplitDir;
      ratio: number;
      wasFirst: boolean;
    };

type SubtreeIdentityNode =
  | ["p", string, number]
  | ["r", string]
  | ["b", string, string]
  | ["s", SplitDir, SubtreeIdentityNode, SubtreeIdentityNode];

function subtreeIdentityValue(node: LayoutNode): SubtreeIdentityNode {
  switch (node.type) {
    case "pane":
      return ["p", node.host ?? "", node.id];
    case "browser":
      return ["r", node.id];
    case "plugin_block":
      return ["b", normBlockHost(node.host) ?? "", node.id];
    case "split":
      return ["s", node.dir, subtreeIdentityValue(node.first), subtreeIdentityValue(node.second)];
  }
}

function subtreeIdentity(node: LayoutNode): string {
  return JSON.stringify(subtreeIdentityValue(node));
}

function findSplitSibling(node: LayoutNode, targetPane: number): SplitSiblingMatch | null {
  if (node.type !== "split") return null;
  const pick = (other: LayoutNode, wasFirst: boolean): SplitSiblingMatch | null => {
    const sib = leaves(other)[0];
    if (sib !== undefined) {
      return { kind: "split", siblingId: sib, dir: node.dir, ratio: clampRatio(node.ratio), wasFirst };
    }
    const blockSib = firstPluginBlock(other);
    if (blockSib !== undefined) {
      const siblingBlocks = pluginBlockRefs(other);
      return {
        kind: "split_block",
        siblingBlockId: blockSib.id,
        ...(blockSib.host ? { siblingBlockHost: blockSib.host } : {}),
        siblingBlocks,
        siblingSubtree: subtreeIdentity(other),
        dir: node.dir,
        ratio: clampRatio(node.ratio),
        wasFirst,
      };
    }
    return null;
  };
  if (node.first.type === "pane" && !node.first.host && node.first.id === targetPane) {
    const match = pick(node.second, true);
    if (match) return match;
  }
  if (node.second.type === "pane" && !node.second.host && node.second.id === targetPane) {
    const match = pick(node.first, false);
    if (match) return match;
  }
  return findSplitSibling(node.first, targetPane) ?? findSplitSibling(node.second, targetPane);
}

export function describePanePlacement(layout: RawLayout | null, paneId: number): PanePlacement | null {
  if (!layout) return null;
  for (const w of layout.windows ?? []) {
    for (let i = 0; i < (w.tabs ?? []).length; i++) {
      const tab = w.tabs[i];
      if (!containsLocalPane(tab.root, paneId)) continue;
      const sib = findSplitSibling(tab.root, paneId);
      if (sib) {
        return { ...sib, workspaceId: w.workspace, title: tab.title ?? null };
      }
      return { kind: "tab", workspaceId: w.workspace, tabIndex: i, title: tab.title ?? null };
    }
  }
  for (const ws of layout.workspaces ?? []) {
    if (ws.host) continue;
    for (let i = 0; i < (ws.tabs ?? []).length; i++) {
      const tab = ws.tabs[i];
      if (!containsLocalPane(tab.root, paneId)) continue;
      const sib = findSplitSibling(tab.root, paneId);
      if (sib) {
        return { ...sib, workspaceId: ws.id, title: tab.title ?? null };
      }
      return { kind: "tab", workspaceId: ws.id, tabIndex: i, title: tab.title ?? null };
    }
  }
  return null;
}

type SiblingTarget =
  | { kind: "pane"; id: number }
  | { kind: "block"; id: string; host?: string; blockKeys?: string[]; subtree?: string };

function subtreeMatchesBlockSet(node: LayoutNode, expectedKeys: string[]): boolean {
  if (expectedKeys.length === 0) return false;
  if (leaves(node).length > 0) return false;
  const actual = pluginBlockRefs(node).map(blockRefKey);
  if (actual.length !== expectedKeys.length) return false;
  const actualSorted = [...actual].sort();
  const expectedSorted = [...expectedKeys].sort();
  return actualSorted.every((k, i) => k === expectedSorted[i]);
}

function splitSubtreeExact(
  node: LayoutNode,
  expectedSubtree: string,
  restoredId: number,
  dir: SplitDir,
  ratio: number,
  restoredFirst: boolean,
): { node: LayoutNode; changed: boolean } {
  if (subtreeIdentity(node) === expectedSubtree) {
    const restoredLeaf: LayoutNode = { type: "pane", id: restoredId };
    return {
      node: {
        type: "split",
        dir,
        ratio: clampRatio(ratio),
        first: restoredFirst ? restoredLeaf : node,
        second: restoredFirst ? node : restoredLeaf,
      },
      changed: true,
    };
  }
  if (node.type !== "split") return { node, changed: false };
  const left = splitSubtreeExact(node.first, expectedSubtree, restoredId, dir, ratio, restoredFirst);
  if (left.changed) return { node: { ...node, first: left.node }, changed: true };
  const right = splitSubtreeExact(node.second, expectedSubtree, restoredId, dir, ratio, restoredFirst);
  if (right.changed) return { node: { ...node, second: right.node }, changed: true };
  return { node, changed: false };
}

function splitPaneWithOrder(
  node: LayoutNode,
  sibling: SiblingTarget,
  restoredId: number,
  dir: SplitDir,
  ratio: number,
  restoredFirst: boolean,
): { node: LayoutNode; changed: boolean } {
  if (sibling.kind === "block" && sibling.subtree) {
    const exact = splitSubtreeExact(node, sibling.subtree, restoredId, dir, ratio, restoredFirst);
    if (exact.changed) return exact;
  } else if (sibling.kind === "block" && sibling.blockKeys && sibling.blockKeys.length > 1) {
    if (subtreeMatchesBlockSet(node, sibling.blockKeys)) {
      const restoredLeaf: LayoutNode = { type: "pane", id: restoredId };
      return {
        node: {
          type: "split",
          dir,
          ratio: clampRatio(ratio),
          first: restoredFirst ? restoredLeaf : node,
          second: restoredFirst ? node : restoredLeaf,
        },
        changed: true,
      };
    }
  }
  if (node.type === "pane") {
    if (sibling.kind === "pane" && !node.host && node.id === sibling.id) {
      const restoredLeaf: LayoutNode = { type: "pane", id: restoredId };
      return {
        node: {
          type: "split",
          dir,
          ratio: clampRatio(ratio),
          first: restoredFirst ? restoredLeaf : node,
          second: restoredFirst ? node : restoredLeaf,
        },
        changed: true,
      };
    }
    return { node, changed: false };
  }
  if (node.type === "plugin_block") {
    if (
      sibling.kind === "block" &&
      node.id === sibling.id &&
      normBlockHost(node.host) === normBlockHost(sibling.host)
    ) {
      const restoredLeaf: LayoutNode = { type: "pane", id: restoredId };
      return {
        node: {
          type: "split",
          dir,
          ratio: clampRatio(ratio),
          first: restoredFirst ? restoredLeaf : node,
          second: restoredFirst ? node : restoredLeaf,
        },
        changed: true,
      };
    }
    return { node, changed: false };
  }
  if (node.type === "browser") return { node, changed: false };
  const left = splitPaneWithOrder(node.first, sibling, restoredId, dir, ratio, restoredFirst);
  if (left.changed) return { node: { ...node, first: left.node }, changed: true };
  const right = splitPaneWithOrder(node.second, sibling, restoredId, dir, ratio, restoredFirst);
  if (right.changed) return { node: { ...node, second: right.node }, changed: true };
  return { node, changed: false };
}

export function reinsertPane(layout: RawLayout, paneId: number, placement: PanePlacement | null): RawLayout {
  if (placement?.kind === "split" || placement?.kind === "split_block") {
    let inserted = false;
    const target: SiblingTarget =
      placement.kind === "split"
        ? { kind: "pane", id: placement.siblingId }
        : {
            kind: "block",
            id: placement.siblingBlockId,
            ...(placement.siblingBlockHost ? { host: placement.siblingBlockHost } : {}),
            ...(placement.siblingBlocks && placement.siblingBlocks.length > 0
              ? { blockKeys: placement.siblingBlocks.map(blockRefKey) }
              : {}),
            ...(placement.siblingSubtree ? { subtree: placement.siblingSubtree } : {}),
          };
    const next = mapTabs(layout, (tab) => {
      if (inserted) return tab;
      const matches =
        target.kind === "pane"
          ? containsLocalPane(tab.root, target.id)
          : containsPluginBlock(tab.root, target.id, target.host);
      if (!matches) return tab;
      const res = splitPaneWithOrder(
        tab.root,
        target,
        paneId,
        placement.dir,
        placement.ratio,
        placement.wasFirst,
      );
      if (res.changed) {
        inserted = true;
        tab.root = res.node;
        tab.focused = paneId;
        tab.zoomed = null;
        if (tab.focused_plugin_block !== undefined) tab.focused_plugin_block = null;
        if (tab.zoomed_plugin_block !== undefined) tab.zoomed_plugin_block = null;
      }
      return tab;
    });
    if (inserted) return next;
    return addTab(layout, paneId, {
      workspaceId: placement.workspaceId,
      title: placement.title,
    });
  }
  if (placement?.kind === "tab") {
    return addTab(layout, paneId, {
      workspaceId: placement.workspaceId,
      index: placement.tabIndex,
      title: placement.title,
    });
  }
  return addTab(layout, paneId);
}
