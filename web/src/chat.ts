import { validateHttpUrl } from "./links";

export const SUPPORTED_AGENT_KINDS = new Set(["claude", "codex", "pi", "agy", "opencode"]);
export const AGENT_MEDIA_MAX_BYTES = 24 * 1024 * 1024;
export const AGENT_MEDIA_CHUNK_DEFAULT = 256 * 1024;
export const MAX_CHAT_ITEMS = 1500;
export const LONG_PROMPT_LINE_LIMIT = 8;
export const LONG_PROMPT_CHAR_LIMIT = 600;
export const LONG_PROMPT_PREVIEW_LINES = 6;
export const DEFAULT_PROMPT_TIMEOUT_MS = 10_000;

export function normalizePromptText(text: string): string {
  return text.replace(/\r\n?/g, "\n");
}

export const ALLOWED_MEDIA_MIMES = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
  "image/heic",
]);

export const ALLOWED_MEDIA_EXTS = new Set(["png", "jpg", "jpeg", "webp", "gif", "heic"]);

export type AgentMediaRef =
  | {
      Inline: {
        id: string;
        mime: string;
        width?: number | null;
        height?: number | null;
        byte_len: number;
        alt?: string | null;
      };
    }
  | {
      Path: {
        id: string;
        path: string;
        cwd?: string | null;
        mime?: string | null;
        alt?: string | null;
      };
    };

export type AgentItemKind =
  | { User: { text: string } }
  | { Assistant: { text: string } }
  | { Thinking: { text: string } }
  | { ToolCall: { call_id: string; name: string; summary: string; detail?: string | null; is_diff: boolean } }
  | { ToolResult: { call_id: string; name?: string | null; output: string; is_error: boolean; truncated: boolean } }
  | { Notice: { text: string; is_error: boolean } }
  | { Other: { label: string; text: string } };

export type AgentItem = {
  seq: number;
  timestamp_ms?: number | null;
  kind: AgentItemKind;
  attachments?: AgentMediaRef[];
};

export type AgentStreamSnapshot = {
  pane: number;
  supported: boolean;
  agent_kind?: string | null;
  session_id?: string | null;
  items: AgentItem[];
  has_more: boolean;
  total_items: number;
};

export type AgentStreamDelta = AgentStreamSnapshot & {
  reset: boolean;
};

export type AgentMediaChunk = {
  mime: string;
  data: number[];
  total_bytes: number;
  eof: boolean;
};

export type AgentPaneMeta = {
  id: number;
  title: string;
  cwd?: string | null;
  agent?: {
    status: string;
    name: string;
    kind?: string | null;
    permission?: number | null;
    message?: string | null;
    topic?: string | null;
  } | null;
  git?: {
    root: string;
    branch: string;
  } | null;
};

export type PendingPromptInfo = {
  pane: number;
  prompt: number;
  title: string;
  body: string;
  request?: string | null;
};

export type PathSearchItem = {
  text: string;
  kind: string;
  description?: string | null;
};

export type ChatTransport = {
  request: (req: unknown) => Promise<unknown>;
  capabilities: () => string[];
};

export function escapeHtml(raw: string): string {
  return raw
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

export function isAgentChatSupported(info: AgentPaneMeta | undefined, capabilities: string[]): boolean {
  if (!capabilities.includes("agent-stream")) return false;
  if (!info?.agent) return false;
  const kind = info.agent.kind?.trim().toLowerCase();
  if (!kind) return true;
  return SUPPORTED_AGENT_KINDS.has(kind);
}

export function isValidMediaId(id: string): boolean {
  return /^[A-Za-z0-9_-]{1,128}$/.test(id);
}

export function normalizeAllowedMime(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const base = raw.split(";", 1)[0].trim().toLowerCase();
  return ALLOWED_MEDIA_MIMES.has(base) ? base : null;
}

function cleanPathExtension(source: string): string | null {
  const trimmed = source.trim();
  if (!trimmed) return null;
  const noFrag = trimmed.split("#", 1)[0];
  const noQuery = noFrag.split("?", 1)[0];
  const lastSlash = Math.max(noQuery.lastIndexOf("/"), noQuery.lastIndexOf("\\"));
  const fileName = lastSlash >= 0 ? noQuery.slice(lastSlash + 1) : noQuery;
  const dot = fileName.lastIndexOf(".");
  if (dot <= 0 || dot === fileName.length - 1) return null;
  return fileName.slice(dot + 1).toLowerCase();
}

export function mimeForPathOrUrl(source: string): string | null {
  const ext = cleanPathExtension(source);
  switch (ext) {
    case "png":
      return "image/png";
    case "jpg":
    case "jpeg":
      return "image/jpeg";
    case "webp":
      return "image/webp";
    case "gif":
      return "image/gif";
    case "heic":
      return "image/heic";
    default:
      return null;
  }
}

export function isAllowedLocalImageSource(source: string): boolean {
  if (/[\u0000-\u001f\u007f]/.test(source)) return false;
  const trimmed = source.trim();
  if (!trimmed) return false;
  const lower = trimmed.toLowerCase();
  if (
    lower.startsWith("http://") ||
    lower.startsWith("https://") ||
    lower.startsWith("data:") ||
    lower.startsWith("javascript:") ||
    lower.startsWith("vbscript:") ||
    lower.startsWith("blob:")
  ) {
    return false;
  }
  if (lower.startsWith("file://") && trimmed.slice(7).trim().length === 0) {
    return false;
  }
  const ext = cleanPathExtension(trimmed);
  return ext !== null && ALLOWED_MEDIA_EXTS.has(ext);
}

export function sanitizeMediaRef(ref: AgentMediaRef): AgentMediaRef | null {
  if ("Inline" in ref) {
    const d = ref.Inline;
    if (!isValidMediaId(d.id)) return null;
    const mime = normalizeAllowedMime(d.mime);
    if (!mime) return null;
    if (typeof d.byte_len !== "number" || !Number.isFinite(d.byte_len) || d.byte_len <= 0 || d.byte_len > AGENT_MEDIA_MAX_BYTES) {
      return null;
    }
    return {
      Inline: {
        id: d.id,
        mime,
        width: typeof d.width === "number" && d.width > 0 ? Math.trunc(d.width) : null,
        height: typeof d.height === "number" && d.height > 0 ? Math.trunc(d.height) : null,
        byte_len: d.byte_len,
        alt: d.alt ?? null,
      },
    };
  }
  if ("Path" in ref) {
    const d = ref.Path;
    if (!isValidMediaId(d.id) || !d.path) return null;
    if (!isAllowedLocalImageSource(d.path)) return null;
    const mime = d.mime ? normalizeAllowedMime(d.mime) : mimeForPathOrUrl(d.path);
    if (d.mime && !mime) return null;
    return {
      Path: {
        id: d.id,
        path: d.path,
        cwd: d.cwd ?? null,
        mime,
        alt: d.alt ?? null,
      },
    };
  }
  return null;
}

export type ResolvedMediaSource = {
  key: string;
  id: string | null;
  alt: string;
  mime: string | null;
  path: string | null;
  width: number | null;
  height: number | null;
  fetchable: boolean;
};

export function normalizeSafePosixPath(raw: string): { abs: boolean; path: string } | null {
  const local = normalizeLocalImagePath(raw);
  if (!local) return null;
  const abs = local.startsWith("/");
  const segs: string[] = [];
  for (const part of local.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") return null;
    segs.push(part);
  }
  if (segs.length === 0) return null;
  return { abs, path: abs ? `/${segs.join("/")}` : segs.join("/") };
}

function normalizeSafeDir(raw: string | null | undefined): string | null {
  if (!raw || /[\u0000-\u001f\u007f]/.test(raw)) return null;
  let s = raw.trim();
  if (s.toLowerCase().startsWith("file://")) {
    try {
      const u = new URL(s);
      if (u.protocol !== "file:") return null;
      s = decodeURIComponent(u.pathname);
    } catch {
      return null;
    }
  }
  if (!s.startsWith("/")) return null;
  const segs: string[] = [];
  for (const part of s.split("/")) {
    if (!part || part === ".") continue;
    if (part === "..") return null;
    segs.push(part);
  }
  return segs.length > 0 ? `/${segs.join("/")}` : "/";
}

export function matchAttachmentForMarkdown(
  source: string,
  attachments: AgentMediaRef[],
  fallbackCwd?: string | null,
): AgentMediaRef | null {
  const normSource = normalizeSafePosixPath(source);
  if (!normSource) return null;

  const pathRefs: Array<{ ref: AgentMediaRef; normPath: string; normCwd: string | null }> = [];
  for (const ref of attachments) {
    if (!("Path" in ref)) continue;
    const normAtt = normalizeSafePosixPath(ref.Path.path);
    if (!normAtt || !normAtt.abs) continue;
    pathRefs.push({
      ref,
      normPath: normAtt.path,
      normCwd: normalizeSafeDir(ref.Path.cwd) ?? normalizeSafeDir(fallbackCwd),
    });
  }
  if (pathRefs.length === 0) return null;

  if (normSource.abs) {
    return pathRefs.find((e) => e.normPath === normSource.path)?.ref ?? null;
  }

  for (const e of pathRefs) {
    if (e.normCwd) {
      const base = e.normCwd === "/" ? "" : e.normCwd;
      if (`${base}/${normSource.path}` === e.normPath) return e.ref;
    }
  }

  const suffix = `/${normSource.path}`;
  return pathRefs.find((e) => e.normPath.endsWith(suffix))?.ref ?? null;
}

export function mediaRefDisplayTitle(ref: AgentMediaRef): string {
  const alt = ("Inline" in ref ? ref.Inline.alt : ref.Path.alt)?.trim();
  if (alt) return alt;
  if ("Path" in ref) {
    const parts = ref.Path.path.split(/[/\\]/);
    const last = parts[parts.length - 1];
    if (last) return last;
  }
  const id = "Inline" in ref ? ref.Inline.id : ref.Path.id;
  return `image-${id.slice(0, 8)}`;
}

export function mediaRefToSource(ref: AgentMediaRef): ResolvedMediaSource {
  if ("Inline" in ref) {
    return {
      key: `id:${ref.Inline.id}`,
      id: ref.Inline.id,
      alt: mediaRefDisplayTitle(ref),
      mime: ref.Inline.mime,
      path: null,
      width: ref.Inline.width ?? null,
      height: ref.Inline.height ?? null,
      fetchable: true,
    };
  }
  return {
    key: `id:${ref.Path.id}`,
    id: ref.Path.id,
    alt: mediaRefDisplayTitle(ref),
    mime: ref.Path.mime ?? mimeForPathOrUrl(ref.Path.path),
    path: ref.Path.path,
    width: null,
    height: null,
    fetchable: true,
  };
}

// MARK: - Markdown Image & Reference Extraction

export type MarkdownImageMatch = {
  alt: string;
  source: string;
  start: number;
  end: number;
};

function extractImageDestination(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("<")) {
    const close = trimmed.indexOf(">");
    if (close > 1) {
      const dest = trimmed.slice(1, close).trim();
      return dest || null;
    }
    return null;
  }
  const firstWs = trimmed.search(/\s/);
  const dest = firstWs >= 0 ? trimmed.slice(0, firstWs) : trimmed;
  return dest || null;
}

export function scanMarkdownImages(text: string): MarkdownImageMatch[] {
  const matches: MarkdownImageMatch[] = [];
  let i = 0;
  let openTicks = 0;

  while (i < text.length) {
    const ch = text[i];
    if (ch === "\\" && openTicks === 0) {
      i += 2;
      continue;
    }
    if (ch === "`") {
      let end = i;
      while (end < text.length && text[end] === "`") end++;
      const count = end - i;
      if (openTicks === 0) openTicks = count;
      else if (count === openTicks) openTicks = 0;
      i = end;
      continue;
    }
    if (openTicks === 0 && ch === "!" && text[i + 1] === "[") {
      let cursor = i + 2;
      let altEnd = -1;
      while (cursor < text.length) {
        const c = text[cursor];
        if (c === "\\") {
          cursor += 2;
          continue;
        }
        if (c === "[") break;
        if (c === "]") {
          altEnd = cursor;
          break;
        }
        cursor++;
      }
      if (altEnd >= 0 && text[altEnd + 1] === "(") {
        let p = altEnd + 2;
        let depth = 1;
        let closeParen = -1;
        while (p < text.length) {
          const c = text[p];
          if (c === "\\") {
            p += 2;
            continue;
          }
          if (c === "(") depth++;
          else if (c === ")") {
            depth--;
            if (depth === 0) {
              closeParen = p;
              break;
            }
          }
          p++;
        }
        if (closeParen >= 0) {
          const alt = text.slice(i + 2, altEnd);
          const inner = text.slice(altEnd + 2, closeParen);
          const source = extractImageDestination(inner);
          if (source && isAllowedLocalImageSource(source)) {
            matches.push({ alt, source, start: i, end: closeParen + 1 });
            i = closeParen + 1;
            continue;
          }
        }
      }
    }
    i++;
  }
  return matches;
}

export function normalizeLocalImagePath(raw: string): string | null {
  let s = raw.trim();
  if ((s.startsWith("<") && s.endsWith(">")) || (s.startsWith("`") && s.endsWith("`"))) {
    s = s.slice(1, -1).trim();
  }
  if ((s.startsWith('"') && s.endsWith('"')) || (s.startsWith("'") && s.endsWith("'"))) {
    s = s.slice(1, -1).trim();
  }
  if (!isAllowedLocalImageSource(s)) return null;
  if (s.toLowerCase().startsWith("file://")) {
    try {
      const u = new URL(s);
      if (u.protocol !== "file:") return null;
      return decodeURIComponent(u.pathname) || null;
    } catch {
      return null;
    }
  }
  return s;
}

export function extractImageReferences(text: string): Array<{ alt: string | null; source: string }> {
  if (!text) return [];
  const seen = new Set<string>();
  const out: Array<{ alt: string | null; source: string }> = [];
  const push = (alt: string | null, rawSource: string) => {
    const norm = normalizeLocalImagePath(rawSource);
    if (!norm || seen.has(norm)) return;
    seen.add(norm);
    const cleanAlt = alt?.trim();
    out.push({ alt: cleanAlt ? cleanAlt : null, source: norm });
  };
  for (const m of scanMarkdownImages(text)) {
    push(m.alt, m.source);
  }
  for (const rawLine of text.replace(/\r\n/g, "\n").split("\n")) {
    const trimmed = rawLine.trim();
    if (!trimmed) continue;
    if (trimmed.startsWith("[") && trimmed.endsWith("]")) {
      const inner = trimmed.slice(1, -1).trim();
      if (inner.toLowerCase().startsWith("image:")) {
        const rest = inner.slice(6).trim();
        if (rest) push(null, rest);
        continue;
      }
    }
    if (
      trimmed.startsWith("/") ||
      trimmed.startsWith("~/") ||
      trimmed.startsWith("./") ||
      trimmed.startsWith("../") ||
      trimmed.toLowerCase().startsWith("file://")
    ) {
      if (!trimmed.includes(" ") || trimmed.startsWith('"') || trimmed.startsWith("'")) {
        push(null, trimmed);
      }
    } else if (!trimmed.includes(" ") && (trimmed.includes("/") || trimmed.includes("."))) {
      push(null, trimmed);
    }
  }
  return out;
}

