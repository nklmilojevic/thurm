import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type { Tab } from "./layout";
import {
  type PaneInfo,
  blockedKindLabel,
  clampProgress,
  formatProgramSummary,
  formatProgramTooltip,
  leadProgram,
  programBlockedKind,
  tabAgentState,
  tabDotClassName,
} from "./main";

test("leadProgram skips seen records, ranks blocked > error > working > done > idle, and breaks ties by latest", () => {
  const info: PaneInfo = {
    id: 1,
    title: "Deploy",
    programs: [
      { id: "a", state: "blocked", kind: "permission", seen: true },
      { id: "b", state: "working", progress: 40, seen: false },
      { id: "c", state: "blocked", kind: "question", title: "EU", message: "Continue?", seen: false },
      { id: "d", state: "blocked", kind: "auth", title: "Login", message: "Enter token", seen: false },
      { id: "e", state: "error", message: "boom", seen: false },
    ],
  };

  expect(leadProgram(info)?.id).toBe("d");
  expect(programBlockedKind(info)).toBe("auth");
});

test("programBlockedKind ignores kind when leading record is not blocked or kind is unknown", () => {
  expect(
    programBlockedKind({
      id: 1,
      title: "Build",
      programs: [{ id: "w", state: "working", kind: "permission", seen: false }],
    }),
  ).toBeNull();

  expect(
    programBlockedKind({
      id: 2,
      title: "Build",
      programs: [{ id: "w", state: "blocked", kind: "future_kind", seen: false }],
    }),
  ).toBeNull();
});

test("clampProgress, formatProgramSummary, and formatProgramTooltip surface id, kind, progress, title, and message", () => {
  expect(clampProgress(-5)).toBe(0);
  expect(clampProgress(130)).toBe(100);
  expect(clampProgress(42.4)).toBe(42);
  expect(clampProgress(Number.NaN)).toBeNull();

  expect(blockedKindLabel("permission")).toBe("Needs permission");
  expect(blockedKindLabel("question")).toBe("Question");
  expect(blockedKindLabel("auth")).toBe("Authentication required");

  const info: PaneInfo = {
    id: 9,
    title: "terraform",
    agent: { status: "NeedsInput", name: "terraform", permission: null },
    programs: [
      { id: "root", state: "working", progress: 15, app: "terraform", message: "Refreshing", seen: false },
      {
        id: "eu-west",
        state: "blocked",
        kind: "permission",
        progress: 75,
        app: "terraform",
        title: "EU West",
        message: "Approve apply?",
        seen: false,
      },
    ],
  };

  const lead = leadProgram(info)!;
  expect(formatProgramSummary(lead)).toBe("Needs permission · EU West: Approve apply? · 75%");

  const tip = formatProgramTooltip(info);
  expect(tip).toContain("eu-west [blocked (permission), 75%] EU West: Approve apply?");
  expect(tip).toContain("root [working, 15%] Refreshing");

  const tab: Tab = { workspace: "Work", root: { type: "pane", id: 9 }, focused: 9 };
  const state = tabAgentState(tab, new Map([[9, info]]));
  expect(state.status).toBe("NeedsInput");
  expect(state.blockedKind).toBe("permission");
  expect(state.lead?.id).toBe("eu-west");
  expect(state.tooltip).toContain("blocked (permission)");
});

