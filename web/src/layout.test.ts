import { expect, test } from "bun:test";
import {
  type LayoutNode,
  type PlacedPluginBlock,
  type RawLayout,
  type Rect,
  type SplitDir,
  addTab,
  canonicalBlockHost,
  containsLocalPane,
  containsPluginBlock,
  describePanePlacement,
  dividerRatioFromPointer,
  dividersOf,
  leaves,
  place,
  reinsertPane,
  removePane,
  resizeDivider,
  splitPane,
  synthesizeLayout,
  tabsOf,
  zoomPane,
} from "./layout";

const pane = (id: number, host?: string): LayoutNode => ({ type: "pane", id, ...(host ? { host } : {}) });
const browser = (id: string, url = "http://localhost:5173"): LayoutNode => ({ type: "browser", id, url });
const pluginBlock = (
  id: string,
  plugin = "demo",
  kind = "panel",
  title = "Demo",
): Extract<LayoutNode, { type: "plugin_block" }> => ({
  type: "plugin_block",
  id,
  plugin,
  kind,
  title,
});
const split = (dir: SplitDir, ratio: number, first: LayoutNode, second: LayoutNode): LayoutNode => ({
  type: "split",
  dir,
  ratio,
  first,
  second,
});

function layout(root: LayoutNode) {
  const out = new Map<number, Rect>();
  const remote: Rect[] = [];
  place(root, { x: 0, y: 0, w: 1000, h: 600 }, out, remote);
  return { out, remote };
}

test("right and down put first on the left and top, with ratio its share", () => {
  const right = layout(split("right", 0.3, pane(1), pane(2))).out;
  expect(right.get(1)).toEqual({ x: 0, y: 0, w: 300, h: 600 });
  expect(right.get(2)).toEqual({ x: 300, y: 0, w: 700, h: 600 });
  const down = layout(split("down", 0.25, pane(1), pane(2))).out;
  expect(down.get(1)).toEqual({ x: 0, y: 0, w: 1000, h: 150 });
  expect(down.get(2)).toEqual({ x: 0, y: 150, w: 1000, h: 450 });
});

test("left and up put second on the left and top, first keeping its share", () => {
  const left = layout(split("left", 0.3, pane(1), pane(2))).out;
  expect(left.get(2)).toEqual({ x: 0, y: 0, w: 700, h: 600 });
  expect(left.get(1)).toEqual({ x: 700, y: 0, w: 300, h: 600 });
  const up = layout(split("up", 0.25, pane(1), pane(2))).out;
  expect(up.get(2)).toEqual({ x: 0, y: 0, w: 1000, h: 450 });
  expect(up.get(1)).toEqual({ x: 0, y: 450, w: 1000, h: 150 });
});

test("nested splits and remote panes", () => {
  // 1 | (2 over 3), where 2 was split up out of 3; 4 is another host's.
  const { out, remote } = layout(split("right", 0.5, pane(1), split("up", 0.5, pane(3), split("down", 0.5, pane(2), pane(4, "devbox")))));
  expect(out.get(1)).toEqual({ x: 0, y: 0, w: 500, h: 600 });
  expect(out.get(3)).toEqual({ x: 500, y: 300, w: 500, h: 300 });
  expect(out.get(2)).toEqual({ x: 500, y: 0, w: 500, h: 150 });
  expect(remote).toEqual([{ x: 500, y: 150, w: 500, h: 150 }]);
});

test("ratios out of range are clamped as in the Mac app", () => {
  expect(layout(split("right", 0, pane(1), pane(2))).out.get(1)!.w).toBe(50);
  expect(layout(split("left", 1, pane(1), pane(2))).out.get(1)!.w).toBe(950);
});

test("tabs of windows, other workspaces and the quick terminal, each once", () => {
  const tab = (id: number) => ({ root: pane(id), focused: id });
  const tabs = tabsOf({
    windows: [{ workspace: 7, tabs: [tab(1), tab(2)] }],
    workspaces: [
      { id: 7, name: "Work", tabs: [tab(1), tab(2)] },
      { id: 8, name: "", tabs: [tab(3), { root: pane(9, "devbox"), focused: 9 }] },
    ],
    quick: tab(5),
  });
  expect(tabs.map((t) => [t.workspace, t.focused])).toEqual([
    ["Work", 1],
    ["Work", 2],
    ["Workspace", 3],
    ["Quick Terminal", 5],
  ]);
  expect(leaves(split("right", 0.5, pane(1), pane(2, "devbox")))).toEqual([1]);
});

