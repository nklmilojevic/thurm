import { DEFAULT_PROMPT_TIMEOUT_MS } from "./chat";

export const DIFF_PROMPT_TIMEOUT_MS = DEFAULT_PROMPT_TIMEOUT_MS;
export const MAX_QUEUED_PROMPTS = 16;
export const MAX_HUNK_SLICE_LINES = 60;
export const MAX_LINE_RANGE_SNIPPET_LINES = 80;
export const MAX_SNIPPET_BYTES = 8 * 1024;
export const MAX_SINGLE_LINE_CHARS = 512;
export const AUTO_EXPAND_MAX_PATCH_BYTES = 128 * 1024;
export const AUTO_EXPAND_MAX_CHANGED_LINES = 2_000;

export type GitDiffScope =
  | "working"
  | "staged"
  | "unstaged"
  | { commit: { rev: string | null } };

export type GitCommitInfo = {
  oid: string;
  short_oid: string;
  summary: string;
  author: string;
  timestamp: number;
};

export type GitFileStatus =
  | "modified"
  | "added"
  | "deleted"
  | "renamed"
  | "untracked"
  | "unmerged"
  | "copied"
  | "type_changed"
  | "other";

export type GitDiffFile = {
  path: string;
  old_path?: string | null;
  status: GitFileStatus | string;
  added: number;
  removed: number;
  patch: string;
  binary: boolean;
  truncated: boolean;
};

export type GitDiff = {
  root: string;
  branch: string;
  files: GitDiffFile[];
  truncated: boolean;
};

export type DiffLineKind = "meta" | "hunk" | "context" | "added" | "removed";

export type DiffLine = {
  index: number;
  kind: DiffLineKind;
  text: string;
  oldLine: number | null;
  newLine: number | null;
  hunkIndex: number | null;
};

export type LineSide = "new" | "old";

export type DiffReviewTarget =
  | { kind: "file"; path: string }
  | {
      kind: "hunk";
      path: string;
      oldRange: [number, number] | null;
      newRange: [number, number] | null;
      header: string;
      patchSlice: string;
    }
  | {
      kind: "lineRange";
      path: string;
      startLine: number;
      endLine: number;
      side: LineSide;
      snippet: string;
    };

export type DiffCapabilities = {
  gitDiff: boolean;
  gitDiffScopes: boolean;
};

export type DiffPaneMeta = {
  cwd?: string | null;
  git?: {
    root?: string | null;
    branch?: string | null;
    added?: number | null;
    removed?: number | null;
  } | null;
};

export function scopeKey(scope: GitDiffScope): string {
  if (typeof scope === "string") return scope;
  return `commit:${scope.commit.rev ?? "HEAD"}`;
}

export function scopeLabel(scope: GitDiffScope): string {
  if (scope === "working") return "Working";
  if (scope === "staged") return "Staged";
  if (scope === "unstaged") return "Unstaged";
  return scope.commit.rev ? `Commit ${scope.commit.rev.slice(0, 7)}` : "Commit HEAD";
}

export function fileStatusBadge(status: string): string {
  switch (status) {
    case "modified":
      return "M";
    case "added":
      return "A";
    case "deleted":
      return "D";
    case "renamed":
      return "R";
    case "untracked":
      return "?";
    case "unmerged":
      return "U";
    case "copied":
      return "C";
    case "type_changed":
      return "T";
    default:
      return "·";
  }
}

export function fileStatusLabel(status: string): string {
  switch (status) {
    case "modified":
      return "Modified";
    case "added":
      return "Added";
    case "deleted":
      return "Deleted";
    case "renamed":
      return "Renamed";
    case "untracked":
      return "Untracked";
    case "unmerged":
      return "Conflicted";
    case "copied":
      return "Copied";
    case "type_changed":
      return "Type Changed";
    default:
      return "Changed";
  }
}

const utf8Encoder = new TextEncoder();

export function validateCommitRef(
  rev: string | null | undefined,
): { ok: true; rev: string | null } | { ok: false; error: string } {
  if (rev === null || rev === undefined) return { ok: true, rev: null };
  const trimmed = rev.trim();
  if (!trimmed) return { ok: true, rev: null };
  if (
    utf8Encoder.encode(trimmed).length > 256 ||
    trimmed.startsWith("-") ||
    trimmed.includes("..") ||
    /[\u0000-\u001f\u007f-\u009f\s]/.test(trimmed)
  ) {
    return { ok: false, error: "Invalid commit reference." };
  }
  return { ok: true, rev: trimmed };
}

export function buildGitDiffRequest(
  pane: number,
  scope: GitDiffScope,
  caps: DiffCapabilities,
): { ok: true; request: unknown } | { ok: false; error: string } {
  if (!caps.gitDiff) {
    return { ok: false, error: "This daemon does not support git diff." };
  }
  if (!caps.gitDiffScopes) {
    if (scope === "working") {
      return { ok: true, request: { GitDiff: { pane } } };
    }
    return {
      ok: false,
      error: "This daemon is older and does not support scoped git diffs.",
    };
  }
  if (typeof scope === "object" && "commit" in scope) {
    const validated = validateCommitRef(scope.commit.rev);
    if (!validated.ok) return validated;
    return {
      ok: true,
      request: {
        GitDiffScoped: {
          pane,
          scope: { commit: { rev: validated.rev } },
        },
      },
    };
  }
  return {
    ok: true,
    request: {
      GitDiffScoped: {
        pane,
        scope,
      },
    },
  };
}