test("tabAgentState prefers blocked permission over non-permission blocked across split panes regardless of order", () => {
  const permPane: PaneInfo = {
    id: 1,
    title: "Deploy",
    agent: { status: "NeedsInput", name: "terraform", permission: null },
    programs: [{ id: "deploy", state: "blocked", kind: "permission", message: "Approve?", seen: false }],
  };
  const questionPane: PaneInfo = {
    id: 2,
    title: "Setup",
    agent: { status: "NeedsInput", name: "cli", permission: null },
    programs: [{ id: "setup", state: "blocked", kind: "question", message: "Region?", seen: false }],
  };
  const plainBlockedPane: PaneInfo = {
    id: 3,
    title: "Prompt",
    agent: { status: "NeedsInput", name: "cli", permission: null },
    programs: [{ id: "prompt", state: "blocked", kind: null, message: "Enter value", seen: false }],
  };

  const split = (left: number, right: number): Tab => ({
    workspace: "Work",
    root: {
      type: "split",
      dir: "right",
      ratio: 0.5,
      first: { type: "pane", id: left },
      second: { type: "pane", id: right },
    },
    focused: left,
  });

  const infoMap = new Map<number, PaneInfo>([
    [1, permPane],
    [2, questionPane],
    [3, plainBlockedPane],
  ]);

  const permFirst = tabAgentState(split(1, 2), infoMap);
  expect(permFirst.status).toBe("NeedsInput");
  expect(permFirst.blockedKind).toBe("permission");
  expect(permFirst.lead?.id).toBe("deploy");

  const questionFirst = tabAgentState(split(2, 1), infoMap);
  expect(questionFirst.status).toBe("NeedsInput");
  expect(questionFirst.blockedKind).toBe("permission");
  expect(questionFirst.lead?.id).toBe("deploy");

  const permThenPlain = tabAgentState(split(1, 3), infoMap);
  expect(permThenPlain.blockedKind).toBe("permission");
  expect(permThenPlain.lead?.id).toBe("deploy");
});

test("tabDotClassName and style.css surface blockedKind even when agent status is absent or not NeedsInput", () => {
  const noAgentBlocked: PaneInfo = {
    id: 10,
    title: "terraform",
    programs: [{ id: "eu-west", state: "blocked", kind: "permission", message: "Approve?", seen: false }],
  };
  const workingAuth: PaneInfo = {
    id: 11,
    title: "gh",
    agent: { status: "Working", name: "gh", permission: null },
    programs: [{ id: "gh-login", state: "blocked", kind: "auth", message: "Authenticate", seen: false }],
  };
  const doneQuestion: PaneInfo = {
    id: 12,
    title: "cli",
    agent: { status: "Done", name: "cli", permission: null },
    programs: [{ id: "q", state: "blocked", kind: "question", message: "Region?", seen: false }],
  };

  const tabFor = (id: number): Tab => ({ workspace: "Work", root: { type: "pane", id }, focused: id });
  const map = new Map<number, PaneInfo>([
    [10, noAgentBlocked],
    [11, workingAuth],
    [12, doneQuestion],
  ]);

  const s10 = tabAgentState(tabFor(10), map);
  expect(s10.status).toBeNull();
  expect(s10.blockedKind).toBe("permission");
  expect(tabDotClassName(s10)).toBe("agent needs-input blocked-permission");

  const s11 = tabAgentState(tabFor(11), map);
  expect(s11.status).toBe("Working");
  expect(s11.blockedKind).toBe("auth");
  expect(tabDotClassName(s11)).toBe("agent needs-input blocked-auth");

  const s12 = tabAgentState(tabFor(12), map);
  expect(s12.status).toBe("Done");
  expect(s12.blockedKind).toBe("question");
  expect(tabDotClassName(s12)).toBe("agent needs-input blocked-question");

  expect(tabDotClassName({ status: "Done", blockedKind: null })).toBe("agent done");
  expect(tabDotClassName({ status: null, blockedKind: null })).toBe("agent");

  const css = readFileSync(new URL("./style.css", import.meta.url), "utf8");
  expect(css).toContain(".agent.blocked-permission");
  expect(css).toContain(".agent.blocked-question");
  expect(css).toContain(".agent.blocked-auth");
  expect(css).not.toContain(".agent.needs-input.blocked-");
  expect(css.indexOf(".agent.done, .agent.idle")).toBeLessThan(css.indexOf(".agent.blocked-permission"));
});
