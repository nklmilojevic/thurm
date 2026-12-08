import { leaves, type Tab } from "./layout";
import type { TodoListKey } from "./todos";

export type InspectorTab = "tasks" | "diff" | "permissions" | "plugin";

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
    if (unmatched.length > 0 && oldEntries.length > 0) {
      type Candidate = { tabIdx: number; tab: Tab; leafIds: number[]; entry: StoredEntry; score: number };
      const candidates: Candidate[] = [];
      for (const u of unmatched) {
        for (const entry of oldEntries) {
          let overlap = 0;
          for (const id of u.leafIds) {
            if (entry.paneIds.has(id)) overlap++;
          }
          if (overlap === 0) continue;
          const focusBonus = entry.paneIds.has(u.tab.focused) ? 1 : 0;
          candidates.push({
            tabIdx: u.idx,
            tab: u.tab,
            leafIds: u.leafIds,
            entry,
            score: overlap * 2 + focusBonus,
          });
        }
      }
      candidates.sort((a, b) => b.score - a.score || a.tabIdx - b.tabIdx);
      for (const c of candidates) {
        if (nextMap.has(c.tab) || claimed.has(c.entry)) continue;
        claimed.add(c.entry);
        nextMap.set(c.tab, {
          paneIds: new Set(c.leafIds),
          state: { ...c.entry.state },
        });
      }
    }

    this.entries = nextMap;
  }

  clear(): void {
    this.entries.clear();
  }
}