test("browser leaves are ignored by leaves/tabsOf and placed as remote placeholders", () => {
  expect(leaves(browser("b1"))).toEqual([]);
  expect(leaves(split("right", 0.5, pane(1), browser("b1")))).toEqual([1]);

  const { out, remote } = layout(split("right", 0.4, pane(1), browser("b1")));
  expect(out.get(1)).toEqual({ x: 0, y: 0, w: 400, h: 600 });
  expect(remote).toEqual([{ x: 400, y: 0, w: 600, h: 600 }]);

  const tabs = tabsOf({
    windows: [
      {
        workspace: 1,
        tabs: [
          { root: browser("only-browser"), focused: 0 },
          { root: split("right", 0.5, pane(2), browser("b2")), focused: 2 },
        ],
      },
    ],
  });
  expect(tabs.length).toBe(1);
  expect(tabs[0].focused).toBe(2);
});

test("plugin_block leaves and floating_plugin_blocks are handled without recursing into missing children", () => {
  const pb = pluginBlock("blk-1", "my-plugin", "dashboard", "Metrics");
  expect(leaves(pb)).toEqual([]);
  expect(containsLocalPane(pb, 1)).toBe(false);
  expect(leaves(split("right", 0.5, pane(1), pb))).toEqual([1]);
  expect(containsLocalPane(split("right", 0.5, pane(1), pb), 1)).toBe(true);

  const { out, remote } = layout(split("right", 0.4, pane(1), pb));
  expect(out.get(1)).toEqual({ x: 0, y: 0, w: 400, h: 600 });
  expect(remote).toEqual([{ x: 400, y: 0, w: 600, h: 600 }]);

  // When callers pass pluginBlocks, plugin_block leaves are reported separately from remote panes.
  const placedBlocks: PlacedPluginBlock[] = [];
  const blockOut = new Map<number, Rect>();
  const blockRemote: Rect[] = [];
  place(split("right", 0.4, pane(1), pb), { x: 0, y: 0, w: 1000, h: 600 }, blockOut, blockRemote, placedBlocks);
  expect(blockOut.get(1)).toEqual({ x: 0, y: 0, w: 400, h: 600 });
  expect(blockRemote).toEqual([]);
  expect(placedBlocks).toEqual([{ node: pb, rect: { x: 400, y: 0, w: 600, h: 600 } }]);
  expect(containsPluginBlock(split("right", 0.5, pane(1), pb), "blk-1")).toBe(true);
  expect(containsPluginBlock(split("right", 0.5, pane(1), pb), "missing")).toBe(false);

  const tabs = tabsOf({
    windows: [
      {
        workspace: 1,
        tabs: [
          { root: pb, focused: 0 },
          { root: split("right", 0.5, pane(2), pb), focused: 2 },
        ],
      },
    ],
  });
  expect(tabs.length).toBe(2);
  expect(tabs[1].focused).toBe(2);

  // Split, remove, and reinsert preserve plugin_block siblings cleanly.
  const base: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            root: split("right", 0.5, pane(1), pb),
            focused: 1,
            floating_hidden: true,
            floating_plugin_blocks: [
              { id: "blk-float", plugin: "my-plugin", kind: "card", title: "Card", frame: [0.1, 0.1, 0.4, 0.4] },
            ],
            focused_plugin_block: "blk-1",
            zoomed_plugin_block: "blk-1",
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };

  const withSplit = splitPane(base, 1, 2, "down", 0.5);
  expect(leaves(withSplit.windows[0].tabs[0].root)).toEqual([1, 2]);
  expect(withSplit.windows[0].tabs[0].focused_plugin_block).toBeNull();
  expect(withSplit.windows[0].tabs[0].zoomed_plugin_block).toBeNull();

  // Zooming a terminal pane also clears block focus and zoom.
  const zoomedWithBlock = zoomPane(
    {
      ...withSplit,
      windows: [
        {
          ...withSplit.windows[0],
          tabs: [
            {
              ...withSplit.windows[0].tabs[0],
              focused_plugin_block: "blk-1",
              zoomed_plugin_block: "blk-1",
            },
          ],
        },
      ],
    },
    1,
  );
  expect(zoomedWithBlock.windows[0].tabs[0].zoomed).toBe(1);
  expect(zoomedWithBlock.windows[0].tabs[0].focused_plugin_block).toBeNull();
  expect(zoomedWithBlock.windows[0].tabs[0].zoomed_plugin_block).toBeNull();

  const placement = describePanePlacement(withSplit, 2);
  const afterRemove2 = removePane(withSplit, 2);
  expect(afterRemove2.windows[0].tabs[0].root).toEqual(split("right", 0.5, pane(1), pb));
  expect(afterRemove2.windows[0].tabs[0].floating_hidden).toBe(true);
  const reinserted = reinsertPane(afterRemove2, 2, placement);
  expect(leaves(reinserted.windows[0].tabs[0].root)).toEqual([1, 2]);

  // Closing the only terminal beside a plugin_block captures the block sibling and restores beside it.
  const blockSiblingPlacement = describePanePlacement(afterRemove2, 1);
  expect(blockSiblingPlacement).toEqual({
    kind: "split_block",
    siblingBlockId: "blk-1",
    siblingBlocks: [{ id: "blk-1" }],
    siblingSubtree: '["b","","blk-1"]',
    dir: "right",
    ratio: 0.5,
    wasFirst: true,
    workspaceId: 1,
    title: null,
  });
  const onlyTiledBlock = removePane(afterRemove2, 1);
  expect(onlyTiledBlock.windows[0].tabs.length).toBe(1);
  expect(onlyTiledBlock.windows[0].tabs[0].root).toEqual(pb);
  expect(onlyTiledBlock.windows[0].tabs[0].floating_hidden).toBe(true);

  const restoredBesideBlock = reinsertPane(onlyTiledBlock, 1, blockSiblingPlacement);
  expect(restoredBesideBlock.windows[0].tabs.length).toBe(1);
  expect(restoredBesideBlock.windows[0].tabs[0].root).toEqual(split("right", 0.5, pane(1), pb));
  expect(restoredBesideBlock.windows[0].tabs[0].focused).toBe(1);

  // Also works when the restored terminal was second (after the block).
  const reversed: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [{ root: split("down", 0.3, pb, pane(5)), focused: 5 }],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };
  const revPlacement = describePanePlacement(reversed, 5);
  expect(revPlacement).toEqual({
    kind: "split_block",
    siblingBlockId: "blk-1",
    siblingBlocks: [{ id: "blk-1" }],
    siblingSubtree: '["b","","blk-1"]',
    dir: "down",
    ratio: 0.3,
    wasFirst: false,
    workspaceId: 1,
    title: null,
  });
  const revRemoved = removePane(reversed, 5);
  const revRestored = reinsertPane(revRemoved, 5, revPlacement);
  expect(revRestored.windows[0].tabs[0].root).toEqual(split("down", 0.3, pb, pane(5)));

  // Falls back to a new tab if the plugin_block sibling is gone.
  const withoutBlock: RawLayout = {
    windows: [{ workspace: 1, selected_tab: 0, tabs: [{ root: pane(9), focused: 9 }] }],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };
  const fallbackBeside = reinsertPane(withoutBlock, 1, blockSiblingPlacement);
  expect(fallbackBeside.windows[0].tabs.length).toBe(2);
  expect(fallbackBeside.windows[0].tabs[1].focused).toBe(1);

  // When root becomes empty, a floating plugin block is promoted and floating_hidden clears.
  const floatOnly: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            root: pane(1),
            focused: 1,
            floating_hidden: true,
            floating_plugin_blocks: [
              { id: "blk-float", plugin: "my-plugin", kind: "card", title: "Card", icon: "cpu", host: "devbox", pane: 1, frame: [0.1, 0.1, 0.4, 0.4] },
            ],
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };
  const promoted = removePane(floatOnly, 1);
  expect(promoted.windows[0].tabs.length).toBe(1);
  expect(promoted.windows[0].tabs[0].root).toEqual({
    type: "plugin_block",
    id: "blk-float",
    plugin: "my-plugin",
    kind: "card",
    title: "Card",
    icon: "cpu",
    host: "devbox",
    pane: 1,
  });
  expect(promoted.windows[0].tabs[0].floating_plugin_blocks).toEqual([]);
  expect(promoted.windows[0].tabs[0].floating_hidden).toBe(false);
});

