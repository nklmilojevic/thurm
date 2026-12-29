import { describe, expect, test } from "bun:test";
import {
  AUTO_EXPAND_MAX_CHANGED_LINES,
  AUTO_EXPAND_MAX_PATCH_BYTES,
  DIFF_PROMPT_TIMEOUT_MS,
  DiffSubmitGuard,
  MAX_QUEUED_PROMPTS,
  MAX_SINGLE_LINE_CHARS,
  PromptQueueManager,
  buildGitCommitsRequest,
  buildGitDiffRequest,
  buildLineRangeTarget,
  computeDiffCardKeys,
  computeDiffSelectionDelta,
  diffRefreshKey,
  extractHunkTarget,
  fileStatusBadge,
  formatDiffReviewPrompt,
  formatDiffReviewSingleLine,
  formatRelativeTimestamp,
  formatTargetLabel,
  parseDiffPatch,
  reconcileDiffExpandedFiles,
  reconcileDiffReviewOnRefresh,
  registerDiffCopyButton,
  sanitizeAgentPrompt,
  selectAutoExpandedFiles,
  setAllDiffFilesExpanded,
  setDiffFileExpanded,
  shouldSkipAutoExpand,
  syncDiffCopyButtonLabels,
  validateCommitRef,
  type DiffExpansionOverrides,
  type DiffLineSelection,
  type DiffReviewTarget,
  type GitDiffFile,
} from "./diff";

const SAMPLE_PATCH = [
  "diff --git a/src/lib.rs b/src/lib.rs",
  "index 1111111..2222222 100644",
  "--- a/src/lib.rs",
  "+++ b/src/lib.rs",
  "@@ -10,4 +10,5 @@ fn demo() {",
  " let a = 1;",
  "-let b = 2;",
  "+let b = 3;",
  "+let c = 4;",
  " return a + b;",
  "\\ No newline at end of file",
  "@@ -30,2 +31,1 @@ fn tail() {",
  "-old_tail();",
  " keep();",
].join("\n");

describe("diff parsing and line selection", () => {
  test("parses hunk headers, line numbers, and meta lines", () => {
    const lines = parseDiffPatch(SAMPLE_PATCH);
    expect(lines.length).toBe(14);
    expect(lines[0].kind).toBe("meta");
    expect(lines[4]).toMatchObject({ kind: "hunk", hunkIndex: 0, oldLine: null, newLine: null });
    expect(lines[5]).toMatchObject({ kind: "context", oldLine: 10, newLine: 10, hunkIndex: 0 });
    expect(lines[6]).toMatchObject({ kind: "removed", oldLine: 11, newLine: null, hunkIndex: 0 });
    expect(lines[7]).toMatchObject({ kind: "added", oldLine: null, newLine: 11, hunkIndex: 0 });
    expect(lines[8]).toMatchObject({ kind: "added", oldLine: null, newLine: 12, hunkIndex: 0 });
    expect(lines[9]).toMatchObject({ kind: "context", oldLine: 12, newLine: 13, hunkIndex: 0 });
    expect(lines[10]).toMatchObject({ kind: "meta", oldLine: null, newLine: null, hunkIndex: 0 });
    expect(lines[11]).toMatchObject({ kind: "hunk", hunkIndex: 1 });
    expect(lines[12]).toMatchObject({ kind: "removed", oldLine: 30, newLine: null, hunkIndex: 1 });
    expect(lines[13]).toMatchObject({ kind: "context", oldLine: 31, newLine: 31, hunkIndex: 1 });
  });

  test("parses combined diff @@@ headers", () => {
    const combined = [
      "@@@ -5,2 -8,2 +10,3 @@@ fn merge() {",
      "  ctx",
      "++added_both",
      " -removed_one",
    ].join("\n");
    const lines = parseDiffPatch(combined);
    expect(lines[0].kind).toBe("hunk");
    expect(lines[1]).toMatchObject({ kind: "context", oldLine: 5, newLine: 10 });
    expect(lines[2]).toMatchObject({ kind: "added", oldLine: null, newLine: 11 });
    expect(lines[3]).toMatchObject({ kind: "removed", oldLine: 6, newLine: null });
  });

  test("extracts hunk target and normalizes forward/reversed line ranges", () => {
    const lines = parseDiffPatch(SAMPLE_PATCH);
    const hunk0 = extractHunkTarget("src/lib.rs", lines, 0);
    expect(hunk0).not.toBeNull();
    expect(formatTargetLabel(hunk0!)).toBe("src/lib.rs:L10-L13");

    // Reversed selection (index 8 -> index 7) normalizes to L11-L12 on new side.
    const range = buildLineRangeTarget("src/lib.rs", lines, 8, 7);
    expect(range).toEqual({
      kind: "lineRange",
      path: "src/lib.rs",
      startLine: 11,
      endLine: 12,
      side: "new",
      snippet: "+let b = 3;\n+let c = 4;",
    });
    expect(formatTargetLabel(range!)).toBe("src/lib.rs:L11-L12");

    // Pure removed line falls back to old side.
    const oldOnly = buildLineRangeTarget("src/lib.rs", lines, 12, 12);
    expect(oldOnly).toEqual({
      kind: "lineRange",
      path: "src/lib.rs",
      startLine: 30,
      endLine: 30,
      side: "old",
      snippet: "-old_tail();",
    });
    expect(formatTargetLabel(oldOnly!)).toBe("src/lib.rs:L30 (old)");

    // Meta / hunk lines alone produce null.
    expect(buildLineRangeTarget("src/lib.rs", lines, 0, 4)).toBeNull();
  });

  test("maps git status badges", () => {
    expect(fileStatusBadge("modified")).toBe("M");
    expect(fileStatusBadge("added")).toBe("A");
    expect(fileStatusBadge("deleted")).toBe("D");
    expect(fileStatusBadge("renamed")).toBe("R");
    expect(fileStatusBadge("untracked")).toBe("?");
    expect(fileStatusBadge("unmerged")).toBe("U");
    expect(fileStatusBadge("copied")).toBe("C");
    expect(fileStatusBadge("type_changed")).toBe("T");
    expect(fileStatusBadge("unknown_future")).toBe("·");
  });
});