export function buildGitCommitsRequest(
  pane: number,
  limit: number,
  caps: Pick<DiffCapabilities, "gitDiffScopes">,
): { ok: true; request: unknown } | { ok: false; error: string } {
  if (!caps.gitDiffScopes) {
    return {
      ok: false,
      error: "This daemon is older and does not support git commit history.",
    };
  }
  const safeLimit = Math.min(50, Math.max(1, Number.isFinite(limit) ? Math.trunc(limit) : 25));
  return {
    ok: true,
    request: {
      GitCommits: {
        pane,
        limit: safeLimit,
      },
    },
  };
}

export function diffRefreshKey(
  pane: number | null,
  info: DiffPaneMeta | undefined,
  scope: GitDiffScope,
  caps: DiffCapabilities,
): string {
  const isCommit = typeof scope === "object" && "commit" in scope;
  return [
    pane ?? "none",
    info?.cwd ?? "",
    info?.git?.root ?? "",
    isCommit ? "" : (info?.git?.branch ?? ""),
    isCommit ? "" : (info?.git?.added ?? ""),
    isCommit ? "" : (info?.git?.removed ?? ""),
    scopeKey(scope),
    caps.gitDiff ? "1" : "0",
    caps.gitDiffScopes ? "1" : "0",
  ].join("|");
}

/** Matches macOS GitDiffInspectorView auto-expand guard (128 KiB patch or >2,000 changed lines). */
export function shouldSkipAutoExpand(file: Pick<GitDiffFile, "patch" | "added" | "removed">): boolean {
  const patch = file.patch ?? "";
  if (patch.length > AUTO_EXPAND_MAX_PATCH_BYTES) return true;
  if (patch.length * 3 > AUTO_EXPAND_MAX_PATCH_BYTES && utf8Encoder.encode(patch).length > AUTO_EXPAND_MAX_PATCH_BYTES) {
    return true;
  }
  return (file.added ?? 0) + (file.removed ?? 0) > AUTO_EXPAND_MAX_CHANGED_LINES;
}

export function selectAutoExpandedFiles(files: readonly GitDiffFile[]): Set<string> {
  const expanded = new Set<string>();
  const autoCount = files.length <= 5 ? files.length : 2;
  for (let i = 0; i < autoCount; i++) {
    const file = files[i];
    if (!shouldSkipAutoExpand(file)) {
      expanded.add(file.path);
    }
  }
  return expanded;
}

export type DiffExpansionOverrides = {
  expanded: Set<string>;
  collapsed: Set<string>;
};

export type DiffHighlightRange = {
  cardKey: string;
  lo: number;
  hi: number;
};

export type DiffLineSelection = {
  cardKey: string;
  filePath: string;
  anchorIndex: number;
  endIndex: number;
};

export type DiffReviewRefreshState = {
  selection: DiffLineSelection | null;
  reviewTarget: DiffReviewTarget | null;
  reviewCardKey: string | null;
};

/** Computes a stable, unique UI key per diff entry (distinguishing same-path delete/add type changes). */
export function computeDiffCardKeys(files: readonly Pick<GitDiffFile, "path" | "status">[]): string[] {
  const seen = new Map<string, number>();
  return files.map((file) => {
    const base = JSON.stringify([file.path, file.status]);
    const idx = seen.get(base) ?? 0;
    seen.set(base, idx + 1);
    return JSON.stringify([file.path, file.status, idx]);
  });
}

/**
 * Reconciles active review card key and line selection on a same-scope refresh.
 * If a card key disappears because its status changed (e.g. `untracked` -> `added`),
 * remaps it only when that path uniquely identifies one card in both old and new diffs.
 * File targets survive patch changes; line/hunk targets and selection indices require
 * an identical patch.
 */
