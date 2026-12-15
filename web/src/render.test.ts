import { expect, test } from "bun:test";
import {
  CELL_WORDS,
  type Colors,
  DEFAULT_BG,
  DIM,
  type DrawMeta,
  HIDDEN,
  NO_COLOR,
  PaneView,
  SEARCH_FG,
  SEARCH_FOCUS,
  SEARCH_FOCUS_BG,
  SEARCH_MATCH,
  SEARCH_MATCH_BG,
  SELECTED,
  UNDERLINE,
  WIDE,
  WIDE_SPACER,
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
  type DrawEvent =
    | { op: "fillText"; text: string; x: number; y: number }
    | { op: "drawImage"; args: number[] }
    | { op: "stroke" };
  const events: DrawEvent[] = [];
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
      const args = [sx, sy, sw, sh, dx, dy, dw, dh];
      drawImageCalls.push(args);
      events.push({ op: "drawImage", args });
    },
    fillRect: (x: number, y: number, w: number, h: number) => {
      fillRectCalls.push({ x, y, w, h, fill: _fillStyle });
    },
    fillText: (text: string, x: number, y: number) => {
      fillTextCalls.push({ text, x, y, font: _font, fill: _fillStyle });
      events.push({ op: "fillText", text, x, y });
    },
    beginPath: () => {},
    setLineDash: () => {},
    moveTo: () => {},
    lineTo: () => {},
    stroke: () => {
      events.push({ op: "stroke" });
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
    events.length = 0;
    view.paint(makeMeta([3], -1), makeRow("row four"));

    // Hover was cleared (repainting row 1 cleanly without underline) before blitting,
    // drawImage copied rows 1..3 -> 0..2, and dirty row 3 was repainted after blitting.
    expect(fakeCanvas.style.cursor).toBe("");
    expect(events).toEqual([
      { op: "fillText", text: "click link", x: 0, y: 28 },
      { op: "drawImage", args: [0, 16, 16 * 8, 3 * 16, 0, 0, 16 * 8, 3 * 16] },
      { op: "fillText", text: "row four", x: 0, y: 60 },
    ]);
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

test("PaneView handles positive shift > 0 blits, shifted clusters on setHover repaint, and |shift| >= rows bailout", () => {
  const drawImageCalls: number[][] = [];
  const fillTextCalls: Array<{ text: string; x: number; y: number }> = [];
  const fakeCtx = {
    font: "",
    fillStyle: "",
    strokeStyle: "",
    lineWidth: 1,
    globalAlpha: 1,
    measureText: (s: string) => ({ width: s.length * 8 }),
    drawImage: (_img: unknown, sx: number, sy: number, sw: number, sh: number, dx: number, dy: number, dw: number, dh: number) => {
      drawImageCalls.push([sx, sy, sw, sh, dx, dy, dw, dh]);
    },
    fillRect: () => {},
    fillText: (text: string, x: number, y: number) => {
      fillTextCalls.push({ text, x, y });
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
    const cols = 12;
    const rows = 4;
    const makeRow = (text: string, linkId = 0) => {
      const buf = new Uint32Array(cols * CELL_WORDS);
      for (let c = 0; c < cols; c++) {
        buf[c * CELL_WORDS] = c < text.length ? text.codePointAt(c)! : 32;
        buf[c * CELL_WORDS + 1] = palette.foreground;
        buf[c * CELL_WORDS + 2] = palette.background;
        buf[c * CELL_WORDS + 3] = NO_COLOR;
        buf[c * CELL_WORDS + 4] = (DEFAULT_BG | (linkId << 16)) >>> 0;
      }
      return buf;
    };
    const concatRows = (list: Uint32Array[]) => {
      const out = new Uint32Array(list.length * cols * CELL_WORDS);
      list.forEach((r, i) => out.set(r, i * cols * CELL_WORDS));
      return out;
    };
    const makeMeta = (
      dirty: number[],
      shift = 0,
      clusters: [number, number, string][] = [],
      links?: string[],
    ): DrawMeta => ({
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
      clusters,
      links,
    });

    // Row 0 has a combining cluster at col 0 ("e\u0301") and an OSC 8 link.
    view.paint(
      makeMeta([0, 1, 2, 3], 0, [[0, 0, "e\u0301"]], ["https://thurm.sh"]),
      concatRows([makeRow("e link", 1), makeRow("row one"), makeRow("row two"), makeRow("row three")]),
    );

    // Positive shift = +2 copies rows 0..2 down to rows 2..4; rows 0 and 1 are exposed.
    drawImageCalls.length = 0;
    fillTextCalls.length = 0;
    view.paint(makeMeta([0, 1], 2), concatRows([makeRow("top zero"), makeRow("top one")]));
    expect(drawImageCalls).toEqual([[0, 0, cols * 8, 2 * 16, 0, 2 * 16, cols * 8, 2 * 16]]);
    expect(view.text).toEqual(["top zero", "top one", "e\u0301 link", "row one"]);
    const shiftedHit = view.linkAt(0, 2);
    expect(shiftedHit?.url).toBe("https://thurm.sh/");

    // Hovering the shifted link repaints row 2 from rowBuffer + shifted clustersByRow.
    fillTextCalls.length = 0;
    expect(view.setHover(shiftedHit)).toBe(true);
    expect(fillTextCalls.some((t) => t.text === "e\u0301" && t.x === 0 && t.y === 2 * 16 + 12)).toBe(true);
    view.setHover(null);

    // |shift| >= rows (including > rows) must bail out of blitting without clearing un-dirtied rows.
    drawImageCalls.length = 0;
    view.paint(makeMeta([0], rows), makeRow("bail pos"));
    view.paint(makeMeta([3], -rows), makeRow("bail neg"));
    expect(drawImageCalls).toEqual([]);
    expect(view.text).toEqual(["bail pos", "top one", "e\u0301 link", "bail neg"]);
    expect(view.linkAt(0, 2)?.url).toBe("https://thurm.sh/");
    view.paint(makeMeta([0], rows + 1), makeRow("bail >pos"));
    view.paint(makeMeta([3], -(rows + 1)), makeRow("bail >neg"));
    expect(drawImageCalls).toEqual([]);
    expect(view.text).toEqual(["bail >pos", "top one", "e\u0301 link", "bail >neg"]);
    expect(view.linkAt(0, 2)?.url).toBe("https://thurm.sh/");
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
  }
});

test("PaneView.paintRow handles HIDDEN, WIDE/WIDE_SPACER, >64-char ASCII split, DIM+underline alpha reset, segmented backgrounds, and canBatchSpace=false", () => {
  const fillRectCalls: Array<{ x: number; y: number; w: number; h: number; fill: string }> = [];
  const fillTextCalls: Array<{ text: string; x: number; y: number; alpha: number }> = [];
  const strokeAlphas: number[] = [];
  let spaceWidthDelta = 0;

  const fakeCtx = {
    font: "",
    fillStyle: "",
    strokeStyle: "",
    lineWidth: 1,
    globalAlpha: 1,
    measureText: (s: string) => ({
      width: s.length * (s.trim() === "" ? 8 + spaceWidthDelta : 8),
    }),
    fillRect: (x: number, y: number, w: number, h: number) => {
      fillRectCalls.push({ x, y, w, h, fill: fakeCtx.fillStyle });
    },
    fillText: (text: string, x: number, y: number) => {
      fillTextCalls.push({ text, x, y, alpha: fakeCtx.globalAlpha });
    },
    beginPath: () => {},
    setLineDash: () => {},
    moveTo: () => {},
    lineTo: () => {},
    stroke: () => {
      strokeAlphas.push(fakeCtx.globalAlpha);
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
  (globalThis as { document?: unknown }).document = { createElement: () => fakeCanvas };

  try {
    const view = new PaneView({ family: "monospace", size: 13, dpr: 1, cw: 8, ch: 16, baseline: 12 });
    const cols = 70;
    const rows = 5;
    const makeEmptyRow = () => {
      const buf = new Uint32Array(cols * CELL_WORDS);
      for (let c = 0; c < cols; c++) {
        buf[c * CELL_WORDS] = 32;
        buf[c * CELL_WORDS + 1] = palette.foreground;
        buf[c * CELL_WORDS + 2] = palette.background;
        buf[c * CELL_WORDS + 3] = NO_COLOR;
        buf[c * CELL_WORDS + 4] = DEFAULT_BG;
      }
      return buf;
    };
    const setCell = (
      buf: Uint32Array,
      col: number,
      ch: string,
      flags: number,
      bg = palette.background,
      fg = palette.foreground,
    ) => {
      const o = col * CELL_WORDS;
      buf[o] = ch.codePointAt(0)!;
      buf[o + 1] = fg;
      buf[o + 2] = bg;
      buf[o + 3] = NO_COLOR;
      buf[o + 4] = flags;
    };

    // Row 0: HIDDEN + UNDERLINE ("secret") must emit neither glyphs nor underline strokes and blank view.text.
    const row0 = makeEmptyRow();
    for (let c = 0; c < 6; c++) setCell(row0, c, "secret"[c], DEFAULT_BG | HIDDEN | UNDERLINE);

    // Row 1: WIDE ("漢") + WIDE_SPACER + ASCII ("!") with non-default bg on the wide cell.
    const row1 = makeEmptyRow();
    setCell(row1, 0, "漢", WIDE, 0x334455);
    setCell(row1, 1, " ", WIDE_SPACER | DEFAULT_BG);
    setCell(row1, 2, "!", DEFAULT_BG);

    // Row 2: 70-char contiguous printable ASCII run -> splits at 64 chars.
    const row2 = makeEmptyRow();
    for (let c = 0; c < 70; c++) setCell(row2, c, "a", DEFAULT_BG);

    // Row 3: DIM + UNDERLINE -> fillText at alpha=0.6, decorate stroke at alpha=1.
    const row3 = makeEmptyRow();
    setCell(row3, 0, "x", DEFAULT_BG | DIM | UNDERLINE);

    // Row 4: Segmented backgrounds: cols 0..2 color A, col 3 default bg, cols 4..5 color A, cols 6..7 color B.
    const row4 = makeEmptyRow();
    for (const c of [0, 1, 2]) setCell(row4, c, " ", 0, 0x112233);
    for (const c of [4, 5]) setCell(row4, c, " ", 0, 0x112233);
    for (const c of [6, 7]) setCell(row4, c, " ", 0, 0x445566);

    const allRows = new Uint32Array(rows * cols * CELL_WORDS);
    [row0, row1, row2, row3, row4].forEach((r, i) => allRows.set(r, i * cols * CELL_WORDS));

    const makeMeta = (dirty: number[]): DrawMeta => ({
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

    view.paint(makeMeta([0, 1, 2, 3, 4]), allRows);

    // Row 0 (HIDDEN): no fillText on y=12, blank view.text, and only row 3 emitted a stroke.
    expect(fillTextCalls.filter((t) => t.y === 12)).toEqual([]);
    expect(view.text[0]).toBe("");

    // Row 1 (WIDE + WIDE_SPACER): single wide glyph at x=0, ASCII "!" at x=16, 2-cell bg rect, no spacer char in text.
    expect(fillTextCalls.filter((t) => t.y === 16 + 12).map((t) => [t.text, t.x])).toEqual([
      ["漢", 0],
      ["!", 16],
    ]);
    expect(view.text[1]).toBe("漢!");
    expect(fillRectCalls.filter((r) => r.y === 16)).toEqual([
      { x: 0, y: 16, w: cols * 8, h: 16, fill: "#1e1e2e" },
      { x: 0, y: 16, w: 16, h: 16, fill: "#334455" },
    ]);

    // Row 2 (>64-char ASCII run): split into 64 + 6.
    expect(fillTextCalls.filter((t) => t.y === 2 * 16 + 12).map((t) => [t.text.length, t.x])).toEqual([
      [64, 0],
      [6, 64 * 8],
    ]);

    // Row 3 (DIM + UNDERLINE): text painted at alpha 0.6, stroke runs after resetting alpha to 1.
    expect(fillTextCalls.filter((t) => t.y === 3 * 16 + 12)).toEqual([
      { text: "x", x: 0, y: 3 * 16 + 12, alpha: 0.6 },
    ]);
    expect(strokeAlphas).toEqual([1]);

    // Row 4 (segmented backgrounds): row clear + 3 separate non-default rects.
    expect(fillRectCalls.filter((r) => r.y === 4 * 16)).toEqual([
      { x: 0, y: 64, w: cols * 8, h: 16, fill: "#1e1e2e" },
      { x: 0, y: 64, w: 3 * 8, h: 16, fill: "#112233" },
      { x: 4 * 8, y: 64, w: 2 * 8, h: 16, fill: "#112233" },
      { x: 6 * 8, y: 64, w: 2 * 8, h: 16, fill: "#445566" },
    ]);

    // canBatchSpace === false: exact ASCII width, mismatched space width -> splits across spaces while batching words.
    spaceWidthDelta = -0.5;
    view.metrics = { family: "narrow-space-mono", size: 13, dpr: 1, cw: 8, ch: 16, baseline: 12 };
    const rowSpace = makeEmptyRow();
    "ab cd".split("").forEach((ch, idx) => setCell(rowSpace, idx, ch, DEFAULT_BG));
    fillTextCalls.length = 0;
    view.paint(makeMeta([0]), rowSpace);
    expect(fillTextCalls.map((t) => [t.text, t.x])).toEqual([
      ["ab", 0],
      ["cd", 3 * 8],
    ]);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
  }
});