function sampleRichLayout(): RawLayout {
  return {
    windows: [
      {
        frame: [10, 20, 1200, 800],
        workspace: 1,
        selected_tab: 0,
        fullscreen: false,
        tabs: [
          {
            title: "Main",
            root: pane(1),
            focused: 1,
            zoomed: null,
            floating: [{ id: 90, host: "remote-box", frame: [0.1, 0.1, 0.3, 0.3] }],
            floating_browsers: [{ id: "b1", url: "https://example.com", frame: [0.2, 0.2, 0.4, 0.4] }],
          },
        ],
      },
    ],
    workspaces: [
      { id: 1, name: "Local", last_active: 100, tabs: [], selected_tab: 0 },
      {
        id: 2,
        name: "RemoteBox",
        host: "devbox",
        last_active: 50,
        tabs: [{ root: pane(77, "devbox"), focused: 77 }],
        selected_tab: 0,
      },
    ],
    quick: { root: pane(88), focused: 88 },
  };
}

test("splitPane splits in all 4 directions, clamps ratio, and preserves remote/floating/untouched workspaces", () => {
  const base = sampleRichLayout();
  for (const dir of ["right", "down", "left", "up"] as const) {
    const next = splitPane(base, 1, 2, dir, dir === "right" ? 0.01 : dir === "left" ? 0.99 : 0.4);
    expect(next.windows[0].tabs[0].focused).toBe(2);
    expect(next.windows[0].tabs[0].floating).toEqual(base.windows[0].tabs[0].floating);
    expect(next.windows[0].tabs[0].floating_browsers).toEqual(base.windows[0].tabs[0].floating_browsers);
    expect(next.windows[0].frame).toEqual([10, 20, 1200, 800]);
    expect(next.workspaces[1]).toEqual(base.workspaces[1]);
    expect(next.quick).toEqual(base.quick);

    const node = next.windows[0].tabs[0].root;
    expect(node.type).toBe("split");
    if (node.type === "split") {
      expect(node.dir).toBe(dir);
      if (dir === "right") expect(node.ratio).toBe(0.05);
      else if (dir === "left") expect(node.ratio).toBe(0.95);
      else expect(node.ratio).toBe(0.4);
      expect(node.first).toEqual(pane(1));
      expect(node.second).toEqual(pane(2));
    }
  }
  // Input layout was not mutated.
  expect(base.windows[0].tabs[0].root).toEqual(pane(1));
});