// MARK: - Markdown Block & Inline Parsing

export type TableAlignment = "left" | "center" | "right";

export type MarkdownListItem = {
  indent: number;
  ordered: boolean;
  checked: boolean | null;
  text: string;
};

export type MarkdownBlock =
  | { kind: "prose"; text: string }
  | { kind: "heading"; level: number; text: string }
  | { kind: "code"; language: string | null; body: string }
  | { kind: "table"; headers: string[]; alignments: TableAlignment[]; rows: string[][] }
  | { kind: "list"; ordered: boolean; items: MarkdownListItem[] }
  | { kind: "blockquote"; blocks: MarkdownBlock[] }
  | { kind: "image"; alt: string; source: string }
  | { kind: "rule" };

function parseFenceOpen(line: string): { char: "`" | "~"; len: number; language: string | null } | null {
  const m = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/);
  if (!m) return null;
  const char = m[1][0] as "`" | "~";
  const rest = m[2].trim();
  if (char === "`" && rest.includes("`")) return null;
  const lang = rest.split(/\s+/, 1)[0] || null;
  return { char, len: m[1].length, language: lang };
}

function isFenceClose(line: string, char: "`" | "~", minLen: number): boolean {
  const m = line.match(/^ {0,3}(`{3,}|~{3,}) *$/);
  if (!m) return false;
  return m[1][0] === char && m[1].length >= minLen;
}

function parseHeading(line: string): { level: number; text: string } | null {
  const m = line.match(/^ {0,3}(#{1,6})(?:[ \t]+(.*))?$/);
  if (!m) return null;
  const text = (m[2] ?? "").replace(/[ \t]+#+[ \t]*$/, "").trim();
  return { level: m[1].length, text };
}

function isHorizontalRule(line: string): boolean {
  const trimmed = line.replace(/[ \t]+/g, "");
  return /^(\*{3,}|-{3,}|_{3,})$/.test(trimmed);
}

function parseBlockquoteLine(line: string): string | null {
  const m = line.match(/^ {0,3}> ?(.*)$/);
  return m ? m[1] : null;
}

function parseListItem(line: string): MarkdownListItem | null {
  const m = line.match(/^( *)([-*+]|\d+[.)])[ \t]+(.*)$/);
  if (!m) return null;
  const indent = m[1].length;
  const ordered = /^\d/.test(m[2]);
  let text = m[3];
  let checked: boolean | null = null;
  const task = text.match(/^\[([ xX])\][ \t]+(.*)$/);
  if (task) {
    checked = task[1].toLowerCase() === "x";
    text = task[2];
  }
  return { indent, ordered, checked, text };
}

function splitTableRow(line: string): string[] | null {
  let s = line.trim();
  if (!s.includes("|")) return null;
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|") && !s.endsWith("\\|")) s = s.slice(0, -1);
  const cells: string[] = [];
  let cur = "";
  for (let i = 0; i < s.length; i++) {
    if (s[i] === "\\" && s[i + 1] === "|") {
      cur += "|";
      i++;
    } else if (s[i] === "|") {
      cells.push(cur.trim());
      cur = "";
    } else {
      cur += s[i];
    }
  }
  cells.push(cur.trim());
  return cells.length > 0 ? cells : null;
}

function parseTableDelimiter(line: string, expectedCols: number): TableAlignment[] | null {
  const cells = splitTableRow(line);
  if (!cells || cells.length !== expectedCols) return null;
  const alignments: TableAlignment[] = [];
  for (const c of cells) {
    if (!/^:?-{1,}:?$/.test(c)) return null;
    if (c.startsWith(":") && c.endsWith(":")) alignments.push("center");
    else if (c.endsWith(":")) alignments.push("right");
    else alignments.push("left");
  }
  return alignments;
}

function splitProseImages(prose: string): MarkdownBlock[] {
  const imgs = scanMarkdownImages(prose);
  if (imgs.length === 0) return [{ kind: "prose", text: prose }];
  const out: MarkdownBlock[] = [];
  let cursor = 0;
  for (const img of imgs) {
    const before = prose.slice(cursor, img.start).trim();
    if (before) out.push({ kind: "prose", text: before });
    out.push({ kind: "image", alt: img.alt, source: img.source });
    cursor = img.end;
  }
  const after = prose.slice(cursor).trim();
  if (after) out.push({ kind: "prose", text: after });
  return out;
}

export function splitMarkdownBlocks(text: string, depth = 0): MarkdownBlock[] {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  const blocks: MarkdownBlock[] = [];
  let proseLines: string[] = [];

  const flushProse = () => {
    const joined = proseLines.join("\n").trim();
    if (joined) blocks.push(...splitProseImages(joined));
    proseLines = [];
  };

  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();
    if (!trimmed) {
      flushProse();
      i++;
      continue;
    }

    const fence = parseFenceOpen(line);
    if (fence) {
      flushProse();
      const body: string[] = [];
      i++;
      while (i < lines.length) {
        if (isFenceClose(lines[i], fence.char, fence.len)) {
          i++;
          break;
        }
        body.push(lines[i]);
        i++;
      }
      blocks.push({ kind: "code", language: fence.language, body: body.join("\n") });
      continue;
    }

    if (i + 1 < lines.length && line.includes("|")) {
      const headers = splitTableRow(line);
      const alignments = headers ? parseTableDelimiter(lines[i + 1], headers.length) : null;
      if (headers && alignments) {
        flushProse();
        const rows: string[][] = [];
        i += 2;
        while (i < lines.length) {
          const rLine = lines[i];
          if (
            !rLine.trim() ||
            parseFenceOpen(rLine) ||
            parseHeading(rLine) ||
            isHorizontalRule(rLine) ||
            parseBlockquoteLine(rLine) !== null ||
            !rLine.includes("|")
          ) {
            break;
          }
          const cells = splitTableRow(rLine);
          if (cells) {
            while (cells.length < headers.length) cells.push("");
            rows.push(cells.slice(0, headers.length));
          }
          i++;
        }
        blocks.push({ kind: "table", headers, alignments, rows });
        continue;
      }
    }

    const heading = parseHeading(line);
    if (heading) {
      flushProse();
      blocks.push({ kind: "heading", level: heading.level, text: heading.text });
      i++;
      continue;
    }

    if (isHorizontalRule(line)) {
      flushProse();
      blocks.push({ kind: "rule" });
      i++;
      continue;
    }

    if (parseBlockquoteLine(line) !== null) {
      flushProse();
      const qLines: string[] = [];
      while (i < lines.length) {
        const q = parseBlockquoteLine(lines[i]);
        if (q === null) break;
        qLines.push(q);
        i++;
      }
      const joined = qLines.join("\n").trim();
      if (joined) {
        const children = depth < 4 ? splitMarkdownBlocks(joined, depth + 1) : [{ kind: "prose" as const, text: joined }];
        if (children.length) blocks.push({ kind: "blockquote", blocks: children });
      }
      continue;
    }

    const firstList = parseListItem(line);
    if (firstList) {
      flushProse();
      const items: MarkdownListItem[] = [];
      while (i < lines.length) {
        const cur = lines[i];
        if (!cur.trim() || parseFenceOpen(cur) || parseHeading(cur) || isHorizontalRule(cur) || parseBlockquoteLine(cur) !== null) {
          break;
        }
        const item = parseListItem(cur);
        if (item) {
          items.push(item);
          i++;
        } else if (items.length > 0 && /^ {2,}|\t/.test(cur)) {
          items[items.length - 1].text += " " + cur.trim();
          i++;
        } else {
          break;
        }
      }
      if (items.length) blocks.push({ kind: "list", ordered: items[0].ordered, items });
      continue;
    }

    proseLines.push(line);
    i++;
  }
  flushProse();
  return blocks;
}

export type InlineToken =
  | { kind: "text"; text: string }
  | { kind: "code"; text: string }
  | { kind: "strong"; text: string }
  | { kind: "em"; text: string }
  | { kind: "strike"; text: string }
  | { kind: "link"; label: string; url: string };

export function parseInlineTokens(text: string): InlineToken[] {
  const tokens: InlineToken[] = [];
  let buf = "";
  const flushText = () => {
    if (buf) {
      tokens.push({ kind: "text", text: buf });
      buf = "";
    }
  };

  let noMoreBackticks = false;
  let maxRunAfter: Int32Array | null = null;
  let noStrong = false;
  let noStrike = false;
  let nextStarPos = -2;
  let nextNlPos = -2;
  let nextCloseBracket = -2;
  let parenMatch: Map<number, number> | null = null;

  const buildMaxBacktickRunAfter = (): Int32Array => {
    const arr = new Int32Array(text.length + 1);
    let curRun = 0;
    let maxRun = 0;
    for (let p = text.length - 1; p >= 0; p--) {
      if (text[p] === "`") {
        curRun++;
        if (curRun > maxRun) maxRun = curRun;
      } else {
        curRun = 0;
      }
      arr[p] = maxRun;
    }
    return arr;
  };

  const buildParenMatch = (from: number): Map<number, number> => {
    const map = new Map<number, number>();
    const stack: number[] = [];
    let p = from;
    while (p < text.length) {
      const c = text[p];
      if (c === "\\") {
        p += 2;
        continue;
      }
      if (c === "(") {
        stack.push(p);
      } else if (c === ")" && stack.length > 0) {
        map.set(stack.pop()!, p);
      }
      p++;
    }
    return map;
  };

  let i = 0;
  while (i < text.length) {
    if (text[i] === "\\" && i + 1 < text.length) {
      buf += text[i + 1];
      i += 2;
      continue;
    }
    if (text[i] === "`" && !noMoreBackticks) {
      let ticks = 0;
      while (text[i + ticks] === "`") ticks++;
      const close =
        maxRunAfter !== null && (maxRunAfter[i + ticks] ?? 0) < ticks
          ? -1
          : text.indexOf(ticks === 1 ? "`" : "`".repeat(ticks), i + ticks);
      if (close > i + ticks) {
        flushText();
        tokens.push({ kind: "code", text: text.slice(i + ticks, close).trim() });
        i = close + ticks;
        continue;
      }
      if (close === -1) {
        if (ticks === 1) {
          noMoreBackticks = true;
        } else {
          maxRunAfter ??= buildMaxBacktickRunAfter();
          const maxRun = maxRunAfter[i + ticks] ?? 0;
          if (maxRun === 0) noMoreBackticks = true;
          const skip = ticks - maxRun;
          buf += text.slice(i, i + skip);
          i += skip;
          continue;
        }
      }
    }
    if (text[i] === "[" && text[i - 1] !== "!") {
      if (nextCloseBracket !== -1 && nextCloseBracket <= i) {
        nextCloseBracket = text.indexOf("]", i + 1);
      }
      const closeBracket = nextCloseBracket;
      if (closeBracket > i + 1 && text[closeBracket + 1] === "(") {
        let closeParen = -1;
        if (parenMatch !== null) {
          closeParen = parenMatch.get(closeBracket + 1) ?? -1;
        } else {
          let p = closeBracket + 2;
          let depth = 1;
          while (p < text.length) {
            const c = text[p];
            if (c === "\\") {
              p += 2;
              continue;
            }
            if (c === "(") depth++;
            else if (c === ")") {
              depth--;
              if (depth === 0) {
                closeParen = p;
                break;
              }
            }
            p++;
          }
          if (closeParen === -1) {
            parenMatch = buildParenMatch(closeBracket + 1);
          }
        }
        if (closeParen > closeBracket + 2) {
          const label = text.slice(i + 1, closeBracket);
          const rawUrl = text.slice(closeBracket + 2, closeParen).trim();
          const safeUrl = validateHttpUrl(rawUrl);
          if (safeUrl) {
            flushText();
            tokens.push({ kind: "link", label, url: safeUrl });
          } else {
            buf += `${label} (${rawUrl})`;
          }
          i = closeParen + 1;
          continue;
        }
      }
    }
    if (!noStrong && text.startsWith("**", i)) {
      const close = text.indexOf("**", i + 2);
      if (close > i + 2) {
        flushText();
        tokens.push({ kind: "strong", text: text.slice(i + 2, close) });
        i = close + 2;
        continue;
      }
      if (close === -1) noStrong = true;
    }
    if (!noStrike && text.startsWith("~~", i)) {
      const close = text.indexOf("~~", i + 2);
      if (close > i + 2) {
        flushText();
        tokens.push({ kind: "strike", text: text.slice(i + 2, close) });
        i = close + 2;
        continue;
      }
      if (close === -1) noStrike = true;
    }
    if (text[i] === "*" && text[i + 1] !== "*") {
      if (nextStarPos !== -1 && nextStarPos <= i) {
        nextStarPos = text.indexOf("*", i + 1);
      }
      const close = nextStarPos;
      if (close > i + 1) {
        if (nextNlPos !== -1 && nextNlPos <= i) {
          nextNlPos = text.indexOf("\n", i + 1);
        }
        if (nextNlPos === -1 || nextNlPos > close) {
          flushText();
          tokens.push({ kind: "em", text: text.slice(i + 1, close) });
          i = close + 1;
          continue;
        }
      }
    }
    buf += text[i];
    i++;
  }
  flushText();
  return tokens;
}

// MARK: - Timeline & Turn Grouping

export type ToolRun = {
  id: string;
  seq: number;
  callId: string;
  name: string;
  summary: string;
  detail: string | null;
  isDiff: boolean;
  output: string | null;
  isError: boolean;
  truncated: boolean;
  completed: boolean;
  timestampMs: number | null;
  attachments: AgentMediaRef[];
};

export type TimelineEntry =
  | { kind: "user"; id: string; seq: number; text: string; timestampMs: number | null; attachments: AgentMediaRef[] }
  | { kind: "assistant"; id: string; seq: number; text: string; timestampMs: number | null; attachments: AgentMediaRef[] }
  | { kind: "thinking"; id: string; seq: number; text: string }
  | { kind: "tool"; id: string; seq: number; run: ToolRun }
  | { kind: "notice"; id: string; seq: number; text: string; isError: boolean }
  | { kind: "other"; id: string; seq: number; label: string; text: string };

