// Canvas2D drawing of a pane from the rows the session hands out (thurm_web::grid): only the
// rows that changed are repainted. Colors arrive resolved (0x00RRGGBB).
import { type LinkHit, findPlainUrlAt, validateHttpUrl } from "./links";

export const CELL_WORDS = 5;
export const NO_COLOR = 0xff000000;

// thurm_proto::cell_flags
export const BOLD = 1 << 0;
export const ITALIC = 1 << 1;
export const UNDERLINE = 1 << 2;
export const DOUBLE_UNDERLINE = 1 << 3;
export const UNDERCURL = 1 << 4;
export const DOTTED_UNDERLINE = 1 << 5;
export const DASHED_UNDERLINE = 1 << 6;
export const STRIKEOUT = 1 << 7;
export const WIDE = 1 << 8;
export const WIDE_SPACER = 1 << 9;
export const HIDDEN = 1 << 10;
export const SELECTED = 1 << 11;
export const SEARCH_MATCH = 1 << 12;
export const DEFAULT_BG = 1 << 13;
export const DIM = 1 << 14;
export const SEARCH_FOCUS = 1 << 15;

// Matches macOS Renderer.swift search highlight colors.
export const SEARCH_MATCH_BG = 0xd7ba5a;
export const SEARCH_FOCUS_BG = 0xf0883e;
export const SEARCH_FG = 0x1b1b1b;

export type Colors = {
  foreground: number;
  background: number;
  cursor: number;
  cursor_text: number;
  selection_fg: number;
  selection_bg: number;
};

export type DrawMeta = {
  cols: number;
  rows: number;
  cursor: { col: number; row: number; shape: string; blinking: boolean; wide: boolean };
  display_offset: number;
  history_size: number;
  modes: number;
  colors: Colors;
  title: string;
  dirty: number[];
  clusters: [number, number, string][];
  links: string[];
};

/** Cell geometry in device pixels, from the font. */
export type Metrics = {
  family: string;
  size: number;
  dpr: number;
  cw: number;
  ch: number;
  baseline: number;
};

export async function measure(family: string, size: number): Promise<Metrics> {
  const dpr = window.devicePixelRatio || 1;
  const px = size * dpr;
  try {
    await document.fonts.load(`${px}px ${family}`);
  } catch {
    // An installed or missing family: measure what the browser falls back to.
  }
  const ctx = document.createElement("canvas").getContext("2d")!;
  ctx.font = `${px}px ${family}`;
  const m = ctx.measureText("M");
  const ascent = m.fontBoundingBoxAscent || px * 0.8;
  const descent = m.fontBoundingBoxDescent || px * 0.2;
  return {
    family,
    size,
    dpr,
    cw: Math.max(1, Math.round(m.width)),
    ch: Math.max(1, Math.ceil(ascent + descent)),
    baseline: Math.round(ascent),
  };
}

export const cssColor = (rgb: number) => `#${(rgb & 0xffffff).toString(16).padStart(6, "0")}`;

export function resolveCellColors(
  flags: number,
  rawFg: number,
  rawBg: number,
  colors: Colors,
  cursorBlock: boolean,
): { fg: number; bg: number; paintBg: boolean } {
  let fg = rawFg;
  let bg = rawBg;
  const isSearchFocus = (flags & SEARCH_FOCUS) !== 0;
  const isSearchMatch = (flags & SEARCH_MATCH) !== 0;
  const isSelected = (flags & SELECTED) !== 0;
  if (isSearchFocus) {
    bg = SEARCH_FOCUS_BG;
    fg = SEARCH_FG;
  } else if (isSearchMatch) {
    bg = SEARCH_MATCH_BG;
    fg = SEARCH_FG;
  } else if (isSelected) {
    bg = colors.selection_bg;
    if (colors.selection_fg !== NO_COLOR) fg = colors.selection_fg;
  }
  if (cursorBlock) {
    bg = colors.cursor;
    fg = colors.cursor_text;
  }
  const paintBg = cursorBlock || isSearchFocus || isSearchMatch || isSelected || !(flags & DEFAULT_BG);
  return { fg, bg, paintBg };
}