test("resizeDivider clamps ratio to [0.05, 0.95] and dividerRatioFromPointer handles all 4 SplitDirs", () => {
  const container: Rect = { x: 100, y: 50, w: 1000, h: 600 };

  // Pointer at x=400 (30% from left edge):
  // - right: first gets 0.30
  // - left: second is on left (0.30), first gets 0.70
  expect(dividerRatioFromPointer("right", container, 400, 200)).toBeCloseTo(0.3, 5);
  expect(dividerRatioFromPointer("left", container, 400, 200)).toBeCloseTo(0.7, 5);
  // Pointer at y=200 (25% from top edge):
  // - down: first gets 0.25
  // - up: second is on top (0.25), first gets 0.75
  expect(dividerRatioFromPointer("down", container, 200, 200)).toBeCloseTo(0.25, 5);
  expect(dividerRatioFromPointer("up", container, 200, 200)).toBeCloseTo(0.75, 5);
  // Extreme pointer coordinates clamp cleanly to [0.05, 0.95]
  expect(dividerRatioFromPointer("right", container, -50, 0)).toBe(0.05);
  expect(dividerRatioFromPointer("right", container, 5000, 0)).toBe(0.95);
  expect(dividerRatioFromPointer("left", container, -50, 0)).toBe(0.95);
  expect(dividerRatioFromPointer("up", container, 0, 5000)).toBe(0.05);

  const base = splitPane(sampleRichLayout(), 1, 2, "left", 0.5);
  const nested = splitPane(base, 2, 3, "up", 0.5);
  const divs = dividersOf(nested.windows[0].tabs[0].root, { x: 0, y: 0, w: 1000, h: 600 });
  expect(divs.length).toBe(2);
  expect(divs[0].dir).toBe("left");
  expect(divs[0].horizontal).toBe(true);
  expect(divs[0].dividerPos).toBe(500);
  expect(divs[1].dir).toBe("up");
  expect(divs[1].horizontal).toBe(false);
  expect(divs[1].dividerPos).toBe(300);

  const resizedRoot = resizeDivider(nested, 1, divs[0].path, 0.99);
  expect((resizedRoot.windows[0].tabs[0].root as { ratio: number }).ratio).toBe(0.95);
  const resizedChild = resizeDivider(resizedRoot, 2, divs[1].path, 0.01);
  const outer = resizedChild.windows[0].tabs[0].root;
  if (outer.type === "split" && outer.second.type === "split") {
    expect(outer.second.ratio).toBe(0.05);
  } else {
    throw new Error("expected nested split");
  }
  expect(resizedChild.workspaces[1]).toEqual(base.workspaces[1]);
});

