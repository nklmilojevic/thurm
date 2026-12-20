// Declarative plugin badges and inspector panels for the web client.
// Security invariant: every DOM element in this module is built strictly via
// document.createElement, document.createTextNode, .textContent, .className,
// and replaceChildren — never raw HTML string parsing or injection sinks.

export const WIDGET_MAX_ID_BYTES = 64;
export const WIDGET_MAX_TITLE_BYTES = 64;
export const WIDGET_MAX_SHORT_TEXT_BYTES = 256;
export const WIDGET_MAX_MARKDOWN_BYTES = 2048;
export const WIDGET_MAX_ICON_BYTES = 64;
export const WIDGET_MAX_PANEL_JSON_BYTES = 65_536;
export const WIDGET_MAX_ACTION_ARGS_BYTES = 4096;
export const WIDGET_MAX_BADGES_PER_PLUGIN = 32;
export const WIDGET_MAX_BADGES_PER_PANE = 4;
export const WIDGET_MAX_GLOBAL_BADGES = 8;
export const WIDGET_MAX_BADGES_TOTAL = 128;
export const WIDGET_MAX_PANELS_PER_PLUGIN = 8;
export const WIDGET_MAX_PANELS_PER_PANE = 4;
export const WIDGET_MAX_GLOBAL_PANELS = 8;
export const WIDGET_MAX_PANELS_TOTAL = 64;
export const WIDGET_MAX_NODES_PER_PANEL = 128;
export const WIDGET_MAX_DEPTH = 6;
export const WIDGET_MAX_LIST_ITEMS = 64;
export const WIDGET_MAX_TABLE_COLUMNS = 16;
export const WIDGET_MAX_TABLE_ROWS = 128;
export const WIDGET_MAX_CODE_BYTES = 16_384;
export const WIDGET_MAX_DIFF_BYTES = 32_768;
export const WIDGET_MAX_DIFF_LINES = 512;
export const WIDGET_MAX_TABS = 16;
export const WIDGET_MAX_STATS = 16;
export const WIDGET_MAX_INPUT_BYTES = 1024;
export const WIDGET_MAX_LANG_BYTES = 32;
export const BLOCK_MAX_NODES = 512;
export const BLOCK_MAX_DOCK_NODES = 64;
export const WIDGET_RATE_BURST = 32;
export const WIDGET_RATE_PER_SEC = 10;

export type BadgeTone = "neutral" | "accent" | "success" | "warning" | "danger";
export type BadgeTarget = "both" | "sidebar" | "header";
export type TextStyle = "body" | "caption" | "mono";
export type ProgressStyle = "ring" | "bar";
export type ButtonStyle = "secondary" | "primary" | "destructive";
export type TableAlign = "left" | "center" | "right";
export type BlockEventKind = "button" | "input" | "tab" | "table_select" | "list_select" | "custom";

export type TableColumn = {
  id: string;
  label: string;
  align: TableAlign;
  width_weight: number | null;
};

export type TableRow = {
  id: string | null;
  cells: string[];
  tone: BadgeTone;
};

export type TabItem = {
  id: string;
  label: string;
  icon: string | null;
  badge: string | null;
};

export type StatItem = {
  label: string;
  value: string;
  delta: string | null;
  tone: BadgeTone;
  icon: string | null;
};

export type BlockInfo = {
  id: string;
  plugin: string;
  kind: string;
  title: string;
  icon: string | null;
  pane: number | null;
  nodes: WidgetNode[];
  dock: WidgetNode[];
  updated_seq: number;
};

export type BlockEventInvoke = {
  id: string;
  kind: BlockEventKind;
  control_id?: string | null;
  value?: string | null;
  row_id?: string | null;
  tab_id?: string | null;
};

export type BadgeInfo = {
  plugin: string;
  id: string;
  pane: number | null;
  text: string;
  icon: string | null;
  tone: BadgeTone;
  tooltip: string | null;
  target: BadgeTarget;
  order: number;
  updated_seq: number;
};

export type ListItem = {
  id: string | null;
  title: string;
  subtitle: string | null;
  badge: string | null;
  icon: string | null;
  tone: BadgeTone;
};

export type WidgetNode =
  | {
      kind: "section";
      title: string | null;
      children: WidgetNode[];
    }
  | {
      kind: "row";
      children: WidgetNode[];
    }
  | {
      kind: "text";
      text: string;
      tone: BadgeTone;
      style: TextStyle;
      multiline: boolean;
    }
  | {
      kind: "markdown";
      text: string;
    }
  | {
      kind: "key_value";
      key: string;
      value: string;
      tone: BadgeTone;
      monospace: boolean;
    }
  | {
      kind: "progress";
      value: number;
      max: number;
      label: string | null;
      sublabel: string | null;
      style: ProgressStyle;
      tone: BadgeTone;
    }
  | {
      kind: "list";
      title: string | null;
      items: ListItem[];
      empty_text: string | null;
    }
  | {
      kind: "button";
      id: string;
      label: string;
      icon: string | null;
      style: ButtonStyle;
      disabled: boolean;
      action: string | null;
      args: unknown;
    }
  | {
      kind: "table";
      id: string | null;
      columns: TableColumn[];
      rows: TableRow[];
      empty_text: string | null;
      selectable: boolean;
      selected_row: string | null;
    }
  | {
      kind: "tabs";
      id: string;
      tabs: TabItem[];
      active: string | null;
    }
  | {
      kind: "code";
      text: string;
      lang: string | null;
      start_line: number | null;
    }
  | {
      kind: "diff";
      text: string;
      path: string | null;
    }
  | {
      kind: "stats";
      items: StatItem[];
    }
  | {
      kind: "badge";
      text: string;
      tone: BadgeTone;
      icon: string | null;
    }
  | {
      kind: "input";
      id: string;
      value: string;
      placeholder: string | null;
      submit_label: string | null;
    }
  | {
      kind: "unknown";
    };

export type PanelInfo = {
  plugin: string;
  id: string;
  pane: number | null;
  title: string;
  icon: string | null;
  order: number;
  nodes: WidgetNode[];
  updated_seq: number;
};

export type WidgetsSnapshot = {
  badges: BadgeInfo[];
  panels: PanelInfo[];
  seq: number;
};

export type WidgetsChangedNotice = {
  kind: "badges" | "panels" | "all";
  seq: number;
  pane: number | null;
  plugin: string | null;
};

export type PanelActionInvoke = {
  plugin: string;
  panel_id: string;
  button_id: string;
  pane: number | null;
};

const VALID_ID_RE = /^[a-zA-Z0-9._-]+$/;

const ICON_GLYPHS: Record<string, string> = {
  "git-branch": "⎇",
  "git-commit": "◉",
  "git-pull-request": "⇄",
  "arrow.triangle.branch": "⎇",
  "arrow.triangle.pull": "⇄",
  "checkmark.circle": "✓",
  "checkmark.circle.fill": "✓",
  "checkmark": "✓",
  "check": "✓",
  "check-circle": "✓",
  "exclamationmark.triangle": "⚠",
  "exclamationmark.triangle.fill": "⚠",
  "alert-triangle": "⚠",
  "warning": "⚠",
  "exclamationmark.circle": "!",
  "alert-circle": "!",
  "xmark.circle": "✕",
  "xmark.circle.fill": "✕",
  "x-circle": "✕",
  "error": "✕",
  "plus.circle": "+",
  "plus-circle": "+",
  "plus": "+",
  "arrow.clockwise": "↻",
  "refresh": "↻",
  "doc.text": "▤",
  "waveform.path.ecg": "∿",
  "chart.bar": "▮",
  "chart.pie": "◔",
  "play.fill": "▶",
  "play.circle": "▶",
  "play": "▶",
  "stop.fill": "■",
  "trash": "✕",
  "terminal": ">_",
  "info.circle": "i",
  "info": "i",
  "gear": "⚙",
  "bolt": "⚡",
  "clock": "◷",
  "hammer": "⚒",
  "wrench": "⚙",
  "cpu": "▣",
  "puzzlepiece.extension": "◈",
};

export function widgetIconGlyph(icon: string | null | undefined): string | null {
  if (!icon) return null;
  return ICON_GLYPHS[icon] ?? null;
}

export function isForbiddenWidgetScalar(codePoint: number, allowMultiline: boolean): boolean {
  if (allowMultiline && (codePoint === 0x0a || codePoint === 0x09)) {
    return false;
  }
  if (codePoint <= 0x1f || codePoint === 0x7f || (codePoint >= 0x80 && codePoint <= 0x9f)) {
    return true;
  }
  if (codePoint === 0x2028 || codePoint === 0x2029) {
    return true;
  }
  if (
    (codePoint >= 0x202a && codePoint <= 0x202e) ||
    (codePoint >= 0x2066 && codePoint <= 0x2069) ||
    codePoint === 0x061c ||
    codePoint === 0x200e ||
    codePoint === 0x200f
  ) {
    return true;
  }
  return false;
}