export function reconcileDiffReviewOnRefresh(
  prevFiles: readonly GitDiffFile[] | null,
  nextFiles: readonly GitDiffFile[],
  state: DiffReviewRefreshState,
): DiffReviewRefreshState {
  const nextCardKeys = computeDiffCardKeys(nextFiles);
  const presentCardKeys = new Set(nextCardKeys);

  let { selection, reviewTarget, reviewCardKey } = state;

  let prevCardKeys: string[] | null = null;
  const remapUniqueCard = (
    oldCardKey: string,
  ): { oldFile: GitDiffFile; newFile: GitDiffFile; newCardKey: string } | null => {
    if (!prevFiles || prevFiles.length === 0) return null;
    if (prevCardKeys === null) prevCardKeys = computeDiffCardKeys(prevFiles);
    const oldIdx = prevCardKeys.indexOf(oldCardKey);
    if (oldIdx < 0) return null;
    const oldFile = prevFiles[oldIdx];
    let prevPathCount = 0;
    for (const f of prevFiles) {
      if (f.path === oldFile.path && ++prevPathCount > 1) return null;
    }
    let nextIdx = -1;
    for (let i = 0; i < nextFiles.length; i++) {
      if (nextFiles[i].path === oldFile.path) {
        if (nextIdx >= 0) return null;
        nextIdx = i;
      }
    }
    if (nextIdx < 0) return null;
    return { oldFile, newFile: nextFiles[nextIdx], newCardKey: nextCardKeys[nextIdx] };
  };

  const normalizeUntrackedAddedPatch = (patch: string): string =>
    patch
      .replace(/\r\n/g, "\n")
      .replace(
        /^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/gm,
        (_m, oldStart: string, oldCount: string | undefined, newStart: string, newCount: string | undefined) =>
          `@@ -${oldStart},${oldCount ?? "1"} +${newStart},${newCount ?? "1"} @@`,
      )
      .replace(/\n\\ No newline at end of file\n?$/m, "\n")
      .replace(/\n$/, "");

  const isEquivalentPatch = (oldFile: GitDiffFile, newFile: GitDiffFile): boolean => {
    if (oldFile.patch === newFile.patch) return true;
    const isUntrackedAddedSwap =
      (oldFile.status === "untracked" && newFile.status === "added") ||
      (oldFile.status === "added" && newFile.status === "untracked");
    if (!isUntrackedAddedSwap) return false;
    return normalizeUntrackedAddedPatch(oldFile.patch) === normalizeUntrackedAddedPatch(newFile.patch);
  };

  if (reviewCardKey !== null && !presentCardKeys.has(reviewCardKey)) {
    const match = reviewTarget !== null ? remapUniqueCard(reviewCardKey) : null;
    const samePatch = match !== null && isEquivalentPatch(match.oldFile, match.newFile);
    if (match && reviewTarget && (reviewTarget.kind === "file" || samePatch)) {
      const prevReviewKey = reviewCardKey;
      reviewCardKey = match.newCardKey;
      if (selection && selection.cardKey === prevReviewKey) {
        selection = samePatch ? { ...selection, cardKey: match.newCardKey } : null;
      }
    } else {
      if (selection && selection.cardKey === reviewCardKey) {
        selection = null;
      }
      reviewTarget = null;
      reviewCardKey = null;
    }
  }

  if (selection !== null && !presentCardKeys.has(selection.cardKey)) {
    const match = remapUniqueCard(selection.cardKey);
    if (match && isEquivalentPatch(match.oldFile, match.newFile)) {
      selection = { ...selection, cardKey: match.newCardKey };
    } else {
      selection = null;
    }
  }

  return { selection, reviewTarget, reviewCardKey };
}

/**
 * Recomputes automatic expansion for `files` and applies still-valid manual expand/collapse overrides.
 * Clears overrides when `resetOverrides` is true (pane, scope, or repository change).
 * When `resetOverrides` is false, preserves a previously expanded `activeReviewPath` if still
 * present and not explicitly collapsed, without recording it as a manual override.
 */
export function reconcileDiffExpandedFiles(
  files: readonly GitDiffFile[],
  targetExpanded: Set<string>,
  overrides: DiffExpansionOverrides,
  resetOverrides: boolean,
  activeReviewPath: string | null = null,
): void {
  const present = new Set(files.map((f) => f.path));
  const keepReviewPath =
    !resetOverrides &&
    activeReviewPath !== null &&
    targetExpanded.has(activeReviewPath) &&
    present.has(activeReviewPath) &&
    !overrides.collapsed.has(activeReviewPath);

  if (resetOverrides) {
    overrides.expanded.clear();
    overrides.collapsed.clear();
  } else {
    for (const p of [...overrides.expanded]) {
      if (!present.has(p)) overrides.expanded.delete(p);
    }
    for (const p of [...overrides.collapsed]) {
      if (!present.has(p)) overrides.collapsed.delete(p);
    }
  }
  targetExpanded.clear();
  for (const p of selectAutoExpandedFiles(files)) {
    if (!overrides.collapsed.has(p)) targetExpanded.add(p);
  }
  for (const p of overrides.expanded) {
    targetExpanded.add(p);
  }
  if (keepReviewPath) {
    targetExpanded.add(activeReviewPath);
  }
}

export function setDiffFileExpanded(
  expanded: Set<string>,
  overrides: DiffExpansionOverrides,
  path: string,
  nextExpanded: boolean,
): void {
  if (nextExpanded) {
    expanded.add(path);
    overrides.collapsed.delete(path);
    overrides.expanded.add(path);
  } else {
    expanded.delete(path);
    overrides.expanded.delete(path);
    overrides.collapsed.add(path);
  }
}

export function setAllDiffFilesExpanded(
  expanded: Set<string>,
  overrides: DiffExpansionOverrides,
  files: readonly Pick<GitDiffFile, "path">[],
  expandAll: boolean,
): void {
  expanded.clear();
  overrides.expanded.clear();
  overrides.collapsed.clear();
  for (const f of files) {
    if (expandAll) {
      expanded.add(f.path);
      overrides.expanded.add(f.path);
    } else {
      overrides.collapsed.add(f.path);
    }
  }
}

