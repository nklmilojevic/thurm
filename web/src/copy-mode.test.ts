import { expect, test } from "bun:test";
import { type CopyModeSnapshot, formatCopyModePill } from "./copy-mode";

function snap(overrides: Partial<CopyModeSnapshot> = {}): CopyModeSnapshot {
  return {
    active: true,
    selection_kind: null,
    pending: "none",
    count: null,
    search_query: "",
    search_forward: true,
    match_count: 0,
    focused_match_index: null,
    cursor_row: 0,
    cursor_col: 0,
    total_rows: 10,
    viewport_top_row: 0,
    viewport_rows: 10,
    cols: 80,
    ...overrides,
  };
}

test("formats copy mode badge, visual modes, search status, and pending counts", () => {
  expect(formatCopyModePill(snap())).toBe("COPY");
  expect(formatCopyModePill(snap({ selection_kind: "char" }))).toBe("COPY · VISUAL");
  expect(formatCopyModePill(snap({ selection_kind: "line" }))).toBe("COPY · LINE");
  expect(formatCopyModePill(snap({ selection_kind: "block" }))).toBe("COPY · BLOCK");
  expect(formatCopyModePill(snap({ count: 12, pending: "g" }))).toBe("COPY · 12g");
  expect(
    formatCopyModePill(
      snap({
        pending: "search_forward",
        search_forward: true,
        search_query: "err",
        match_count: 4,
        focused_match_index: 1,
      }),
    ),
  ).toBe("COPY · /err (2/4)");
  expect(
    formatCopyModePill(
      snap({
        selection_kind: "char",
        pending: "none",
        search_forward: false,
        search_query: "missing",
        match_count: 0,
      }),
    ),
  ).toBe("COPY · VISUAL · ?missing (0/0)");
});