function utf8CharLen(codePoint: number): number {
  if (codePoint <= 0x7f) return 1;
  if (codePoint <= 0x7ff) return 2;
  if (codePoint <= 0xffff) return 3;
  return 4;
}

export function sanitizeWidgetText(
  raw: unknown,
  allowMultiline = false,
  maxBytes?: number,
): string {
  if (typeof raw !== "string" || raw.length === 0) return "";
  let out = "";
  let bytes = 0;
  for (const ch of raw) {
    const cp = ch.codePointAt(0);
    if (cp === undefined || isForbiddenWidgetScalar(cp, allowMultiline)) continue;
    const chBytes = utf8CharLen(cp);
    if (maxBytes !== undefined && bytes + chBytes > maxBytes) break;
    out += ch;
    bytes += chBytes;
  }
  return out;
}

export function parseWidgetId(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  if (raw.length === 0 || raw.length > WIDGET_MAX_ID_BYTES) return null;
  return VALID_ID_RE.test(raw) ? raw : null;
}

export function parseWidgetIcon(raw: unknown): string | null {
  if (typeof raw !== "string") return null;
  if (raw.length === 0 || raw.length > WIDGET_MAX_ICON_BYTES) return null;
  return VALID_ID_RE.test(raw) ? raw : null;
}

export function normalizeBadgeTone(raw: unknown): BadgeTone {
  switch (raw) {
    case "neutral":
    case "accent":
    case "success":
    case "warning":
    case "danger":
      return raw;
    default:
      return "neutral";
  }
}

export function normalizeBadgeTarget(raw: unknown): BadgeTarget {
  switch (raw) {
    case "both":
    case "sidebar":
    case "header":
      return raw;
    default:
      return "both";
  }
}

export function normalizeTextStyle(raw: unknown): TextStyle {
  switch (raw) {
    case "body":
    case "caption":
    case "mono":
      return raw;
    default:
      return "body";
  }
}

export function normalizeProgressStyle(raw: unknown): ProgressStyle {
  switch (raw) {
    case "ring":
    case "bar":
      return raw;
    default:
      return "ring";
  }
}

export function normalizeButtonStyle(raw: unknown): ButtonStyle {
  switch (raw) {
    case "secondary":
    case "primary":
    case "destructive":
      return raw;
    default:
      return "secondary";
  }
}

function asPaneId(raw: unknown): number | null {
  if (typeof raw !== "number" || !Number.isFinite(raw) || !Number.isInteger(raw) || raw < 0) {
    return null;
  }
  return raw;
}

function asInt(raw: unknown, fallback = 0): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return fallback;
  return Math.trunc(raw);
}

function asNonNegInt(raw: unknown, fallback = 0): number {
  const n = asInt(raw, fallback);
  return n < 0 ? fallback : n;
}

function isPlainRecord(raw: unknown): raw is Record<string, unknown> {
  return typeof raw === "object" && raw !== null && !Array.isArray(raw);
}

export function validateSafeWidgetUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/\s/.test(trimmed)) return null;
  for (const ch of trimmed) {
    const cp = ch.codePointAt(0);
    if (cp === undefined || isForbiddenWidgetScalar(cp, false)) return null;
  }
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  if (parsed.username || parsed.password) return null;
  return parsed.href;
}

function decodeBadgeInfo(raw: unknown): BadgeInfo | null {
  if (!isPlainRecord(raw)) return null;
  const plugin = sanitizeWidgetText(raw.plugin, false, 128);
  const id = parseWidgetId(raw.id);
  if (!plugin || !id) return null;
  return {
    plugin,
    id,
    pane: asPaneId(raw.pane),
    text: sanitizeWidgetText(raw.text, false, WIDGET_MAX_TITLE_BYTES),
    icon: parseWidgetIcon(raw.icon),
    tone: normalizeBadgeTone(raw.tone),
    tooltip:
      typeof raw.tooltip === "string"
        ? sanitizeWidgetText(raw.tooltip, false, WIDGET_MAX_SHORT_TEXT_BYTES)
        : null,
    target: normalizeBadgeTarget(raw.target),
    order: asInt(raw.order, 0),
    updated_seq: asNonNegInt(raw.updated_seq, 0),
  };
}

function decodeListItem(raw: unknown): ListItem | null {
  if (!isPlainRecord(raw)) return null;
  const title = sanitizeWidgetText(raw.title, false, WIDGET_MAX_SHORT_TEXT_BYTES);
  const id = raw.id === undefined || raw.id === null ? null : parseWidgetId(raw.id);
  return {
    id,
    title,
    subtitle:
      typeof raw.subtitle === "string"
        ? sanitizeWidgetText(raw.subtitle, false, WIDGET_MAX_SHORT_TEXT_BYTES)
        : null,
    badge:
      typeof raw.badge === "string"
        ? sanitizeWidgetText(raw.badge, false, WIDGET_MAX_SHORT_TEXT_BYTES)
        : null,
    icon: parseWidgetIcon(raw.icon),
    tone: normalizeBadgeTone(raw.tone),
  };
}