export type ActivityGroup = {
  kind: "activity";
  id: string;
  seq: number;
  steps: Array<{ kind: "thinking"; seq: number; text: string } | { kind: "tool"; run: ToolRun }>;
  startedAtMs: number | null;
  endedAtMs: number | null;
};

export type TurnSummary = {
  stepCount: number;
  elapsedMs: number | null;
  editedFiles: string[];
};

export type DisplayItem =
  | { kind: "user"; id: string; seq: number; text: string; timestampMs: number | null; attachments: AgentMediaRef[] }
  | {
      kind: "assistant";
      id: string;
      seq: number;
      text: string;
      timestampMs: number | null;
      attachments: AgentMediaRef[];
      summary?: TurnSummary;
    }
  | ActivityGroup
  | { kind: "notice"; id: string; seq: number; text: string; isError: boolean }
  | { kind: "other"; id: string; seq: number; label: string; text: string };

function safeAttachments(raw?: AgentMediaRef[]): AgentMediaRef[] {
  if (!Array.isArray(raw)) return [];
  const out: AgentMediaRef[] = [];
  for (const r of raw) {
    const clean = sanitizeMediaRef(r);
    if (clean) out.push(clean);
  }
  return out;
}

export function buildTimelineEntries(items: AgentItem[]): TimelineEntry[] {
  const entries: TimelineEntry[] = [];
  const toolIdxByCall = new Map<string, number>();
  const openTools: number[] = [];

  const settleOpenTools = () => {
    for (const idx of openTools) {
      const e = entries[idx];
      if (e?.kind === "tool" && !e.run.completed) e.run.completed = true;
    }
    openTools.length = 0;
  };

  for (const item of items) {
    const k = item.kind;
    const attachments = safeAttachments(item.attachments);
    if ("User" in k) {
      settleOpenTools();
      entries.push({
        kind: "user",
        id: `u-${item.seq}`,
        seq: item.seq,
        text: k.User.text,
        timestampMs: item.timestamp_ms ?? null,
        attachments,
      });
    } else if ("Assistant" in k) {
      entries.push({
        kind: "assistant",
        id: `a-${item.seq}`,
        seq: item.seq,
        text: k.Assistant.text,
        timestampMs: item.timestamp_ms ?? null,
        attachments,
      });
    } else if ("Thinking" in k) {
      entries.push({ kind: "thinking", id: `t-${item.seq}`, seq: item.seq, text: k.Thinking.text });
    } else if ("ToolCall" in k) {
      const c = k.ToolCall;
      const run: ToolRun = {
        id: c.call_id ? `tool-${item.seq}-${c.call_id}` : `tool-${item.seq}`,
        seq: item.seq,
        callId: c.call_id,
        name: c.name,
        summary: c.summary,
        detail: c.detail ?? null,
        isDiff: c.is_diff,
        output: null,
        isError: false,
        truncated: false,
        completed: false,
        timestampMs: item.timestamp_ms ?? null,
        attachments,
      };
      const idx = entries.length;
      if (c.call_id) toolIdxByCall.set(c.call_id, idx);
      openTools.push(idx);
      entries.push({ kind: "tool", id: run.id, seq: item.seq, run });
    } else if ("ToolResult" in k) {
      const r = k.ToolResult;
      const idx = r.call_id ? toolIdxByCall.get(r.call_id) : undefined;
      const existing = idx !== undefined ? entries[idx] : undefined;
      if (existing?.kind === "tool") {
        existing.run.output = r.output;
        existing.run.isError = r.is_error;
        existing.run.truncated = r.truncated;
        existing.run.completed = true;
        if (!existing.run.name && r.name) existing.run.name = r.name;
        if (existing.run.timestampMs === null) existing.run.timestampMs = item.timestamp_ms ?? null;
        if (attachments.length) existing.run.attachments.push(...attachments);
        const openPos = openTools.indexOf(idx!);
        if (openPos >= 0) openTools.splice(openPos, 1);
      } else {
        const run: ToolRun = {
          id: r.call_id ? `tool-${item.seq}-${r.call_id}` : `tool-${item.seq}`,
          seq: item.seq,
          callId: r.call_id,
          name: r.name ?? "Tool",
          summary: r.is_error ? "Failed" : "Result",
          detail: null,
          isDiff: false,
          output: r.output,
          isError: r.is_error,
          truncated: r.truncated,
          completed: true,
          timestampMs: item.timestamp_ms ?? null,
          attachments,
        };
        entries.push({ kind: "tool", id: run.id, seq: item.seq, run });
      }
    } else if ("Notice" in k) {
      entries.push({ kind: "notice", id: `n-${item.seq}`, seq: item.seq, text: k.Notice.text, isError: k.Notice.is_error });
    } else if ("Other" in k) {
      entries.push({ kind: "other", id: `o-${item.seq}`, seq: item.seq, label: k.Other.label, text: k.Other.text });
    }
  }
  return entries;
}

type ToolCategory = "read" | "edit" | "search" | "command" | "plan" | "question" | "other";

export function toolCategory(name: string): ToolCategory {
  const lower = name.trim().toLowerCase();
  if (["read", "read_file", "view_file", "view_file_outline", "view_code_item", "cat", "list_dir", "find_by_name", "glob", "ls"].includes(lower)) {
    return "read";
  }
  if (["edit", "edit_file", "write", "write_file", "write_to_file", "replace_file_content", "multi_replace_file_content", "apply_patch", "notebookedit", "str_replace_editor"].includes(lower)) {
    return "edit";
  }
  if (["grep", "grep_search", "ripgrep", "rg", "search", "search_web", "websearch", "web_search", "webfetch", "read_url_content", "find"].includes(lower)) {
    return "search";
  }
  if (["bash", "run_command", "shell", "exec", "command", "terminal", "execute"].includes(lower)) {
    return "command";
  }
  if (["update_steps", "todo", "todowrite", "task"].includes(lower)) return "plan";
  if (["ask_question", "askuserquestion"].includes(lower)) return "question";
  if (lower.includes("read") || lower.includes("list_") || lower.includes("view_")) return "read";
  if (lower.includes("edit") || lower.includes("write") || lower.includes("patch")) return "edit";
  if (lower.includes("search") || lower.includes("grep") || lower.includes("find")) return "search";
  if (lower.includes("command") || lower.includes("bash") || lower.includes("shell")) return "command";
  return "other";
}

export function shortToolSummary(raw: string, gitRoot?: string | null, cwd?: string | null): string {
  const firstLine = raw.replace(/\r\n/g, "\n").split("\n", 1)[0].trim();
  if (!firstLine) return "";
  if (!firstLine.includes(" ") && firstLine.includes("/")) {
    for (const base of [gitRoot, cwd]) {
      const b = base?.trim().replace(/\/$/, "");
      if (b && firstLine.startsWith(`${b}/`)) {
        const rel = firstLine.slice(b.length + 1);
        const comps = rel.split("/");
        return comps.length > 2 ? comps.slice(-2).join("/") : rel;
      }
    }
    const comps = firstLine.split("/").filter(Boolean);
    return comps.length >= 2 ? comps.slice(-2).join("/") : (comps[comps.length - 1] ?? firstLine);
  }
  return firstLine;
}

export function toolActionLabel(run: ToolRun, active: boolean, gitRoot?: string | null, cwd?: string | null): string {
  const target = shortToolSummary(run.summary, gitRoot, cwd);
  switch (toolCategory(run.name)) {
    case "read":
      return target ? `${active ? "Reading" : "Read"} ${target}` : active ? "Reading files…" : "Read files";
    case "edit":
      return target ? `${active ? "Editing" : "Edited"} ${target}` : active ? "Editing files…" : "Edited files";
    case "search":
      return target ? `${active ? "Searching" : "Searched"} ${target}` : active ? "Searching…" : "Searched";
    case "command":
      return target ? `${active ? "Running" : "Ran"} ${target}` : active ? "Running command…" : "Ran command";
    case "plan":
      return active ? "Updating plan…" : "Updated plan";
    case "question":
      return active ? "Waiting for your answer" : "Asked a question";
    default: {
      const clean = run.name.replace(/_/g, " ");
      return target ? `${clean} · ${target}` : active ? `${clean}…` : clean;
    }
  }
}

export function activityHeadline(
  group: ActivityGroup,
  isLive: boolean,
  gitRoot?: string | null,
  cwd?: string | null,
): string {
  const runs = group.steps.filter((s): s is { kind: "tool"; run: ToolRun } => s.kind === "tool").map((s) => s.run);
  const inFlight = [...runs].reverse().find((r) => !r.completed);
  if (isLive) {
    if (inFlight) return toolActionLabel(inFlight, true, gitRoot, cwd);
    const last = group.steps[group.steps.length - 1];
    if (last?.kind === "thinking") return "Thinking…";
    if (last?.kind === "tool") return toolActionLabel(last.run, true, gitRoot, cwd);
    return "Working…";
  }
  if (runs.length === 0) {
    return group.steps.length > 1 ? `Thought (${group.steps.length})` : "Thought";
  }
  if (runs.length === 1) return toolActionLabel(runs[0], false, gitRoot, cwd);
  let reads = 0;
  let edits = 0;
  let searches = 0;
  let commands = 0;
  let other = 0;
  for (const r of runs) {
    const cat = toolCategory(r.name);
    if (cat === "read") reads++;
    else if (cat === "edit") edits++;
    else if (cat === "search") searches++;
    else if (cat === "command") commands++;
    else if (cat === "other") other++;
  }
  const parts: string[] = [];
  if (reads > 0) parts.push(reads === 1 ? "1 read" : `${reads} reads`);
  if (edits > 0) parts.push(edits === 1 ? "1 edit" : `${edits} edits`);
  if (commands > 0) parts.push(commands === 1 ? "1 command" : `${commands} commands`);
  if (searches > 0) parts.push(searches === 1 ? "1 search" : `${searches} searches`);
  if (other > 0 && parts.length < 2) parts.push(other === 1 ? "1 tool" : `${other} tools`);
  return parts.length > 0 ? parts.slice(0, 3).join(" · ") : `Ran ${runs.length} steps`;
}

export function groupDisplayItems(
  entries: TimelineEntry[],
  gitRoot?: string | null,
  cwd?: string | null,
): DisplayItem[] {
  const out: DisplayItem[] = [];
  let pending: ActivityGroup["steps"] = [];

  const flush = () => {
    if (pending.length === 0) return;
    const first = pending[0];
    const seq = first.kind === "thinking" ? first.seq : first.run.seq;
    let startedAtMs: number | null = null;
    let endedAtMs: number | null = null;
    for (const s of pending) {
      if (s.kind === "tool" && s.run.timestampMs !== null) {
        if (startedAtMs === null || s.run.timestampMs < startedAtMs) startedAtMs = s.run.timestampMs;
        if (endedAtMs === null || s.run.timestampMs > endedAtMs) endedAtMs = s.run.timestampMs;
      }
    }
    out.push({
      kind: "activity",
      id: `activity-${seq}`,
      seq,
      steps: pending,
      startedAtMs,
      endedAtMs,
    });
    pending = [];
  };

  for (const e of entries) {
    if (e.kind === "thinking") {
      pending.push({ kind: "thinking", seq: e.seq, text: e.text });
    } else if (e.kind === "tool") {
      pending.push({ kind: "tool", run: e.run });
    } else {
      flush();
      out.push(e);
    }
  }
  flush();

  // Compute turn summaries onto terminating assistant turns.
  let turnStartMs: number | null = null;
  let turnSteps = 0;
  let turnFiles: string[] = [];
  let seenFiles = new Set<string>();
  let firstGroupStart: number | null = null;
  let lastGroupEnd: number | null = null;
  const reset = (ts: number | null) => {
    turnStartMs = ts;
    turnSteps = 0;
    turnFiles = [];
    seenFiles = new Set();
    firstGroupStart = null;
    lastGroupEnd = null;
  };
  for (const item of out) {
    if (item.kind === "user") {
      reset(item.timestampMs);
    } else if (item.kind === "activity") {
      turnSteps += item.steps.length;
      if (firstGroupStart === null) firstGroupStart = item.startedAtMs;
      if (item.endedAtMs !== null) lastGroupEnd = item.endedAtMs;
      for (const s of item.steps) {
        if (s.kind === "tool" && (s.run.isDiff || toolCategory(s.run.name) === "edit")) {
          const short = shortToolSummary(s.run.summary, gitRoot, cwd);
          if (short && !seenFiles.has(short)) {
            seenFiles.add(short);
            turnFiles.push(short);
          }
        }
      }
    } else if (item.kind === "assistant") {
      if (turnSteps > 0 || turnFiles.length > 0) {
        const start = turnStartMs ?? firstGroupStart;
        const end = item.timestampMs ?? lastGroupEnd;
        const elapsedMs = start !== null && end !== null && end >= start ? end - start : null;
        item.summary = { stepCount: turnSteps, elapsedMs, editedFiles: turnFiles };
        reset(item.timestampMs);
      }
    }
  }
  return out;
}

export function formatTurnSummary(summary: TurnSummary): string {
  const parts: string[] = [];
  if (summary.stepCount > 0) {
    parts.push(summary.stepCount === 1 ? "1 step" : `${summary.stepCount} steps`);
  }
  if (summary.elapsedMs !== null && summary.elapsedMs >= 1000) {
    const secs = Math.round(summary.elapsedMs / 1000);
    if (secs < 60) parts.push(`${secs}s`);
    else parts.push(`${Math.floor(secs / 60)}m ${secs % 60}s`);
  }
  if (summary.editedFiles.length > 0) {
    parts.push(summary.editedFiles.length === 1 ? "1 file" : `${summary.editedFiles.length} files`);
  }
  return parts.join(" · ");
}

export function shouldCollapseUserPrompt(text: string): {
  collapsed: boolean;
  preview: string;
  totalLines: number;
} {
  const lines = text.replace(/\r\n/g, "\n").split("\n");
  const overLines = lines.length > LONG_PROMPT_LINE_LIMIT;
  const overChars = text.length > LONG_PROMPT_CHAR_LIMIT;
  if (!overLines && !overChars) {
    return { collapsed: false, preview: text, totalLines: lines.length };
  }
  let preview = lines.slice(0, LONG_PROMPT_PREVIEW_LINES).join("\n");
  if (preview.length > LONG_PROMPT_CHAR_LIMIT) {
    preview = preview.slice(0, LONG_PROMPT_CHAR_LIMIT).trimEnd() + "…";
  }
  return { collapsed: true, preview, totalLines: lines.length };
}

export function classifyComposerKeydown(
  e: { key: string; shiftKey: boolean; isComposing?: boolean; keyCode?: number },
  autocompleteOpen: boolean,
): "send" | "newline" | "autocomplete" | "passthrough" {
  if (e.isComposing || e.keyCode === 229) return "passthrough";
  if (e.key === "Enter") {
    if (autocompleteOpen) return "autocomplete";
    return e.shiftKey ? "newline" : "send";
  }
  return "passthrough";
}