describe("prompt formatting and sanitization", () => {
  test("DEFAULT_PROMPT_TIMEOUT_MS is valid (10_000)", () => {
    expect(DIFF_PROMPT_TIMEOUT_MS).toBe(10_000);
  });

  test("sanitizeAgentPrompt normalizes newlines and strips disallowed control chars", () => {
    const raw = " \x00hello\r\n\t\x07world\x7f\rline3  ";
    expect(sanitizeAgentPrompt(raw)).toBe("hello\n\tworld\nline3");
  });

  test("formats file, hunk, and lineRange prompts + single-line fallback", () => {
    const filePrompt = formatDiffReviewPrompt({ kind: "file", path: "src/main.ts" }, "Check error handling");
    expect(filePrompt).toBe("Review `src/main.ts`:\nCheck error handling");

    const fileEmpty = formatDiffReviewPrompt({ kind: "file", path: "src/main.ts" }, "   ");
    expect(fileEmpty).toBe("Please review and explain the changes in `src/main.ts`.");

    const linePrompt = formatDiffReviewPrompt(
      {
        kind: "lineRange",
        path: "src/lib.rs",
        startLine: 11,
        endLine: 12,
        side: "new",
        snippet: "+let b = 3;\n+let c = 4;",
      },
      "Use checked_add\r\nhere",
    );
    expect(linePrompt).toBe(
      "Review `src/lib.rs:L11-L12`:\nUse checked_add\nhere\n\n```diff\n+let b = 3;\n+let c = 4;\n```",
    );

    const single = formatDiffReviewSingleLine(
      {
        kind: "lineRange",
        path: "src/lib.rs",
        startLine: 11,
        endLine: 12,
        side: "new",
        snippet: "+let b = 3;\n+let c = 4;",
      },
      "line1\nline2\t\tline3",
    );
    expect(single).toBe("Review `src/lib.rs:L11-L12`: line1 line2 line3");
    expect(single.includes("\n")).toBe(false);
    expect(single.includes("\r")).toBe(false);

    const huge = formatDiffReviewSingleLine({ kind: "file", path: "a.ts" }, "x".repeat(700));
    expect([...huge].length).toBeLessThanOrEqual(MAX_SINGLE_LINE_CHARS);
    expect(huge.includes("\n")).toBe(false);

    const fourTicks = formatDiffReviewPrompt(
      {
        kind: "lineRange",
        path: "README.md",
        startLine: 1,
        endLine: 2,
        side: "new",
        snippet: "+````ts\n+const x = 1;\n+````",
      },
      "Check fence",
    );
    expect(fourTicks).toContain("`````diff\n+````ts\n+const x = 1;\n+````\n`````");
  });
});

describe("capability routing and commit validation", () => {
  test("enforces git-diff vs git-diff-scopes without silent downgrade", () => {
    expect(buildGitDiffRequest(7, "working", { gitDiff: false, gitDiffScopes: false }).ok).toBe(false);

    expect(buildGitDiffRequest(7, "working", { gitDiff: true, gitDiffScopes: false })).toEqual({
      ok: true,
      request: { GitDiff: { pane: 7 } },
    });

    for (const scope of ["staged", "unstaged", { commit: { rev: "HEAD" } }] as const) {
      const res = buildGitDiffRequest(7, scope, { gitDiff: true, gitDiffScopes: false });
      expect(res.ok).toBe(false);
    }

    expect(buildGitDiffRequest(7, "staged", { gitDiff: true, gitDiffScopes: true })).toEqual({
      ok: true,
      request: { GitDiffScoped: { pane: 7, scope: "staged" } },
    });
    expect(
      buildGitDiffRequest(7, { commit: { rev: "  HEAD~1  " } }, { gitDiff: true, gitDiffScopes: true }),
    ).toEqual({
      ok: true,
      request: { GitDiffScoped: { pane: 7, scope: { commit: { rev: "HEAD~1" } } } },
    });
  });

  test("validates commit refs and commits limit", () => {
    expect(validateCommitRef("  ")).toEqual({ ok: true, rev: null });
    expect(validateCommitRef("-bad").ok).toBe(false);
    expect(validateCommitRef("a..b").ok).toBe(false);
    expect(validateCommitRef("bad ref").ok).toBe(false);
    expect(validateCommitRef("a".repeat(257)).ok).toBe(false);
    // UTF-8 byte cap (> 256 bytes even when UTF-16 length <= 256) and C1/Unicode whitespace
    expect(validateCommitRef("é".repeat(129)).ok).toBe(false);
    expect(validateCommitRef("🚀".repeat(65)).ok).toBe(false);
    expect(validateCommitRef("HEAD\u0080").ok).toBe(false);
    expect(validateCommitRef("HEAD\u009f").ok).toBe(false);
    expect(validateCommitRef("HEAD\u00a01").ok).toBe(false);

    expect(buildGitCommitsRequest(7, 25, { gitDiffScopes: false }).ok).toBe(false);
    expect(buildGitCommitsRequest(7, 999, { gitDiffScopes: true })).toEqual({
      ok: true,
      request: { GitCommits: { pane: 7, limit: 50 } },
    });
  });

  test("diffRefreshKey tracks cwd/git/scope changes cleanly", () => {
    const k1 = diffRefreshKey(
      1,
      { cwd: "/repo", git: { root: "/repo", branch: "main", added: 1, removed: 0 } },
      "working",
      { gitDiff: true, gitDiffScopes: true },
    );
    const k2 = diffRefreshKey(
      1,
      { cwd: "/repo", git: { root: "/repo", branch: "main", added: 2, removed: 0 } },
      "working",
      { gitDiff: true, gitDiffScopes: true },
    );
    expect(k1).not.toBe(k2);

    const c1 = diffRefreshKey(
      1,
      { cwd: "/repo", git: { root: "/repo", branch: "main", added: 1, removed: 0 } },
      { commit: { rev: "abc" } },
      { gitDiff: true, gitDiffScopes: true },
    );
    const c2 = diffRefreshKey(
      1,
      { cwd: "/repo", git: { root: "/repo", branch: "main", added: 99, removed: 0 } },
      { commit: { rev: "abc" } },
      { gitDiff: true, gitDiffScopes: true },
    );
    expect(c1).toBe(c2);
  });

  test("formats relative commit timestamps", () => {
    const nowMs = 1_700_003_600_000;
    expect(formatRelativeTimestamp(1_700_003_580, nowMs)).toBe("just now");
    expect(formatRelativeTimestamp(1_700_003_300, nowMs)).toBe("5m ago");
    expect(formatRelativeTimestamp(1_700_000_000, nowMs)).toBe("1h ago");
  });
});

