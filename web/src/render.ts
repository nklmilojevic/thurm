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
  shift?: number;
  dirty: number[];
  clusters: [number, number, string][];
  links?: string[];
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
  private links: string[] = [];
  private rowBuffer = new Uint32Array(0);
  private clustersByRow = new Map<number, Map<number, string>>();
  private colOffsets: number[][] = [];
  private widthOffsets: number[][] = [];
  private hoveredLink: LinkHit | null = null;
  private cachedFontKey = "";
  private fontStrings: [string, string, string, string] = ["", "", "", ""];
  private canBatchAscii: [boolean, boolean, boolean, boolean] = [false, false, false, false];
  private canBatchSpace: [boolean, boolean, boolean, boolean] = [false, false, false, false];

  constructor(public metrics: Metrics) {}

  private ensureFontCache() {
    const { family, size, dpr, cw } = this.metrics;
    const key = `${family}|${size}|${dpr}|${cw}`;
    if (this.cachedFontKey === key) return;
    this.cachedFontKey = key;
    const px = size * dpr;
    this.fontStrings = [
      `${px}px ${family}`,
      `bold ${px}px ${family}`,
      `italic ${px}px ${family}`,
      `italic bold ${px}px ${family}`,
    ];
    const probe = typeof this.ctx.measureText === "function";
    for (let s = 0; s < 4; s++) {
      if (!probe) {
        this.canBatchAscii[s] = false;
        this.canBatchSpace[s] = false;
        continue;
      }
      this.ctx.font = this.fontStrings[s];
      const target = 10 * cw;
      const exact =
        Math.abs(this.ctx.measureText("MMMMMMMMMM").width - target) < 0.02 &&
        Math.abs(this.ctx.measureText("iiiiiiiiii").width - target) < 0.02 &&
        Math.abs(this.ctx.measureText("WWWWWWWWWW").width - target) < 0.02;
      this.canBatchAscii[s] = exact;
      this.canBatchSpace[s] = exact && Math.abs(this.ctx.measureText("          ").width - target) < 0.02;
    }
  }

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

  private blitShift(shift: number) {
    const { cw, ch } = this.metrics;
    const n = Math.abs(shift);
    const keepRows = this.rows - n;
    const w = this.cols * cw;
    const keepH = keepRows * ch;
    if (keepRows > 0 && w > 0 && typeof this.ctx.drawImage === "function") {
      const sy = shift > 0 ? 0 : n * ch;
      const dy = shift > 0 ? n * ch : 0;
      this.ctx.globalAlpha = 1;
      this.ctx.drawImage(this.canvas, 0, sy, w, keepH, 0, dy, w, keepH);
    }
    const rowWords = this.cols * CELL_WORDS;
    const keepWords = keepRows * rowWords;
    if (shift > 0) {
      this.rowBuffer.copyWithin(n * rowWords, 0, keepWords);
      this.rowBuffer.fill(0, 0, n * rowWords);
      for (let r = this.rows - 1; r >= n; r--) {
        this.text[r] = this.text[r - n];
        this.colOffsets[r] = this.colOffsets[r - n];
        this.widthOffsets[r] = this.widthOffsets[r - n];
      }
      for (let r = 0; r < n; r++) {
        this.text[r] = "";
        this.colOffsets[r] = [];
        this.widthOffsets[r] = [];
      }
    } else {
      this.rowBuffer.copyWithin(0, n * rowWords);
      this.rowBuffer.fill(0, keepWords);
      for (let r = 0; r < keepRows; r++) {
        this.text[r] = this.text[r + n];
        this.colOffsets[r] = this.colOffsets[r + n];
        this.widthOffsets[r] = this.widthOffsets[r + n];
      }
      for (let r = keepRows; r < this.rows; r++) {
        this.text[r] = "";
        this.colOffsets[r] = [];
        this.widthOffsets[r] = [];
      }
    }
    const shiftedClusters = new Map<number, Map<number, string>>();
    for (const [r, map] of this.clustersByRow) {
      const to = r + shift;
      if (to >= 0 && to < this.rows) shiftedClusters.set(to, map);
    }
    this.clustersByRow = shiftedClusters;
  }

  paint(meta: DrawMeta, cells: Uint32Array) {
    const dimsChanged = meta.cols !== this.cols || meta.rows !== this.rows;
    if (dimsChanged) {
      this.cols = meta.cols;
      this.rows = meta.rows;
      this.text = Array.from({ length: meta.rows }, () => "");
      this.rowBuffer = new Uint32Array(meta.cols * meta.rows * CELL_WORDS);
      this.clustersByRow.clear();
      this.colOffsets = Array.from({ length: meta.rows }, () => []);
      this.widthOffsets = Array.from({ length: meta.rows }, () => []);
      this.setHover(null);
    }
    const canvasResized = this.size(meta.cols, meta.rows);
    const shift = meta.shift ?? 0;
    const canBlit =
      shift !== 0 &&
      !dimsChanged &&
      !canvasResized &&
      Math.abs(shift) < this.rows &&
      meta.dirty.length < this.rows;
    if (canBlit) {
      if (this.hoveredLink) this.setHover(null);
      this.blitShift(shift);
    }
    if (meta.links !== undefined) {
      this.links = meta.links;
    }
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
    this.ensureFontCache();
    const { ctx } = this;
    const { cw, ch, baseline, dpr } = this.metrics;
    const colors = meta.colors;
    const y = row * ch;

    let lastFill = colors.background;
    ctx.fillStyle = cssColor(lastFill);
    ctx.fillRect(0, y, this.cols * cw, ch);

    const cursor = meta.cursor;
    const cursorHere = cursor.row === row && cursor.shape !== "Hidden";

    // Pass 1: batch contiguous horizontal background runs of identical color.
    let bgStartPx = 0;
    let bgEndPx = 0;
    let bgColor = -1;
    const flushBg = () => {
      if (bgColor !== -1) {
        if (lastFill !== bgColor) {
          ctx.fillStyle = cssColor(bgColor);
          lastFill = bgColor;
        }
        ctx.fillRect(bgStartPx, y, bgEndPx - bgStartPx, ch);
        bgColor = -1;
      }
    };
    for (let col = 0; col < this.cols; col++) {
      const o = col * CELL_WORDS;
      const flags = cells[o + 4] & 0xffff;
      const block = cursorHere && cursor.col === col && cursor.shape === "Block" && this.focused;
      const { bg, paintBg } = resolveCellColors(flags, cells[o + 1], cells[o + 2], colors, block);
      if (paintBg && bg !== colors.background) {
        const width = flags & WIDE ? 2 : 1;
        const x0 = col * cw;
        const x1 = (col + width) * cw;
        if (bgColor === bg && x0 <= bgEndPx) {
          if (x1 > bgEndPx) bgEndPx = x1;
        } else {
          flushBg();
          bgStartPx = x0;
          bgEndPx = x1;
          bgColor = bg;
        }
      } else if (bgColor !== -1 && col * cw >= bgEndPx) {
        flushBg();
      }
    }
    flushBg();

    // Pass 2: glyphs (batched ASCII runs when exact monospace advance is verified) + decorations.
    let line = "";
    const rowCols: number[] = [];
    const rowWidths: number[] = [];
    const hover = this.hoveredLink?.row === row ? this.hoveredLink : null;
    const rowClusterBase = row * 65536;

    let curFontIdx = -1;
    let curAlpha = 1;
    let runText = "";
    let runStartCol = 0;
    let runFontIdx = -1;
    let runFg = -1;
    let runDim = false;
    let runPendingSpaces = 0;
    let pendingDecors: Array<[number, number, number, number, number]> | null = null;

    const applyTextState = (fontIdx: number, fg: number, dim: boolean) => {
      if (curFontIdx !== fontIdx) {
        ctx.font = this.fontStrings[fontIdx];
        curFontIdx = fontIdx;
      }
      if (lastFill !== fg) {
        ctx.fillStyle = cssColor(fg);
        lastFill = fg;
      }
      const alpha = dim ? 0.6 : 1;
      if (curAlpha !== alpha) {
        ctx.globalAlpha = alpha;
        curAlpha = alpha;
      }
    };

    const flushTextRun = () => {
      if (runText.length > 0) {
        applyTextState(runFontIdx, runFg, runDim);
        ctx.fillText(runText, runStartCol * cw, y + baseline);
        runText = "";
      }
      runPendingSpaces = 0;
    };

    for (let col = 0; col < this.cols; col++) {
      const o = col * CELL_WORDS;
      const flags = cells[o + 4] & 0xffff;
      if (flags & WIDE_SPACER) continue;
      const width = flags & WIDE ? 2 : 1;
      const code = cells[o];
      const cluster = clusters.get(rowClusterBase + col);
      const glyph = cluster ?? (code > 32 ? String.fromCodePoint(code) : " ");
      const visibleGlyph = flags & HIDDEN ? " " : glyph;
      for (let k = 0; k < visibleGlyph.length; k++) {
        rowCols.push(col);
        rowWidths.push(width);
      }
      line += visibleGlyph;

      const hoveredHere = hover !== null && col >= hover.startCol && col < hover.endCol;
      const decorations =
        flags & (UNDERLINE | DOUBLE_UNDERLINE | UNDERCURL | DOTTED_UNDERLINE | DASHED_UNDERLINE | STRIKEOUT);
      const needsFg = visibleGlyph !== " " || (decorations !== 0 && !(flags & HIDDEN)) || hoveredHere;
      if (!needsFg) {
        if (runText.length > 0) {
          if (this.canBatchSpace[runFontIdx] && runText.length + runPendingSpaces + 1 < 64) {
            runPendingSpaces++;
          } else {
            flushTextRun();
          }
        }
        continue;
      }

      const block = cursorHere && cursor.col === col && cursor.shape === "Block" && this.focused;
      const { fg } = resolveCellColors(flags, cells[o + 1], cells[o + 2], colors, block);

      if (visibleGlyph !== " ") {
        const fontIdx = (flags & BOLD ? 1 : 0) | (flags & ITALIC ? 2 : 0);
        const dim = (flags & DIM) !== 0;
        const batchable =
          this.canBatchAscii[fontIdx] && cluster === undefined && width === 1 && code >= 0x21 && code <= 0x7e;
        if (batchable) {
          if (
            runText.length > 0 &&
            runFontIdx === fontIdx &&
            runFg === fg &&
            runDim === dim &&
            runStartCol + runText.length + runPendingSpaces === col &&
            runText.length + runPendingSpaces + 1 <= 64
          ) {
            if (runPendingSpaces > 0) {
              runText += " ".repeat(runPendingSpaces);
              runPendingSpaces = 0;
            }
            runText += visibleGlyph;
          } else {
            flushTextRun();
            runStartCol = col;
            runFontIdx = fontIdx;
            runFg = fg;
            runDim = dim;
            runText = visibleGlyph;
            runPendingSpaces = 0;
          }
        } else {
          flushTextRun();
          applyTextState(fontIdx, fg, dim);
          ctx.fillText(visibleGlyph, col * cw, y + baseline);
        }
      } else if (runText.length > 0) {
        if (this.canBatchSpace[runFontIdx] && runText.length + runPendingSpaces + 1 < 64) {
          runPendingSpaces++;
        } else {
          flushTextRun();
        }
      }

      if (decorations && !(flags & HIDDEN)) {
        (pendingDecors ??= []).push([flags, cells[o + 3] === NO_COLOR ? fg : cells[o + 3], fg, col * cw, cw * width]);
      } else if (hoveredHere) {
        (pendingDecors ??= []).push([UNDERLINE, fg, fg, col * cw, cw * width]);
      }
    }
    flushTextRun();
    if (curAlpha !== 1) {
      ctx.globalAlpha = 1;
      curAlpha = 1;
    }
    if (pendingDecors) {
      for (const [dFlags, dUl, dFg, dx, dw] of pendingDecors) {
        this.decorate(dFlags, dUl, dFg, dx, y, dw);
      }
    }

    this.text[row] = line.trimEnd();
    this.colOffsets[row] = rowCols;
    this.widthOffsets[row] = rowWidths;

    if (cursorHere && !(cursor.shape === "Block" && this.focused)) {
      const x = cursor.col * cw;
      const w = cursor.wide ? cw * 2 : cw;
      const t = Math.max(1, Math.round(dpr * (cursor.shape === "Beam" ? 2 : 1.5)));
      const cursorColor = cssColor(colors.cursor);
      ctx.fillStyle = cursorColor;
      ctx.strokeStyle = cursorColor;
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
    const osc8 = osc8LinkAt(this.rowBuffer, this.links, this.cols, this.rows, row, col);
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