// MARK: - Chunked Media Blob Cache

export type MediaChunkFetcher = (
  pane: number,
  id: string,
  offset: number,
  maxBytes: number,
) => Promise<AgentMediaChunk>;

export type BlobUrlOps = {
  createObjectURL: (blob: Blob) => string;
  revokeObjectURL: (url: string) => void;
};

const defaultBlobUrlOps: BlobUrlOps = {
  createObjectURL: (blob) => URL.createObjectURL(blob),
  revokeObjectURL: (url) => URL.revokeObjectURL(url),
};

export type CachedMediaEntry = {
  url: string;
  mime: string;
  bytes: number;
};

export type MediaEvictionEvent = {
  pane: number;
  id: string;
  evictedByPane: number;
};

export type MediaEvictionListener = (event: MediaEvictionEvent) => void;

type StoredMediaEntry = {
  pane: number;
  id: string;
  entry: CachedMediaEntry;
};

export class MediaBlobCache {
  private entries = new Map<string, StoredMediaEntry>();
  private inflight = new Map<string, { promise: Promise<CachedMediaEntry>; abort: AbortController }>();
  private evictionListeners = new Set<MediaEvictionListener>();
  private totalBytes = 0;

  constructor(
    private ops: BlobUrlOps = defaultBlobUrlOps,
    private maxEntries = 64,
    private maxBytes = 64 * 1024 * 1024,
  ) {}

  onEvict(listener: MediaEvictionListener): () => void {
    this.evictionListeners.add(listener);
    return () => {
      this.evictionListeners.delete(listener);
    };
  }

  private key(pane: number, id: string): string {
    return `${pane}:${id}`;
  }

  peek(pane: number, id: string): CachedMediaEntry | undefined {
    return this.entries.get(this.key(pane, id))?.entry;
  }

  get(pane: number, id: string): CachedMediaEntry | undefined {
    const k = this.key(pane, id);
    const hit = this.entries.get(k);
    if (!hit) return undefined;
    // Refresh LRU order.
    this.entries.delete(k);
    this.entries.set(k, hit);
    return hit.entry;
  }

  get size(): number {
    return this.entries.size;
  }

  get bytes(): number {
    return this.totalBytes;
  }

  async load(pane: number, id: string, fetcher: MediaChunkFetcher): Promise<CachedMediaEntry> {
    if (!isValidMediaId(id)) throw new Error("invalid media id");
    const existing = this.get(pane, id);
    if (existing) return existing;
    const k = this.key(pane, id);
    const pending = this.inflight.get(k);
    if (pending) return pending.promise;

    const abort = new AbortController();
    const promise = (async () => {
      try {
        const chunks: Uint8Array[] = [];
        let offset = 0;
        let mime: string | null = null;
        let expectedTotal = Infinity;

        while (true) {
          if (abort.signal.aborted) throw new Error("aborted");
          const chunk = await fetcher(pane, id, offset, AGENT_MEDIA_CHUNK_DEFAULT);
          if (abort.signal.aborted) throw new Error("aborted");

          const chunkMime = normalizeAllowedMime(chunk.mime);
          if (!chunkMime) throw new Error(`disallowed media mime: ${chunk.mime}`);
          if (mime === null) mime = chunkMime;
          else if (mime !== chunkMime) throw new Error("mismatched chunk mime");

          if (chunk.total_bytes > AGENT_MEDIA_MAX_BYTES) {
            throw new Error("media exceeds 24 MiB limit");
          }
          expectedTotal = chunk.total_bytes;

          const bytes = new Uint8Array(chunk.data);
          if (offset + bytes.byteLength > AGENT_MEDIA_MAX_BYTES) {
            throw new Error("media exceeds 24 MiB limit");
          }
          if (bytes.byteLength > 0) {
            chunks.push(bytes);
            offset += bytes.byteLength;
          }
          if (chunk.eof || bytes.byteLength === 0 || offset >= expectedTotal) break;
        }

        if (!mime || offset === 0) throw new Error("empty media payload");
        const merged = new Uint8Array(offset);
        let at = 0;
        for (const c of chunks) {
          merged.set(c, at);
          at += c.byteLength;
        }
        const blob = new Blob([merged], { type: mime });
        const url = this.ops.createObjectURL(blob);
        if (abort.signal.aborted) {
          this.ops.revokeObjectURL(url);
          throw new Error("aborted");
        }
        const entry: CachedMediaEntry = { url, mime, bytes: offset };
        this.insert(pane, id, k, entry);
        return entry;
      } finally {
        const cur = this.inflight.get(k);
        if (cur?.abort === abort) this.inflight.delete(k);
      }
    })();

    this.inflight.set(k, { promise, abort });
    return promise;
  }

  private insert(pane: number, id: string, k: string, entry: CachedMediaEntry) {
    const prev = this.entries.get(k);
    if (prev) {
      this.totalBytes -= prev.entry.bytes;
      this.entries.delete(k);
      this.ops.revokeObjectURL(prev.entry.url);
    }
    this.entries.set(k, { pane, id, entry });
    this.totalBytes += entry.bytes;
    while (this.entries.size > this.maxEntries || this.totalBytes > this.maxBytes) {
      const oldestKey = this.entries.keys().next().value;
      if (oldestKey === undefined || oldestKey === k) break;
      const oldest = this.entries.get(oldestKey)!;
      this.entries.delete(oldestKey);
      this.totalBytes -= oldest.entry.bytes;
      this.ops.revokeObjectURL(oldest.entry.url);
      if (this.evictionListeners.size > 0) {
        const event: MediaEvictionEvent = {
          pane: oldest.pane,
          id: oldest.id,
          evictedByPane: pane,
        };
        for (const listener of [...this.evictionListeners]) {
          listener(event);
        }
      }
    }
  }

  revokePane(pane: number) {
    const prefix = `${pane}:`;
    for (const [k, pending] of this.inflight) {
      if (k.startsWith(prefix)) {
        pending.abort.abort();
        this.inflight.delete(k);
      }
    }
    for (const [k, stored] of this.entries) {
      if (k.startsWith(prefix)) {
        this.entries.delete(k);
        this.totalBytes -= stored.entry.bytes;
        this.ops.revokeObjectURL(stored.entry.url);
      }
    }
  }

  revokeAll() {
    for (const pending of this.inflight.values()) pending.abort.abort();
    this.inflight.clear();
    for (const stored of this.entries.values()) this.ops.revokeObjectURL(stored.entry.url);
    this.entries.clear();
    this.totalBytes = 0;
  }
}

function itemMediaIds(item: AgentItem): string[] {
  const raw = item.attachments;
  if (!Array.isArray(raw) || raw.length === 0) return [];
  const ids: string[] = [];
  for (const r of raw) {
    const clean = sanitizeMediaRef(r);
    if (!clean) continue;
    ids.push("Inline" in clean ? clean.Inline.id : clean.Path.id);
  }
  return ids;
}

// MARK: - Pane Chat Stream State

export class PaneChatStream {
  supported: boolean | null = null;
  agentKind: string | null = null;
  sessionId: string | null = null;
  items: AgentItem[] = [];
  hasMore = false;
  totalItems = 0;
  loadingOlder = false;
  error: string | null = null;
  private itemIndex = new Map<number, number>();
  private mediaRefCounts = new Map<string, number>();

  constructor(readonly pane: number) {}

  hasMediaId(id: string): boolean {
    return (this.mediaRefCounts.get(id) ?? 0) > 0;
  }

  private addItemMedia(item: AgentItem) {
    for (const id of itemMediaIds(item)) {
      this.mediaRefCounts.set(id, (this.mediaRefCounts.get(id) ?? 0) + 1);
    }
  }

  private removeItemMedia(item: AgentItem): boolean {
    let droppedAny = false;
    for (const id of itemMediaIds(item)) {
      const next = (this.mediaRefCounts.get(id) ?? 0) - 1;
      if (next <= 0) {
        this.mediaRefCounts.delete(id);
        droppedAny = true;
      } else {
        this.mediaRefCounts.set(id, next);
      }
    }
    return droppedAny;
  }

  reset() {
    this.supported = null;
    this.agentKind = null;
    this.sessionId = null;
    this.items = [];
    this.hasMore = false;
    this.totalItems = 0;
    this.loadingOlder = false;
    this.error = null;
    this.itemIndex.clear();
    this.mediaRefCounts.clear();
  }

  applySnapshot(snap: AgentStreamSnapshot, prepend = false): boolean {
    this.supported = snap.supported;
    this.agentKind = snap.agent_kind ?? null;
    this.sessionId = snap.session_id ?? null;
    this.hasMore = snap.has_more;
    this.totalItems = snap.total_items;
    this.error = null;
    let droppedMedia = false;
    if (!prepend) {
      droppedMedia = this.mediaRefCounts.size > 0;
      this.items = [];
      this.itemIndex.clear();
      this.mediaRefCounts.clear();
    }
    if (this.mergeItems(snap.items, prepend).droppedMedia) droppedMedia = true;
    return droppedMedia;
  }

  applyDelta(delta: AgentStreamDelta): boolean {
    this.supported = delta.supported;
    this.agentKind = delta.agent_kind ?? null;
    this.sessionId = delta.session_id ?? null;
    this.hasMore = delta.has_more;
    this.totalItems = delta.total_items;
    this.error = null;
    let droppedMedia = false;
    if (delta.reset) {
      droppedMedia = this.mediaRefCounts.size > 0;
      this.items = [];
      this.itemIndex.clear();
      this.mediaRefCounts.clear();
    }
    const { trimmedFront, droppedMedia: mergedDropped } = this.mergeItems(delta.items, false);
    if (trimmedFront) this.hasMore = true;
    return droppedMedia || mergedDropped;
  }

  private mergeItems(incoming: AgentItem[], prepend = false): { trimmedFront: boolean; droppedMedia: boolean } {
    if (incoming.length === 0) return { trimmedFront: false, droppedMedia: false };
    let needsSort = prepend;
    let droppedMedia = false;
    let lastSeq = this.items.length > 0 ? this.items[this.items.length - 1].seq : Number.NEGATIVE_INFINITY;
    for (const item of incoming) {
      const idx = this.itemIndex.get(item.seq);
      if (idx !== undefined) {
        if (this.removeItemMedia(this.items[idx])) droppedMedia = true;
        this.items[idx] = item;
        this.addItemMedia(item);
      } else {
        if (!needsSort && item.seq > lastSeq) {
          lastSeq = item.seq;
        } else {
          needsSort = true;
        }
        this.itemIndex.set(item.seq, this.items.length);
        this.items.push(item);
        this.addItemMedia(item);
      }
    }
    if (!needsSort && this.items.length <= MAX_CHAT_ITEMS) {
      return { trimmedFront: false, droppedMedia };
    }
    if (needsSort) {
      this.items.sort((a, b) => a.seq - b.seq);
    }
    let trimmedFront = false;
    if (this.items.length > MAX_CHAT_ITEMS) {
      let evictedItems: AgentItem[];
      if (prepend) {
        evictedItems = this.items.slice(MAX_CHAT_ITEMS);
        this.items = this.items.slice(0, MAX_CHAT_ITEMS);
      } else {
        const cut = this.items.length - MAX_CHAT_ITEMS;
        evictedItems = this.items.slice(0, cut);
        this.items = this.items.slice(cut);
        trimmedFront = true;
      }
      for (const evicted of evictedItems) {
        if (this.removeItemMedia(evicted)) droppedMedia = true;
      }
    }
    this.itemIndex.clear();
    for (let i = 0; i < this.items.length; i++) {
      this.itemIndex.set(this.items[i].seq, i);
    }
    return { trimmedFront, droppedMedia };
  }
}

export function unwrapAgentStreamResponse(
  raw: unknown,
): AgentStreamSnapshot | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const inner = (obj.AgentStreamV2 ?? obj.AgentStream) as AgentStreamSnapshot | undefined;
  if (!inner || typeof inner !== "object" || typeof inner.pane !== "number") return null;
  return inner;
}

export function unwrapAgentStreamEvent(
  ev: unknown,
): AgentStreamDelta | null {
  if (!ev || typeof ev !== "object") return null;
  const obj = ev as Record<string, unknown>;
  const inner = (obj.AgentStreamV2 ?? obj.AgentStream) as AgentStreamDelta | undefined;
  if (!inner || typeof inner !== "object" || typeof inner.pane !== "number") return null;
  return inner;
}

// MARK: - Lightbox Modal

type LightboxItem = {
  url: string;
  mime: string;
  title: string;
  dimensions: string | null;
};

class MediaLightbox {
  private dialog: HTMLDialogElement;
  private img: HTMLImageElement;
  private titleEl: HTMLElement;
  private counterEl: HTMLElement;
  private zoomLabel: HTMLElement;
  private copyBtn: HTMLButtonElement;
  private downloadLink: HTMLAnchorElement;
  private stage: HTMLElement;
  private items: LightboxItem[] = [];
  private index = 0;
  private zoom = 1;
  private panX = 0;
  private panY = 0;
  private dragging = false;
  private dragStartX = 0;
  private dragStartY = 0;

