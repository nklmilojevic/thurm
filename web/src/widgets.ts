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
export const WIDGET_RATE_BURST = 32;
export const WIDGET_RATE_PER_SEC = 10;

export type BadgeTone = "neutral" | "accent" | "success" | "warning" | "danger";
export type BadgeTarget = "both" | "sidebar" | "header";
export type TextStyle = "body" | "caption" | "mono";
export type ProgressStyle = "ring" | "bar";
export type ButtonStyle = "secondary" | "primary" | "destructive";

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
  "checkmark.circle": "✓",
  "checkmark.circle.fill": "✓",
  "checkmark": "✓",
  "exclamationmark.triangle": "⚠",
  "exclamationmark.triangle.fill": "⚠",
  "exclamationmark.circle": "!",
  "xmark.circle": "✕",
  "xmark.circle.fill": "✕",
  "plus.circle": "+",
  "plus": "+",
  "arrow.clockwise": "↻",
  "arrow.triangle.branch": "⎇",
  "doc.text": "▤",
  "waveform.path.ecg": "∿",
  "play.fill": "▶",
  "play": "▶",
  "stop.fill": "■",
  "trash": "✕",
  "terminal": ">_",
  "info.circle": "i",
  "gear": "⚙",
  "bolt": "⚡",
  "clock": "◷",
  "hammer": "⚒",
  "wrench": "⚙",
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
  state: { count: number },
): WidgetNode | null {
  if (depth > WIDGET_MAX_DEPTH) return null;
  if (state.count >= WIDGET_MAX_NODES_PER_PANEL) return null;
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
          if (state.count >= WIDGET_MAX_NODES_PER_PANEL) break;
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
  busyButtonIds?: ReadonlySet<string>;
  errorMessage?: string | null;
};

export function renderWidgetNode(
  node: WidgetNode,
  panel: PanelInfo,
  opts: RenderPanelOptions,
  depth = 1,
  state: { count: number } = { count: 0 },
): HTMLElement | null {
  if (depth > WIDGET_MAX_DEPTH || state.count >= WIDGET_MAX_NODES_PER_PANEL) {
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
        if (state.count >= WIDGET_MAX_NODES_PER_PANEL) break;
        state.count += 1;
        const li = document.createElement("li");
        li.className = "widget-list-item";
        if (item.id) li.dataset.itemId = item.id;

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
  }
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

  const state = { count: 0 };
  let renderedCount = 0;
  for (const node of panel.nodes) {
    const el = renderWidgetNode(node, panel, opts, 1, state);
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