export function osc8LinkAt(
  rowBuffer: Uint32Array,
  links: readonly string[],
  cols: number,
  rows: number,
  row: number,
  col: number,
): LinkHit | null {
  if (row < 0 || row >= rows || col < 0 || col >= cols || cols === 0) return null;
  const rowBase = row * cols;
  if (rowBuffer.length < (rowBase + cols) * CELL_WORDS) return null;
  const cellWord4 = rowBuffer[(rowBase + col) * CELL_WORDS + 4];
  const linkId = (cellWord4 >>> 16) & 0xffff;
  if (linkId === 0) return null;
  const rawUrl = links[linkId - 1];
  if (!rawUrl) return null;
  const safeUrl = validateHttpUrl(rawUrl);
  if (!safeUrl) return null;
  let startCol = col;
  while (startCol > 0 && ((rowBuffer[(rowBase + startCol - 1) * CELL_WORDS + 4] >>> 16) & 0xffff) === linkId) {
    startCol--;
  }
  let endCol = col + 1;
  while (endCol < cols && ((rowBuffer[(rowBase + endCol) * CELL_WORDS + 4] >>> 16) & 0xffff) === linkId) {
    endCol++;
  }
  return { url: safeUrl, row, startCol, endCol, linkId };
}

export class PaneView {
  readonly canvas = document.createElement("canvas");
  private ctx = this.canvas.getContext("2d", { alpha: false })!;
  cols = 0;
  rows = 0;
  /** The text of each row, for selection-free reading (tests, accessibility). */
  text: string[] = [];
  meta: DrawMeta | null = null;
  focused = false;
  private rowBuffer = new Uint32Array(0);
  private clustersByRow = new Map<number, Map<number, string>>();
  private colOffsets: number[][] = [];
  private widthOffsets: number[][] = [];
  private hoveredLink: LinkHit | null = null;

  constructor(public metrics: Metrics) {}

  /** Sizes the canvas for cols×rows; true when it changed (and everything must be redrawn). */
  size(cols: number, rows: number): boolean {
    const { cw, ch, dpr } = this.metrics;
    const w = cols * cw;
    const h = rows * ch;
    if (this.canvas.width === w && this.canvas.height === h) return false;
    this.canvas.width = w;
    this.canvas.height = h;
    this.canvas.style.width = `${w / dpr}px`;
    this.canvas.style.height = `${h / dpr}px`;
    return true;
  }

  paint(meta: DrawMeta, cells: Uint32Array) {
    if (meta.cols !== this.cols || meta.rows !== this.rows) {
      this.cols = meta.cols;
      this.rows = meta.rows;
      this.text = Array.from({ length: meta.rows }, () => "");
      this.rowBuffer = new Uint32Array(meta.cols * meta.rows * CELL_WORDS);
      this.clustersByRow.clear();
      this.colOffsets = Array.from({ length: meta.rows }, () => []);
      this.widthOffsets = Array.from({ length: meta.rows }, () => []);
      this.setHover(null);
    }
    this.size(meta.cols, meta.rows);
    this.meta = meta;
    const clusters = new Map<number, string>();
    const clustersByRowNew = new Map<number, Map<number, string>>();
    for (const [row, col, text] of meta.clusters) {
      clusters.set(row * 65536 + col, text);
      let rowMap = clustersByRowNew.get(row);
      if (!rowMap) {
        rowMap = new Map<number, string>();
        clustersByRowNew.set(row, rowMap);
      }
      rowMap.set(col, text);
    }
    let hoveredRowDirty = false;
    meta.dirty.forEach((row, i) => {
      const slice = cells.subarray(i * meta.cols * CELL_WORDS, (i + 1) * meta.cols * CELL_WORDS);
      if (row >= 0 && row < this.rows) {
        this.rowBuffer.set(slice, row * this.cols * CELL_WORDS);
        this.clustersByRow.set(row, clustersByRowNew.get(row) ?? new Map());
        if (this.hoveredLink?.row === row) hoveredRowDirty = true;
      }
      this.paintRow(meta, row, slice, clusters);
    });
    if (hoveredRowDirty && this.hoveredLink) {
      const prev = this.hoveredLink;
      const current = this.linkAt(prev.startCol, prev.row);
      if (
        !current ||
        current.url !== prev.url ||
        current.startCol !== prev.startCol ||
        current.endCol !== prev.endCol ||
        current.linkId !== prev.linkId
      ) {
        this.setHover(null);
      }
    }
  }

