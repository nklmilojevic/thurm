export type TodoStatus = "pending" | "active" | "done";

export type TodoItem = {
  id: number;
  text: string;
  status: TodoStatus;
};

export type TodoGroup = {
  title: string;
  progress?: number | null;
  items: TodoItem[];
};

export type TodoListKey = { pane: number } | { named: string };

export type TodoList = {
  list: TodoListKey;
  groups: TodoGroup[];
  next_id: number;
  rev: number;
  updated_at_ms: number;
};

export type TodoSummary = {
  done: number;
  active: number;
  total: number;
  progress: number;
  activeText: string | null;
};

export function todoStorageKey(key: TodoListKey): string {
  return "pane" in key ? `pane:${key.pane}` : `named:${key.named}`;
}

export function todoDisplayLabel(key: TodoListKey): string {
  return "pane" in key ? `Pane ${key.pane}` : key.named;
}

export function todoGroupProgress(group: TodoGroup): number {
  if (typeof group.progress === "number" && Number.isFinite(group.progress)) {
    return Math.min(1, Math.max(0, group.progress));
  }
  if (group.items.length === 0) return 0;
  let score = 0;
  for (const item of group.items) {
    if (item.status === "done") score += 1;
    else if (item.status === "active") score += 0.5;
  }
  return Math.min(1, Math.max(0, score / group.items.length));
}

export function todoSummary(list: TodoList | undefined): TodoSummary | null {
  if (!list || list.groups.length === 0) return null;
  let done = 0;
  let active = 0;
  let total = 0;
  let activeText: string | null = null;
  for (const g of list.groups) {
    for (const item of g.items) {
      total++;
      if (item.status === "done") done++;
      else if (item.status === "active") {
        active++;
        if (activeText === null) activeText = item.text;
      }
    }
  }
  const progress =
    total === 0
      ? list.groups.reduce((acc, g) => acc + todoGroupProgress(g), 0) / list.groups.length
      : (done + 0.5 * active) / total;
  return {
    done,
    active,
    total,
    progress: Math.min(1, Math.max(0, progress)),
    activeText,
  };
}

/** Smart-case space-separated fuzzy subsequence matcher. Returns matched indices or null. */
export function fuzzyMatchIndices(query: string, text: string): Set<number> | null {
  const terms = query.trim().split(/\s+/).filter(Boolean);
  if (terms.length === 0) return new Set();
  const chars = [...text];
  const lower = [...text.toLowerCase()];
  const matched = new Set<number>();
  for (const term of terms) {
    const caseSensitive = term !== term.toLowerCase();
    const needle = [...(caseSensitive ? term : term.toLowerCase())];
    const hay = caseSensitive ? chars : lower;
    let hi = 0;
    const pos: number[] = [];
    for (const ch of needle) {
      while (hi < hay.length && hay[hi] !== ch) hi++;
      if (hi >= hay.length) return null;
      pos.push(hi);
      hi++;
    }
    for (const p of pos) matched.add(p);
  }
  return matched;
}

export class TodoClientStore {
  private map = new Map<string, TodoList>();

  clear() {
    this.map.clear();
  }

  setAll(lists: TodoList[]) {
    this.map.clear();
    for (const l of lists) {
      if (l.groups.length > 0) this.map.set(todoStorageKey(l.list), l);
    }
  }

  applyChanged(list: TodoListKey, state: TodoList | null | undefined) {
    const k = todoStorageKey(list);
    if (state && state.groups.length > 0) {
      const existing = this.map.get(k);
      if (existing && existing.rev > state.rev) return;
      this.map.set(k, state);
    } else {
      this.map.delete(k);
    }
  }

  get(key: TodoListKey): TodoList | undefined {
    return this.map.get(todoStorageKey(key));
  }

  namedLists(): TodoList[] {
    const out: TodoList[] = [];
    for (const l of this.map.values()) {
      if ("named" in l.list && l.groups.length > 0) out.push(l);
    }
    out.sort((a, b) => todoDisplayLabel(a.list).localeCompare(todoDisplayLabel(b.list)));
    return out;
  }

  summaryForPanes(paneIds: number[]): TodoSummary | null {
    for (const id of paneIds) {
      const s = todoSummary(this.get({ pane: id }));
      if (s && s.total > 0) return s;
    }
    return null;
  }
}
