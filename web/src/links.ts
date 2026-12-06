// URL scheme validation and link hit-testing for terminal OSC 8 hyperlinks and plain-text URLs.

export type LinkHit = {
  url: string;
  row: number;
  startCol: number;
  /** Exclusive column end. */
  endCol: number;
  linkId: number;
};

/**
 * Validates that `raw` is a syntactically valid `http:` or `https:` URL.
 * Strictly rejects `javascript:`, `data:`, `file:`, `vbscript:`, `mailto:`, `blob:`,
 * relative URLs, and strings containing ASCII control characters.
 */
export function validateHttpUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (/[\u0000-\u001f\u007f]/.test(trimmed)) return null;
  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
  return parsed.href;
}

/** Whether the Cmd (macOS) or Ctrl (other platforms) link modifier is active without Alt. */
export function isLinkModifier(
  e: { metaKey: boolean; ctrlKey: boolean; altKey?: boolean },
  mac: boolean,
): boolean {
  if (e.altKey) return false;
  return mac ? e.metaKey && !e.ctrlKey : e.ctrlKey && !e.metaKey;
}

const PLAIN_URL_RE = /https?:\/\/[^\s<>"'`{}\[\]]+/gi;
const TRAILING_PUNCT = new Set([".", ",", ";", ":", "!", "?", "'", '"', "]"]);

function trimPlainUrlCandidate(raw: string): string {
  let s = raw;
  while (s.length > 0) {
    const last = s[s.length - 1];
    if (TRAILING_PUNCT.has(last)) {
      s = s.slice(0, -1);
      continue;
    }
    if (last === ")") {
      // Preserve balanced parentheses inside URLs like Wikipedia links; trim unmatched trailing ')'.
      let open = 0;
      let close = 0;
      for (const ch of s) {
        if (ch === "(") open++;
        else if (ch === ")") close++;
      }
      if (close > open) {
        s = s.slice(0, -1);
        continue;
      }
    }
    break;
  }
  return s;
}

/**
 * Finds a validated `http:`/`https:` plain-text URL on `rowText` overlapping terminal column `col`.
 * `colOfOffset` optionally maps UTF-16 character offsets in `rowText` to terminal columns
 * (accounting for wide characters).
 */
export function findPlainUrlAt(
  rowText: string,
  col: number,
  colOfOffset?: number[],
  widthOfOffset?: number[],
): { url: string; startCol: number; endCol: number } | null {
  if (!rowText || col < 0) return null;
  PLAIN_URL_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = PLAIN_URL_RE.exec(rowText)) !== null) {
    const candidate = trimPlainUrlCandidate(match[0]);
    if (!candidate) continue;
    const startOff = match.index;
    const endOff = startOff + candidate.length;
    const startCol = colOfOffset ? (colOfOffset[startOff] ?? startOff) : startOff;
    const lastOff = endOff - 1;
    const lastCol = colOfOffset ? (colOfOffset[lastOff] ?? lastOff) : lastOff;
    const lastWidth = widthOfOffset ? (widthOfOffset[lastOff] ?? 1) : 1;
    const endCol = lastCol + lastWidth;
    if (col < startCol || col >= endCol) continue;
    const safeUrl = validateHttpUrl(candidate);
    if (safeUrl) {
      return { url: safeUrl, startCol, endCol };
    }
  }
  return null;
}

/** Opens `raw` in a new tab with `noopener,noreferrer` only if it passes `validateHttpUrl`. */
export function openSafeUrl(
  raw: string,
  opener: (url: string) => void = (u) => {
    window.open(u, "_blank", "noopener,noreferrer");
  },
): boolean {
  const safe = validateHttpUrl(raw);
  if (!safe) return false;
  opener(safe);
  return true;
}