  private paintRow(meta: DrawMeta, row: number, cells: Uint32Array, clusters: Map<number, string>) {
    const { ctx } = this;
    const { cw, ch, baseline, family, size, dpr } = this.metrics;
    const colors = meta.colors;
    const y = row * ch;
    ctx.fillStyle = cssColor(colors.background);
    ctx.fillRect(0, y, this.cols * cw, ch);

    const cursor = meta.cursor;
    const cursorHere = cursor.row === row && cursor.shape !== "Hidden";
    let line = "";
    const rowCols: number[] = [];
    const rowWidths: number[] = [];
    const hover = this.hoveredLink?.row === row ? this.hoveredLink : null;

    for (let col = 0; col < this.cols; col++) {
      const o = col * CELL_WORDS;
      const flags = cells[o + 4] & 0xffff;
      const block = cursorHere && cursor.col === col && cursor.shape === "Block" && this.focused;
      const { fg, bg, paintBg } = resolveCellColors(flags, cells[o + 1], cells[o + 2], colors, block);
      const width = flags & WIDE ? 2 : 1;
      if (paintBg) {
        ctx.fillStyle = cssColor(bg);
        ctx.fillRect(col * cw, y, cw * width, ch);
      }
      if (flags & WIDE_SPACER) continue;
      const code = cells[o];
      const glyph = clusters.get(row * 65536 + col) ?? (code > 32 ? String.fromCodePoint(code) : " ");
      const visibleGlyph = flags & HIDDEN ? " " : glyph;
      for (let k = 0; k < visibleGlyph.length; k++) {
        rowCols.push(col);
        rowWidths.push(width);
      }
      line += visibleGlyph;
      const hoveredHere = hover !== null && col >= hover.startCol && col < hover.endCol;
      if (visibleGlyph !== " ") {
        ctx.font = `${flags & ITALIC ? "italic " : ""}${flags & BOLD ? "bold " : ""}${size * dpr}px ${family}`;
        ctx.fillStyle = cssColor(fg);
        ctx.globalAlpha = flags & DIM ? 0.6 : 1;
        ctx.fillText(visibleGlyph, col * cw, y + baseline);
        ctx.globalAlpha = 1;
      }
      const decorations =
        flags & (UNDERLINE | DOUBLE_UNDERLINE | UNDERCURL | DOTTED_UNDERLINE | DASHED_UNDERLINE | STRIKEOUT);
      if (decorations && !(flags & HIDDEN)) {
        this.decorate(flags, cells[o + 3] === NO_COLOR ? fg : cells[o + 3], fg, col * cw, y, cw * width);
      } else if (hoveredHere) {
        this.decorate(UNDERLINE, fg, fg, col * cw, y, cw * width);
      }
    }
    this.text[row] = line.trimEnd();
    this.colOffsets[row] = rowCols;
    this.widthOffsets[row] = rowWidths;

    if (cursorHere && !(cursor.shape === "Block" && this.focused)) {
      const x = cursor.col * cw;
      const w = cursor.wide ? cw * 2 : cw;
      const t = Math.max(1, Math.round(dpr * (cursor.shape === "Beam" ? 2 : 1.5)));
      ctx.fillStyle = cssColor(colors.cursor);
      ctx.strokeStyle = cssColor(colors.cursor);
      ctx.lineWidth = t;
      if (cursor.shape === "Beam") ctx.fillRect(x, y, t, ch);
      else if (cursor.shape === "Underline") ctx.fillRect(x, y + ch - t, w, t);
      else ctx.strokeRect(x + t / 2, y + t / 2, w - t, ch - t);
    }
  }