  constructor() {
    this.dialog = document.createElement("dialog");
    this.dialog.className = "chat-lightbox";
    this.dialog.setAttribute("closedby", "any");
    this.dialog.setAttribute("aria-label", "Image preview");

    const topbar = document.createElement("div");
    topbar.className = "chat-lightbox-bar";
    this.titleEl = document.createElement("span");
    this.titleEl.className = "chat-lightbox-title";
    this.counterEl = document.createElement("span");
    this.counterEl.className = "chat-lightbox-counter";

    const controls = document.createElement("div");
    controls.className = "chat-lightbox-controls";
    const prevBtn = this.makeBtn("←", "Previous image (Left arrow)", () => this.step(-1));
    const nextBtn = this.makeBtn("→", "Next image (Right arrow)", () => this.step(1));
    const zoomOutBtn = this.makeBtn("−", "Zoom out (-)", () => this.setZoom(this.zoom / 1.25));
    this.zoomLabel = document.createElement("span");
    this.zoomLabel.className = "chat-lightbox-zoom";
    const zoomInBtn = this.makeBtn("+", "Zoom in (+)", () => this.setZoom(this.zoom * 1.25));
    const resetBtn = this.makeBtn("1:1", "Reset zoom (0)", () => this.resetView());
    this.copyBtn = this.makeBtn("Copy", "Copy image", () => void this.copyCurrent());
    this.downloadLink = document.createElement("a");
    this.downloadLink.className = "chat-lightbox-btn";
    this.downloadLink.textContent = "Save";
    const closeBtn = this.makeBtn("×", "Close (Escape)", () => this.close());
    controls.append(
      prevBtn,
      nextBtn,
      zoomOutBtn,
      this.zoomLabel,
      zoomInBtn,
      resetBtn,
      this.copyBtn,
      this.downloadLink,
      closeBtn,
    );
    topbar.append(this.titleEl, this.counterEl, controls);

    this.stage = document.createElement("div");
    this.stage.className = "chat-lightbox-stage";
    this.img = document.createElement("img");
    this.img.className = "chat-lightbox-img";
    this.img.draggable = false;
    this.stage.append(this.img);

    this.dialog.append(topbar, this.stage);

    // Safari fallback for `closedby="any"` (pointer press + release outside dialog box).
    if (!("closedBy" in HTMLDialogElement.prototype)) {
      let pressedOutside = false;
      const outside = (e: PointerEvent) => {
        const r = this.dialog.getBoundingClientRect();
        return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
      };
      this.dialog.addEventListener("pointerdown", (e) => {
        pressedOutside = outside(e);
      });
      this.dialog.addEventListener("pointerup", (e) => {
        if (pressedOutside && outside(e)) this.close();
        pressedOutside = false;
      });
    }

    this.dialog.addEventListener("keydown", (e) => {
      if (e.key === "ArrowLeft") {
        e.preventDefault();
        this.step(-1);
      } else if (e.key === "ArrowRight") {
        e.preventDefault();
        this.step(1);
      } else if (e.key === "+" || e.key === "=") {
        e.preventDefault();
        this.setZoom(this.zoom * 1.25);
      } else if (e.key === "-") {
        e.preventDefault();
        this.setZoom(this.zoom / 1.25);
      } else if (e.key === "0") {
        e.preventDefault();
        this.resetView();
      }
    });

    this.stage.addEventListener("pointerdown", (e) => {
      if (this.zoom <= 1) return;
      this.dragging = true;
      this.dragStartX = e.clientX - this.panX;
      this.dragStartY = e.clientY - this.panY;
      this.stage.setPointerCapture?.(e.pointerId);
    });
    this.stage.addEventListener("pointermove", (e) => {
      if (!this.dragging) return;
      this.panX = e.clientX - this.dragStartX;
      this.panY = e.clientY - this.dragStartY;
      this.applyTransform();
    });
    this.stage.addEventListener("pointerup", () => {
      this.dragging = false;
    });
    this.stage.addEventListener(
      "wheel",
      (e) => {
        if (!e.ctrlKey && !e.metaKey) return;
        e.preventDefault();
        const factor = e.deltaY < 0 ? 1.12 : 1 / 1.12;
        this.setZoom(this.zoom * factor);
      },
      { passive: false },
    );

    this.dialog.addEventListener("close", () => {
      this.dialog.returnValue = "";
      this.items = [];
    });
  }

  private makeBtn(label: string, title: string, onClick: () => void): HTMLButtonElement {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "chat-lightbox-btn";
    b.textContent = label;
    b.title = title;
    b.onclick = onClick;
    return b;
  }

  open(items: LightboxItem[], startIndex: number) {
    if (items.length === 0) return;
    if (!this.dialog.isConnected && typeof document !== "undefined") {
      document.body.append(this.dialog);
    }
    this.items = items;
    this.index = Math.max(0, Math.min(startIndex, items.length - 1));
    this.resetView();
    this.renderCurrent();
    if (!this.dialog.open) this.dialog.showModal();
  }

  close() {
    if (this.dialog.open) this.dialog.close();
  }

  dispose() {
    this.close();
    this.dialog.remove();
  }

  private step(delta: number) {
    if (this.items.length <= 1) return;
    this.index = (this.index + delta + this.items.length) % this.items.length;
    this.resetView();
    this.renderCurrent();
  }

  private resetView() {
    this.zoom = 1;
    this.panX = 0;
    this.panY = 0;
    this.applyTransform();
  }

  private setZoom(next: number) {
    this.zoom = Math.max(0.25, Math.min(8, next));
    if (this.zoom <= 1) {
      this.panX = 0;
      this.panY = 0;
    }
    this.applyTransform();
  }

  private applyTransform() {
    this.img.style.transform = `translate(${this.panX}px, ${this.panY}px) scale(${this.zoom})`;
    this.zoomLabel.textContent = `${Math.round(this.zoom * 100)}%`;
    this.stage.classList.toggle("zoomed", this.zoom > 1);
  }

  private renderCurrent() {
    const cur = this.items[this.index];
    if (!cur) return;
    this.img.src = cur.url;
    this.img.alt = cur.title;
    this.titleEl.textContent = cur.dimensions ? `${cur.title} · ${cur.dimensions}` : cur.title;
    this.counterEl.textContent = this.items.length > 1 ? `${this.index + 1} / ${this.items.length}` : "";
    this.downloadLink.href = cur.url;
    this.downloadLink.download = cur.title;
    this.copyBtn.disabled = typeof navigator === "undefined" || !navigator.clipboard?.write;
  }

  private async copyCurrent() {
    const cur = this.items[this.index];
    if (!cur || typeof ClipboardItem === "undefined" || !navigator.clipboard?.write) return;
    try {
      const resp = await fetch(cur.url);
      const blob = await resp.blob();
      await navigator.clipboard.write([new ClipboardItem({ [blob.type || cur.mime]: blob })]);
      this.copyBtn.textContent = "Copied";
      setTimeout(() => {
        this.copyBtn.textContent = "Copy";
      }, 1400);
    } catch {
      this.copyBtn.textContent = "Failed";
      setTimeout(() => {
        this.copyBtn.textContent = "Copy";
      }, 1400);
    }
  }
}

// MARK: - Chat Pane DOM Controller

export type ChatPaneOptions = {
  pane: number;
  transport: ChatTransport;
  mediaCache: MediaBlobCache;
  readOnly?: () => boolean;
  onToggleTerminal: () => void;
  onFocusPane: () => void;
};

type ActivityStepSnapshot =
  | { kind: "thinking"; seq: number; text: string }
  | {
      kind: "tool";
      callId: string;
      name: string;
      summary: string;
      detail: string | null;
      isDiff: boolean;
      output: string | null;
      isError: boolean;
      truncated: boolean;
      completed: boolean;
      mediaSig: string;
    };

type TurnSnapshot =
  | { kind: "user"; seq: number; text: string; expanded: boolean; mediaSig: string }
  | { kind: "assistant"; seq: number; text: string; cwd: string; summaryKey: string | null; mediaSig: string }
  | {
      kind: "activity";
      seq: number;
      isLive: boolean;
      gitRoot: string;
      cwd: string;
      steps: ActivityStepSnapshot[];
    }
  | { kind: "notice"; seq: number; text: string; isError: boolean }
  | { kind: "other"; seq: number; label: string; text: string };

type RenderedTurn = {
  key: string;
  kind: DisplayItem["kind"];
  snapshot: TurnSnapshot;
  el: HTMLElement;
  parsedMarkdown?: { text: string; blocks: MarkdownBlock[] };
};

function turnSnapshotsEqual(a: TurnSnapshot, b: TurnSnapshot): boolean {
  if (a.kind !== b.kind || a.seq !== b.seq) return false;
  switch (a.kind) {
    case "user":
      return b.kind === "user" && a.text === b.text && a.expanded === b.expanded && a.mediaSig === b.mediaSig;
    case "assistant":
      return (
        b.kind === "assistant" &&
        a.text === b.text &&
        a.cwd === b.cwd &&
        a.summaryKey === b.summaryKey &&
        a.mediaSig === b.mediaSig
      );
    case "activity": {
      if (
        b.kind !== "activity" ||
        a.isLive !== b.isLive ||
        a.gitRoot !== b.gitRoot ||
        a.cwd !== b.cwd ||
        a.steps.length !== b.steps.length
      ) {
        return false;
      }
      for (let i = 0; i < a.steps.length; i++) {
        const sa = a.steps[i];
        const sb = b.steps[i];
        if (sa.kind !== sb.kind) return false;
        if (sa.kind === "thinking") {
          if (sb.kind !== "thinking" || sa.seq !== sb.seq || sa.text !== sb.text) return false;
        } else {
          if (
            sb.kind !== "tool" ||
            sa.callId !== sb.callId ||
            sa.name !== sb.name ||
            sa.summary !== sb.summary ||
            sa.detail !== sb.detail ||
            sa.isDiff !== sb.isDiff ||
            sa.output !== sb.output ||
            sa.isError !== sb.isError ||
            sa.truncated !== sb.truncated ||
            sa.completed !== sb.completed ||
            sa.mediaSig !== sb.mediaSig
          ) {
            return false;
          }
        }
      }
      return true;
    }
    case "notice":
      return b.kind === "notice" && a.text === b.text && a.isError === b.isError;
    case "other":
      return b.kind === "other" && a.label === b.label && a.text === b.text;
  }
}

export class ChatPaneController {
  readonly root: HTMLElement;
  readonly stream: PaneChatStream;
  private timelineEl: HTMLElement;
  private colEl: HTMLElement;
  private olderBtnEl: HTMLButtonElement | null = null;
  private errorEl: HTMLElement | null = null;
  private emptyEl: HTMLElement | null = null;
  private renderedTurns: RenderedTurn[] = [];
  private hasRenderedOnce = false;
  private renderRafId: number | null = null;
  private renderDirty = false;
  private jumpBtn: HTMLButtonElement;
  private permDockEl: HTMLElement;
  private composerWrap: HTMLElement;
  private textarea: HTMLTextAreaElement;
  private sendBtn: HTMLButtonElement;
  private stopBtn: HTMLButtonElement;
  private acEl: HTMLElement;
  private headerTitleEl: HTMLElement;
  private headerDotEl: HTMLElement;
  private lastHeaderTitle = "";
  private lastHeaderDotClass = "agent";
  private lastStopHidden = true;
  private lastPermSig = "";
  private info: AgentPaneMeta | undefined;
  private pendingPrompt: PendingPromptInfo | null = null;
  private pendingPromptFetchedFor: number | null = null;
  private expandedPrompts = new Set<number>();
  private openActivities = new Set<string>();
  private stickToBottom = true;
  private disposed = false;
  private mediaErrors = new Map<string, string>();
  private mediaLoading = new Set<string>();
  private mediaPendingPaint = new Set<string>();
  private mediaEvicted = new Set<string>();
  private unsubscribeMediaEvict: () => void;
  private lightbox = new MediaLightbox();
  private acMatches: PathSearchItem[] = [];
  private acIndex = 0;
  private acRange: { start: number; end: number } | null = null;
  private acTimer: ReturnType<typeof setTimeout> | undefined;
  private acSeq = 0;
  private denyReasonOpen = false;

  constructor(private opts: ChatPaneOptions) {
    this.stream = new PaneChatStream(opts.pane);
    this.unsubscribeMediaEvict = opts.mediaCache.onEvict((ev) => {
      if (this.disposed || ev.pane !== this.opts.pane) return;
      if (ev.evictedByPane === this.opts.pane) {
        if (!this.mediaLoading.has(ev.id) && this.stream.hasMediaId(ev.id)) {
          this.mediaPendingPaint.delete(ev.id);
          this.mediaEvicted.add(ev.id);
        }
      } else if (this.mediaPendingPaint.has(ev.id)) {
        this.mediaPendingPaint.delete(ev.id);
        if (this.stream.hasMediaId(ev.id)) {
          this.mediaEvicted.add(ev.id);
        }
      }
    });

    this.root = document.createElement("div");
    this.root.className = "chat-pane";
    this.root.dataset.pane = String(opts.pane);
    this.root.addEventListener("pointerdown", () => this.opts.onFocusPane());

    // Compact native-matched pane header bar
    const header = document.createElement("div");
    header.className = "pane-bar chat-pane-bar";
    this.headerDotEl = document.createElement("span");
    this.headerDotEl.className = "agent";
    this.headerTitleEl = document.createElement("span");
    this.headerTitleEl.className = "pane-bar-title";
    this.lastHeaderTitle = `Pane ${opts.pane}`;
    this.headerTitleEl.textContent = this.lastHeaderTitle;
    const termBtn = document.createElement("button");
    termBtn.type = "button";
    termBtn.className = "pane-bar-toggle active";
    termBtn.textContent = "Terminal";
    termBtn.title = "Switch back to Terminal view";
    termBtn.setAttribute("aria-pressed", "true");
    termBtn.onclick = (e) => {
      e.stopPropagation();
      this.opts.onToggleTerminal();
    };
    header.append(this.headerDotEl, this.headerTitleEl, termBtn);

    // Scrollable timeline
    const scrollWrap = document.createElement("div");
    scrollWrap.className = "chat-scroll-wrap";
    this.timelineEl = document.createElement("div");
    this.timelineEl.className = "chat-scroll";
    this.colEl = document.createElement("div");
    this.colEl.className = "chat-column";
    this.timelineEl.append(this.colEl);
    this.timelineEl.addEventListener("scroll", () => {
      const dist = this.timelineEl.scrollHeight - this.timelineEl.scrollTop - this.timelineEl.clientHeight;
      this.stickToBottom = dist <= 32;
      this.jumpBtn.hidden = this.stickToBottom;
    });

    this.jumpBtn = document.createElement("button");
    this.jumpBtn.type = "button";
    this.jumpBtn.className = "chat-jump-latest";
    this.jumpBtn.textContent = "↓ Latest";
    this.jumpBtn.hidden = true;
    this.jumpBtn.onclick = () => {
      this.stickToBottom = true;
      this.timelineEl.scrollTop = this.timelineEl.scrollHeight;
      this.jumpBtn.hidden = true;
    };
    scrollWrap.append(this.timelineEl, this.jumpBtn);

    // Pinned permission dock
    this.permDockEl = document.createElement("div");
    this.permDockEl.className = "chat-permission-dock";
    this.permDockEl.hidden = true;

    // Pinned composer
    this.composerWrap = document.createElement("div");
    this.composerWrap.className = "chat-composer";

    this.acEl = document.createElement("div");
    this.acEl.className = "chat-autocomplete";
    this.acEl.setAttribute("role", "listbox");
    this.acEl.hidden = true;

    const composerRow = document.createElement("div");
    composerRow.className = "chat-composer-row";
    this.textarea = document.createElement("textarea");
    this.textarea.className = "chat-input";
    this.textarea.rows = 1;
    this.textarea.placeholder = "Message agent… (Enter to send, Shift+Enter for newline, @ for files)";
    this.textarea.setAttribute("aria-label", "Message agent");
    this.textarea.addEventListener("keydown", (e) => this.handleComposerKeydown(e));
    this.textarea.addEventListener("input", () => {
      this.autoGrowTextarea();
      this.updateAutocomplete();
    });

    const btnCol = document.createElement("div");
    btnCol.className = "chat-composer-actions";
    this.stopBtn = document.createElement("button");
    this.stopBtn.type = "button";
    this.stopBtn.className = "chat-stop-btn";
    this.stopBtn.textContent = "Stop";
    this.stopBtn.title = "Interrupt agent";
    this.stopBtn.hidden = true;
    this.stopBtn.onclick = () => void this.interrupt();

    this.sendBtn = document.createElement("button");
    this.sendBtn.type = "button";
    this.sendBtn.className = "chat-send-btn";
    this.sendBtn.textContent = "Send";
    this.sendBtn.onclick = () => void this.submitPrompt();

    btnCol.append(this.stopBtn, this.sendBtn);
    composerRow.append(this.textarea, btnCol);
    this.composerWrap.append(this.acEl, composerRow);

    this.root.append(header, scrollWrap, this.permDockEl, this.composerWrap);
    this.syncReadOnly();
  }

