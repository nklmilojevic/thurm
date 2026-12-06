import { expect, test } from "bun:test";
import {
  CELL_WORDS,
  type Colors,
  DEFAULT_BG,
  type DrawMeta,
  NO_COLOR,
  PaneView,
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

test("PaneView.paint clears stale hoveredLink underline when dirty row overwrites the link", () => {
  const strokes: { fillText?: string; strokeCount: number } = { strokeCount: 0 };
  const fakeCtx = {
    fillStyle: "",
    strokeStyle: "",
    lineWidth: 1,
    font: "",
    globalAlpha: 1,
    fillRect: () => {},
    fillText: () => {},
    beginPath: () => {},
    setLineDash: () => {},
    moveTo: () => {},
    lineTo: () => {},
    stroke: () => {
      strokes.strokeCount++;
    },
    strokeRect: () => {},
  };
  const fakeCanvas = {
    width: 0,
    height: 0,
    style: { width: "", height: "", cursor: "" },
    getContext: () => fakeCtx,
  };
  const prevDoc = (globalThis as { document?: unknown }).document;
  (globalThis as { document?: unknown }).document = {
    createElement: () => fakeCanvas,
  };

  try {
    const view = new PaneView({ family: "monospace", size: 13, dpr: 1, cw: 8, ch: 16, baseline: 12 });
    const cols = 20;
    const rows = 1;
    const makeRow = (text: string) => {
      const buf = new Uint32Array(cols * CELL_WORDS);
      for (let c = 0; c < text.length && c < cols; c++) {
        buf[c * CELL_WORDS] = text.codePointAt(c)!;
        buf[c * CELL_WORDS + 1] = palette.foreground;
        buf[c * CELL_WORDS + 2] = palette.background;
        buf[c * CELL_WORDS + 3] = NO_COLOR;
        buf[c * CELL_WORDS + 4] = DEFAULT_BG;
      }
      return buf;
    };
    const meta = (dirty: number[]): DrawMeta => ({
      cols,
      rows,
      cursor: { col: 0, row: 0, shape: "Hidden", blinking: false, wide: false },
      display_offset: 0,
      history_size: 0,
      modes: 0,
      colors: palette,
      title: "",
      dirty,
      clusters: [],
      links: [],
    });

    view.paint(meta([0]), makeRow("https://thurm.sh"));
    const hit = view.linkAt(2, 0);
    expect(hit).not.toBeNull();
    expect(view.setHover(hit)).toBe(true);
    expect(fakeCanvas.style.cursor).toBe("pointer");
    expect(strokes.strokeCount).toBeGreaterThan(0);

    // Dirty row keeps the same link -> hover stays intact.
    strokes.strokeCount = 0;
    view.paint(meta([0]), makeRow("https://thurm.sh"));
    expect(fakeCanvas.style.cursor).toBe("pointer");
    expect(strokes.strokeCount).toBeGreaterThan(0);

    // Dirty row overwrites the link with plain text -> hover clears and final repaint has zero strokes.
    view.paint(meta([0]), makeRow("overwritten text"));
    expect(fakeCanvas.style.cursor).toBe("");
    // Calling setHover(null) again returns false (already cleared).
    expect(view.setHover(null)).toBe(false);
    strokes.strokeCount = 0;
    view.paint(meta([0]), makeRow("overwritten text"));
    expect(strokes.strokeCount).toBe(0);
  } finally {
    if (prevDoc === undefined) {
      delete (globalThis as { document?: unknown }).document;
    } else {
      (globalThis as { document?: unknown }).document = prevDoc;
    }
  }
});