/**
 * Computes minimal row-index segments to remove/add when transitioning from `prev` to `next`.
 * For overlapping ranges on the same card, leaves their intersection untouched.
 */
export function computeDiffSelectionDelta(
  prev: DiffHighlightRange | null,
  next: DiffHighlightRange | null,
): { remove: DiffHighlightRange[]; add: DiffHighlightRange[] } {
  const remove: DiffHighlightRange[] = [];
  const add: DiffHighlightRange[] = [];
  if (prev && next && prev.cardKey === next.cardKey) {
    if (next.hi < prev.lo || next.lo > prev.hi) {
      remove.push(prev);
      add.push(next);
    } else {
      if (prev.lo < next.lo) remove.push({ cardKey: prev.cardKey, lo: prev.lo, hi: next.lo - 1 });
      if (prev.hi > next.hi) remove.push({ cardKey: prev.cardKey, lo: next.hi + 1, hi: prev.hi });
      if (next.lo < prev.lo) add.push({ cardKey: next.cardKey, lo: next.lo, hi: prev.lo - 1 });
      if (next.hi > prev.hi) add.push({ cardKey: next.cardKey, lo: prev.hi + 1, hi: next.hi });
    }
  } else {
    if (prev) remove.push(prev);
    if (next) add.push(next);
  }
  return { remove, add };
}

export function registerDiffCopyButton<T>(map: Map<string, T[]>, path: string, btn: T): void {
  const list = map.get(path);
  if (list) list.push(btn);
  else map.set(path, [btn]);
}

export function syncDiffCopyButtonLabels(
  map: ReadonlyMap<string, readonly { textContent: string | null }[]>,
  prevPath: string | null,
  nextPath: string | null,
): void {
  if (prevPath !== null && prevPath !== nextPath) {
    for (const btn of map.get(prevPath) ?? []) {
      btn.textContent = "Copy";
    }
  }
  if (nextPath !== null) {
    for (const btn of map.get(nextPath) ?? []) {
      btn.textContent = "Copied";
    }
  }
}

export function parseDiffPatch(patch: string): DiffLine[] {
  if (!patch) return [];
  const rawLines = patch.replace(/\r\n?/g, "\n").split("\n");
  if (rawLines.length > 0 && rawLines[rawLines.length - 1] === "") {
    rawLines.pop();
  }

  const out: DiffLine[] = [];
  let oldLine = 0;
  let newLine = 0;
  let inHunk = false;
  let combinedPrefixLen = 0;
  let hunkIndex = -1;

  for (let i = 0; i < rawLines.length; i++) {
    const text = rawLines[i];
    if (text.startsWith("@@@")) {
      const m = text.match(/^@@@\s+((?:-\d+(?:,\d+)?\s+)+)\+(\d+)(?:,\d+)?\s+@@@/);
      if (m) {
        hunkIndex++;
        inHunk = true;
        const minusGroups = m[1].trim().split(/\s+/);
        combinedPrefixLen = Math.max(2, minusGroups.length);
        const firstMinus = minusGroups[0].match(/^-(\d+)/);
        oldLine = firstMinus ? Number(firstMinus[1]) : 1;
        newLine = Number(m[2]);
        out.push({
          index: i,
          kind: "hunk",
          text,
          oldLine: null,
          newLine: null,
          hunkIndex,
        });
        continue;
      }
    }
    if (text.startsWith("@@")) {
      const m = text.match(/^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@/);
      if (m) {
        hunkIndex++;
        inHunk = true;
        combinedPrefixLen = 0;
        oldLine = Number(m[1]);
        newLine = Number(m[2]);
        out.push({
          index: i,
          kind: "hunk",
          text,
          oldLine: null,
          newLine: null,
          hunkIndex,
        });
        continue;
      }
    }

    if (!inHunk) {
      out.push({
        index: i,
        kind: "meta",
        text,
        oldLine: null,
        newLine: null,
        hunkIndex: null,
      });
      continue;
    }

    if (text.startsWith("\\")) {
      out.push({
        index: i,
        kind: "meta",
        text,
        oldLine: null,
        newLine: null,
        hunkIndex,
      });
      continue;
    }

    if (combinedPrefixLen > 0) {
      const prefix = text.slice(0, combinedPrefixLen);
      if (prefix.includes("+")) {
        out.push({
          index: i,
          kind: "added",
          text,
          oldLine: null,
          newLine: newLine++,
          hunkIndex,
        });
      } else if (prefix.includes("-")) {
        out.push({
          index: i,
          kind: "removed",
          text,
          oldLine: oldLine++,
          newLine: null,
          hunkIndex,
        });
      } else {
        out.push({
          index: i,
          kind: "context",
          text,
          oldLine: oldLine++,
          newLine: newLine++,
          hunkIndex,
        });
      }
      continue;
    }

    if (text.startsWith("+")) {
      out.push({
        index: i,
        kind: "added",
        text,
        oldLine: null,
        newLine: newLine++,
        hunkIndex,
      });
    } else if (text.startsWith("-")) {
      out.push({
        index: i,
        kind: "removed",
        text,
        oldLine: oldLine++,
        newLine: null,
        hunkIndex,
      });
    } else {
      out.push({
        index: i,
        kind: "context",
        text,
        oldLine: oldLine++,
        newLine: newLine++,
        hunkIndex,
      });
    }
  }

  return out;
}

