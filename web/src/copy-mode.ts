// Pure-Rust Vim Copy Mode snapshot types and status pill formatting.

export type CopySelectionKind = "char" | "line" | "block";
export type CopyPendingKey = "none" | "g" | "f" | "F" | "t" | "T" | "search_forward" | "search_backward";

export type CopyModeSnapshot = {
  active: boolean;
  selection_kind: CopySelectionKind | null;
  pending: CopyPendingKey;
  count: number | null;
  search_query: string;
  search_forward: boolean;
  match_count: number;
  focused_match_index: number | null;
  cursor_row: number;
  cursor_col: number;
  total_rows: number;
  viewport_top_row: number;
  viewport_rows: number;
  cols: number;
};

export type CopyModeKeyResult = {
  outcome: "ignored" | "handled" | "exit" | "yank";
  yanked?: string;
  snapshot?: CopyModeSnapshot;
};

export function formatCopyModeBadge(state: CopyModeSnapshot): string {
  switch (state.selection_kind) {
    case "char":
      return "COPY · VISUAL";
    case "line":
      return "COPY · LINE";
    case "block":
      return "COPY · BLOCK";
    default:
      return "COPY";
  }
}

export function formatCopyModePending(state: CopyModeSnapshot): string | null {
  const count = state.count !== null ? String(state.count) : "";
  const key =
    state.pending === "g" ||
    state.pending === "f" ||
    state.pending === "F" ||
    state.pending === "t" ||
    state.pending === "T"
      ? state.pending
      : "";
  const combined = count + key;
  return combined || null;
}

export function formatCopyModeSearch(state: CopyModeSnapshot): string | null {
  const editing = state.pending === "search_forward" || state.pending === "search_backward";
  if (!editing && !state.search_query) return null;
  const prefix = state.search_forward ? "/" : "?";
  if (state.match_count > 0) {
    const current = state.focused_match_index !== null ? String(state.focused_match_index + 1) : "-";
    return `${prefix}${state.search_query} (${current}/${state.match_count})`;
  }
  if (state.search_query) {
    return `${prefix}${state.search_query} (0/0)`;
  }
  return prefix;
}

export function formatCopyModePill(state: CopyModeSnapshot): string {
  const parts: string[] = [formatCopyModeBadge(state)];
  const search = formatCopyModeSearch(state);
  if (search) parts.push(search);
  const pending = formatCopyModePending(state);
  if (pending) parts.push(pending);
  return parts.join(" · ");
}