  syncReadOnly() {
    const ro = Boolean(this.opts.readOnly?.());
    this.textarea.disabled = ro;
    this.sendBtn.disabled = ro;
    this.textarea.placeholder = ro
      ? "Read-only share — request keyboard control to message agent"
      : "Message agent… (Enter to send, Shift+Enter for newline, @ for files)";
    if (ro) {
      this.closeAutocomplete();
      this.stopBtn.hidden = true;
      this.lastStopHidden = true;
    } else {
      const stopHidden =
        this.info?.agent?.status !== "Working" || !this.opts.transport.capabilities().includes("agent-interrupt");
      this.stopBtn.hidden = stopHidden;
      this.lastStopHidden = stopHidden;
    }
    this.renderPermissionDock();
  }

  focus() {
    this.textarea.focus({ preventScroll: true });
  }

  updatePaneInfo(info: AgentPaneMeta | undefined) {
    const prevIsWorking = this.info?.agent?.status === "Working";
    const prevGitRoot = this.info?.git?.root ?? null;
    const prevCwd = this.info?.cwd ?? null;
    this.info = info;

    const agent = info?.agent;
    const nextTitle = agent
      ? `${agent.name} · ${info?.title || `Pane ${this.opts.pane}`}`
      : info?.title || `Pane ${this.opts.pane}`;
    if (nextTitle !== this.lastHeaderTitle) {
      this.lastHeaderTitle = nextTitle;
      this.headerTitleEl.textContent = nextTitle;
    }
    const status = agent?.status ?? "Idle";
    const statusCls = status.replace(/[A-Z]/g, (c, i) => (i ? "-" : "") + c.toLowerCase());
    const nextDotClass = `agent ${statusCls}`;
    if (nextDotClass !== this.lastHeaderDotClass) {
      this.lastHeaderDotClass = nextDotClass;
      this.headerDotEl.className = nextDotClass;
    }
    const ro = Boolean(this.opts.readOnly?.());
    const nextStopHidden =
      ro || agent?.status !== "Working" || !this.opts.transport.capabilities().includes("agent-interrupt");
    if (nextStopHidden !== this.lastStopHidden) {
      this.lastStopHidden = nextStopHidden;
      this.stopBtn.hidden = nextStopHidden;
    }

    const permId = agent?.permission ?? null;
    if (permId === null) {
      this.pendingPrompt = null;
      this.pendingPromptFetchedFor = null;
      this.denyReasonOpen = false;
      this.renderPermissionDock();
    } else if (this.pendingPromptFetchedFor !== permId) {
      this.pendingPromptFetchedFor = permId;
      this.renderPermissionDock();
      void this.fetchPendingPrompt(permId);
    } else {
      this.renderPermissionDock();
    }

    const nextIsWorking = agent?.status === "Working";
    const nextGitRoot = info?.git?.root ?? null;
    const nextCwd = info?.cwd ?? null;
    if (
      !this.hasRenderedOnce ||
      prevIsWorking !== nextIsWorking ||
      prevGitRoot !== nextGitRoot ||
      prevCwd !== nextCwd
    ) {
      this.scheduleRender();
    }
  }

  private async fetchPendingPrompt(permId: number) {
    try {
      const r = (await this.opts.transport.request({ GetPendingPrompt: { pane: this.opts.pane } })) as {
        PendingPrompt?: PendingPromptInfo | null;
      };
      if (this.disposed) return;
      if (this.info?.agent?.permission !== permId) return;
      this.pendingPrompt = r?.PendingPrompt ?? null;
      this.renderPermissionDock();
    } catch {
      // Fall back to PaneInfo.agent.message.
    }
  }

  async subscribe() {
    const caps = this.opts.transport.capabilities();
    const useV2 = caps.includes("agent-media");
    try {
      const req = useV2
        ? { SubscribeAgentV2: { pane: this.opts.pane, limit: 80 } }
        : { SubscribeAgent: { pane: this.opts.pane, limit: 80 } };
      const resp = await this.opts.transport.request(req);
      if (this.disposed) return;
      const snap = unwrapAgentStreamResponse(resp);
      if (snap && snap.pane === this.opts.pane) {
        if (this.stream.applySnapshot(snap)) this.pruneMediaTracking();
        this.flushRender();
      }
    } catch (err) {
      if (this.disposed) return;
      this.stream.error = err instanceof Error ? err.message : String(err);
      this.flushRender();
    }
  }

  async loadOlder() {
    if (this.stream.loadingOlder || !this.stream.hasMore || this.stream.items.length === 0) return;
    this.stream.loadingOlder = true;
    this.flushRender();
    const beforeSeq = this.stream.items[0].seq;
    const prevHeight = this.timelineEl.scrollHeight;
    const prevTop = this.timelineEl.scrollTop;
    const useV2 = this.opts.transport.capabilities().includes("agent-media");
    try {
      const req = useV2
        ? { AgentStreamPageV2: { pane: this.opts.pane, before_seq: beforeSeq, limit: 60 } }
        : { AgentStreamPage: { pane: this.opts.pane, before_seq: beforeSeq, limit: 60 } };
      const resp = await this.opts.transport.request(req);
      if (this.disposed) return;
      const snap = unwrapAgentStreamResponse(resp);
      if (snap && snap.pane === this.opts.pane) {
        if (this.stream.applySnapshot(snap, true)) this.pruneMediaTracking();
      }
    } catch {
      // Keep existing items.
    } finally {
      this.stream.loadingOlder = false;
      if (!this.disposed) {
        this.flushRender();
        const delta = this.timelineEl.scrollHeight - prevHeight;
        if (delta > 0) this.timelineEl.scrollTop = prevTop + delta;
      }
    }
  }

  applyDelta(delta: AgentStreamDelta) {
    if (delta.pane !== this.opts.pane) return;
    if (this.stream.applyDelta(delta)) this.pruneMediaTracking();
    this.scheduleRender();
  }

  private pruneMediaTracking() {
    for (const id of this.mediaEvicted) {
      if (!this.stream.hasMediaId(id)) this.mediaEvicted.delete(id);
    }
    for (const id of this.mediaPendingPaint) {
      if (!this.stream.hasMediaId(id)) this.mediaPendingPaint.delete(id);
    }
    for (const id of this.mediaErrors.keys()) {
      if (!this.stream.hasMediaId(id)) this.mediaErrors.delete(id);
    }
  }

  dispose(sendUnsubscribe: boolean) {
    if (this.disposed) return;
    this.disposed = true;
    this.renderDirty = false;
    if (this.renderRafId !== null) {
      if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(this.renderRafId);
      this.renderRafId = null;
    }
    clearTimeout(this.acTimer);
    this.lightbox.dispose();
    this.unsubscribeMediaEvict();
    this.opts.mediaCache.revokePane(this.opts.pane);
    this.mediaErrors.clear();
    this.mediaLoading.clear();
    this.mediaPendingPaint.clear();
    this.mediaEvicted.clear();
    if (sendUnsubscribe) {
      void this.opts.transport.request({ UnsubscribeAgent: { pane: this.opts.pane } }).catch(() => {});
    }
    this.root.remove();
  }

  private autoGrowTextarea() {
    this.textarea.style.height = "auto";
    this.textarea.style.height = `${Math.min(this.textarea.scrollHeight, 160)}px`;
  }