test("addTab, zoomPane, removePane, and describePanePlacement + reinsertPane preserve fields", () => {
  const base = synthesizeLayout([1], 1);
  const withTab = addTab(base, 2, { afterPane: 1, title: "Logs" });
  expect(withTab.windows[0].tabs.length).toBe(2);
  expect(withTab.windows[0].selected_tab).toBe(1);
  expect(withTab.windows[0].tabs[1].title).toBe("Logs");

  const splitTab = splitPane(withTab, 2, 3, "right", 0.4);
  const zoomed = zoomPane(splitTab, 3);
  expect(zoomed.windows[0].tabs[1].zoomed).toBe(3);
  const unzoomed = zoomPane(zoomed, 3);
  expect(unzoomed.windows[0].tabs[1].zoomed).toBeNull();

  // Capture placement before removing pane 2 (which is `first` in right 0.4 split with pane 3).
  const placement = describePanePlacement(splitTab, 2);
  expect(placement).toEqual({
    kind: "split",
    siblingId: 3,
    dir: "right",
    ratio: 0.4,
    wasFirst: true,
    workspaceId: 1,
    title: "Logs",
  });

  const removed = removePane(splitTab, 2);
  expect(removed.windows[0].tabs[1].root).toEqual(pane(3));
  expect(removed.windows[0].tabs[1].focused).toBe(3);

  const reinserted = reinsertPane(removed, 2, placement);
  expect(reinserted.windows[0].tabs[1].root).toEqual(split("right", 0.4, pane(2), pane(3)));
  expect(reinserted.windows[0].tabs[1].focused).toBe(2);

  // If sibling is also gone, reinsertPane falls back to adding a tab cleanly.
  const allRemoved = removePane(removed, 3);
  expect(allRemoved.windows[0].tabs.length).toBe(1);
  const fallbackReinserted = reinsertPane(allRemoved, 2, placement);
  expect(fallbackReinserted.windows[0].tabs.length).toBe(2);
  expect(fallbackReinserted.windows[0].tabs[1].focused).toBe(2);
});

test("reinsertPane matches plugin block sibling by host and ID", () => {
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            title: "Remote",
            root: {
              type: "plugin_block",
              id: "blk-1",
              plugin: "plugin:demo",
              kind: "notes",
              host: "other-host",
            },
            focused: 0,
          },
          {
            title: "Local",
            root: split(
              "right",
              0.35,
              pane(10),
              {
                type: "plugin_block",
                id: "blk-1",
                plugin: "plugin:demo",
                kind: "notes",
              },
            ),
            focused: 10,
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
  };
  const placement = describePanePlacement(layout, 10);
  expect(placement?.kind).toBe("split_block");
  const removed = removePane(layout, 10);
  const restored = reinsertPane(removed, 10, placement);
  expect(restored.windows[0].tabs[0].root).toEqual({
    type: "plugin_block",
    id: "blk-1",
    plugin: "plugin:demo",
    kind: "notes",
    host: "other-host",
  });
  expect(restored.windows[0].tabs[1].root).toEqual(
    split("right", 0.35, pane(10), {
      type: "plugin_block",
      id: "blk-1",
      plugin: "plugin:demo",
      kind: "notes",
    }),
  );
});