function decodeWidgetNode(
  raw: unknown,
  depth: number,
  state: { count: number; maxNodes?: number },
): WidgetNode | null {
  const maxNodes = state.maxNodes ?? WIDGET_MAX_NODES_PER_PANEL;
  if (depth > WIDGET_MAX_DEPTH) return null;
  if (state.count >= maxNodes) return null;
  state.count += 1;

  if (!isPlainRecord(raw) || typeof raw.kind !== "string") {
    return { kind: "unknown" };
  }

  switch (raw.kind) {
    case "section": {
      const children: WidgetNode[] = [];
      if (Array.isArray(raw.children)) {
        for (const c of raw.children) {
          const decoded = decodeWidgetNode(c, depth + 1, state);
          if (decoded) children.push(decoded);
        }
      }
      return {
        kind: "section",
        title:
          typeof raw.title === "string"
            ? sanitizeWidgetText(raw.title, false, WIDGET_MAX_TITLE_BYTES)
            : null,
        children,
      };
    }
    case "row": {
      const children: WidgetNode[] = [];
      if (Array.isArray(raw.children)) {
        for (const c of raw.children) {
          const decoded = decodeWidgetNode(c, depth + 1, state);
          if (decoded) children.push(decoded);
        }
      }
      return {
        kind: "row",
        children,
      };
    }
    case "text": {
      const multiline = raw.multiline === true;
      return {
        kind: "text",
        text: sanitizeWidgetText(
          raw.text,
          multiline,
          multiline ? WIDGET_MAX_MARKDOWN_BYTES : WIDGET_MAX_SHORT_TEXT_BYTES,
        ),
        tone: normalizeBadgeTone(raw.tone),
        style: normalizeTextStyle(raw.style),
        multiline,
      };
    }
    case "markdown":
      return {
        kind: "markdown",
        text: sanitizeWidgetText(raw.text, true, WIDGET_MAX_MARKDOWN_BYTES),
      };
    case "key_value":
      return {
        kind: "key_value",
        key: sanitizeWidgetText(raw.key, false, WIDGET_MAX_TITLE_BYTES),
        value: sanitizeWidgetText(raw.value, false, WIDGET_MAX_SHORT_TEXT_BYTES),
        tone: normalizeBadgeTone(raw.tone),
        monospace: raw.monospace === true,
      };
    case "progress": {
      const rawVal = typeof raw.value === "number" && Number.isFinite(raw.value) ? raw.value : 0;
      const rawMax = typeof raw.max === "number" && Number.isFinite(raw.max) ? raw.max : 1.0;
      return {
        kind: "progress",
        value: Math.max(0, rawVal),
        max: rawMax > 0 ? rawMax : 1.0,
        label:
          typeof raw.label === "string"
            ? sanitizeWidgetText(raw.label, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
        sublabel:
          typeof raw.sublabel === "string"
            ? sanitizeWidgetText(raw.sublabel, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
        style: normalizeProgressStyle(raw.style),
        tone: normalizeBadgeTone(raw.tone),
      };
    }
    case "list": {
      const items: ListItem[] = [];
      if (Array.isArray(raw.items)) {
        for (const item of raw.items) {
          if (items.length >= WIDGET_MAX_LIST_ITEMS) break;
          if (state.count >= maxNodes) break;
          const decoded = decodeListItem(item);
          if (decoded) {
            state.count += 1;
            items.push(decoded);
          }
        }
      }
      return {
        kind: "list",
        title:
          typeof raw.title === "string"
            ? sanitizeWidgetText(raw.title, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
        items,
        empty_text:
          typeof raw.empty_text === "string"
            ? sanitizeWidgetText(raw.empty_text, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
      };
    }
    case "button": {
      const id = parseWidgetId(raw.id);
      if (!id) return { kind: "unknown" };
      return {
        kind: "button",
        id,
        label: sanitizeWidgetText(raw.label, false, WIDGET_MAX_TITLE_BYTES),
        icon: parseWidgetIcon(raw.icon),
        style: normalizeButtonStyle(raw.style),
        disabled: raw.disabled === true,
        action:
          typeof raw.action === "string"
            ? sanitizeWidgetText(raw.action, false, WIDGET_MAX_ID_BYTES)
            : null,
        args: raw.args ?? null,
      };
    }
    case "table": {
      const columns: TableColumn[] = [];
      if (Array.isArray(raw.columns)) {
        for (const col of raw.columns) {
          if (columns.length >= WIDGET_MAX_TABLE_COLUMNS) break;
          if (!isPlainRecord(col)) continue;
          const id = parseWidgetId(col.id);
          if (!id) continue;
          const align: TableAlign =
            col.align === "center" || col.align === "right" ? col.align : "left";
          const ww =
            typeof col.width_weight === "number" &&
            Number.isFinite(col.width_weight) &&
            col.width_weight > 0
              ? col.width_weight
              : null;
          columns.push({
            id,
            label: sanitizeWidgetText(col.label, false, WIDGET_MAX_TITLE_BYTES),
            align,
            width_weight: ww,
          });
        }
      }
      const rows: TableRow[] = [];
      if (Array.isArray(raw.rows)) {
        for (const row of raw.rows) {
          if (rows.length >= WIDGET_MAX_TABLE_ROWS) break;
          if (state.count >= maxNodes) break;
          if (!isPlainRecord(row)) continue;
          state.count += 1;
          const cells = Array.isArray(row.cells)
            ? row.cells
                .slice(0, columns.length || WIDGET_MAX_TABLE_COLUMNS)
                .map((cell) => sanitizeWidgetText(cell, false, WIDGET_MAX_SHORT_TEXT_BYTES))
            : [];
          rows.push({
            id: row.id === undefined || row.id === null ? null : parseWidgetId(row.id),
            cells,
            tone: normalizeBadgeTone(row.tone),
          });
        }
      }
      return {
        kind: "table",
        id: raw.id === undefined || raw.id === null ? null : parseWidgetId(raw.id),
        columns,
        rows,
        empty_text:
          typeof raw.empty_text === "string"
            ? sanitizeWidgetText(raw.empty_text, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
        selectable: raw.selectable === true,
        selected_row:
          raw.selected_row === undefined || raw.selected_row === null
            ? null
            : parseWidgetId(raw.selected_row),
      };
    }
    case "tabs": {
      const id = parseWidgetId(raw.id);
      if (!id) return { kind: "unknown" };
      const tabs: TabItem[] = [];
      if (Array.isArray(raw.tabs)) {
        for (const tab of raw.tabs) {
          if (tabs.length >= WIDGET_MAX_TABS) break;
          if (state.count >= maxNodes) break;
          if (!isPlainRecord(tab)) continue;
          const tid = parseWidgetId(tab.id);
          if (!tid) continue;
          state.count += 1;
          tabs.push({
            id: tid,
            label: sanitizeWidgetText(tab.label, false, WIDGET_MAX_TITLE_BYTES),
            icon: parseWidgetIcon(tab.icon),
            badge:
              typeof tab.badge === "string"
                ? sanitizeWidgetText(tab.badge, false, WIDGET_MAX_TITLE_BYTES)
                : null,
          });
        }
      }
      return {
        kind: "tabs",
        id,
        tabs,
        active:
          raw.active === undefined || raw.active === null ? null : parseWidgetId(raw.active),
      };
    }
    case "code": {
      const startLine =
        typeof raw.start_line === "number" && Number.isFinite(raw.start_line) && raw.start_line >= 0
          ? Math.trunc(raw.start_line)
          : null;
      const rawLang =
        typeof raw.lang === "string"
          ? sanitizeWidgetText(raw.lang, false, WIDGET_MAX_LANG_BYTES)
          : null;
      const lang = rawLang && SAFE_CODE_LANG_RE.test(rawLang) ? rawLang : null;
      return {
        kind: "code",
        text: sanitizeWidgetText(raw.text, true, WIDGET_MAX_CODE_BYTES),
        lang,
        start_line: startLine,
      };
    }
    case "diff":
      return {
        kind: "diff",
        text: sanitizeWidgetText(raw.text, true, WIDGET_MAX_DIFF_BYTES),
        path:
          typeof raw.path === "string"
            ? sanitizeWidgetText(raw.path, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
      };
    case "stats": {
      const items: StatItem[] = [];
      if (Array.isArray(raw.items)) {
        for (const item of raw.items) {
          if (items.length >= WIDGET_MAX_STATS) break;
          if (state.count >= maxNodes) break;
          if (!isPlainRecord(item)) continue;
          state.count += 1;
          items.push({
            label: sanitizeWidgetText(item.label, false, WIDGET_MAX_TITLE_BYTES),
            value: sanitizeWidgetText(item.value, false, WIDGET_MAX_TITLE_BYTES),
            delta:
              typeof item.delta === "string"
                ? sanitizeWidgetText(item.delta, false, WIDGET_MAX_TITLE_BYTES)
                : null,
            tone: normalizeBadgeTone(item.tone),
            icon: parseWidgetIcon(item.icon),
          });
        }
      }
      return { kind: "stats", items };
    }
    case "badge":
      return {
        kind: "badge",
        text: sanitizeWidgetText(raw.text, false, WIDGET_MAX_TITLE_BYTES),
        tone: normalizeBadgeTone(raw.tone),
        icon: parseWidgetIcon(raw.icon),
      };
    case "input": {
      const id = parseWidgetId(raw.id);
      if (!id) return { kind: "unknown" };
      return {
        kind: "input",
        id,
        value: sanitizeWidgetText(raw.value, false, WIDGET_MAX_INPUT_BYTES),
        placeholder:
          typeof raw.placeholder === "string"
            ? sanitizeWidgetText(raw.placeholder, false, WIDGET_MAX_SHORT_TEXT_BYTES)
            : null,
        submit_label:
          typeof raw.submit_label === "string"
            ? sanitizeWidgetText(raw.submit_label, false, WIDGET_MAX_TITLE_BYTES)
            : null,
      };
    }
    default:
      return { kind: "unknown" };
  }
}

function decodePanelInfo(raw: unknown): PanelInfo | null {
  if (!isPlainRecord(raw)) return null;
  const plugin = sanitizeWidgetText(raw.plugin, false, 128);
  const id = parseWidgetId(raw.id);
  if (!plugin || !id) return null;
  const nodes: WidgetNode[] = [];
  const state = { count: 0 };
  if (Array.isArray(raw.nodes)) {
    for (const n of raw.nodes) {
      const decoded = decodeWidgetNode(n, 1, state);
      if (decoded) nodes.push(decoded);
    }
  }
  return {
    plugin,
    id,
    pane: asPaneId(raw.pane),
    title: sanitizeWidgetText(raw.title, false, WIDGET_MAX_TITLE_BYTES) || id,
    icon: parseWidgetIcon(raw.icon),
    order: asInt(raw.order, 0),
    nodes,
    updated_seq: asNonNegInt(raw.updated_seq, 0),
  };
}

export function decodeWidgetsSnapshot(raw: unknown): WidgetsSnapshot {
  if (!isPlainRecord(raw)) {
    return { badges: [], panels: [], seq: 0 };
  }
  const badges: BadgeInfo[] = [];
  if (Array.isArray(raw.badges)) {
    for (const b of raw.badges) {
      if (badges.length >= WIDGET_MAX_BADGES_TOTAL) break;
      const decoded = decodeBadgeInfo(b);
      if (decoded) badges.push(decoded);
    }
  }
  const panels: PanelInfo[] = [];
  if (Array.isArray(raw.panels)) {
    for (const p of raw.panels) {
      if (panels.length >= WIDGET_MAX_PANELS_TOTAL) break;
      const decoded = decodePanelInfo(p);
      if (decoded) panels.push(decoded);
    }
  }
  return {
    badges,
    panels,
    seq: asNonNegInt(raw.seq, 0),
  };
}

export function decodeWidgetsChangedNotice(raw: unknown): WidgetsChangedNotice | null {
  if (!isPlainRecord(raw)) return null;
  const kind =
    raw.kind === "badges" || raw.kind === "panels" || raw.kind === "all" ? raw.kind : "all";
  return {
    kind,
    seq: asNonNegInt(raw.seq, 0),
    pane: asPaneId(raw.pane),
    plugin: typeof raw.plugin === "string" ? sanitizeWidgetText(raw.plugin, false, 128) : null,
  };
}

function cmpAscii(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

function compareWidgetEntry(
  a: { order: number; plugin: string; id: string; pane: number | null },
  b: { order: number; plugin: string; id: string; pane: number | null },
): number {
  if (a.order !== b.order) return a.order - b.order;
  const pCmp = cmpAscii(a.plugin, b.plugin);
  if (pCmp !== 0) return pCmp;
  const idCmp = cmpAscii(a.id, b.id);
  if (idCmp !== 0) return idCmp;
  return (a.pane ?? -1) - (b.pane ?? -1);
}

export function panelSelectionKey(panel: Pick<PanelInfo, "plugin" | "id" | "pane">): string {
  return `${panel.plugin}\0${panel.id}\0${panel.pane === null ? "global" : panel.pane}`;
}

export function buildPanelActionRequest(invoke: PanelActionInvoke): {
  Ext: { method: "ui.panel.action"; params: string };
} {
  const payload: {
    plugin: string;
    panel_id: string;
    button_id: string;
    pane?: number;
  } = {
    plugin: invoke.plugin,
    panel_id: invoke.panel_id,
    button_id: invoke.button_id,
  };
  if (invoke.pane !== null && invoke.pane !== undefined) {
    payload.pane = invoke.pane;
  }
  return {
    Ext: {
      method: "ui.panel.action",
      params: JSON.stringify(payload),
    },
  };
}

export function decodeBlockInfo(raw: unknown): BlockInfo | null {
  if (!isPlainRecord(raw)) return null;
  const id = parseWidgetId(raw.id);
  const plugin = sanitizeWidgetText(raw.plugin, false, 128);
  const kind = parseWidgetId(raw.kind);
  if (!id || !plugin || !kind) return null;
  const nodes: WidgetNode[] = [];
  const state = { count: 0, maxNodes: BLOCK_MAX_NODES };
  if (Array.isArray(raw.nodes)) {
    for (const n of raw.nodes) {
      const decoded = decodeWidgetNode(n, 1, state);
      if (decoded) nodes.push(decoded);
    }
  }
  const dock: WidgetNode[] = [];
  const dockState = { count: 0, maxNodes: BLOCK_MAX_DOCK_NODES };
  if (Array.isArray(raw.dock)) {
    for (const n of raw.dock) {
      const decoded = decodeWidgetNode(n, 1, dockState);
      if (decoded) dock.push(decoded);
    }
  }
  return {
    id,
    plugin,
    kind,
    title: sanitizeWidgetText(raw.title, false, WIDGET_MAX_TITLE_BYTES) || kind,
    icon: parseWidgetIcon(raw.icon),
    pane: asPaneId(raw.pane),
    nodes,
    dock,
    updated_seq: asNonNegInt(raw.updated_seq, 0),
  };
}

export function buildBlockEventRequest(invoke: BlockEventInvoke): {
  Ext: { method: "blocks.event"; params: string };
} {
  const payload: Record<string, unknown> = {
    id: invoke.id,
    kind: invoke.kind,
  };
  if (invoke.control_id) payload.control_id = invoke.control_id;
  if (invoke.value !== undefined && invoke.value !== null) payload.value = invoke.value;
  if (invoke.row_id) payload.row_id = invoke.row_id;
  if (invoke.tab_id) payload.tab_id = invoke.tab_id;
  return {
    Ext: {
      method: "blocks.event",
      params: JSON.stringify(payload),
    },
  };
}

export function buildBlockKeyRequest(
  id: string,
  key: string,
  modifiers: string[] = [],
): { Ext: { method: "blocks.key"; params: string } } {
  return {
    Ext: {
      method: "blocks.key",
      params: JSON.stringify({ id, key, modifiers }),
    },
  };
}

export class WidgetClientStore {
  private badges: BadgeInfo[] = [];
  private panels: PanelInfo[] = [];
  private seq = 0;

  clear() {
    this.badges = [];
    this.panels = [];
    this.seq = 0;
  }

  get sequence(): number {
    return this.seq;
  }

  applySnapshot(snapshot: WidgetsSnapshot) {
    this.badges = [...snapshot.badges].sort(compareWidgetEntry);
    this.panels = [...snapshot.panels].sort(compareWidgetEntry);
    this.seq = snapshot.seq;
  }

  allBadges(): readonly BadgeInfo[] {
    return this.badges;
  }

  allPanels(): readonly PanelInfo[] {
    return this.panels;
  }

  badgesForPane(pane: number, target?: "sidebar" | "header"): BadgeInfo[] {
    const out = this.badges.filter((b) => {
      if (b.pane !== pane) return false;
      if (target === "sidebar") return b.target !== "header";
      if (target === "header") return b.target !== "sidebar";
      return true;
    });
    return out.slice(0, WIDGET_MAX_BADGES_PER_PANE);
  }

  badgesForTab(paneIds: number[], target: "sidebar" | "header" = "sidebar"): BadgeInfo[] {
    if (paneIds.length === 0) return [];
    const set = new Set(paneIds);
    const out = this.badges.filter((b) => {
      if (b.pane === null || !set.has(b.pane)) return false;
      if (target === "sidebar") return b.target !== "header";
      return b.target !== "sidebar";
    });
    return out.slice(0, WIDGET_MAX_BADGES_PER_PANE);
  }

  globalBadges(): BadgeInfo[] {
    return this.badges.filter((b) => b.pane === null).slice(0, WIDGET_MAX_GLOBAL_BADGES);
  }

  panelsForPane(pane: number | null): PanelInfo[] {
    const scoped: PanelInfo[] = [];
    const global: PanelInfo[] = [];
    for (const p of this.panels) {
      if (pane !== null && p.pane === pane) {
        if (scoped.length < WIDGET_MAX_PANELS_PER_PANE) scoped.push(p);
      } else if (p.pane === null) {
        if (global.length < WIDGET_MAX_GLOBAL_PANELS) global.push(p);
      }
    }
    return [...scoped, ...global].sort(compareWidgetEntry);
  }
}

// MARK: - Strictly Text-Only Safe Markdown & Widget DOM Renderer

function findClosingInlineDelimiter(text: string, from: number, marker: string): number {
  let i = from;
  while (i < text.length) {
    if (text[i] === "\\") {
      i += 2;
      continue;
    }
    if (text[i] === "`") {
      let tickEnd = i;
      while (tickEnd < text.length && text[tickEnd] === "`") tickEnd++;
      const tickLen = tickEnd - i;
      const closeTick = text.indexOf("`".repeat(tickLen), tickEnd);
      i = closeTick >= 0 ? closeTick + tickLen : text.length;
      continue;
    }
    if (text.startsWith(marker, i)) {
      if (marker === "_" && isWordBoundaryChar(text[i + 1])) {
        i++;
        continue;
      }
      return i;
    }
    i++;
  }
  return -1;
}

function isWordBoundaryChar(ch: string | undefined): boolean {
  if (!ch) return false;
  return /[a-zA-Z0-9]/.test(ch);
}

function parseMarkdownLinkAt(
  text: string,
  start: number,
): { label: string; href: string; end: number } | null {
  if (text[start] !== "[") return null;
  let i = start + 1;
  let labelEnd = -1;
  while (i < text.length) {
    const ch = text[i];
    if (ch === "\\") {
      i += 2;
      continue;
    }
    if (ch === "[") return null;
    if (ch === "]") {
      labelEnd = i;
      break;
    }
    i++;
  }
  if (labelEnd < 0 || text[labelEnd + 1] !== "(") return null;
  let p = labelEnd + 2;
  let depth = 1;
  let closeParen = -1;
  while (p < text.length) {
    const ch = text[p];
    if (ch === "\\") {
      p += 2;
      continue;
    }
    if (ch === "(") depth++;
    else if (ch === ")") {
      depth--;
      if (depth === 0) {
        closeParen = p;
        break;
      }
    }
    p++;
  }
  if (closeParen < 0) return null;
  const label = text.slice(start + 1, labelEnd);
  const href = text.slice(labelEnd + 2, closeParen);
  return { label, href, end: closeParen + 1 };
}

function appendInlineMarkdown(
  parent: HTMLElement | DocumentFragment,
  text: string,
  depth = 0,
): void {
  if (!text) return;
  if (depth > 4) {
    parent.append(document.createTextNode(text));
    return;
  }
  let buf = "";
  const flush = () => {
    if (buf) {
      parent.append(document.createTextNode(buf));
      buf = "";
    }
  };
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    if (ch === "\\" && i + 1 < text.length) {
      buf += text[i + 1];
      i += 2;
      continue;
    }
    if (ch === "`") {
      let tickEnd = i;
      while (tickEnd < text.length && text[tickEnd] === "`") tickEnd++;
      const tickCount = tickEnd - i;
      const needle = "`".repeat(tickCount);
      const close = text.indexOf(needle, tickEnd);
      if (close >= 0) {
        flush();
        const code = document.createElement("code");
        code.className = "widget-md-code";
        code.textContent = text.slice(tickEnd, close);
        parent.append(code);
        i = close + tickCount;
        continue;
      }
    }
    if (ch === "[") {
      const link = parseMarkdownLinkAt(text, i);
      if (link) {
        flush();
        const safeUrl = validateSafeWidgetUrl(link.href);
        if (safeUrl) {
          const a = document.createElement("a");
          a.className = "widget-md-link";
          a.href = safeUrl;
          a.target = "_blank";
          a.rel = "noopener noreferrer";
          a.textContent = link.label;
          parent.append(a);
        } else {
          parent.append(document.createTextNode(text.slice(i, link.end)));
        }
        i = link.end;
        continue;
      }
    }
    if (text.startsWith("**", i)) {
      const close = findClosingInlineDelimiter(text, i + 2, "**");
      if (close > i + 2) {
        flush();
        const strong = document.createElement("strong");
        appendInlineMarkdown(strong, text.slice(i + 2, close), depth + 1);
        parent.append(strong);
        i = close + 2;
        continue;
      }
    }
    if (ch === "*" && text[i + 1] !== "*" && !/\s/.test(text[i + 1] ?? "")) {
      const close = findClosingInlineDelimiter(text, i + 1, "*");
      if (close > i + 1 && !/\s/.test(text[close - 1] ?? "")) {
        flush();
        const em = document.createElement("em");
        appendInlineMarkdown(em, text.slice(i + 1, close), depth + 1);
        parent.append(em);
        i = close + 1;
        continue;
      }
    }
    if (
      ch === "_" &&
      text[i + 1] !== "_" &&
      !isWordBoundaryChar(text[i - 1]) &&
      !/\s/.test(text[i + 1] ?? "")
    ) {
      const close = findClosingInlineDelimiter(text, i + 1, "_");
      if (close > i + 1 && !/\s/.test(text[close - 1] ?? "")) {
        flush();
        const em = document.createElement("em");
        appendInlineMarkdown(em, text.slice(i + 1, close), depth + 1);
        parent.append(em);
        i = close + 1;
        continue;
      }
    }
    buf += ch;
    i++;
  }
  flush();
}

const LIST_ITEM_RE = /^\s*[-*]\s+(\S.*)$/;
const HEADING_RE = /^(#{1,6})\s+(\S.*)$/;

export function renderSafeMarkdown(rawText: string): DocumentFragment {
  const frag = document.createDocumentFragment();
  const safe = sanitizeWidgetText(rawText, true, WIDGET_MAX_MARKDOWN_BYTES);
  const lines = safe.split("\n");
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();
    if (!trimmed) {
      i++;
      continue;
    }
    const headingMatch = HEADING_RE.exec(trimmed);
    if (headingMatch) {
      const h3 = document.createElement("h3");
      h3.className = `widget-md-h widget-md-h${Math.min(3, headingMatch[1].length)}`;
      appendInlineMarkdown(h3, headingMatch[2]);
      frag.append(h3);
      i++;
      continue;
    }
    if (LIST_ITEM_RE.test(line)) {
      const ul = document.createElement("ul");
      ul.className = "widget-md-list";
      while (i < lines.length) {
        const listMatch = LIST_ITEM_RE.exec(lines[i]);
        if (!listMatch) break;
        const li = document.createElement("li");
        appendInlineMarkdown(li, listMatch[1]);
        ul.append(li);
        i++;
      }
      frag.append(ul);
      continue;
    }
    const paraLines: string[] = [];
    while (i < lines.length) {
      const cur = lines[i];
      const curTrim = cur.trim();
      if (!curTrim || HEADING_RE.test(curTrim) || LIST_ITEM_RE.test(cur)) {
        break;
      }
      paraLines.push(cur);
      i++;
    }
    if (paraLines.length === 0) {
      i++;
      continue;
    }
    const p = document.createElement("p");
    p.className = "widget-md-p";
    appendInlineMarkdown(p, paraLines.join(" "));
    frag.append(p);
  }
  return frag;
}

export function renderBadgePill(badge: BadgeInfo): HTMLElement {
  const pill = document.createElement("span");
  pill.className = `widget-badge-pill tone-${badge.tone}`;
  pill.dataset.plugin = badge.plugin;
  pill.dataset.badgeId = badge.id;
  if (badge.tooltip) pill.title = badge.tooltip;
  else if (badge.text) pill.title = badge.text;

  const glyph = widgetIconGlyph(badge.icon);
  if (glyph) {
    const iconEl = document.createElement("span");
    iconEl.className = "widget-badge-icon";
    iconEl.setAttribute("aria-hidden", "true");
    iconEl.textContent = glyph;
    pill.append(iconEl);
  }
  const textEl = document.createElement("span");
  textEl.className = "widget-badge-text";
  textEl.textContent = badge.text;
  pill.append(textEl);
  return pill;
}

export type PanelActionHandler = (
  invoke: PanelActionInvoke,
  node: Extract<WidgetNode, { kind: "button" }>,
) => void;

export type RenderPanelOptions = {
  onAction: PanelActionHandler;
  onBlockEvent?: (ev: BlockEventInvoke) => void;
  busyButtonIds?: ReadonlySet<string>;
  errorMessage?: string | null;
  inputDrafts?: Map<string, string>;
};

const SAFE_CODE_LANG_RE = /^[a-zA-Z0-9._+-]+$/;
const HUNK_HEADER_RE = /^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@/;
const MAX_INPUT_DRAFTS = 256;
const containerInputDrafts = new WeakMap<HTMLElement, Map<string, string>>();

function getContainerInputDrafts(container: HTMLElement): Map<string, string> {
  let map = containerInputDrafts.get(container);
  if (!map) {
    map = new Map();
    containerInputDrafts.set(container, map);
  }
  return map;
}

function setBoundedDraft(map: Map<string, string>, key: string, value: string): void {
  if (map.has(key)) map.delete(key);
  map.set(key, value);
  while (map.size > MAX_INPUT_DRAFTS) {
    const oldest = map.keys().next().value;
    if (oldest === undefined) break;
    map.delete(oldest);
  }
}

export function renderWidgetNode(
  node: WidgetNode,
  panel: PanelInfo,
  opts: RenderPanelOptions,
  depth = 1,
  state: { count: number; maxNodes?: number } = { count: 0 },
): HTMLElement | null {
  const maxNodes = state.maxNodes ?? WIDGET_MAX_NODES_PER_PANEL;
  const interactive = typeof opts.onBlockEvent === "function";
  if (depth > WIDGET_MAX_DEPTH || state.count >= maxNodes) {
    return null;
  }
  state.count += 1;

  switch (node.kind) {
    case "unknown":
      return null;

    case "section": {
      const sec = document.createElement("section");
      sec.className = "widget-section";
      if (node.title) {
        const title = document.createElement("div");
        title.className = "widget-section-title";
        title.textContent = node.title;
        sec.append(title);
      }
      const body = document.createElement("div");
      body.className = "widget-section-body";
      for (const child of node.children) {
        const el = renderWidgetNode(child, panel, opts, depth + 1, state);
        if (el) body.append(el);
      }
      sec.append(body);
      return sec;
    }

    case "row": {
      const row = document.createElement("div");
      row.className = "widget-row";
      for (const child of node.children) {
        const el = renderWidgetNode(child, panel, opts, depth + 1, state);
        if (el) row.append(el);
      }
      return row;
    }

    case "text": {
      const el = document.createElement("div");
      el.className = `widget-text tone-${node.tone} style-${node.style}${node.multiline ? " multiline" : ""}`;
      el.textContent = node.text;
      return el;
    }

    case "markdown": {
      const el = document.createElement("div");
      el.className = "widget-markdown";
      el.append(renderSafeMarkdown(node.text));
      return el;
    }

    case "key_value": {
      const row = document.createElement("div");
      row.className = "widget-kv";
      const k = document.createElement("span");
      k.className = "widget-kv-key";
      k.textContent = node.key;
      const v = document.createElement("span");
      v.className = `widget-kv-value tone-${node.tone}${node.monospace ? " mono" : ""}`;
      v.textContent = node.value;
      row.append(k, v);
      return row;
    }

    case "progress": {
      const max = Number.isFinite(node.max) && node.max > 0 ? node.max : 1.0;
      const val = Number.isFinite(node.value) && node.value >= 0 ? node.value : 0;
      const ratio = Math.min(1, Math.max(0, val / max));
      const pct = Math.round(ratio * 100);

      const wrap = document.createElement("div");
      wrap.className = `widget-progress style-${node.style} tone-${node.tone}`;

      if (node.style === "ring") {
        const ring = document.createElement("div");
        ring.className = "widget-progress-ring";
        ring.setAttribute("role", "progressbar");
        ring.setAttribute("aria-valuemin", "0");
        ring.setAttribute("aria-valuemax", String(max));
        ring.setAttribute("aria-valuenow", String(val));
        if (node.label) ring.setAttribute("aria-label", node.label);
        ring.style.setProperty("--widget-progress", `${pct}%`);
        const inner = document.createElement("span");
        inner.className = "widget-progress-ring-pct";
        inner.textContent = `${pct}%`;
        ring.append(inner);
        wrap.append(ring);

        if (node.label || node.sublabel) {
          const meta = document.createElement("div");
          meta.className = "widget-progress-meta";
          if (node.label) {
            const lbl = document.createElement("div");
            lbl.className = "widget-progress-label";
            lbl.textContent = node.label;
            meta.append(lbl);
          }
          if (node.sublabel) {
            const sub = document.createElement("div");
            sub.className = "widget-progress-sublabel";
            sub.textContent = node.sublabel;
            meta.append(sub);
          }
          wrap.append(meta);
        }
      } else {
        if (node.label || node.sublabel) {
          const head = document.createElement("div");
          head.className = "widget-progress-bar-head";
          if (node.label) {
            const lbl = document.createElement("span");
            lbl.className = "widget-progress-label";
            lbl.textContent = node.label;
            head.append(lbl);
          }
          if (node.sublabel) {
            const sub = document.createElement("span");
            sub.className = "widget-progress-sublabel";
            sub.textContent = node.sublabel;
            head.append(sub);
          }
          wrap.append(head);
        }
        const track = document.createElement("div");
        track.className = "widget-progress-track";
        track.setAttribute("role", "progressbar");
        track.setAttribute("aria-valuemin", "0");
        track.setAttribute("aria-valuemax", String(max));
        track.setAttribute("aria-valuenow", String(val));
        if (node.label) track.setAttribute("aria-label", node.label);
        const fill = document.createElement("div");
        fill.className = "widget-progress-fill";
        fill.style.width = `${pct}%`;
        track.append(fill);
        wrap.append(track);
      }

      return wrap;
    }

    case "list": {
      const box = document.createElement("div");
      box.className = "widget-list";
      if (node.title) {
        const title = document.createElement("div");
        title.className = "widget-list-title";
        title.textContent = node.title;
        box.append(title);
      }
      if (node.items.length === 0) {
        const empty = document.createElement("div");
        empty.className = "widget-list-empty";
        empty.textContent = node.empty_text ?? "No items.";
        box.append(empty);
        return box;
      }
      const ul = document.createElement("ul");
      ul.className = "widget-list-items";
      for (const item of node.items.slice(0, WIDGET_MAX_LIST_ITEMS)) {
        if (state.count >= maxNodes) break;
        state.count += 1;
        const li = document.createElement("li");
        const isSelectable = interactive && Boolean(item.id);
        li.className = isSelectable ? "widget-list-item selectable" : "widget-list-item";
        if (item.id) li.dataset.itemId = item.id;
        if (isSelectable && item.id) {
          const itemId = item.id;
          li.tabIndex = 0;
          li.setAttribute("tabindex", "0");
          li.setAttribute("role", "button");
          const selectItem = () => {
            opts.onBlockEvent?.({ id: panel.id, kind: "list_select", row_id: itemId });
          };
          li.onclick = selectItem;
          li.onkeydown = (e: KeyboardEvent) => {
            if (e.key === "Enter" || e.key === " ") {
              e.preventDefault();
              selectItem();
            }
          };
        }

        const glyph = widgetIconGlyph(item.icon);
        if (glyph) {
          const iconEl = document.createElement("span");
          iconEl.className = `widget-list-icon tone-${item.tone}`;
          iconEl.setAttribute("aria-hidden", "true");
          iconEl.textContent = glyph;
          li.append(iconEl);
        }

        const main = document.createElement("div");
        main.className = "widget-list-main";
        const title = document.createElement("div");
        title.className = "widget-list-item-title";
        title.textContent = item.title;
        main.append(title);
        if (item.subtitle) {
          const sub = document.createElement("div");
          sub.className = "widget-list-item-subtitle";
          sub.textContent = item.subtitle;
          main.append(sub);
        }
        li.append(main);

        if (item.badge) {
          const badge = document.createElement("span");
          badge.className = `widget-badge-pill tone-${item.tone}`;
          badge.textContent = item.badge;
          li.append(badge);
        }

        ul.append(li);
      }
      box.append(ul);
      return box;
    }

    case "button": {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `widget-btn style-${node.style}`;
      btn.dataset.buttonId = node.id;
      const busy = opts.busyButtonIds?.has(node.id) ?? false;
      btn.disabled = node.disabled || busy;

      const glyph = widgetIconGlyph(node.icon);
      if (glyph) {
        const iconEl = document.createElement("span");
        iconEl.className = "widget-btn-icon";
        iconEl.setAttribute("aria-hidden", "true");
        iconEl.textContent = glyph;
        btn.append(iconEl);
      }
      const lbl = document.createElement("span");
      lbl.textContent = node.label;
      btn.append(lbl);

      btn.onclick = () => {
        if (btn.disabled) return;
        opts.onAction(
          {
            plugin: panel.plugin,
            panel_id: panel.id,
            button_id: node.id,
            pane: panel.pane,
          },
          node,
        );
      };
      return btn;
    }

    case "table": {
      const wrap = document.createElement("div");
      wrap.className = "widget-table-wrap";
      const table = document.createElement("table");
      table.className = "widget-table";
      const cols = node.columns.slice(0, WIDGET_MAX_TABLE_COLUMNS);
      const weights = cols.map((col) =>
        typeof col.width_weight === "number" && Number.isFinite(col.width_weight) && col.width_weight > 0
          ? col.width_weight
          : null,
      );
      if (weights.some((w) => w !== null) && cols.length > 0) {
        const resolved = weights.map((w) => w ?? 1);
        const maxW = Math.max(...resolved);
        // Scale down by maxW so even huge finite weights sum without overflowing to Infinity.
        const scaled = resolved.map((w) => w / maxW);
        const total = scaled.reduce((acc, w) => acc + w, 0);
        if (Number.isFinite(total) && total > 0) {
          table.className = "widget-table weighted";
          const colgroup = document.createElement("colgroup");
          for (const w of scaled) {
            const colEl = document.createElement("col");
            const pct = Math.min(100, Math.max(0, (w / total) * 100));
            colEl.style.width = `${pct.toFixed(2)}%`;
            colgroup.append(colEl);
          }
          table.append(colgroup);
        }
      }
      const thead = document.createElement("thead");
      const hrow = document.createElement("tr");
      for (const col of cols) {
        const th = document.createElement("th");
        th.className = `align-${col.align}`;
        th.textContent = col.label;
        hrow.append(th);
      }
      thead.append(hrow);
      table.append(thead);

      const tbody = document.createElement("tbody");
      if (node.rows.length === 0) {
        const tr = document.createElement("tr");
        const td = document.createElement("td");
        td.colSpan = Math.max(1, cols.length);
        td.className = "widget-table-empty";
        td.textContent = node.empty_text ?? "No rows.";
        tr.append(td);
        tbody.append(tr);
      } else {
        for (const row of node.rows.slice(0, WIDGET_MAX_TABLE_ROWS)) {
          if (state.count >= maxNodes) break;
          state.count += 1;
          const tr = document.createElement("tr");
          const isSelected = Boolean(row.id && row.id === node.selected_row);
          const isSelectable = interactive && node.selectable && Boolean(row.id);
          tr.className = `tone-${row.tone}${isSelected ? " selected" : ""}${isSelectable ? " selectable" : ""}`;
          if (row.id) tr.dataset.rowId = row.id;
          for (let i = 0; i < cols.length; i++) {
            const td = document.createElement("td");
            td.className = `align-${cols[i].align}`;
            td.textContent = row.cells[i] ?? "";
            tr.append(td);
          }
          if (isSelectable && row.id) {
            const rid = row.id;
            const tableId = node.id;
            tr.tabIndex = 0;
            tr.setAttribute("tabindex", "0");
            tr.setAttribute("role", "button");
            tr.setAttribute("aria-selected", String(isSelected));
            const selectRow = () => {
              const ev: BlockEventInvoke = {
                id: panel.id,
                kind: "table_select",
                row_id: rid,
              };
              if (tableId) ev.control_id = tableId;
              opts.onBlockEvent?.(ev);
            };
            tr.onclick = selectRow;
            tr.onkeydown = (e: KeyboardEvent) => {
              if (e.key === "Enter" || e.key === " ") {
                e.preventDefault();
                selectRow();
              }
            };
          }
          tbody.append(tr);
        }
      }
      table.append(tbody);
      wrap.append(table);
      return wrap;
    }

    case "tabs": {
      const bar = document.createElement("div");
      bar.className = "widget-tabs";
      if (interactive) bar.setAttribute("role", "tablist");
      bar.dataset.tabsId = node.id;
      for (const tab of node.tabs.slice(0, WIDGET_MAX_TABS)) {
        if (state.count >= maxNodes) break;
        state.count += 1;
        const active = tab.id === node.active;
        const item = interactive
          ? document.createElement("button")
          : document.createElement("span");
        if (interactive) {
          const btn = item as HTMLButtonElement;
          btn.type = "button";
          btn.setAttribute("role", "tab");
          btn.setAttribute("aria-selected", String(active));
          btn.onclick = () => {
            opts.onBlockEvent?.({ id: panel.id, kind: "tab", control_id: node.id, tab_id: tab.id });
          };
        }
        item.className = `widget-tab${active ? " active" : ""}${interactive ? "" : " readonly"}`;
        item.dataset.tabId = tab.id;
        const glyph = widgetIconGlyph(tab.icon);
        if (glyph) {
          const iconEl = document.createElement("span");
          iconEl.className = "widget-tab-icon";
          iconEl.setAttribute("aria-hidden", "true");
          iconEl.textContent = glyph;
          item.append(iconEl);
        }
        const lbl = document.createElement("span");
        lbl.textContent = tab.label;
        item.append(lbl);
        if (tab.badge) {
          const badge = document.createElement("span");
          badge.className = "widget-tab-badge";
          badge.textContent = tab.badge;
          item.append(badge);
        }
        bar.append(item);
      }
      return bar;
    }

    case "code": {
      const box = document.createElement("div");
      box.className = "widget-code";
      const safeLang = node.lang && SAFE_CODE_LANG_RE.test(node.lang) ? node.lang : null;
      if (safeLang) {
        const hdr = document.createElement("div");
        hdr.className = "widget-code-lang";
        hdr.textContent = safeLang;
        box.append(hdr);
      }
      const pre = document.createElement("pre");
      const code = document.createElement("code");
      if (safeLang) code.className = `lang-${safeLang}`;
      if (node.start_line !== null && Number.isFinite(node.start_line) && node.start_line >= 0) {
        const lines = node.text.split("\n");
        const base = Math.trunc(node.start_line);
        for (let i = 0; i < lines.length; i += 1) {
          const row = document.createElement("span");
          row.className = "widget-code-line";
          const ln = document.createElement("span");
          ln.className = "widget-code-lineno";
          ln.setAttribute("aria-hidden", "true");
          ln.textContent = String(base + i);
          const content = document.createElement("span");
          content.className = "widget-code-text";
          content.textContent = lines[i];
          row.append(ln, content);
          code.append(row);
          if (i + 1 < lines.length) code.append(document.createTextNode("\n"));
        }
      } else {
        code.textContent = node.text;
      }
      pre.append(code);
      box.append(pre);
      return box;
    }

    case "diff": {
      const box = document.createElement("div");
      box.className = "widget-diff";
      if (node.path) {
        const hdr = document.createElement("div");
        hdr.className = "widget-diff-path";
        hdr.textContent = node.path;
        box.append(hdr);
      }
      const lines = node.text.split("\n");
      const limit = Math.min(lines.length, WIDGET_MAX_DIFF_LINES);
      let inHunk = false;
      let oldRem = 0;
      let newRem = 0;
      for (let i = 0; i < limit; i++) {
        const line = lines[i];
        const el = document.createElement("div");
        let cls = "widget-diff-line";
        if (line.startsWith("@@")) {
          cls += " hunk";
          inHunk = true;
          const m = HUNK_HEADER_RE.exec(line);
          if (m) {
            oldRem = m[1] === undefined ? 1 : Number(m[1]);
            newRem = m[2] === undefined ? 1 : Number(m[2]);
          } else {
            oldRem = Infinity;
            newRem = Infinity;
          }
        } else if (line.startsWith("diff --git ")) {
          inHunk = false;
          oldRem = 0;
          newRem = 0;
        } else if (inHunk) {
          if (line.startsWith("+")) {
            cls += " add";
            if (Number.isFinite(newRem)) newRem -= 1;
          } else if (line.startsWith("-")) {
            cls += " del";
            if (Number.isFinite(oldRem)) oldRem -= 1;
          } else if (!line.startsWith("\\")) {
            if (Number.isFinite(oldRem)) oldRem -= 1;
            if (Number.isFinite(newRem)) newRem -= 1;
          }
          if (Number.isFinite(oldRem) && Number.isFinite(newRem) && oldRem <= 0 && newRem <= 0) {
            inHunk = false;
          }
        } else if (
          !line.startsWith("+++") &&
          !line.startsWith("---") &&
          !line.startsWith("index ")
        ) {
          if (line.startsWith("+")) cls += " add";
          else if (line.startsWith("-")) cls += " del";
        }
        el.className = cls;
        el.textContent = line || " ";
        box.append(el);
      }
      if (lines.length > limit) {
        const remaining = lines.length - limit;
        const trunc = document.createElement("div");
        trunc.className = "widget-diff-truncated";
        trunc.textContent = `… ${remaining} more line${remaining === 1 ? "" : "s"} truncated`;
        box.append(trunc);
      }
      return box;
    }

    case "stats": {
      const grid = document.createElement("div");
      grid.className = "widget-stats";
      for (const item of node.items.slice(0, WIDGET_MAX_STATS)) {
        if (state.count >= maxNodes) break;
        state.count += 1;
        const card = document.createElement("div");
        card.className = `widget-stat-card tone-${item.tone}`;
        const labelRow = document.createElement("div");
        labelRow.className = "widget-stat-label-row";
        const glyph = widgetIconGlyph(item.icon);
        if (glyph) {
          const iconEl = document.createElement("span");
          iconEl.className = `widget-stat-icon tone-${item.tone}`;
          iconEl.setAttribute("aria-hidden", "true");
          iconEl.textContent = glyph;
          labelRow.append(iconEl);
        }
        const label = document.createElement("div");
        label.className = "widget-stat-label";
        label.textContent = item.label;
        labelRow.append(label);
        const valRow = document.createElement("div");
        valRow.className = "widget-stat-value-row";
        const val = document.createElement("span");
        val.className = "widget-stat-value";
        val.textContent = item.value;
        valRow.append(val);
        if (item.delta) {
          const delta = document.createElement("span");
          delta.className = `widget-stat-delta tone-${item.tone}`;
          delta.textContent = item.delta;
          valRow.append(delta);
        }
        card.append(labelRow, valRow);
        grid.append(card);
      }
      return grid;
    }

    case "badge": {
      const pill = document.createElement("span");
      pill.className = `widget-badge-pill tone-${node.tone}`;
      const glyph = widgetIconGlyph(node.icon);
      if (glyph) {
        const iconEl = document.createElement("span");
        iconEl.className = "widget-badge-icon";
        iconEl.setAttribute("aria-hidden", "true");
        iconEl.textContent = glyph;
        pill.append(iconEl);
      }
      const txt = document.createElement("span");
      txt.textContent = node.text;
      pill.append(txt);
      return pill;
    }

    case "input": {
      if (!interactive) {
        const display = document.createElement("div");
        display.className = node.value
          ? "widget-input-readonly"
          : "widget-input-readonly placeholder";
        display.dataset.inputId = node.id;
        display.textContent = node.value || node.placeholder || "";
        return display;
      }
      const form = document.createElement("form");
      form.className = "widget-input-row";
      const input = document.createElement("input");
      input.type = "text";
      input.className = "widget-input";
      input.dataset.inputId = node.id;
      const draftKey = `${panelSelectionKey(panel)}\0${node.id}`;
      const drafts = opts.inputDrafts;
      input.value = drafts?.has(draftKey) ? drafts.get(draftKey)! : node.value;
      if (node.placeholder) input.placeholder = node.placeholder;
      input.setAttribute("aria-label", node.placeholder || node.submit_label || node.id);
      input.oninput = () => {
        if (drafts) setBoundedDraft(drafts, draftKey, input.value);
      };
      form.append(input);
      if (node.submit_label) {
        const submit = document.createElement("button");
        submit.type = "submit";
        submit.className = "widget-btn style-primary";
        submit.textContent = node.submit_label;
        form.append(submit);
      }
      form.onsubmit = (e) => {
        e.preventDefault();
        const clean = sanitizeWidgetText(input.value, false, WIDGET_MAX_INPUT_BYTES);
        drafts?.delete(draftKey);
        opts.onBlockEvent?.({ id: panel.id, kind: "input", control_id: node.id, value: clean });
      };
      return form;
    }
  }
}

export function renderPluginBlock(
  container: HTMLElement,
  block: BlockInfo,
  opts: RenderPanelOptions,
): void {
  const pseudoPanel: PanelInfo = {
    plugin: block.plugin,
    id: block.id,
    pane: block.pane,
    title: block.title,
    icon: block.icon,
    order: 0,
    nodes: block.nodes,
    updated_seq: block.updated_seq,
  };
  const inputDrafts = opts.inputDrafts ?? getContainerInputDrafts(container);
  const blockOpts: RenderPanelOptions = {
    ...opts,
    inputDrafts,
    onAction: (req, node) => {
      if (opts.onBlockEvent) {
        opts.onBlockEvent({ id: block.id, kind: "button", control_id: req.button_id });
      } else {
        opts.onAction(req, node);
      }
    },
  };
  const body = document.createElement("div");
  body.className = "widget-block-body";
  const bodyState = { count: 0, maxNodes: BLOCK_MAX_NODES };
  for (const node of block.nodes) {
    const el = renderWidgetNode(node, pseudoPanel, blockOpts, 1, bodyState);
    if (el) body.append(el);
  }
  const parts: HTMLElement[] = [body];
  if (block.dock.length > 0) {
    const dock = document.createElement("div");
    dock.className = "widget-block-dock";
    const dockState = { count: 0, maxNodes: BLOCK_MAX_DOCK_NODES };
    for (const node of block.dock) {
      const el = renderWidgetNode(node, pseudoPanel, blockOpts, 1, dockState);
      if (el) dock.append(el);
    }
    parts.push(dock);
  }
  container.replaceChildren(...parts);
}

export function renderPluginPanel(
  container: HTMLElement,
  panel: PanelInfo,
  opts: RenderPanelOptions,
): void {
  const head = document.createElement("div");
  head.className = "widget-panel-head";

  const titleWrap = document.createElement("div");
  titleWrap.className = "widget-panel-title-wrap";
  const glyph = widgetIconGlyph(panel.icon);
  if (glyph) {
    const iconEl = document.createElement("span");
    iconEl.className = "widget-panel-icon";
    iconEl.setAttribute("aria-hidden", "true");
    iconEl.textContent = glyph;
    titleWrap.append(iconEl);
  }
  const titleEl = document.createElement("span");
  titleEl.className = "widget-panel-title";
  titleEl.textContent = panel.title;
  titleWrap.append(titleEl);

  const scopeEl = document.createElement("span");
  scopeEl.className = "widget-panel-scope";
  scopeEl.textContent = panel.pane !== null ? `Pane ${panel.pane}` : "Global";

  head.append(titleWrap, scopeEl);

  const body = document.createElement("div");
  body.className = "widget-panel-body";

  if (opts.errorMessage) {
    const err = document.createElement("div");
    err.className = "widget-panel-error";
    err.setAttribute("role", "alert");
    err.textContent = opts.errorMessage;
    body.append(err);
  }

  const inputDrafts = opts.inputDrafts ?? getContainerInputDrafts(container);
  const panelOpts: RenderPanelOptions = { ...opts, inputDrafts };
  const state = { count: 0 };
  let renderedCount = 0;
  for (const node of panel.nodes) {
    const el = renderWidgetNode(node, panel, panelOpts, 1, state);
    if (el) {
      body.append(el);
      renderedCount++;
    }
  }

  if (renderedCount === 0) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "No items to display.";
    body.append(empty);
  }

  container.replaceChildren(head, body);
}

export type ReconcilePluginTabsParams = {
  tabsStrip: HTMLElement;
  closeBtn: HTMLElement | null;
  tabButtons: Map<string, HTMLButtonElement>;
  panels: readonly PanelInfo[];
  inspectorTab: "tasks" | "diff" | "plugin";
  activeKey: string | null;
  onSelectPanel: (key: string) => void;
};

function findChildByClass(el: HTMLElement, className: string): HTMLElement | null {
  for (let i = 0; i < el.children.length; i++) {
    const child = el.children[i] as HTMLElement;
    if (child.className === className) return child;
  }
  return null;
}

export function reconcilePluginInspectorTabs(params: ReconcilePluginTabsParams): {
  activeTabId: string | null;
} {
  const { tabsStrip, closeBtn, tabButtons, panels, inspectorTab, activeKey, onSelectPanel } = params;
  const prevActiveEl = typeof document !== "undefined" ? document.activeElement : null;
  let focusedBtn: HTMLButtonElement | null = null;
  if (prevActiveEl) {
    for (const btn of tabButtons.values()) {
      if (btn === prevActiveEl) {
        focusedBtn = btn;
        break;
      }
    }
  }

  const desiredKeys = new Set<string>();
  for (const panel of panels) {
    desiredKeys.add(panelSelectionKey(panel));
  }

  for (const [key, btn] of tabButtons) {
    if (!desiredKeys.has(key)) {
      if (btn === focusedBtn) focusedBtn = null;
      btn.remove();
      tabButtons.delete(key);
    }
  }

  let activeTabId: string | null = null;
  const orderedButtons: HTMLButtonElement[] = [];

  for (let idx = 0; idx < panels.length; idx++) {
    const panel = panels[idx];
    const key = panelSelectionKey(panel);
    const selectedTab = inspectorTab === "plugin" && key === activeKey;
    const tabId = `inspector-tab-plugin-${idx}`;

    let tabBtn = tabButtons.get(key);
    if (!tabBtn) {
      tabBtn = document.createElement("button");
      tabBtn.type = "button";
      tabBtn.className = "inspector-tab inspector-tab-plugin";
      tabBtn.setAttribute("role", "tab");
      tabBtn.setAttribute("aria-controls", "plugin-panel");
      tabBtn.dataset.panelKey = key;
      tabBtn.onclick = () => onSelectPanel(key);
      tabButtons.set(key, tabBtn);
    }

    if (tabBtn.id !== tabId) tabBtn.id = tabId;
    tabBtn.setAttribute("aria-selected", String(selectedTab));
    if (tabBtn.title !== panel.title) tabBtn.title = panel.title;

    let lbl = findChildByClass(tabBtn, "widget-tab-label");
    if (!lbl) {
      lbl = document.createElement("span");
      lbl.className = "widget-tab-label";
      tabBtn.append(lbl);
    }
    if (lbl.textContent !== panel.title) {
      lbl.textContent = panel.title;
    }

    const glyph = widgetIconGlyph(panel.icon);
    let iconSpan = findChildByClass(tabBtn, "widget-tab-icon");
    if (glyph) {
      if (!iconSpan) {
        iconSpan = document.createElement("span");
        iconSpan.className = "widget-tab-icon";
        iconSpan.setAttribute("aria-hidden", "true");
        tabBtn.insertBefore(iconSpan, lbl);
      }
      if (iconSpan.textContent !== glyph) {
        iconSpan.textContent = glyph;
      }
    } else if (iconSpan) {
      iconSpan.remove();
    }

    if (selectedTab) activeTabId = tabId;
    orderedButtons.push(tabBtn);
  }

  let anchor: Node | null = closeBtn && closeBtn.parentNode === tabsStrip ? closeBtn : null;
  for (let i = orderedButtons.length - 1; i >= 0; i--) {
    const tabBtn = orderedButtons[i];
    if (tabBtn.parentNode !== tabsStrip || tabBtn.nextSibling !== anchor) {
      tabsStrip.insertBefore(tabBtn, anchor);
    }
    anchor = tabBtn;
  }

  if (focusedBtn && typeof document !== "undefined" && document.activeElement !== focusedBtn) {
    focusedBtn.focus();
  }

  return { activeTabId };
}