describe("PromptQueueManager", () => {
  test("queues when agent is busy and auto-dispatches on ready transition", async () => {
    const q = new PromptQueueManager();
    const sent: Array<{ pane: number; text: string }> = [];
    const sender = async (pane: number, text: string) => {
      sent.push({ pane, text });
    };

    const busyPane = { agent: { name: "Claude Code", status: "Working" } };
    const idlePane = { agent: { name: "Claude Code", status: "Idle" } };

    const r1 = await q.enqueueOrSend(7, "a.rs:L1", "first\nreview", "first review", busyPane, sender);
    const r2 = await q.enqueueOrSend(7, "b.rs:L2", "second\nreview", "second review", busyPane, sender);
    expect(r1).toEqual({ outcome: "queued", position: 1, agentName: "Claude Code" });
    expect(r2).toEqual({ outcome: "queued", position: 2, agentName: "Claude Code" });
    expect(sent.length).toBe(0);

    // Transition Working -> Idle dispatches FIFO head only.
    q.onPaneStatusChanged(7, "Working", "Idle", idlePane, sender);
    await Promise.resolve();
    expect(sent).toEqual([{ pane: 7, text: "first\nreview" }]);
    expect(q.getState(7).queued.map((x) => x.locationLabel)).toEqual(["b.rs:L2"]);

    // Next Working -> Done transition dispatches second item.
    q.onPaneStatusChanged(7, "Working", "Done", idlePane, sender);
    await Promise.resolve();
    expect(sent).toEqual([
      { pane: 7, text: "first\nreview" },
      { pane: 7, text: "second\nreview" },
    ]);
    expect(q.getState(7).queued.length).toBe(0);
  });

  test("re-queues busy-race rejections and never loop-requeues non-busy errors", async () => {
    const q = new PromptQueueManager();
    const idlePane = { agent: { name: "Codex", status: "Idle" } };

    const busyRace = await q.enqueueOrSend(3, "f.ts:L5", "msg", "msg", idlePane, async () => {
      throw new Error("the agent is working");
    });
    expect(busyRace.outcome).toBe("queued");
    expect(q.getState(3).queued.length).toBe(1);
    expect(q.getState(3).failedPrompt).toBeNull();
    q.clearPane(3);

    const pendingErr = await q.enqueueOrSend(3, "f.ts:L5", "msg", "msg", idlePane, async () => {
      throw new Error("an agent prompt is already pending");
    });
    expect(pendingErr).toEqual({
      outcome: "failed",
      error: "an agent prompt is already pending",
      kind: "already_pending",
    });
    // Must NOT push back onto queued!
    expect(q.getState(3).queued.length).toBe(0);
    expect(q.getState(3).failedPrompt?.kind).toBe("already_pending");
  });

  test("offers single-line recovery for bracketed paste rejection", async () => {
    const q = new PromptQueueManager();
    const idlePane = { agent: { name: "Agent", status: "Idle" } };
    const sent: string[] = [];

    const fail = await q.enqueueOrSend(
      9,
      "x.py:L1-L2",
      "multi\nline",
      "Review `x.py:L1-L2`: multi line",
      idlePane,
      async (_pane, text) => {
        if (text.includes("\n")) {
          throw new Error("the agent must enable bracketed paste for a multiline prompt");
        }
        sent.push(text);
      },
    );
    expect(fail).toMatchObject({ outcome: "failed", kind: "bracketed_paste" });

    const recovered = await q.sendSingleLineFailed(9, idlePane, async (_pane, text) => {
      sent.push(text);
    });
    expect(recovered).toEqual({ outcome: "sent", agentName: "Agent" });
    expect(sent).toEqual(["Review `x.py:L1-L2`: multi line"]);
    expect(q.getState(9).failedPrompt).toBeNull();
  });

  test("resets isSending on disconnect and ignores late dead-socket rejections", async () => {
    const q = new PromptQueueManager();
    const idlePane = { agent: { name: "Claude Code", status: "Idle" } };
    let rejectInFlight!: (err: Error) => void;

    const sendPromise = q.enqueueOrSend(
      5,
      "a.ts:L1",
      "check",
      "check",
      idlePane,
      () =>
        new Promise<void>((_res, rej) => {
          rejectInFlight = rej;
        }),
    );
    expect(q.getState(5).isSending).toBe(true);

    q.onDisconnected();
    expect(q.getState(5).isSending).toBe(false);

    // Late rejection from dead WebSocket must not set failedPrompt or corrupt state.
    rejectInFlight(new Error("disconnected"));
    await sendPromise;
    expect(q.getState(5).isSending).toBe(false);
    expect(q.getState(5).failedPrompt).toBeNull();

    // New review after reconnect works immediately.
    const sent: string[] = [];
    const ok = await q.enqueueOrSend(5, "a.ts:L2", "next", "next", idlePane, async (_p, t) => {
      sent.push(t);
    });
    expect(ok).toEqual({ outcome: "sent", agentName: "Claude Code" });
    expect(sent).toEqual(["next"]);
  });

  test("rejects missing agent and enforces queue bound", async () => {
    const q = new PromptQueueManager();
    const sender = async () => {};
    const noAgent = await q.enqueueOrSend(1, "a.ts", "hi", "hi", { agent: null }, sender);
    expect(noAgent.outcome).toBe("rejected");

    const busyPane = { agent: { name: "Claude Code", status: "Working" } };
    for (let i = 0; i < MAX_QUEUED_PROMPTS; i++) {
      const r = await q.enqueueOrSend(1, `f:${i}`, `p${i}`, `p${i}`, busyPane, sender);
      expect(r.outcome).toBe("queued");
    }
    const over = await q.enqueueOrSend(1, "f:over", "over", "over", busyPane, sender);
    expect(over.outcome).toBe("rejected");

    const id0 = q.getState(1).queued[0].id;
    q.remove(1, id0);
    expect(q.getState(1).queued.length).toBe(MAX_QUEUED_PROMPTS - 1);
    q.clearPane(1);
    expect(q.getState(1).queued.length).toBe(0);
  });

  test("preserves failedPrompt when retry/single-line is rejected or unrelated send hits busy", async () => {
    const q = new PromptQueueManager();
    const idlePane = { agent: { name: "Claude Code", status: "Idle" } };
    const noAgentPane = { agent: null };

    const fail = await q.enqueueOrSend(
      11,
      "a.ts:L1",
      "multi\nline",
      "single line",
      idlePane,
      async () => {
        throw new Error("the agent must enable bracketed paste for a multiline prompt");
      },
    );
    expect(fail).toMatchObject({ outcome: "failed", kind: "bracketed_paste" });
    expect(q.getState(11).failedPrompt).not.toBeNull();

    // Agent gone when clicking Retry / Send Single-Line -> rejected AND failedPrompt preserved.
    const rejectedRetry = await q.retryFailed(11, noAgentPane, async () => {});
    expect(rejectedRetry.outcome).toBe("rejected");
    expect(q.getState(11).failedPrompt?.item.promptText).toBe("multi\nline");

    const rejectedSingle = await q.sendSingleLineFailed(11, noAgentPane, async () => {});
    expect(rejectedSingle.outcome).toBe("rejected");
    expect(q.getState(11).failedPrompt?.item.singleLineFallback).toBe("single line");

    // Unrelated send hitting busy-race must not wipe existing unacknowledged failedPrompt.
    const busyRace = await q.enqueueOrSend(11, "b.ts:L2", "other", "other", idlePane, async () => {
      throw new Error("the agent is working");
    });
    expect(busyRace.outcome).toBe("queued");
    expect(q.getState(11).failedPrompt?.item.promptText).toBe("multi\nline");

    // Recovering with single-line while working queues it and clears failedPrompt.
    const busyPane = { agent: { name: "Claude Code", status: "Working" } };
    const queuedSingle = await q.sendSingleLineFailed(11, busyPane, async () => {});
    expect(queuedSingle).toMatchObject({ outcome: "queued" });
    expect(q.getState(11).failedPrompt).toBeNull();
  });

  test("DiffSubmitGuard prevents duplicate queueing on rapid double-submit while RPC is in flight", async () => {
    const q = new PromptQueueManager();
    const guard = new DiffSubmitGuard();
    const idlePane = { agent: { name: "Claude Code", status: "Idle" } };
    let resolveRpc!: () => void;
    const sent: string[] = [];

    const submit = () =>
      guard.run(() =>
        q.enqueueOrSend(12, "c.ts:L5", "check", "check", idlePane, (_p, t) => {
          sent.push(t);
          return new Promise<void>((res) => {
            resolveRpc = res;
          });
        }),
      );

    const p1 = submit();
    expect(guard.inFlight).toBe(true);
    const p2 = submit();

    const r2 = await p2;
    expect(r2).toEqual({ skipped: true });
    expect(sent.length).toBe(1);
    expect(q.getState(12).queued.length).toBe(0);

    resolveRpc();
    const r1 = await p1;
    expect(r1).toMatchObject({ skipped: false, stale: false, value: { outcome: "sent" } });
    expect(guard.inFlight).toBe(false);

    // Resetting guard marks any in-flight completion stale and allows immediate new submission.
    const p3 = submit();
    expect(guard.inFlight).toBe(true);
    guard.reset();
    expect(guard.inFlight).toBe(false);
    resolveRpc();
    const r3 = await p3;
    expect(r3).toMatchObject({ skipped: false, stale: true });
  });

  test("busy-race requeues fromQueue even when queue is full, and fails non-fromQueue when queue is full", async () => {
    const q = new PromptQueueManager();
    const busyPane = { agent: { name: "Claude Code", status: "Working" } };
    const idlePane = { agent: { name: "Claude Code", status: "Idle" } };

    // Case 1: fromQueue === true — fill to MAX_QUEUED_PROMPTS, pop head via sendNow (leaving 15),
    // enqueue a 16th item while sendNow is in flight, then reject sendNow as busy:
    // fromQueue MUST still unshift back to index 0 without dropping!
    let rejectInFlight!: (err: Error) => void;
    for (let i = 0; i < MAX_QUEUED_PROMPTS; i++) {
      const r = await q.enqueueOrSend(20, `q:${i}`, `p${i}`, `p${i}`, busyPane, async () => {});
      expect(r.outcome).toBe("queued");
    }
    const headId = q.getState(20).queued[0].id;
    const sendNowPromise = q.sendNow(20, headId, idlePane, () => new Promise<void>((_res, rej) => {
      rejectInFlight = rej;
    }));
    // Queue now has MAX_QUEUED_PROMPTS - 1; add one more while isSending so queue is at MAX_QUEUED_PROMPTS again.
    const extra = await q.enqueueOrSend(20, "q:extra", "pExtra", "pExtra", idlePane, async () => {});
    expect(extra.outcome).toBe("queued");
    expect(q.getState(20).queued.length).toBe(MAX_QUEUED_PROMPTS);

    rejectInFlight(new Error("the agent is working"));
    const sendNowRes = await sendNowPromise;
    expect(sendNowRes?.outcome).toBe("queued");
    expect(q.getState(20).queued[0].locationLabel).toBe("q:0");
    expect(q.getState(20).queued.length).toBe(MAX_QUEUED_PROMPTS + 1);

    // Case 2: non-fromQueue dispatch hitting busy when queue is already full (>= MAX_QUEUED_PROMPTS)
    // must NOT silently drop or report "queued" — it sets failedPrompt and returns "failed".
    const q3 = new PromptQueueManager();
    let rejectFirst!: (err: Error) => void;
    const pFirst = q3.enqueueOrSend(22, "first:L1", "first", "first", idlePane, () => new Promise<void>((_res, rej) => {
      rejectFirst = rej;
    }));
    for (let i = 0; i < MAX_QUEUED_PROMPTS; i++) {
      const r = await q3.enqueueOrSend(22, `q:${i}`, `p${i}`, `p${i}`, idlePane, async () => {});
      expect(r.outcome).toBe("queued");
    }
    rejectFirst(new Error("the agent is working"));
    const firstRes = await pFirst;
    expect(firstRes).toEqual({ outcome: "failed", error: "Review queue is full", kind: "other" });
    expect(q3.getState(22).failedPrompt?.item.locationLabel).toBe("first:L1");
    expect(q3.getState(22).failedPrompt?.errorMessage).toBe("Review queue is full");
    expect(q3.getState(22).queued.length).toBe(MAX_QUEUED_PROMPTS);
  });

  test("auto-expand guard skips files over 128 KiB patch bytes or 2,000 changed lines", () => {
    const mkFile = (path: string, patch: string, added: number, removed: number): GitDiffFile => ({
      path,
      status: "modified",
      added,
      removed,
      patch,
      binary: false,
      truncated: false,
    });

    const small = mkFile("src/a.ts", "x".repeat(1024), 10, 5);
    const atLimitBytes = mkFile("src/exact-bytes.ts", "a".repeat(AUTO_EXPAND_MAX_PATCH_BYTES), 100, 0);
    const overBytesAscii = mkFile("src/big-ascii.ts", "a".repeat(AUTO_EXPAND_MAX_PATCH_BYTES + 1), 100, 0);
    // Multi-byte UTF-8: 44,000 3-byte chars = 132,000 UTF-8 bytes > 131,072 bytes even though .length < 131,072!
    const overBytesUtf8 = mkFile("src/big-utf8.ts", "€".repeat(44_000), 10, 0);
    const atLimitLines = mkFile("src/exact-lines.ts", "+x", 1500, 500);
    const overLines = mkFile("src/big-lines.ts", "+x", 1500, 501);

    expect(shouldSkipAutoExpand(small)).toBe(false);
    expect(shouldSkipAutoExpand(atLimitBytes)).toBe(false);
    expect(shouldSkipAutoExpand(overBytesAscii)).toBe(true);
    expect(shouldSkipAutoExpand(overBytesUtf8)).toBe(true);
    expect(shouldSkipAutoExpand(atLimitLines)).toBe(false);
    expect(shouldSkipAutoExpand(overLines)).toBe(true);
    expect(AUTO_EXPAND_MAX_PATCH_BYTES).toBe(128 * 1024);
    expect(AUTO_EXPAND_MAX_CHANGED_LINES).toBe(2_000);

    // <= 5 files: expands only those passing the size/line guard.
    const expandedSmallSet = selectAutoExpandedFiles([small, overBytesAscii, overBytesUtf8, overLines, atLimitLines]);
    expect([...expandedSmallSet]).toEqual(["src/a.ts", "src/exact-lines.ts"]);

    // > 5 files: considers only first 2 files, still enforcing the guard.
    const expandedLargeSet = selectAutoExpandedFiles([
      overLines,
      small,
      mkFile("src/c.ts", "+c", 1, 0),
      mkFile("src/d.ts", "+d", 1, 0),
      mkFile("src/e.ts", "+e", 1, 0),
      mkFile("src/f.ts", "+f", 1, 0),
    ]);
    expect([...expandedLargeSet]).toEqual(["src/a.ts"]);
  });

  test("reconcileDiffExpandedFiles re-applies auto-expand limits on refresh while preserving manual overrides", () => {
    const mkUntracked = (path: string, added: number): GitDiffFile => ({
      path,
      status: "untracked",
      added,
      removed: 0,
      patch: "+line\n",
      binary: false,
      truncated: false,
    });

    const expanded = new Set<string>();
    const overrides: DiffExpansionOverrides = { expanded: new Set(), collapsed: new Set() };

    // Initial load: small untracked file is auto-expanded.
    reconcileDiffExpandedFiles([mkUntracked("new.log", 20)], expanded, overrides, true);
    expect(expanded.has("new.log")).toBe(true);

    // Same-scope refresh: patch grows past 2,000 changed lines -> collapses automatically unless manually expanded.
    reconcileDiffExpandedFiles([mkUntracked("new.log", 2_500)], expanded, overrides, false);
    expect(expanded.has("new.log")).toBe(false);

    // Explicit manual expand survives subsequent same-scope refreshes above the limit.
    setDiffFileExpanded(expanded, overrides, "new.log", true);
    expect(expanded.has("new.log")).toBe(true);
    reconcileDiffExpandedFiles([mkUntracked("new.log", 2_600)], expanded, overrides, false);
    expect(expanded.has("new.log")).toBe(true);

    // Removing the file prunes its manual override; if it reappears oversized, it starts collapsed again.
    reconcileDiffExpandedFiles([], expanded, overrides, false);
    expect(overrides.expanded.size).toBe(0);
    reconcileDiffExpandedFiles([mkUntracked("new.log", 2_600)], expanded, overrides, false);
    expect(expanded.has("new.log")).toBe(false);

    // Manual collapse-all keeps small files collapsed across same-scope refreshes, until scope resets.
    const smallFiles = [mkUntracked("a.ts", 5), mkUntracked("b.ts", 5)];
    reconcileDiffExpandedFiles(smallFiles, expanded, overrides, true);
    expect([...expanded]).toEqual(["a.ts", "b.ts"]);
    setAllDiffFilesExpanded(expanded, overrides, smallFiles, false);
    reconcileDiffExpandedFiles(smallFiles, expanded, overrides, false);
    expect([...expanded]).toEqual([]);
    reconcileDiffExpandedFiles(smallFiles, expanded, overrides, true);
    expect([...expanded]).toEqual(["a.ts", "b.ts"]);
  });

  test("computeDiffCardKeys, computeDiffSelectionDelta, and syncDiffCopyButtonLabels handle same-path type-change cards and incremental range edits", () => {
    // 1. Two same-path delete/add entries (file -> symlink type change) get distinct stable keys.
    const delEntry = { path: "config.json", status: "deleted" as const };
    const addEntry = { path: "config.json", status: "added" as const };
    const [delKey, addKey] = computeDiffCardKeys([delEntry, addEntry]);
    expect(delKey).not.toBe(addKey);
    // Keys stay stable when an unrelated file is inserted ahead of them on refresh.
    const [, delKeyAfter, addKeyAfter] = computeDiffCardKeys([
      { path: "aaa.ts", status: "modified" },
      delEntry,
      addEntry,
    ]);
    expect(delKeyAfter).toBe(delKey);
    expect(addKeyAfter).toBe(addKey);

    // 2. Copy feedback updates BOTH same-path cards, and resets BOTH after a full rebuild + expiry.
    const copyButtons = new Map<string, { textContent: string | null }[]>();
    const btnA = { textContent: "Copy" as string | null };
    const btnB = { textContent: "Copy" as string | null };
    registerDiffCopyButton(copyButtons, "config.json", btnA);
    registerDiffCopyButton(copyButtons, "config.json", btnB);
    syncDiffCopyButtonLabels(copyButtons, null, "config.json");
    expect(btnA.textContent).toBe("Copied");
    expect(btnB.textContent).toBe("Copied");

    // Simulate full renderDiffPanel rebuild during active timer: clear map, recreate both buttons as "Copied".
    copyButtons.clear();
    const rebuiltA = { textContent: "Copied" as string | null };
    const rebuiltB = { textContent: "Copied" as string | null };
    registerDiffCopyButton(copyButtons, "config.json", rebuiltA);
    registerDiffCopyButton(copyButtons, "config.json", rebuiltB);
    // Timer expires: both rebuilt buttons must reset to "Copy".
    syncDiffCopyButtonLabels(copyButtons, "config.json", null);
    expect(rebuiltA.textContent).toBe("Copy");
    expect(rebuiltB.textContent).toBe("Copy");

    // 3. Incremental selection delta touches only entering/leaving rows on same card, and full ranges on card switch/cancel.
    expect(
      computeDiffSelectionDelta({ cardKey: delKey, lo: 1, hi: 1000 }, { cardKey: delKey, lo: 1, hi: 1001 }),
    ).toEqual({
      remove: [],
      add: [{ cardKey: delKey, lo: 1001, hi: 1001 }],
    });
    expect(
      computeDiffSelectionDelta({ cardKey: delKey, lo: 1, hi: 1000 }, { cardKey: delKey, lo: 1, hi: 999 }),
    ).toEqual({
      remove: [{ cardKey: delKey, lo: 1000, hi: 1000 }],
      add: [],
    });
    expect(
      computeDiffSelectionDelta({ cardKey: delKey, lo: 10, hi: 20 }, { cardKey: delKey, lo: 5, hi: 15 }),
    ).toEqual({
      remove: [{ cardKey: delKey, lo: 16, hi: 20 }],
      add: [{ cardKey: delKey, lo: 5, hi: 9 }],
    });
    // Switching from the deleted card to the added card for the same path clears the first and selects the second.
    expect(
      computeDiffSelectionDelta({ cardKey: delKey, lo: 2, hi: 4 }, { cardKey: addKey, lo: 2, hi: 4 }),
    ).toEqual({
      remove: [{ cardKey: delKey, lo: 2, hi: 4 }],
      add: [{ cardKey: addKey, lo: 2, hi: 4 }],
    });
    // Canceling clears the old range.
    expect(computeDiffSelectionDelta({ cardKey: addKey, lo: 2, hi: 4 }, null)).toEqual({
      remove: [{ cardKey: addKey, lo: 2, hi: 4 }],
      add: [],
    });
  });

  test("reconcileDiffExpandedFiles keeps the active review card open as the diff grows from 5 to 6 files, then collapses it after review ends", () => {
    const mkFile = (path: string): GitDiffFile => ({
      path,
      status: "modified",
      added: 2,
      removed: 1,
      patch: "@@ -1 +1 @@\n-old\n+new\n",
      binary: false,
      truncated: false,
    });

    const fiveFiles = ["f1.ts", "f2.ts", "f3.ts", "f4.ts", "f5.ts"].map(mkFile);
    const sixFiles = [...fiveFiles, mkFile("f6.ts")];
    const expanded = new Set<string>();
    const overrides: DiffExpansionOverrides = { expanded: new Set(), collapsed: new Set() };

    // Initial 5-file diff auto-expands all 5 cards (no manual overrides).
    reconcileDiffExpandedFiles(fiveFiles, expanded, overrides, true);
    expect([...expanded]).toEqual(["f1.ts", "f2.ts", "f3.ts", "f4.ts", "f5.ts"]);

    // While reviewing the 3rd file, adding a 6th file shrinks auto-expand to 2, but keeps f3.ts open
    // without recording it as a manual override.
    reconcileDiffExpandedFiles(sixFiles, expanded, overrides, false, "f3.ts");
    expect([...expanded]).toEqual(["f1.ts", "f2.ts", "f3.ts"]);
    expect(overrides.expanded.has("f3.ts")).toBe(false);

    // Once the review ends, the next same-scope refresh returns f3.ts to normal auto-expansion.
    reconcileDiffExpandedFiles(sixFiles, expanded, overrides, false, null);
    expect([...expanded]).toEqual(["f1.ts", "f2.ts"]);

    // Explicit collapse override still takes precedence even while f3.ts is the active review path.
    reconcileDiffExpandedFiles(fiveFiles, expanded, overrides, true);
    setDiffFileExpanded(expanded, overrides, "f3.ts", false);
    reconcileDiffExpandedFiles(sixFiles, expanded, overrides, false, "f3.ts");
    expect(expanded.has("f3.ts")).toBe(false);
  });

  test("reconcileDiffReviewOnRefresh remaps unique untracked->added transitions while keeping delete/add pairs distinct", () => {
    const patchV1 = "@@ -0,0 +1,2 @@\n+const a = 1;\n+const b = 2;\n";
    const patchV2 = "@@ -0,0 +1,2 @@\n+const a = 1;\n+const b = 3;\n";
    const mk = (path: string, status: GitDiffFile["status"], patch = patchV1): GitDiffFile => ({
      path,
      status,
      added: 2,
      removed: 0,
      patch,
      binary: false,
      truncated: false,
    });

    // 1. Unique untracked card staged without edits (untracked -> added, identical patch):
    //    lineRange target and selection indices survive under the remapped card key.
    const prevUntracked = [mk("new.ts", "untracked", patchV1)];
    const nextAddedSame = [mk("new.ts", "added", patchV1)];
    const [untrackedKey] = computeDiffCardKeys(prevUntracked);
    const [addedKey] = computeDiffCardKeys(nextAddedSame);
    const lineTarget: DiffReviewTarget = {
      kind: "lineRange",
      path: "new.ts",
      startLine: 1,
      endLine: 2,
      side: "new",
      snippet: "+const a = 1;\n+const b = 2;",
    };
    const selection: DiffLineSelection = { cardKey: untrackedKey, filePath: "new.ts", anchorIndex: 1, endIndex: 2 };

    expect(
      reconcileDiffReviewOnRefresh(prevUntracked, nextAddedSame, {
        selection,
        reviewTarget: lineTarget,
        reviewCardKey: untrackedKey,
      }),
    ).toEqual({
      selection: { cardKey: addedKey, filePath: "new.ts", anchorIndex: 1, endIndex: 2 },
      reviewTarget: lineTarget,
      reviewCardKey: addedKey,
    });

    // Hunk target also survives when the patch text is unchanged.
    const hunkTarget: DiffReviewTarget = {
      kind: "hunk",
      path: "new.ts",
      oldRange: null,
      newRange: [1, 2],
      header: "@@ -0,0 +1,2 @@",
      patchSlice: patchV1,
    };
    expect(
      reconcileDiffReviewOnRefresh(prevUntracked, nextAddedSame, {
        selection: null,
        reviewTarget: hunkTarget,
        reviewCardKey: untrackedKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: hunkTarget,
      reviewCardKey: addedKey,
    });

    // 1b. One-line untracked file staged without edits: daemon untracked header `@@ -0,0 +1,1 @@`
    //     vs git staged header `@@ -0,0 +1 @@` both retain line selection and hunk review,
    //     while changed one-line content still clears them.
    const oneLineUntracked = [mk("one.ts", "untracked", "@@ -0,0 +1,1 @@\n+export const x = 1;\n")];
    const oneLineAdded = [mk("one.ts", "added", "@@ -0,0 +1 @@\n+export const x = 1;\n")];
    const oneLineAddedEdited = [mk("one.ts", "added", "@@ -0,0 +1 @@\n+export const x = 2;\n")];
    const [oneUntrackedKey] = computeDiffCardKeys(oneLineUntracked);
    const [oneAddedKey] = computeDiffCardKeys(oneLineAdded);
    const oneLineSel: DiffLineSelection = { cardKey: oneUntrackedKey, filePath: "one.ts", anchorIndex: 1, endIndex: 1 };
    const oneLineTarget: DiffReviewTarget = {
      kind: "lineRange",
      path: "one.ts",
      startLine: 1,
      endLine: 1,
      side: "new",
      snippet: "+export const x = 1;",
    };
    const oneHunkTarget: DiffReviewTarget = {
      kind: "hunk",
      path: "one.ts",
      oldRange: null,
      newRange: [1, 1],
      header: "@@ -0,0 +1,1 @@",
      patchSlice: "@@ -0,0 +1,1 @@\n+export const x = 1;\n",
    };
    expect(
      reconcileDiffReviewOnRefresh(oneLineUntracked, oneLineAdded, {
        selection: oneLineSel,
        reviewTarget: oneLineTarget,
        reviewCardKey: oneUntrackedKey,
      }),
    ).toEqual({
      selection: { ...oneLineSel, cardKey: oneAddedKey },
      reviewTarget: oneLineTarget,
      reviewCardKey: oneAddedKey,
    });
    expect(
      reconcileDiffReviewOnRefresh(oneLineUntracked, oneLineAdded, {
        selection: oneLineSel,
        reviewTarget: oneHunkTarget,
        reviewCardKey: oneUntrackedKey,
      }),
    ).toEqual({
      selection: { ...oneLineSel, cardKey: oneAddedKey },
      reviewTarget: oneHunkTarget,
      reviewCardKey: oneAddedKey,
    });
    expect(
      reconcileDiffReviewOnRefresh(oneLineUntracked, oneLineAddedEdited, {
        selection: oneLineSel,
        reviewTarget: oneLineTarget,
        reviewCardKey: oneUntrackedKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: null,
      reviewCardKey: null,
    });

    // Also handle one-line files without a trailing newline (git diff appends `\ No newline at end of file`).
    const oneLineNoEofAdded = [
      mk("one.ts", "added", "@@ -0,0 +1 @@\n+export const x = 1;\n\\ No newline at end of file\n"),
    ];
    expect(
      reconcileDiffReviewOnRefresh(oneLineUntracked, oneLineNoEofAdded, {
        selection: oneLineSel,
        reviewTarget: oneLineTarget,
        reviewCardKey: oneUntrackedKey,
      }),
    ).toEqual({
      selection: { ...oneLineSel, cardKey: oneAddedKey },
      reviewTarget: oneLineTarget,
      reviewCardKey: oneAddedKey,
    });
    expect(
      reconcileDiffReviewOnRefresh(oneLineUntracked, oneLineNoEofAdded, {
        selection: oneLineSel,
        reviewTarget: oneHunkTarget,
        reviewCardKey: oneUntrackedKey,
      }),
    ).toEqual({
      selection: { ...oneLineSel, cardKey: oneAddedKey },
      reviewTarget: oneHunkTarget,
      reviewCardKey: oneAddedKey,
    });

    // 2. Unique untracked -> added with CHANGED patch:
    //    file target survives, while line/hunk targets and line selection are cleared.
    const nextAddedChanged = [mk("new.ts", "added", patchV2)];
    const fileTarget: DiffReviewTarget = { kind: "file", path: "new.ts" };
    expect(
      reconcileDiffReviewOnRefresh(prevUntracked, nextAddedChanged, {
        selection: null,
        reviewTarget: fileTarget,
        reviewCardKey: untrackedKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: fileTarget,
      reviewCardKey: addedKey,
    });
    expect(
      reconcileDiffReviewOnRefresh(prevUntracked, nextAddedChanged, {
        selection,
        reviewTarget: lineTarget,
        reviewCardKey: untrackedKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: null,
      reviewCardKey: null,
    });
    expect(
      reconcileDiffReviewOnRefresh(prevUntracked, nextAddedChanged, {
        selection: null,
        reviewTarget: hunkTarget,
        reviewCardKey: untrackedKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: null,
      reviewCardKey: null,
    });

    // 3. Delete/add pair (type change) stays distinct and is never ambiguously remapped.
    const pair = [mk("link.json", "deleted", "-old\n"), mk("link.json", "added", "+new\n")];
    const [delKey, addKeyPair] = computeDiffCardKeys(pair);
    const pairFileTarget: DiffReviewTarget = { kind: "file", path: "link.json" };
    // Both present -> each keeps its own card key.
    expect(
      reconcileDiffReviewOnRefresh(pair, pair, {
        selection: null,
        reviewTarget: pairFileTarget,
        reviewCardKey: delKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: pairFileTarget,
      reviewCardKey: delKey,
    });
    expect(
      reconcileDiffReviewOnRefresh(pair, pair, {
        selection: null,
        reviewTarget: pairFileTarget,
        reviewCardKey: addKeyPair,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: pairFileTarget,
      reviewCardKey: addKeyPair,
    });
    // Deleted card disappears leaving only added card -> NOT remapped because path wasn't unique in prev.
    expect(
      reconcileDiffReviewOnRefresh(pair, [mk("link.json", "added", "+new\n")], {
        selection: null,
        reviewTarget: pairFileTarget,
        reviewCardKey: delKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: null,
      reviewCardKey: null,
    });
    // Single modified card splits into delete/add pair -> NOT remapped because path isn't unique in next.
    const singleMod = [mk("link.json", "modified", "-old\n+new\n")];
    const [modKey] = computeDiffCardKeys(singleMod);
    expect(
      reconcileDiffReviewOnRefresh(singleMod, pair, {
        selection: null,
        reviewTarget: pairFileTarget,
        reviewCardKey: modKey,
      }),
    ).toEqual({
      selection: null,
      reviewTarget: null,
      reviewCardKey: null,
    });
  });
});
