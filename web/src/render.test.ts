import { expect, test } from "bun:test";
import {
  CELL_WORDS,
  type Colors,
  DEFAULT_BG,
  NO_COLOR,
  SEARCH_FG,
  SEARCH_FOCUS,
  SEARCH_FOCUS_BG,
  SEARCH_MATCH,
  SEARCH_MATCH_BG,
  SELECTED,
  osc8LinkAt,
  resolveCellColors,
} from "./render";

const palette: Colors = {
  foreground: 0xcdd6f4,
  background: 0x1e1e2e,
  cursor: 0xf5e0dc,
  cursor_text: 0x1e1e2e,
  selection_fg: 0x1e1e2e,
  selection_bg: 0x89b4fa,
};

test("resolveCellColors prioritizes SEARCH_FOCUS over SEARCH_MATCH and SELECTED", () => {
  expect(resolveCellColors(SEARCH_MATCH | DEFAULT_BG, 0xffffff, 0x000000, palette, false)).toEqual({
    fg: SEARCH_FG,
    bg: SEARCH_MATCH_BG,
    paintBg: true,
  });
  expect(resolveCellColors(SEARCH_FOCUS | SEARCH_MATCH | SELECTED, 0xffffff, 0x000000, palette, false)).toEqual({
    fg: SEARCH_FG,
    bg: SEARCH_FOCUS_BG,
    paintBg: true,
  });
  expect(resolveCellColors(SELECTED | DEFAULT_BG, 0xffffff, 0x000000, palette, false)).toEqual({
    fg: palette.selection_fg,
    bg: palette.selection_bg,
    paintBg: true,
  });
  expect(resolveCellColors(DEFAULT_BG, 0xaabbcc, 0x1e1e2e, palette, false)).toEqual({
    fg: 0xaabbcc,
    bg: 0x1e1e2e,
    paintBg: false,
  });
  expect(resolveCellColors(SEARCH_MATCH, 0xaabbcc, NO_COLOR, palette, true)).toEqual({
    fg: palette.cursor_text,
    bg: palette.cursor,
    paintBg: true,
  });
});

test("osc8LinkAt hit-tests contiguous link cells and enforces http/https only", () => {
  const cols = 6;
  const rows = 2;
  const buf = new Uint32Array(cols * rows * CELL_WORDS);
  // Row 0, cols 1..=3 linkId=1 ("https://thurm.sh"); col 4 linkId=2 ("javascript:alert(1)")
  for (const c of [1, 2, 3]) {
    buf[(0 * cols + c) * CELL_WORDS + 4] = (1 << 16) >>> 0;
  }
  buf[(0 * cols + 4) * CELL_WORDS + 4] = (2 << 16) >>> 0;
  // Row 1, col 0 linkId=3 ("file:///etc/passwd")
  buf[(1 * cols + 0) * CELL_WORDS + 4] = (3 << 16) >>> 0;

  const links = ["https://thurm.sh", "javascript:alert(1)", "file:///etc/passwd"];
  expect(osc8LinkAt(buf, links, cols, rows, 0, 0)).toBeNull();
  expect(osc8LinkAt(buf, links, cols, rows, 0, 2)).toEqual({
    url: "https://thurm.sh/",
    row: 0,
    startCol: 1,
    endCol: 4,
    linkId: 1,
  });
  // Blocked schemes must never hit-test as clickable links.
  expect(osc8LinkAt(buf, links, cols, rows, 0, 4)).toBeNull();
  expect(osc8LinkAt(buf, links, cols, rows, 1, 0)).toBeNull();
});