function capSnippetLines(lines: string[], maxLines: number, maxBytes = MAX_SNIPPET_BYTES): string {
  const out: string[] = [];
  let bytes = 0;
  let truncated = false;
  for (const line of lines) {
    if (out.length >= maxLines) {
      truncated = true;
      break;
    }
    const lineBytes = new TextEncoder().encode(line).length + (out.length > 0 ? 1 : 0);
    if (out.length > 0 && bytes + lineBytes > maxBytes) {
      truncated = true;
      break;
    }
    out.push(line);
    bytes += lineBytes;
  }
  if (truncated) {
    out.push("... (truncated)");
  }
  return out.join("\n");
}

export function extractHunkTarget(
  path: string,
  lines: DiffLine[],
  hunkIndex: number,
): DiffReviewTarget | null {
  const hunkLines = lines.filter((l) => l.hunkIndex === hunkIndex);
  if (hunkLines.length === 0) return null;
  const header = hunkLines[0].kind === "hunk" ? hunkLines[0].text : "";
  let oldMin: number | null = null;
  let oldMax: number | null = null;
  let newMin: number | null = null;
  let newMax: number | null = null;

  for (const l of hunkLines) {
    if (l.oldLine !== null) {
      oldMin = oldMin === null ? l.oldLine : Math.min(oldMin, l.oldLine);
      oldMax = oldMax === null ? l.oldLine : Math.max(oldMax, l.oldLine);
    }
    if (l.newLine !== null) {
      newMin = newMin === null ? l.newLine : Math.min(newMin, l.newLine);
      newMax = newMax === null ? l.newLine : Math.max(newMax, l.newLine);
    }
  }

  const patchSlice = capSnippetLines(
    hunkLines.map((l) => l.text),
    MAX_HUNK_SLICE_LINES,
  );

  return {
    kind: "hunk",
    path,
    oldRange: oldMin !== null && oldMax !== null ? [oldMin, oldMax] : null,
    newRange: newMin !== null && newMax !== null ? [newMin, newMax] : null,
    header,
    patchSlice,
  };
}

export function isSelectableDiffLine(line: DiffLine): boolean {
  return line.kind === "added" || line.kind === "removed" || line.kind === "context";
}

export function buildLineRangeTarget(
  path: string,
  lines: DiffLine[],
  startIndex: number,
  endIndex: number,
): DiffReviewTarget | null {
  const lo = Math.max(0, Math.min(startIndex, endIndex));
  const hi = Math.min(lines.length - 1, Math.max(startIndex, endIndex));
  const selected: DiffLine[] = [];
  for (let i = lo; i <= hi; i++) {
    const l = lines[i];
    if (l && isSelectableDiffLine(l)) {
      selected.push(l);
    }
  }
  if (selected.length === 0) return null;

  const newNums = selected.map((l) => l.newLine).filter((n): n is number => n !== null);
  let startLine = 0;
  let endLine = 0;
  let side: LineSide = "new";

  if (newNums.length > 0) {
    startLine = Math.min(...newNums);
    endLine = Math.max(...newNums);
    side = "new";
  } else {
    const oldNums = selected.map((l) => l.oldLine).filter((n): n is number => n !== null);
    if (oldNums.length === 0) return null;
    startLine = Math.min(...oldNums);
    endLine = Math.max(...oldNums);
    side = "old";
  }

  const snippet = capSnippetLines(
    selected.map((l) => l.text),
    MAX_LINE_RANGE_SNIPPET_LINES,
  );

  return {
    kind: "lineRange",
    path,
    startLine,
    endLine,
    side,
    snippet,
  };
}

function formatLineSpan(path: string, start: number, end: number, side: LineSide): string {
  const span = start === end ? `${path}:L${start}` : `${path}:L${start}-L${end}`;
  return side === "old" ? `${span} (old)` : span;
}

export function formatTargetLabel(target: DiffReviewTarget): string {
  switch (target.kind) {
    case "file":
      return target.path;
    case "lineRange":
      return formatLineSpan(target.path, target.startLine, target.endLine, target.side);
    case "hunk":
      if (target.newRange) {
        return formatLineSpan(target.path, target.newRange[0], target.newRange[1], "new");
      }
      if (target.oldRange) {
        return formatLineSpan(target.path, target.oldRange[0], target.oldRange[1], "old");
      }
      return target.path;
  }
}

export function sanitizeAgentPrompt(text: string): string {
  return text
    .replace(/\r\n?/g, "\n")
    .replace(/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/g, "")
    .trim();
}

function wrapDiffFence(body: string): string {
  let maxRun = 0;
  let cur = 0;
  for (let i = 0; i < body.length; i++) {
    if (body.charCodeAt(i) === 96) {
      cur++;
      if (cur > maxRun) maxRun = cur;
    } else {
      cur = 0;
    }
  }
  const fence = "`".repeat(Math.max(3, maxRun + 1));
  return `${fence}diff\n${body}\n${fence}`;
}