  private decorate(flags: number, ul: number, fg: number, x: number, y: number, w: number) {
    const { ctx } = this;
    const { ch, dpr } = this.metrics;
    const t = Math.max(1, Math.round(dpr));
    const under = y + ch - t * 2;
    ctx.strokeStyle = cssColor(ul);
    ctx.lineWidth = t;
    ctx.beginPath();
    if (flags & UNDERCURL) {
      const amp = t * 1.5;
      ctx.moveTo(x, under);
      for (let i = 0; i <= 4; i++) ctx.lineTo(x + (w * i) / 4, under + (i % 2 ? amp : -amp) / 2);
    } else if (flags & (UNDERLINE | DOUBLE_UNDERLINE | DOTTED_UNDERLINE | DASHED_UNDERLINE)) {
      ctx.setLineDash(flags & DOTTED_UNDERLINE ? [t, t] : flags & DASHED_UNDERLINE ? [t * 3, t * 2] : []);
      ctx.moveTo(x, under + t / 2);
      ctx.lineTo(x + w, under + t / 2);
      if (flags & DOUBLE_UNDERLINE) {
        ctx.moveTo(x, under - t * 1.5);
        ctx.lineTo(x + w, under - t * 1.5);
      }
    }
    ctx.stroke();
    ctx.setLineDash([]);
    if (flags & STRIKEOUT) {
      ctx.strokeStyle = cssColor(fg);
      ctx.beginPath();
      ctx.moveTo(x, y + ch / 2);
      ctx.lineTo(x + w, y + ch / 2);
      ctx.stroke();
    }
  }

  /** Hit-tests OSC 8 (`DrawMeta.links`) and plain-text `http:`/`https:` URLs at `(col, row)`. */
  linkAt(col: number, row: number): LinkHit | null {
    if (!this.meta || row < 0 || row >= this.rows || col < 0 || col >= this.cols) return null;
    const osc8 = osc8LinkAt(this.rowBuffer, this.meta.links, this.cols, this.rows, row, col);
    if (osc8) return osc8;
    const plain = findPlainUrlAt(this.text[row] ?? "", col, this.colOffsets[row], this.widthOffsets[row]);
    return plain ? { ...plain, row, linkId: 0 } : null;
  }

  /** Updates the Cmd/Ctrl-hovered link underline and pointer cursor affordance. */
  setHover(hit: LinkHit | null): boolean {
    const prev = this.hoveredLink;
    if (
      prev?.url === hit?.url &&
      prev?.row === hit?.row &&
      prev?.startCol === hit?.startCol &&
      prev?.endCol === hit?.endCol &&
      prev?.linkId === hit?.linkId
    ) {
      return false;
    }
    this.hoveredLink = hit;
    this.canvas.style.cursor = hit ? "pointer" : "";
    if (!this.meta) return true;
    const rows = new Set<number>();
    if (prev) rows.add(prev.row);
    if (hit) rows.add(hit.row);
    for (const r of rows) {
      if (r < 0 || r >= this.rows) continue;
      const slice = this.rowBuffer.subarray(r * this.cols * CELL_WORDS, (r + 1) * this.cols * CELL_WORDS);
      const rowClusters = this.clustersByRow.get(r);
      const clusters = new Map<number, string>();
      if (rowClusters) {
        for (const [c, txt] of rowClusters) clusters.set(r * 65536 + c, txt);
      }
      this.paintRow(this.meta, r, slice, clusters);
    }
    return true;
  }

  /** The cell under a point in CSS pixels relative to the canvas. */
  cellAt(x: number, y: number): { col: number; row: number; rightHalf: boolean } {
    const { cw, ch, dpr } = this.metrics;
    const px = x * dpr;
    const col = Math.min(Math.max(Math.floor(px / cw), 0), Math.max(this.cols - 1, 0));
    const row = Math.min(Math.max(Math.floor((y * dpr) / ch), 0), Math.max(this.rows - 1, 0));
    return { col, row, rightHalf: px - col * cw > cw / 2 };
  }

  /** Where the cursor is, in CSS pixels relative to the canvas (for the IME). */
  cursorRect(): { x: number; y: number; h: number } {
    const { cw, ch, dpr } = this.metrics;
    const c = this.meta?.cursor ?? { col: 0, row: 0 };
    return { x: (c.col * cw) / dpr, y: (c.row * ch) / dpr, h: ch / dpr };
  }
}
