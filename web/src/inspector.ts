import { leaves, type Tab } from "./layout";
import type { TodoListKey } from "./todos";

export type InspectorTab = "tasks" | "diff" | "permissions" | "plugin";

export type InspectorCapabilities = {
  todo: boolean;
  diff: boolean;
  permissions: boolean;
};

export type TabInspectorState = {
  open: boolean;
  tab: InspectorTab;
  pluginPanelKey: string | null;
  todoPinnedList: TodoListKey | null;
};

export function defaultTabInspectorState(): TabInspectorState {
  return {
    open: false,
    tab: "tasks",
    pluginPanelKey: null,
    todoPinnedList: null,
  };
}

export function resolveEffectiveTabPane(tab: Tab | undefined, zoomedPane: number | null): number | null {
  if (!tab) return null;
  const tabLeaves = leaves(tab.root);
  if (zoomedPane !== null && tabLeaves.includes(zoomedPane)) return zoomedPane;
  if (tabLeaves.includes(tab.focused)) return tab.focused;
  return tabLeaves[0] ?? null;
}

export function resolveSupportedInspectorTab(
  preferred: InspectorTab,
  capabilities: InspectorCapabilities,
  hasPanels: boolean,
): InspectorTab {
  if (preferred === "tasks" && capabilities.todo) return "tasks";
  if (preferred === "diff" && capabilities.diff) return "diff";
  if (preferred === "permissions" && capabilities.permissions) return "permissions";
  if (preferred === "plugin" && hasPanels) return "plugin";
  if (capabilities.todo) return "tasks";
  if (capabilities.diff) return "diff";
  if (capabilities.permissions) return "permissions";
  if (hasPanels) return "plugin";
  return preferred;
}

export function resolveRestoredInspectorState(
  saved: TabInspectorState,
  capabilities: InspectorCapabilities,
  incomingPanelKeys: readonly string[],
): TabInspectorState {
  const hasPanels = incomingPanelKeys.length > 0;
  const tab = resolveSupportedInspectorTab(saved.tab, capabilities, hasPanels);
  let pluginPanelKey = saved.pluginPanelKey;
  if (pluginPanelKey && !incomingPanelKeys.includes(pluginPanelKey)) {
    pluginPanelKey = null;
  }
  if (tab === "plugin" && !pluginPanelKey && hasPanels) {
    pluginPanelKey = incomingPanelKeys[0];
  }
  const open = saved.open && (capabilities.todo || capabilities.diff || capabilities.permissions || hasPanels);
  return {
    open,
    tab,
    pluginPanelKey,
    todoPinnedList: saved.todoPinnedList,
  };
}

type StoredEntry = {
  paneIds: Set<number>;
  state: TabInspectorState;
};

export class TabInspectorStore {
  private entries = new Map<Tab, StoredEntry>();

  get(tab: Tab | undefined): TabInspectorState {
    if (!tab) return defaultTabInspectorState();
    const existing = this.entries.get(tab);
    return existing ? { ...existing.state } : defaultTabInspectorState();
  }

  set(tab: Tab | undefined, patch: Partial<TabInspectorState>): TabInspectorState {
    if (!tab) return { ...defaultTabInspectorState(), ...patch };
    const prev = this.entries.get(tab)?.state ?? defaultTabInspectorState();
    const next: TabInspectorState = { ...prev, ...patch };
    this.entries.set(tab, {
      paneIds: new Set(leaves(tab.root)),
      state: next,
    });
    return { ...next };
  }

  reconcile(nextTabs: readonly Tab[]): void {
    const nextMap = new Map<Tab, StoredEntry>();
    const claimed = new Set<StoredEntry>();
    const unmatched: { idx: number; tab: Tab; leafIds: number[] }[] = [];

    for (let idx = 0; idx < nextTabs.length; idx++) {
      const tab = nextTabs[idx];
      const exact = this.entries.get(tab);
      if (exact && !claimed.has(exact)) {
        claimed.add(exact);
        nextMap.set(tab, {
          paneIds: new Set(leaves(tab.root)),
          state: { ...exact.state },
        });
      } else {
        unmatched.push({ idx, tab, leafIds: leaves(tab.root) });
      }
    }

    const oldEntries = [...this.entries.values()].filter((e) => !claimed.has(e));
    type MatchItem = { idx: number; tab: Tab; leafIds: number[]; entry: StoredEntry; score: number };

    const scoreOverlap = (u: { idx: number; tab: Tab; leafIds: number[] }, entry: StoredEntry): number => {
      let overlap = 0;
      for (const id of u.leafIds) {
        if (entry.paneIds.has(id)) overlap++;
      }
      if (overlap === 0) return 0;
      const focusBonus = entry.paneIds.has(u.tab.focused) ? 1 : 0;
      return overlap * 2 + focusBonus;
    };

    if (unmatched.length > 0 && oldEntries.length > 0) {
      let progress = true;
      while (progress) {
        progress = false;
        const soleByEntry = new Map<StoredEntry, MatchItem[]>();
        for (const u of unmatched) {
          if (nextMap.has(u.tab)) continue;
          let sole: MatchItem | null = null;
          let count = 0;
          for (const entry of oldEntries) {
            if (claimed.has(entry)) continue;
            const score = scoreOverlap(u, entry);
            if (score === 0) continue;
            count++;
            if (count > 1) break;
            sole = { idx: u.idx, tab: u.tab, leafIds: u.leafIds, entry, score };
          }
          if (count === 1 && sole) {
            const list = soleByEntry.get(sole.entry);
            if (list) list.push(sole);
            else soleByEntry.set(sole.entry, [sole]);
          }
        }
        for (const [entry, contenders] of soleByEntry) {
          if (claimed.has(entry)) continue;
          contenders.sort((a, b) => b.score - a.score || a.idx - b.idx);
          const winner = contenders[0];
          if (!nextMap.has(winner.tab)) {
            claimed.add(entry);
            nextMap.set(winner.tab, {
              paneIds: new Set(winner.leafIds),
              state: { ...entry.state },
            });
            progress = true;
          }
        }
      }

      const candidates: MatchItem[] = [];
      for (const u of unmatched) {
        if (nextMap.has(u.tab)) continue;
        for (const entry of oldEntries) {
          if (claimed.has(entry)) continue;
          const score = scoreOverlap(u, entry);
          if (score > 0) {
            candidates.push({ idx: u.idx, tab: u.tab, leafIds: u.leafIds, entry, score });
          }
        }
      }
      candidates.sort((a, b) => b.score - a.score || a.idx - b.idx);
      for (const c of candidates) {
        if (nextMap.has(c.tab) || claimed.has(c.entry)) continue;
        claimed.add(c.entry);
        nextMap.set(c.tab, {
          paneIds: new Set(c.leafIds),
          state: { ...c.entry.state },
        });
      }
    }

    for (const u of unmatched) {
      if (!nextMap.has(u.tab)) {
        nextMap.set(u.tab, {
          paneIds: new Set(u.leafIds),
          state: defaultTabInspectorState(),
        });
      }
    }

    this.entries = nextMap;
  }

  clear(): void {
    this.entries.clear();
  }
}