export function formatDiffReviewPrompt(target: DiffReviewTarget, comment: string): string {
  const body = sanitizeAgentPrompt(comment);
  switch (target.kind) {
    case "file": {
      if (!body) {
        return `Please review and explain the changes in \`${target.path}\`.`;
      }
      return `Review \`${target.path}\`:\n${body}`;
    }
    case "lineRange": {
      const label = formatLineSpan(target.path, target.startLine, target.endLine, target.side);
      const instr = body || `Please review the selected lines in \`${label}\`.`;
      const parts = [`Review \`${label}\`:\n${instr}`];
      if (target.snippet) parts.push(wrapDiffFence(target.snippet));
      return parts.join("\n\n");
    }
    case "hunk": {
      const label = formatTargetLabel(target);
      const instr = body || `Please review this diff hunk in \`${label}\`.`;
      const parts = [`Review \`${label}\`:\n${instr}`];
      if (target.patchSlice) parts.push(wrapDiffFence(target.patchSlice));
      return parts.join("\n\n");
    }
  }
}

export function formatDiffReviewSingleLine(target: DiffReviewTarget, comment: string): string {
  const collapsed = sanitizeAgentPrompt(comment).replace(/\s+/g, " ").trim();
  const label = formatTargetLabel(target);
  let line: string;
  if (target.kind === "file") {
    line = collapsed
      ? `Review \`${label}\`: ${collapsed}`
      : `Please review and explain the changes in \`${label}\`.`;
  } else if (target.kind === "hunk") {
    line = collapsed
      ? `Review \`${label}\`: ${collapsed}`
      : `Please review this diff hunk in \`${label}\`.`;
  } else {
    line = collapsed
      ? `Review \`${label}\`: ${collapsed}`
      : `Please review the selected lines in \`${label}\`.`;
  }
  const chars = [...line];
  if (chars.length <= MAX_SINGLE_LINE_CHARS) return line;
  return `${chars.slice(0, MAX_SINGLE_LINE_CHARS - 1).join("")}…`;
}

export type QueuedReviewPrompt = {
  id: string;
  locationLabel: string;
  promptText: string;
  singleLineFallback: string;
  createdAt: number;
};

export type FailureKind =
  | "bracketed_paste"
  | "already_pending"
  | "not_ready"
  | "shell_foreground"
  | "other";

export type FailedReviewPrompt = {
  item: QueuedReviewPrompt;
  errorMessage: string;
  kind: FailureKind;
};

export type PanePromptQueueState = {
  queued: QueuedReviewPrompt[];
  isSending: boolean;
  failedPrompt: FailedReviewPrompt | null;
  lastStatusMessage: string | null;
};

export type PromptPaneMeta = {
  agent?: {
    name?: string | null;
    status?: string | null;
  } | null;
};

export type PromptSender = (pane: number, text: string) => Promise<void>;

export type EnqueueResult =
  | { outcome: "sent"; agentName: string }
  | { outcome: "queued"; position: number; agentName: string }
  | { outcome: "failed"; error: string; kind: FailureKind }
  | { outcome: "rejected"; error: string };

export function isAgentBusyStatus(status: string | null | undefined): boolean {
  return (
    status === "Working" ||
    status === "NeedsInput" ||
    status === "working" ||
    status === "needs_input"
  );
}

export function isAgentReadyStatus(status: string | null | undefined): boolean {
  return (
    status === "Idle" ||
    status === "Done" ||
    status === "Error" ||
    status === "idle" ||
    status === "done" ||
    status === "error"
  );
}

export function classifyPromptError(message: string): "busy" | FailureKind {
  const lower = message.toLowerCase();
  if (
    lower.includes("agent is working") ||
    lower.includes("needs input") ||
    lower.includes("answer its request") ||
    lower.includes("has an input request")
  ) {
    return "busy";
  }
  if (lower.includes("bracketed paste")) return "bracketed_paste";
  if (lower.includes("already pending")) return "already_pending";
  if (lower.includes("not ready")) return "not_ready";
  if (lower.includes("shell, not an agent") || lower.includes("no agent is running")) {
    return "shell_foreground";
  }
  return "other";
}

function emptyPaneQueueState(): PanePromptQueueState {
  return {
    queued: [],
    isSending: false,
    failedPrompt: null,
    lastStatusMessage: null,
  };
}

export class PromptQueueManager {
  private panes = new Map<number, PanePromptQueueState>();
  private paneEpochs = new Map<number, number>();
  private epoch = 0;
  private nextItemId = 1;
  private onChange?: () => void;

  constructor(onChange?: () => void) {
    this.onChange = onChange;
  }

  getState(pane: number): PanePromptQueueState {
    return this.panes.get(pane) ?? emptyPaneQueueState();
  }

  private ensureState(pane: number): PanePromptQueueState {
    let st = this.panes.get(pane);
    if (!st) {
      st = emptyPaneQueueState();
      this.panes.set(pane, st);
    }
    return st;
  }

  private notify() {
    this.onChange?.();
  }

