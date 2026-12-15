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

test("PaneView blits shifted rows, shifts rowBuffer/links, and batches background and ASCII runs", () => {
  const drawImageCalls: number[][] = [];
  const fillRectCalls: Array<{ x: number; y: number; w: number; h: number; fill: string }> = [];
  const fillTextCalls: Array<{ text: string; x: number; y: number; font: string; fill: string }> = [];
  let fontAssigns = 0;
  let fillStyleAssigns = 0;
  let _font = "";
  let _fillStyle = "";
  let measureCharWidth = 8;

  const fakeCtx = {
    get font() {
      return _font;
    },
    set font(v: string) {
      fontAssigns++;
      _font = v;
    },
    get fillStyle() {
      return _fillStyle;
    },
    set fillStyle(v: string) {
      fillStyleAssigns++;
      _fillStyle = v;
    },
    strokeStyle: "",
    lineWidth: 1,
    globalAlpha: 1,
    measureText: (s: string) => ({ width: s.length * measureCharWidth }),
    drawImage: (_img: unknown, sx: number, sy: number, sw: number, sh: number, dx: number, dy: number, dw: number, dh: number) => {
      drawImageCalls.push([sx, sy, sw, sh, dx, dy, dw, dh]);
    },
    fillRect: (x: number, y: number, w: number, h: number) => {
      fillRectCalls.push({ x, y, w, h, fill: _fillStyle });
    },
    fillText: (text: string, x: number, y: number) => {
      fillTextCalls.push({ text, x, y, font: _font, fill: _fillStyle });
    },
    beginPath: () => {},
    setLineDash: () => {},
    moveTo: () => {},
    lineTo: () => {},
    stroke: () => {},
    strokeRect: () => {},
  };
  const fakeCanvas = {
    width: 0,
    height: 0,
    style: { width: "", height: "", cursor: "" },
    getContext: () => fakeCtx,
  };
  const prevDoc = (globalThis as { document?: unknown }).document;
  (globalThis as { document?: unknown }).document = { createElement: () => fakeCanvas };

  try {
    const view = new PaneView({ family: "monospace", size: 13, dpr: 1, cw: 8, ch: 16, baseline: 12 });
    const cols = 16;
    const rows = 4;
    const makeRow = (text: string, bg = palette.background, flags = DEFAULT_BG, linkId = 0) => {
      const buf = new Uint32Array(cols * CELL_WORDS);
      for (let c = 0; c < cols; c++) {
        const ch = c < text.length ? text.codePointAt(c)! : 32;
        buf[c * CELL_WORDS] = ch;
        buf[c * CELL_WORDS + 1] = palette.foreground;
        buf[c * CELL_WORDS + 2] = bg;
        buf[c * CELL_WORDS + 3] = NO_COLOR;
        buf[c * CELL_WORDS + 4] = (flags | (linkId << 16)) >>> 0;
      }
      return buf;
    };
    const concatRows = (list: Uint32Array[]) => {
      const out = new Uint32Array(list.length * cols * CELL_WORDS);
      list.forEach((r, i) => out.set(r, i * cols * CELL_WORDS));
      return out;
    };
    const makeMeta = (dirty: number[], shift = 0, links?: string[]): DrawMeta => ({
      cols,
      rows,
      cursor: { col: 0, row: 0, shape: "Hidden", blinking: false, wide: false },
      display_offset: 0,
      history_size: 0,
      modes: 0,
      colors: palette,
      title: "",
      shift,
      dirty,
      clusters: [],
      links,
    });

    // Initial full paint with an OSC 8 link on row 1 and contiguous non-default bg on row 0.
    view.paint(
      makeMeta([0, 1, 2, 3], 0, ["https://thurm.sh"]),
      concatRows([
        makeRow("hello world", 0x223344, 0),
        makeRow("click link", palette.background, DEFAULT_BG, 1),
        makeRow("row two"),
        makeRow("row three"),
      ]),
    );

    // Row 0 had 16 cells of 0x223344 bg: should be batched into 1 row clear + 1 bg run fillRect!
    const row0Rects = fillRectCalls.filter((r) => r.y === 0);
    expect(row0Rects).toHaveLength(2);
    expect(row0Rects[1]).toEqual({ x: 0, y: 0, w: 16 * 8, h: 16, fill: "#223344" });

    // Exact monospace advance (8 === cw) batches "hello world" into a single fillText call!
    const row0Texts = fillTextCalls.filter((t) => t.y === 12);
    expect(row0Texts.map((t) => [t.text, t.x])).toEqual([["hello world", 0]]);

    // Hover link on row 1, then scroll up by 1 (shift = -1) with links omitted (unchanged).
    const hit1 = view.linkAt(2, 1);
    expect(hit1?.url).toBe("https://thurm.sh/");
    expect(view.setHover(hit1)).toBe(true);

    drawImageCalls.length = 0;
    fillTextCalls.length = 0;
    view.paint(makeMeta([3], -1), makeRow("row four"));

    // Hover was cleared (repainting row 1 cleanly without underline) before blitting,
    // drawImage copied rows 1..3 -> 0..2, and dirty row 3 was repainted after blitting.
    expect(fakeCanvas.style.cursor).toBe("");
    expect(drawImageCalls).toEqual([[0, 16, 16 * 8, 3 * 16, 0, 0, 16 * 8, 3 * 16]]);
    expect(fillTextCalls.map((t) => t.text)).toEqual(["click link", "row four"]);
    // Shifted text & cached OSC 8 link moved from row 1 -> row 0 cleanly even with meta.links omitted!
    expect(view.text).toEqual(["click link", "row two", "row three", "row four"]);
    expect(view.linkAt(2, 0)?.url).toBe("https://thurm.sh/");

    // With no hover active, a subsequent shift = -1 repaints ONLY the single newly exposed row.
    drawImageCalls.length = 0;
    fillTextCalls.length = 0;
    view.paint(makeMeta([3], -1), makeRow("row five"));
    expect(drawImageCalls).toEqual([[0, 16, 16 * 8, 3 * 16, 0, 0, 16 * 8, 3 * 16]]);
    expect(fillTextCalls.map((t) => t.text)).toEqual(["row five"]);
    expect(view.text).toEqual(["row two", "row three", "row four", "row five"]);

    // Non-exact font advance falls back to per-cell fillText while still caching ctx.font & ctx.fillStyle.
    measureCharWidth = 7.7;
    view.metrics = { family: "fractional-mono", size: 13, dpr: 1, cw: 8, ch: 16, baseline: 12 };
    fillTextCalls.length = 0;
    fontAssigns = 0;
    fillStyleAssigns = 0;
    view.paint(makeMeta([0]), makeRow("abcd"));
    expect(fillTextCalls.map((t) => [t.text, t.x])).toEqual([
      ["a", 0],
      ["b", 8],
      ["c", 16],
      ["d", 24],
    ]);
    // 4 probe assigns during ensureFontCache + 1 text font assign (not 4 per-cell assigns).
    expect(fontAssigns).toBe(5);
    // 1 row bg fillStyle + 1 fg fillStyle (not 4 per-cell assigns).
    expect(fillStyleAssigns).toBe(2);
  } finally {
    if (prevDoc === undefined) {
      delete (globalThis as { document?: unknown }).document;
    } else {
      (globalThis as { document?: unknown }).document = prevDoc;
    }
  }
});
