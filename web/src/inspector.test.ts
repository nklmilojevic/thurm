import { describe, expect, test } from "bun:test";
import {
  TabInspectorStore,
  resolveEffectiveTabPane,
  resolveRestoredInspectorState,
} from "./inspector";
import type { Tab } from "./layout";

function singlePaneTab(id: number, workspace = "Main"): Tab {
  return { workspace, root: { type: "pane", id }, focused: id };
}

function splitTab(first: number, second: number, focused = first, workspace = "Main"): Tab {
  return {
    workspace,
    root: {
      type: "split",
      dir: "right",
      ratio: 0.5,
      first: { type: "pane", id: first },
      second: { type: "pane", id: second },
    },
    focused,
  };
}

describe("TabInspectorStore", () => {
  test("opening the task sidebar in one tab leaves other tabs and new tabs closed", () => {
    const store = new TabInspectorStore();
    const tab1 = singlePaneTab(1);
    const tab2 = singlePaneTab(2);

    expect(store.get(tab1).open).toBe(false);
    expect(store.get(tab2).open).toBe(false);

    store.set(tab1, { open: true, tab: "tasks" });
    expect(store.get(tab1)).toMatchObject({ open: true, tab: "tasks" });
    expect(store.get(tab2).open).toBe(false);

    const tab3 = singlePaneTab(3);
    store.reconcile([singlePaneTab(1), singlePaneTab(2), tab3]);
    expect(store.get(tab3).open).toBe(false);
  });

  test("preserves each tab's independent mode, pinned todo list, and plugin panel across layout reloads", () => {
    const store = new TabInspectorStore();
    const tab1 = singlePaneTab(10);
    const tab2 = singlePaneTab(20);
    const tab3 = singlePaneTab(30);

    store.set(tab1, { open: true, tab: "tasks", todoPinnedList: { named: "sprint" } });
    store.set(tab2, { open: true, tab: "diff" });
    store.set(tab3, { open: true, tab: "plugin", pluginPanelKey: "alpha:panel-2" });

    const nextTab2 = singlePaneTab(20);
    const nextTab1 = splitTab(10, 11, 11);
    const nextTab3 = singlePaneTab(30);
    const nextTab4 = singlePaneTab(40);
    store.reconcile([nextTab2, nextTab1, nextTab3, nextTab4]);

    expect(store.get(nextTab1)).toEqual({
      open: true,
      tab: "tasks",
      pluginPanelKey: null,
      todoPinnedList: { named: "sprint" },
    });
    expect(store.get(nextTab2)).toEqual({
      open: true,
      tab: "diff",
      pluginPanelKey: null,
      todoPinnedList: null,
    });
    expect(store.get(nextTab3)).toEqual({
      open: true,
      tab: "plugin",
      pluginPanelKey: "alpha:panel-2",
      todoPinnedList: null,
    });
    expect(store.get(nextTab4).open).toBe(false);
  });

  test("moving a split pane into a new tab keeps state on original tab and starts new tab closed", () => {
    const store = new TabInspectorStore();
    const original = splitTab(1, 2, 1);
    store.set(original, { open: true, tab: "tasks" });

    const remaining = singlePaneTab(1);
    const moved = singlePaneTab(2);
    store.reconcile([remaining, moved]);

    expect(store.get(remaining).open).toBe(true);
    expect(store.get(moved).open).toBe(false);
  });

  test("moving a focused pane into an earlier existing tab preserves both tabs' inspector states", () => {
    const store = new TabInspectorStore();
    const tabB = singlePaneTab(3);
    const tabA = splitTab(1, 2, 1);
    store.reconcile([tabB, tabA]);
    store.set(tabA, { open: true, tab: "tasks", todoPinnedList: { named: "alpha" } });

    // Move pane 2 from tabA into earlier default-state tabB with focus on pane 2.
    const nextB = splitTab(3, 2, 2);
    const nextA = singlePaneTab(1);
    store.reconcile([nextB, nextA]);

    expect(store.get(nextB)).toEqual({
      open: false,
      tab: "tasks",
      pluginPanelKey: null,
      todoPinnedList: null,
    });
    expect(store.get(nextA)).toEqual({
      open: true,
      tab: "tasks",
      pluginPanelKey: null,
      todoPinnedList: { named: "alpha" },
    });
  });

  test("closing an open tab prunes its state and clear resets non-default state", () => {
    const store = new TabInspectorStore();
    const tab1 = singlePaneTab(1);
    const tab2 = singlePaneTab(2);
    store.set(tab1, { open: true, tab: "tasks" });
    expect(store.get(tab2).open).toBe(false);

    const remainingTab2 = singlePaneTab(2);
    store.reconcile([remainingTab2]);
    expect(store.get(tab1).open).toBe(false);
    expect(store.get(remainingTab2).open).toBe(false);

    store.set(remainingTab2, { open: true, tab: "diff" });
    expect(store.get(remainingTab2).open).toBe(true);
    store.clear();
    expect(store.get(remainingTab2).open).toBe(false);
  });

  test("resolves restored plugin panel against locally zoomed pane and preserves second pane-specific panel", () => {
    const zoomedSplit = splitTab(10, 20, 10);
    expect(resolveEffectiveTabPane(zoomedSplit, 20)).toBe(20);
    expect(resolveEffectiveTabPane(zoomedSplit, null)).toBe(10);

    const caps = { todo: true, diff: true, permissions: false };
    const saved = {
      open: true,
      tab: "plugin" as const,
      pluginPanelKey: "ext:second-panel",
      todoPinnedList: null,
    };

    // Only the zoomed pane (20) exposes ext:second-panel alongside ext:first-panel.
    const restored = resolveRestoredInspectorState(saved, caps, ["ext:first-panel", "ext:second-panel"]);
    expect(restored).toEqual(saved);

    // If evaluated against a pane without any panels, plugin mode falls back cleanly.
    const fallback = resolveRestoredInspectorState(saved, caps, []);
    expect(fallback).toEqual({
      open: true,
      tab: "tasks",
      pluginPanelKey: null,
      todoPinnedList: null,
    });
  });
});