  async enqueueOrSend(
    pane: number,
    locationLabel: string,
    promptText: string,
    singleLineFallback: string,
    paneInfo: PromptPaneMeta | undefined,
    sendFn: PromptSender,
  ): Promise<EnqueueResult> {
    const cleanPrompt = sanitizeAgentPrompt(promptText);
    const cleanSingle = sanitizeAgentPrompt(singleLineFallback).replace(/\s+/g, " ").trim();
    if (!cleanPrompt && !cleanSingle) {
      return { outcome: "rejected", error: "Review comment cannot be empty." };
    }
    if (!paneInfo?.agent) {
      return { outcome: "rejected", error: "No coding agent is active in this pane." };
    }

    const agentName = paneInfo.agent.name?.trim() || "Agent";
    const st = this.ensureState(pane);
    const item: QueuedReviewPrompt = {
      id: `qr-${this.nextItemId++}`,
      locationLabel,
      promptText: cleanPrompt || cleanSingle,
      singleLineFallback: cleanSingle || cleanPrompt.replace(/\s+/g, " ").trim(),
      createdAt: Date.now(),
    };

    if (isAgentBusyStatus(paneInfo.agent.status) || st.isSending || st.queued.length > 0) {
      if (st.queued.length >= MAX_QUEUED_PROMPTS) {
        return {
          outcome: "rejected",
          error: `Review queue is full (max ${MAX_QUEUED_PROMPTS}).`,
        };
      }
      st.queued.push(item);
      st.lastStatusMessage = `Queued (#${st.queued.length}) for ${agentName}`;
      this.notify();
      return { outcome: "queued", position: st.queued.length, agentName };
    }

    return this.dispatchItem(pane, item, agentName, sendFn, false);
  }

  private async dispatchItem(
    pane: number,
    item: QueuedReviewPrompt,
    agentName: string,
    sendFn: PromptSender,
    fromQueue: boolean,
  ): Promise<EnqueueResult> {
    const st = this.ensureState(pane);
    const sendEpoch = this.epoch;
    const sendPaneEpoch = this.paneEpochs.get(pane) ?? 0;
    st.isSending = true;
    this.notify();

    try {
      await sendFn(pane, item.promptText);
      if (this.epoch !== sendEpoch || (this.paneEpochs.get(pane) ?? 0) !== sendPaneEpoch) {
        return { outcome: "sent", agentName };
      }
      const cur = this.ensureState(pane);
      cur.isSending = false;
      cur.lastStatusMessage = `Sent to ${agentName}`;
      this.notify();
      return { outcome: "sent", agentName };
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (this.epoch !== sendEpoch || (this.paneEpochs.get(pane) ?? 0) !== sendPaneEpoch) {
        return { outcome: "rejected", error: msg };
      }
      const cur = this.ensureState(pane);
      cur.isSending = false;
      const cls = classifyPromptError(msg);
      if (cls === "busy") {
        if (fromQueue) {
          cur.queued.unshift(item);
        } else if (cur.queued.length >= MAX_QUEUED_PROMPTS) {
          cur.failedPrompt = {
            item,
            errorMessage: "Review queue is full",
            kind: "other",
          };
          cur.lastStatusMessage = null;
          this.notify();
          return { outcome: "failed", error: "Review queue is full", kind: "other" };
        } else {
          cur.queued.push(item);
        }
        cur.lastStatusMessage = `Queued (#${cur.queued.length}) for ${agentName}`;
        this.notify();
        return { outcome: "queued", position: cur.queued.length, agentName };
      }
      // Non-busy errors must NEVER loop-requeue at index 0.
      cur.failedPrompt = {
        item,
        errorMessage: msg,
        kind: cls,
      };
      cur.lastStatusMessage = null;
      this.notify();
      return { outcome: "failed", error: msg, kind: cls };
    }
  }

  onPaneStatusChanged(
    pane: number,
    oldStatus: string | null | undefined,
    newStatus: string | null | undefined,
    paneInfo: PromptPaneMeta | undefined,
    sendFn: PromptSender,
  ): void {
    const st = this.panes.get(pane);
    if (!st || st.isSending || st.failedPrompt || st.queued.length === 0) return;
    if (!paneInfo?.agent) return;
    if (!isAgentReadyStatus(newStatus)) return;
    if (oldStatus !== undefined && oldStatus !== null && !isAgentBusyStatus(oldStatus)) {
      return;
    }
    const next = st.queued.shift();
    if (!next) return;
    const agentName = paneInfo.agent.name?.trim() || "Agent";
    void this.dispatchItem(pane, next, agentName, sendFn, true);
  }

  async sendNow(
    pane: number,
    itemId: string | undefined,
    paneInfo: PromptPaneMeta | undefined,
    sendFn: PromptSender,
  ): Promise<EnqueueResult | null> {
    const st = this.panes.get(pane);
    if (!st || st.isSending || st.queued.length === 0) return null;
    if (!paneInfo?.agent) {
      return { outcome: "rejected", error: "No coding agent is active in this pane." };
    }
    const idx = itemId ? st.queued.findIndex((q) => q.id === itemId) : 0;
    if (idx < 0) return null;
    const [item] = st.queued.splice(idx, 1);
    const agentName = paneInfo.agent.name?.trim() || "Agent";
    return this.dispatchItem(pane, item, agentName, sendFn, true);
  }