  private handleComposerKeydown(e: KeyboardEvent) {
    if (this.acEl.hidden === false && this.acMatches.length > 0) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        this.acIndex = (this.acIndex + 1) % this.acMatches.length;
        this.renderAutocomplete();
        return;
      }
      if (e.key === "ArrowUp") {
        e.preventDefault();
        this.acIndex = (this.acIndex - 1 + this.acMatches.length) % this.acMatches.length;
        this.renderAutocomplete();
        return;
      }
      if (e.key === "Tab") {
        e.preventDefault();
        this.acceptAutocomplete(this.acMatches[this.acIndex]);
        return;
      }
      if (e.key === "Escape") {
        e.preventDefault();
        this.closeAutocomplete();
        return;
      }
    }

    const action = classifyComposerKeydown(e, !this.acEl.hidden && this.acMatches.length > 0);
    if (action === "autocomplete") {
      e.preventDefault();
      this.acceptAutocomplete(this.acMatches[this.acIndex]);
      return;
    }
    if (action === "send") {
      e.preventDefault();
      void this.submitPrompt();
    }
  }

  private updateAutocomplete() {
    if (!this.opts.transport.capabilities().includes("path-search")) return;
    const pos = this.textarea.selectionStart ?? this.textarea.value.length;
    const before = this.textarea.value.slice(0, pos);
    const match = before.match(/(?:^|\s)@([^\s@]*)$/);
    if (!match) {
      this.closeAutocomplete();
      return;
    }
    const query = match[1];
    const start = pos - query.length - 1;
    this.acRange = { start, end: pos };
    clearTimeout(this.acTimer);
    const seq = ++this.acSeq;
    this.acTimer = setTimeout(() => {
      void this.opts.transport
        .request({ SearchPaths: { pane: this.opts.pane, query } })
        .then((r: any) => {
          if (this.disposed || seq !== this.acSeq) return;
          const items = (r?.PathMatches?.items ?? []) as PathSearchItem[];
          this.acMatches = items.slice(0, 12);
          this.acIndex = 0;
          this.renderAutocomplete();
        })
        .catch(() => {
          if (seq === this.acSeq) this.closeAutocomplete();
        });
    }, 90);
  }

  private renderAutocomplete() {
    this.acEl.replaceChildren();
    if (this.acMatches.length === 0) {
      this.acEl.hidden = true;
      return;
    }
    this.acEl.hidden = false;
    this.acMatches.forEach((m, idx) => {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = `chat-ac-item${idx === this.acIndex ? " active" : ""}`;
      btn.setAttribute("role", "option");
      btn.setAttribute("aria-selected", String(idx === this.acIndex));
      btn.textContent = m.text;
      btn.onclick = () => this.acceptAutocomplete(m);
      this.acEl.append(btn);
    });
  }

  private acceptAutocomplete(item: PathSearchItem | undefined) {
    if (!item || !this.acRange) {
      this.closeAutocomplete();
      return;
    }
    const val = this.textarea.value;
    const insert = `@${item.text} `;
    this.textarea.value = val.slice(0, this.acRange.start) + insert + val.slice(this.acRange.end);
    const nextPos = this.acRange.start + insert.length;
    this.textarea.setSelectionRange(nextPos, nextPos);
    this.closeAutocomplete();
    this.autoGrowTextarea();
    this.textarea.focus();
  }

  private closeAutocomplete() {
    clearTimeout(this.acTimer);
    this.acMatches = [];
    this.acRange = null;
    this.acEl.hidden = true;
    this.acEl.replaceChildren();
  }

  private async submitPrompt() {
    if (this.opts.readOnly?.()) return;
    const text = normalizePromptText(this.textarea.value).trim();
    if (!text) return;
    this.textarea.value = "";
    this.closeAutocomplete();
    this.autoGrowTextarea();
    this.stickToBottom = true;
    try {
      await this.opts.transport.request({
        AgentPrompt: {
          pane: this.opts.pane,
          text,
          wait: false,
          timeout_ms: DEFAULT_PROMPT_TIMEOUT_MS,
        },
      });
    } catch (err) {
      if (!this.disposed) {
        this.stream.error = err instanceof Error ? err.message : String(err);
        this.scheduleRender();
      }
    }
  }

  private async interrupt() {
    if (this.opts.readOnly?.()) return;
    try {
      await this.opts.transport.request({ InterruptAgent: { pane: this.opts.pane } });
    } catch {
      // Ignore if agent already stopped.
    }
  }

  private renderPermissionDock() {
    const permId = this.info?.agent?.permission ?? null;
    const ro = Boolean(this.opts.readOnly?.());
    const supportsExt = this.opts.transport.capabilities().includes("permission-actions");
    const sig =
      permId === null
        ? "none"
        : JSON.stringify([
            permId,
            ro,
            supportsExt,
            this.denyReasonOpen,
            this.pendingPrompt?.title ?? null,
            this.pendingPrompt?.request ?? null,
            this.pendingPrompt?.body ?? null,
            this.info?.agent?.name ?? null,
            this.info?.agent?.message ?? null,
          ]);
    if (sig === this.lastPermSig) return;
    this.lastPermSig = sig;

    this.permDockEl.replaceChildren();
    if (permId === null) {
      this.permDockEl.hidden = true;
      return;
    }
    this.permDockEl.hidden = false;

    const head = document.createElement("div");
    head.className = "chat-perm-title";
    head.textContent = this.pendingPrompt?.title || `${this.info?.agent?.name ?? "Agent"} needs permission`;
    this.permDockEl.append(head);

    const reqText = this.pendingPrompt?.request ?? this.pendingPrompt?.body ?? this.info?.agent?.message;
    if (reqText) {
      const pre = document.createElement("pre");
      pre.className = "chat-perm-body";
      pre.textContent = reqText;
      this.permDockEl.append(pre);
    }

    if (ro) {
      const note = document.createElement("div");
      note.className = "notice-readonly-note";
      note.textContent = "Read-only share — approval disabled";
      this.permDockEl.append(note);
      return;
    }

    const actions = document.createElement("div");
    actions.className = "chat-perm-actions";

    const answer = (payload: unknown) => {
      void this.opts.transport.request(payload).catch(() => {});
    };

    const allowOnce = document.createElement("button");
    allowOnce.type = "button";
    allowOnce.className = "chat-perm-allow";
    allowOnce.textContent = "Allow";
    allowOnce.onclick = () =>
      answer(
        supportsExt
          ? { AnswerPermissionWith: { pane: this.opts.pane, prompt: permId, action: "AllowOnce" } }
          : { AnswerPermission: { pane: this.opts.pane, prompt: permId, allow: true } },
      );
    actions.append(allowOnce);

    if (supportsExt) {
      const allowSession = document.createElement("button");
      allowSession.type = "button";
      allowSession.className = "chat-perm-session";
      allowSession.textContent = "Allow for Session";
      allowSession.onclick = () =>
        answer({ AnswerPermissionWith: { pane: this.opts.pane, prompt: permId, action: "AllowForSession" } });
      actions.append(allowSession);
    }

    const denyBtn = document.createElement("button");
    denyBtn.type = "button";
    denyBtn.className = "chat-perm-deny";
    denyBtn.textContent = "Deny";
    denyBtn.onclick = () =>
      answer(
        supportsExt
          ? { AnswerPermissionWith: { pane: this.opts.pane, prompt: permId, action: "Deny" } }
          : { AnswerPermission: { pane: this.opts.pane, prompt: permId, allow: false } },
      );
    actions.append(denyBtn);

    if (supportsExt) {
      const reasonToggle = document.createElement("button");
      reasonToggle.type = "button";
      reasonToggle.className = "chat-perm-reason-btn";
      reasonToggle.textContent = "Deny with reason…";
      reasonToggle.onclick = () => {
        this.denyReasonOpen = !this.denyReasonOpen;
        this.renderPermissionDock();
      };
      actions.append(reasonToggle);
    }
    this.permDockEl.append(actions);

    if (supportsExt && this.denyReasonOpen) {
      const form = document.createElement("form");
      form.className = "chat-perm-reason-form";
      const input = document.createElement("input");
      input.type = "text";
      input.className = "chat-perm-reason-input";
      input.placeholder = "Tell the agent why…";
      const send = document.createElement("button");
      send.type = "submit";
      send.className = "chat-perm-deny";
      send.textContent = "Send denial";
      form.onsubmit = (e) => {
        e.preventDefault();
        const reason = input.value.trim();
        if (!reason) return;
        answer({ AnswerPermissionWith: { pane: this.opts.pane, prompt: permId, action: { DenyWithReason: { reason } } } });
      };
      form.append(input, send);
      this.permDockEl.append(form);
    }
  }

  private scheduleRender() {
    if (this.disposed) return;
    if (typeof requestAnimationFrame !== "function") {
      this.renderTimeline();
      return;
    }
    this.renderDirty = true;
    if (this.renderRafId !== null) return;
    this.renderRafId = requestAnimationFrame(() => {
      this.renderRafId = null;
      if (this.disposed || !this.renderDirty) return;
      this.renderDirty = false;
      this.renderTimeline();
    });
  }

  private flushRender() {
    if (this.disposed) return;
    if (this.renderRafId !== null) {
      if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(this.renderRafId);
      this.renderRafId = null;
    }
    this.renderDirty = false;
    this.renderTimeline();
  }

  private mediaSignature(attachments: readonly AgentMediaRef[]): string {
    if (attachments.length === 0) return "";
    const entries: unknown[] = [];
    for (const ref of attachments) {
      const id = "Inline" in ref ? ref.Inline.id : ref.Path.id;
      const cached = this.opts.mediaCache.peek(this.opts.pane, id);
      const err = cached ? null : (this.mediaErrors.get(id) ?? null);
      const evicted =
        !cached &&
        err === null &&
        !this.mediaLoading.has(id) &&
        (this.mediaEvicted.has(id) || this.mediaPendingPaint.has(id));
      const state = cached ? "cached" : err !== null ? "error" : evicted ? "evicted" : "loading";
      entries.push([ref, state, cached?.url ?? null, err]);
    }
    return JSON.stringify(entries);
  }

  private buildTurnSnapshot(item: DisplayItem, isLive: boolean): TurnSnapshot {
    const gitRoot = this.info?.git?.root ?? "";
    const cwd = this.info?.cwd ?? "";
    switch (item.kind) {
      case "user":
        return {
          kind: "user",
          seq: item.seq,
          text: item.text,
          expanded: this.expandedPrompts.has(item.seq),
          mediaSig: this.mediaSignature(item.attachments),
        };
      case "assistant":
        return {
          kind: "assistant",
          seq: item.seq,
          text: item.text,
          cwd,
          summaryKey: item.summary ? formatTurnSummary(item.summary) : null,
          mediaSig: this.mediaSignature(item.attachments),
        };
      case "activity":
        return {
          kind: "activity",
          seq: item.seq,
          isLive,
          gitRoot,
          cwd,
          steps: item.steps.map((step): ActivityStepSnapshot =>
            step.kind === "thinking"
              ? { kind: "thinking", seq: step.seq, text: step.text }
              : {
                  kind: "tool",
                  callId: step.run.callId,
                  name: step.run.name,
                  summary: step.run.summary,
                  detail: step.run.detail,
                  isDiff: step.run.isDiff,
                  output: step.run.output,
                  isError: step.run.isError,
                  truncated: step.run.truncated,
                  completed: step.run.completed,
                  mediaSig: this.mediaSignature(step.run.attachments),
                },
          ),
        };
      case "notice":
        return { kind: "notice", seq: item.seq, text: item.text, isError: item.isError };
      case "other":
        return { kind: "other", seq: item.seq, label: item.label, text: item.text };
    }
  }

  private renderDisplayItem(
    item: DisplayItem,
    isLive: boolean,
    parsedMarkdown?: { text: string; blocks: MarkdownBlock[] },
  ): { el: HTMLElement; parsedMarkdown?: { text: string; blocks: MarkdownBlock[] } } {
    switch (item.kind) {
      case "user": {
        const el = document.createElement("section");
        el.className = "chat-user";
        this.populateUserTurn(el, item);
        return { el };
      }
      case "assistant": {
        const el = document.createElement("article");
        el.className = "chat-assistant";
        const nextParsed = this.populateAssistantTurn(el, item, parsedMarkdown);
        return { el, parsedMarkdown: nextParsed };
      }
      case "activity": {
        const el = document.createElement("details");
        el.className = "chat-activity";
        this.populateActivityGroup(el, item, isLive);
        return { el };
      }
      case "notice": {
        const el = document.createElement("div");
        this.populateNoticeTurn(el, item);
        return { el };
      }
      case "other": {
        const el = document.createElement("div");
        this.populateOtherTurn(el, item);
        return { el };
      }
    }
  }

  private patchTurnInPlace(turn: RenderedTurn, item: DisplayItem, isLive: boolean) {
    switch (item.kind) {
      case "user":
        this.populateUserTurn(turn.el, item);
        break;
      case "assistant":
        turn.parsedMarkdown = this.populateAssistantTurn(turn.el, item, turn.parsedMarkdown);
        break;
      case "activity":
        this.populateActivityGroup(turn.el as HTMLDetailsElement, item, isLive);
        break;
      case "notice":
        this.populateNoticeTurn(turn.el, item);
        break;
      case "other":
        this.populateOtherTurn(turn.el, item);
        break;
    }
  }

  private populateNoticeTurn(el: HTMLElement, item: Extract<DisplayItem, { kind: "notice" }>) {
    el.className = `chat-notice${item.isError ? " error" : ""}`;
    el.textContent = item.text;
  }

  private populateOtherTurn(el: HTMLElement, item: Extract<DisplayItem, { kind: "other" }>) {
    el.className = "chat-notice";
    el.textContent = item.label ? `${item.label}: ${item.text}` : item.text;
  }

  private renderTimeline() {
    this.hasRenderedOnce = true;
    const entries = buildTimelineEntries(this.stream.items);
    const display = groupDisplayItems(entries, this.info?.git?.root, this.info?.cwd);

    const wantOlder = this.stream.hasMore;
    const wantError = Boolean(this.stream.error);
    const wantEmpty = display.length === 0;
    const headerChanged =
      wantOlder !== (this.olderBtnEl !== null) ||
      wantError !== (this.errorEl !== null) ||
      wantEmpty !== (this.emptyEl !== null);

    const syncTimelineControls = () => {
      if (wantOlder && this.olderBtnEl) {
        const nextDisabled = this.stream.loadingOlder;
        const nextText = this.stream.loadingOlder ? "Loading older…" : "Load older messages";
        if (this.olderBtnEl.disabled !== nextDisabled) this.olderBtnEl.disabled = nextDisabled;
        if (this.olderBtnEl.textContent !== nextText) this.olderBtnEl.textContent = nextText;
      }
      if (wantError && this.errorEl) {
        const nextError = this.stream.error!;
        if (this.errorEl.textContent !== nextError) this.errorEl.textContent = nextError;
      }
      if (wantEmpty && this.emptyEl) {
        const nextEmpty =
          this.stream.supported === false
            ? "Structured transcript is not available for this session yet."
            : "Waiting for agent activity…";
        if (this.emptyEl.textContent !== nextEmpty) this.emptyEl.textContent = nextEmpty;
      }
    };

    const isWorking = this.info?.agent?.status === "Working";
    const lastIdx = display.length - 1;
    const nextKeys: string[] = new Array(display.length);
    const nextSnapshots: TurnSnapshot[] = new Array(display.length);
    for (let idx = 0; idx < display.length; idx++) {
      const item = display[idx];
      nextKeys[idx] = `${item.kind}:${item.id}`;
      nextSnapshots[idx] = this.buildTurnSnapshot(item, isWorking && idx === lastIdx);
    }

    let canIncremental = !headerChanged && display.length >= this.renderedTurns.length;
    if (canIncremental) {
      for (let i = 0; i < this.renderedTurns.length; i++) {
        if (this.renderedTurns[i].key !== nextKeys[i]) {
          canIncremental = false;
          break;
        }
      }
    }

    if (canIncremental) {
      syncTimelineControls();
      for (let i = 0; i < this.renderedTurns.length; i++) {
        const turn = this.renderedTurns[i];
        const snap = nextSnapshots[i];
        if (!turnSnapshotsEqual(turn.snapshot, snap)) {
          this.patchTurnInPlace(turn, display[i], isWorking && i === lastIdx);
          turn.snapshot = snap;
        }
      }
      for (let i = this.renderedTurns.length; i < display.length; i++) {
        const item = display[i];
        const rendered = this.renderDisplayItem(item, isWorking && i === lastIdx);
        this.colEl.append(rendered.el);
        this.renderedTurns.push({
          key: nextKeys[i],
          kind: item.kind,
          snapshot: nextSnapshots[i],
          el: rendered.el,
          parsedMarkdown: rendered.parsedMarkdown,
        });
      }
      if (this.stickToBottom) {
        this.timelineEl.scrollTop = this.timelineEl.scrollHeight;
        this.jumpBtn.hidden = true;
      }
      return;
    }

    const prevTop = this.stickToBottom ? 0 : this.timelineEl.scrollTop;
    const prevByKey = new Map<string, RenderedTurn>();
    for (const turn of this.renderedTurns) {
      prevByKey.set(turn.key, turn);
    }

    const children: HTMLElement[] = [];
    if (wantOlder) {
      if (!this.olderBtnEl) {
        const olderBtn = document.createElement("button");
        olderBtn.type = "button";
        olderBtn.className = "chat-load-older";
        olderBtn.onclick = () => void this.loadOlder();
        this.olderBtnEl = olderBtn;
      }
      children.push(this.olderBtnEl);
    } else {
      this.olderBtnEl = null;
    }

    if (wantError) {
      if (!this.errorEl) {
        const err = document.createElement("div");
        err.className = "chat-notice error";
        this.errorEl = err;
      }
      children.push(this.errorEl);
    } else {
      this.errorEl = null;
    }

    if (wantEmpty) {
      if (!this.emptyEl) {
        const empty = document.createElement("div");
        empty.className = "chat-empty";
        this.emptyEl = empty;
      }
      children.push(this.emptyEl);
    } else {
      this.emptyEl = null;
    }

    syncTimelineControls();

    const nextTurns: RenderedTurn[] = [];
    for (let idx = 0; idx < display.length; idx++) {
      const item = display[idx];
      const key = nextKeys[idx];
      const snap = nextSnapshots[idx];
      const isLive = isWorking && idx === lastIdx;
      const prev = prevByKey.get(key);
      if (prev && prev.kind === item.kind) {
        if (!turnSnapshotsEqual(prev.snapshot, snap)) {
          this.patchTurnInPlace(prev, item, isLive);
          prev.snapshot = snap;
        }
        nextTurns.push(prev);
        children.push(prev.el);
      } else {
        const rendered = this.renderDisplayItem(item, isLive);
        nextTurns.push({
          key,
          kind: item.kind,
          snapshot: snap,
          el: rendered.el,
          parsedMarkdown: rendered.parsedMarkdown,
        });
        children.push(rendered.el);
      }
    }

    this.renderedTurns = nextTurns;
    this.colEl.replaceChildren(...children);
    if (this.stickToBottom) {
      this.timelineEl.scrollTop = this.timelineEl.scrollHeight;
      this.jumpBtn.hidden = true;
    } else {
      this.timelineEl.scrollTop = prevTop;
    }
  }

  private populateUserTurn(wrap: HTMLElement, item: Extract<DisplayItem, { kind: "user" }>) {
    wrap.replaceChildren();

    const sources: ResolvedMediaSource[] = item.attachments.map(mediaRefToSource);
    if (sources.length > 0) {
      wrap.append(this.renderMediaGallery(sources));
    } else {
      const refs = extractImageReferences(item.text);
      if (refs.length > 0) {
        wrap.append(
          this.renderMediaGallery(
            refs.map((r) => ({
              key: `v1:${r.source}`,
              id: null,
              alt: r.alt ?? r.source.split(/[/\\]/).pop() ?? r.source,
              mime: mimeForPathOrUrl(r.source),
              path: r.source,
              width: null,
              height: null,
              fetchable: false,
            })),
          ),
        );
      }
    }

    if (item.text.trim()) {
      const collapseInfo = shouldCollapseUserPrompt(item.text);
      const isExpanded = this.expandedPrompts.has(item.seq);
      const body = document.createElement("div");
      body.className = "chat-user-text";
      body.textContent = collapseInfo.collapsed && !isExpanded ? collapseInfo.preview : item.text;
      wrap.append(body);

      if (collapseInfo.collapsed) {
        const toggle = document.createElement("button");
        toggle.type = "button";
        toggle.className = "chat-collapse-btn";
        toggle.textContent = isExpanded ? "Show less" : `Show all ${collapseInfo.totalLines} lines`;
        toggle.onclick = () => {
          if (this.expandedPrompts.has(item.seq)) this.expandedPrompts.delete(item.seq);
          else this.expandedPrompts.add(item.seq);
          this.flushRender();
        };
        wrap.append(toggle);
      }
    }
  }

  private populateAssistantTurn(
    wrap: HTMLElement,
    item: Extract<DisplayItem, { kind: "assistant" }>,
    cached?: { text: string; blocks: MarkdownBlock[] },
  ): { text: string; blocks: MarkdownBlock[] } {
    wrap.replaceChildren();

    const blocks = cached && cached.text === item.text ? cached.blocks : splitMarkdownBlocks(item.text);
    const renderedKeys = new Set<string>();
    const resolveImageSource = (alt: string, source: string): ResolvedMediaSource => {
      const matched = matchAttachmentForMarkdown(source, item.attachments, this.info?.cwd);
      const src: ResolvedMediaSource = matched
        ? mediaRefToSource(matched)
        : {
            key: `md:${source}`,
            id: null,
            alt: alt || source.split(/[/\\]/).pop() || source,
            mime: mimeForPathOrUrl(source),
            path: source,
            width: null,
            height: null,
            fetchable: false,
          };
      renderedKeys.add(src.key);
      return src;
    };

    for (const b of blocks) {
      if (b.kind === "image") {
        wrap.append(this.renderMediaGallery([resolveImageSource(b.alt, b.source)]));
      } else {
        wrap.append(this.renderMarkdownBlock(b, resolveImageSource));
      }
    }

    const extraMedia = item.attachments.map(mediaRefToSource).filter((s) => !renderedKeys.has(s.key));
    if (extraMedia.length > 0) {
      wrap.append(this.renderMediaGallery(extraMedia));
    }

    if (item.summary) {
      const footer = document.createElement("div");
      footer.className = "chat-turn-footer";
      footer.textContent = formatTurnSummary(item.summary);
      wrap.append(footer);
    }
    return { text: item.text, blocks };
  }

  private renderMarkdownBlock(
    block: MarkdownBlock,
    resolveImageSource?: (alt: string, source: string) => ResolvedMediaSource,
  ): HTMLElement {
    switch (block.kind) {
      case "heading": {
        const tag = `h${Math.min(6, Math.max(1, block.level))}` as "h1" | "h2" | "h3" | "h4" | "h5" | "h6";
        const h = document.createElement(tag);
        h.className = `chat-md-h chat-md-h${block.level}`;
        this.appendInlineTokens(h, block.text);
        return h;
      }
      case "prose": {
        const p = document.createElement("p");
        p.className = "chat-md-p";
        this.appendInlineTokens(p, block.text);
        return p;
      }
      case "code": {
        const card = document.createElement("div");
        card.className = "chat-code-card";
        const bar = document.createElement("div");
        bar.className = "chat-code-bar";
        const lang = document.createElement("span");
        lang.className = "chat-code-lang";
        lang.textContent = block.language ?? "text";
        const copy = document.createElement("button");
        copy.type = "button";
        copy.className = "chat-code-copy";
        copy.textContent = "Copy";
        copy.onclick = () => {
          void navigator.clipboard?.writeText(block.body).then(() => {
            copy.textContent = "Copied";
            setTimeout(() => {
              copy.textContent = "Copy";
            }, 1200);
          });
        };
        bar.append(lang, copy);
        const pre = document.createElement("pre");
        pre.className = "chat-code-pre";
        const code = document.createElement("code");
        code.textContent = block.body;
        pre.append(code);
        card.append(bar, pre);
        return card;
      }
      case "table": {
        const wrap = document.createElement("div");
        wrap.className = "chat-table-wrap";
        wrap.tabIndex = 0;
        wrap.setAttribute("role", "region");
        wrap.setAttribute("aria-label", "Data table");
        const table = document.createElement("table");
        table.className = "chat-table";
        const thead = document.createElement("thead");
        const hr = document.createElement("tr");
        block.headers.forEach((h, i) => {
          const th = document.createElement("th");
          th.style.textAlign = block.alignments[i] ?? "left";
          this.appendInlineTokens(th, h);
          hr.append(th);
        });
        thead.append(hr);
        const tbody = document.createElement("tbody");
        for (const r of block.rows) {
          const tr = document.createElement("tr");
          r.forEach((cell, i) => {
            const td = document.createElement("td");
            td.style.textAlign = block.alignments[i] ?? "left";
            this.appendInlineTokens(td, cell);
            tr.append(td);
          });
          tbody.append(tr);
        }
        table.append(thead, tbody);
        wrap.append(table);
        return wrap;
      }
      case "list": {
        const listEl = document.createElement(block.ordered ? "ol" : "ul");
        listEl.className = "chat-md-list";
        for (const item of block.items) {
          const li = document.createElement("li");
          if (item.checked !== null) {
            li.className = "chat-md-task";
            const cb = document.createElement("input");
            cb.type = "checkbox";
            cb.disabled = true;
            cb.checked = item.checked;
            const span = document.createElement("span");
            this.appendInlineTokens(span, item.text);
            li.append(cb, span);
          } else {
            this.appendInlineTokens(li, item.text);
          }
          listEl.append(li);
        }
        return listEl;
      }
      case "blockquote": {
        const bq = document.createElement("blockquote");
        bq.className = "chat-md-quote";
        for (const child of block.blocks) bq.append(this.renderMarkdownBlock(child, resolveImageSource));
        return bq;
      }
      case "rule": {
        const hr = document.createElement("hr");
        hr.className = "chat-md-rule";
        return hr;
      }
      case "image": {
        const src = resolveImageSource
          ? resolveImageSource(block.alt, block.source)
          : {
              key: `md:${block.source}`,
              id: null,
              alt: block.alt || block.source,
              mime: mimeForPathOrUrl(block.source),
              path: block.source,
              width: null,
              height: null,
              fetchable: false,
            };
        return this.renderMediaGallery([src]);
      }
    }
  }

  private appendInlineTokens(parent: HTMLElement, text: string) {
    for (const tok of parseInlineTokens(text)) {
      if (tok.kind === "text") {
        parent.append(document.createTextNode(tok.text));
      } else if (tok.kind === "code") {
        const code = document.createElement("code");
        code.className = "chat-inline-code";
        code.textContent = tok.text;
        parent.append(code);
      } else if (tok.kind === "strong") {
        const el = document.createElement("strong");
        el.textContent = tok.text;
        parent.append(el);
      } else if (tok.kind === "em") {
        const el = document.createElement("em");
        el.textContent = tok.text;
        parent.append(el);
      } else if (tok.kind === "strike") {
        const el = document.createElement("s");
        el.textContent = tok.text;
        parent.append(el);
      } else if (tok.kind === "link") {
        const a = document.createElement("a");
        a.href = tok.url;
        a.target = "_blank";
        a.rel = "noopener noreferrer";
        a.className = "chat-md-link";
        a.textContent = tok.label;
        parent.append(a);
      }
    }
  }

  private populateActivityGroup(details: HTMLDetailsElement, group: ActivityGroup, isLive: boolean) {
    details.open = this.openActivities.has(group.id);
    details.ontoggle = () => {
      if (details.open) this.openActivities.add(group.id);
      else this.openActivities.delete(group.id);
    };

    const summary = document.createElement("summary");
    summary.className = "chat-activity-summary";
    const dot = document.createElement("span");
    dot.className = `chat-activity-dot${isLive ? " live" : ""}`;
    const label = document.createElement("span");
    label.className = "chat-activity-label";
    label.textContent = activityHeadline(group, isLive, this.info?.git?.root, this.info?.cwd);
    summary.append(dot, label);

    const rail = document.createElement("div");
    rail.className = "chat-rail";

    for (const step of group.steps) {
      const row = document.createElement("div");
      row.className = "chat-rail-step";
      const node = document.createElement("span");
      if (step.kind === "thinking") {
        node.className = "chat-rail-node thinking";
        const body = document.createElement("div");
        body.className = "chat-thinking-text";
        body.textContent = step.text;
        row.append(node, body);
      } else {
        const r = step.run;
        node.className = `chat-rail-node ${!r.completed ? "running" : r.isError ? "error" : "done"}`;
        const content = document.createElement("div");
        content.className = "chat-tool-step";
        const title = document.createElement("div");
        title.className = "chat-tool-title";
        title.textContent = toolActionLabel(r, !r.completed, this.info?.git?.root, this.info?.cwd);
        content.append(title);

        if (r.detail && r.isDiff) {
          content.append(this.renderCompactDiff(r.detail));
        } else if (r.detail) {
          const pre = document.createElement("pre");
          pre.className = "chat-tool-detail";
          pre.textContent = r.detail;
          content.append(pre);
        }
        if (r.output) {
          const pre = document.createElement("pre");
          pre.className = `chat-tool-output${r.isError ? " error" : ""}`;
          pre.textContent = r.truncated ? `${r.output}\n…(truncated)` : r.output;
          content.append(pre);
        }
        if (r.attachments.length > 0) {
          content.append(this.renderMediaGallery(r.attachments.map(mediaRefToSource)));
        }
        row.append(node, content);
      }
      rail.append(row);
    }

    details.replaceChildren(summary, rail);
  }

  private renderCompactDiff(diff: string): HTMLElement {
    const pre = document.createElement("pre");
    pre.className = "chat-diff-snippet";
    const lines = diff.replace(/\r\n/g, "\n").split("\n").slice(0, 32);
    lines.forEach((line, idx) => {
      const span = document.createElement("span");
      span.className = line.startsWith("+") && !line.startsWith("+++")
        ? "diff-add"
        : line.startsWith("-") && !line.startsWith("---")
          ? "diff-del"
          : line.startsWith("@@")
            ? "diff-hunk"
            : "diff-ctx";
      span.textContent = idx < lines.length - 1 ? `${line}\n` : line;
      pre.append(span);
    });
    return pre;
  }

  private renderMediaGallery(sources: ResolvedMediaSource[]): HTMLElement {
    const grid = document.createElement("div");
    grid.className = sources.length === 1 ? "chat-media-single" : "chat-media-grid";
    const visible = sources.slice(0, 4);

    const openAt = (startIdx: number) => {
      const items: LightboxItem[] = [];
      let mappedIdx = 0;
      sources.forEach((s, idx) => {
        const cached = s.id ? this.opts.mediaCache.get(this.opts.pane, s.id) : undefined;
        if (cached) {
          if (idx === startIdx) mappedIdx = items.length;
          items.push({
            url: cached.url,
            mime: cached.mime,
            title: s.alt,
            dimensions: s.width && s.height ? `${s.width}×${s.height}` : null,
          });
        }
      });
      if (items.length > 0) this.lightbox.open(items, mappedIdx);
    };

    visible.forEach((src, idx) => {
      const card = document.createElement("div");
      card.className = "chat-media-card";

      const id = src.id;
      const cached = id ? this.opts.mediaCache.get(this.opts.pane, id) : undefined;

      if (cached) {
        if (id) {
          this.mediaPendingPaint.delete(id);
          this.mediaEvicted.delete(id);
        }
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "chat-media-btn";
        btn.title = src.alt;
        btn.onclick = () => openAt(idx);
        const img = document.createElement("img");
        img.className = "chat-media-img";
        img.src = cached.url;
        img.alt = src.alt;
        img.loading = "lazy";
        btn.append(img);
        if (idx === 3 && sources.length > 4) {
          const badge = document.createElement("span");
          badge.className = "chat-media-overflow";
          badge.textContent = `+${sources.length - 4}`;
          btn.append(badge);
        }
        card.append(btn);
      } else if (id && src.fetchable) {
        const errMsg = this.mediaErrors.get(id);
        if (errMsg) {
          const errBox = document.createElement("div");
          errBox.className = "chat-media-fallback error";
          const txt = document.createElement("span");
          txt.textContent = `${src.alt}: ${errMsg}`;
          const retry = document.createElement("button");
          retry.type = "button";
          retry.textContent = "Retry";
          retry.onclick = () => {
            this.mediaErrors.delete(id);
            this.mediaEvicted.delete(id);
            this.mediaPendingPaint.delete(id);
            this.ensureMediaLoaded(id);
            this.flushRender();
          };
          errBox.append(txt, retry);
          card.append(errBox);
        } else if ((this.mediaEvicted.has(id) || this.mediaPendingPaint.has(id)) && !this.mediaLoading.has(id)) {
          this.mediaPendingPaint.delete(id);
          this.mediaEvicted.add(id);
          const evictedBox = document.createElement("div");
          evictedBox.className = "chat-media-fallback";
          const txt = document.createElement("span");
          txt.textContent = `${src.alt} (unloaded)`;
          const reload = document.createElement("button");
          reload.type = "button";
          reload.className = "chat-media-reload";
          reload.textContent = "Reload";
          reload.onclick = () => {
            this.mediaEvicted.delete(id);
            this.mediaPendingPaint.delete(id);
            this.mediaErrors.delete(id);
            this.ensureMediaLoaded(id);
            this.flushRender();
          };
          evictedBox.append(txt, reload);
          card.append(evictedBox);
        } else {
          const skel = document.createElement("div");
          skel.className = "chat-media-skeleton";
          skel.textContent = `Loading ${src.alt}…`;
          card.append(skel);
          this.ensureMediaLoaded(id);
        }
      } else {
        const chip = document.createElement("div");
        chip.className = "chat-media-fallback";
        chip.textContent = src.path ? `${src.alt} (${src.path})` : src.alt;
        card.append(chip);
      }
      grid.append(card);
    });

    return grid;
  }

  private ensureMediaLoaded(id: string) {
    if (this.opts.mediaCache.get(this.opts.pane, id)) {
      this.mediaEvicted.delete(id);
      return;
    }
    if (this.mediaLoading.has(id)) return;
    this.mediaLoading.add(id);
    const fetcher: MediaChunkFetcher = async (pane, mediaId, offset, maxBytes) => {
      const resp = (await this.opts.transport.request({
        ReadAgentMedia: { pane, id: mediaId, offset, max_bytes: maxBytes },
      })) as { AgentMediaChunk?: AgentMediaChunk };
      if (!resp?.AgentMediaChunk) throw new Error("unexpected media response");
      return resp.AgentMediaChunk;
    };
    void this.opts.mediaCache
      .load(this.opts.pane, id, fetcher)
      .then(() => {
        if (this.disposed) return;
        this.mediaLoading.delete(id);
        if (!this.stream.hasMediaId(id)) {
          this.mediaPendingPaint.delete(id);
          this.mediaEvicted.delete(id);
          return;
        }
        if (this.opts.mediaCache.peek(this.opts.pane, id)) {
          this.mediaPendingPaint.add(id);
          this.mediaEvicted.delete(id);
        } else {
          this.mediaPendingPaint.delete(id);
          this.mediaEvicted.add(id);
        }
        this.scheduleRender();
      })
      .catch((err) => {
        if (this.disposed) return;
        this.mediaLoading.delete(id);
        this.mediaPendingPaint.delete(id);
        this.mediaEvicted.delete(id);
        if (this.stream.hasMediaId(id)) {
          this.mediaErrors.set(id, err instanceof Error ? err.message : String(err));
          this.scheduleRender();
        }
      });
  }
}