test("reinsertPane wraps whole sibling subtree of plugin blocks", () => {
  const twoBlocks = split(
    "down",
    0.5,
    { type: "plugin_block", id: "blk-a", plugin: "plugin:demo", kind: "notes" },
    { type: "plugin_block", id: "blk-b", plugin: "plugin:demo", kind: "notes" },
  );
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            title: "Mixed",
            root: split("right", 0.4, pane(20), twoBlocks),
            focused: 20,
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
  };
  const placement = describePanePlacement(layout, 20);
  const removed = removePane(layout, 20);
  expect(removed.windows[0].tabs[0].root).toEqual(twoBlocks);
  const restored = reinsertPane(removed, 20, placement);
  expect(restored.windows[0].tabs[0].root).toEqual(split("right", 0.4, pane(20), twoBlocks));
});

test("tabsOf retains standalone plugin block tabs", () => {
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            title: "Board",
            root: { type: "plugin_block", id: "blk-only", plugin: "plugin:demo", kind: "board" },
            focused: 0,
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
  };
  const found = tabsOf(layout);
  expect(found.length).toBe(1);
  expect(found[0].title).toBe("Board");
});

test("reinsertPane matches exact sibling subtree instead of enclosing split with browser", () => {
  const twoBlocks = split(
    "down",
    0.5,
    { type: "plugin_block", id: "blk-a", plugin: "plugin:demo", kind: "notes" },
    { type: "plugin_block", id: "blk-b", plugin: "plugin:demo", kind: "notes" },
  );
  const inner = split("right", 0.4, pane(20), twoBlocks);
  const browser: LayoutNode = { type: "browser", id: "br-1", url: "https://example.com" };
  const outer = split("right", 0.3, browser, inner);
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [{ title: "Mixed", root: outer, focused: 20 }],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
  };
  const placement = describePanePlacement(layout, 20);
  const removed = removePane(layout, 20);
  expect(removed.windows[0].tabs[0].root).toEqual(split("right", 0.3, browser, twoBlocks));
  const restored = reinsertPane(removed, 20, placement);
  expect(restored.windows[0].tabs[0].root).toEqual(outer);
});

test("deeply nested block sibling fingerprint encodes once and round-trips undo", () => {
  expect(canonicalBlockHost(undefined)).toBeUndefined();
  expect(canonicalBlockHost("")).toBeUndefined();
  expect(canonicalBlockHost("local")).toBeUndefined();
  expect(canonicalBlockHost("box")).toBe("box");

  let deep: LayoutNode = pluginBlock("blk-leaf", "plugin:demo", "notes", "Leaf");
  for (let i = 0; i < 60; i++) {
    deep = split("right", 0.5, deep, pluginBlock(`blk-${i}`, "plugin:demo", "notes", `N${i}`));
  }
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [{ root: split("down", 0.25, pane(7), deep), focused: 7 }],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };
  const placement = describePanePlacement(layout, 7);
  expect(placement?.kind).toBe("split_block");
  if (placement?.kind === "split_block") {
    expect((placement.siblingSubtree?.length ?? 0) < 10_000).toBe(true);
  }
  const afterClose = removePane(layout, 7);
  const restored = reinsertPane(afterClose, 7, placement);
  expect(restored.windows[0].tabs[0].root).toEqual(split("down", 0.25, pane(7), deep));
});

test("reinsertPane matches local block sibling after explicit local host is omitted", () => {
  const layout: RawLayout = {
    windows: [
      {
        workspace: 1,
        selected_tab: 0,
        tabs: [
          {
            root: split(
              "right",
              0.4,
              pane(11),
              { ...pluginBlock("blk-local", "plugin:demo", "notes", "Local"), host: "local" },
            ),
            focused: 11,
          },
        ],
      },
    ],
    workspaces: [{ id: 1, name: "Main", tabs: [] }],
    quick: null,
  };
  const placement = describePanePlacement(layout, 11);
  expect(placement?.kind).toBe("split_block");
  if (placement?.kind === "split_block") {
    expect(placement.siblingBlockHost).toBeUndefined();
  }
  const afterClose = removePane(layout, 11);
  const omittedHostLayout: RawLayout = {
    ...afterClose,
    windows: [
      {
        ...afterClose.windows[0],
        tabs: [{ root: pluginBlock("blk-local", "plugin:demo", "notes", "Local"), focused: 0 }],
      },
    ],
  };
  const restored = reinsertPane(omittedHostLayout, 11, placement);
  expect(restored.windows[0].tabs).toHaveLength(1);
  expect(restored.windows[0].tabs[0].root).toEqual(
    split("right", 0.4, pane(11), pluginBlock("blk-local", "plugin:demo", "notes", "Local")),
  );
});