  async retryFailed(
    pane: number,
    paneInfo: PromptPaneMeta | undefined,
    sendFn: PromptSender,
  ): Promise<EnqueueResult> {
    const st = this.panes.get(pane);
    if (!st?.failedPrompt) {
      return { outcome: "rejected", error: "No failed prompt to retry." };
    }
    if (st.isSending) {
      return { outcome: "rejected", error: "Another prompt send is already in progress." };
    }
    const prevFailed = st.failedPrompt;
    const { item } = prevFailed;
    const myEpoch = this.epoch;
    const myPaneEpoch = this.paneEpochs.get(pane) ?? 0;
    const res = await this.enqueueOrSend(
      pane,
      item.locationLabel,
      item.promptText,
      item.singleLineFallback,
      paneInfo,
      sendFn,
    );
    if (
      this.epoch === myEpoch &&
      (this.paneEpochs.get(pane) ?? 0) === myPaneEpoch &&
      (res.outcome === "sent" || res.outcome === "queued")
    ) {
      const cur = this.panes.get(pane);
      if (cur && cur.failedPrompt === prevFailed) {
        cur.failedPrompt = null;
        this.notify();
      }
    }
    return res;
  }

  async sendSingleLineFailed(
    pane: number,
    paneInfo: PromptPaneMeta | undefined,
    sendFn: PromptSender,
  ): Promise<EnqueueResult> {
    const st = this.panes.get(pane);
    if (!st?.failedPrompt) {
      return { outcome: "rejected", error: "No failed prompt to send." };
    }
    if (st.isSending) {
      return { outcome: "rejected", error: "Another prompt send is already in progress." };
    }
    const prevFailed = st.failedPrompt;
    const { item } = prevFailed;
    const myEpoch = this.epoch;
    const myPaneEpoch = this.paneEpochs.get(pane) ?? 0;
    const res = await this.enqueueOrSend(
      pane,
      item.locationLabel,
      item.singleLineFallback,
      item.singleLineFallback,
      paneInfo,
      sendFn,
    );
    if (
      this.epoch === myEpoch &&
      (this.paneEpochs.get(pane) ?? 0) === myPaneEpoch &&
      (res.outcome === "sent" || res.outcome === "queued")
    ) {
      const cur = this.panes.get(pane);
      if (cur && cur.failedPrompt === prevFailed) {
        cur.failedPrompt = null;
        this.notify();
      }
    }
    return res;
  }

  discardFailed(pane: number): void {
    const st = this.panes.get(pane);
    if (!st?.failedPrompt) return;
    st.failedPrompt = null;
    this.notify();
  }

  clearStatus(pane: number): void {
    const st = this.panes.get(pane);
    if (!st || !st.lastStatusMessage) return;
    st.lastStatusMessage = null;
    this.notify();
  }

  remove(pane: number, itemId: string): void {
    const st = this.panes.get(pane);
    if (!st) return;
    const prev = st.queued.length;
    st.queued = st.queued.filter((q) => q.id !== itemId);
    if (st.queued.length !== prev) this.notify();
  }

  clearPane(pane: number): void {
    this.paneEpochs.set(pane, (this.paneEpochs.get(pane) ?? 0) + 1);
    if (this.panes.delete(pane)) {
      this.notify();
    }
  }

  onDisconnected(): void {
    this.epoch++;
    let changed = false;
    for (const st of this.panes.values()) {
      if (st.isSending) {
        st.isSending = false;
        changed = true;
      }
    }
    if (changed) this.notify();
  }
}

export class DiffSubmitGuard {
  private _inFlight = false;
  private gen = 0;

  get inFlight(): boolean {
    return this._inFlight;
  }

  async run<T>(
    fn: () => Promise<T>,
  ): Promise<{ skipped: true } | { skipped: false; stale: boolean; value: T }> {
    if (this._inFlight) return { skipped: true };
    this._inFlight = true;
    const myGen = this.gen;
    try {
      const value = await fn();
      return { skipped: false, stale: this.gen !== myGen, value };
    } finally {
      if (this.gen === myGen) {
        this._inFlight = false;
      }
    }
  }

  reset(): void {
    this.gen++;
    this._inFlight = false;
  }
}

export function formatRelativeTimestamp(unixSeconds: number, nowMs = Date.now()): string {
  if (!Number.isFinite(unixSeconds) || unixSeconds <= 0) return "";
  const diffSec = Math.max(0, Math.floor(nowMs / 1000 - unixSeconds));
  if (diffSec < 60) return "just now";
  const mins = Math.floor(diffSec / 60);
  if (mins < 60) return `${mins}m ago`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h ago`;
  const days = Math.floor(hrs / 24);
  if (days < 30) return `${days}d ago`;
  const months = Math.floor(days / 30);
  if (months < 12) return `${months}mo ago`;
  return `${Math.floor(months / 12)}y ago`;
}
