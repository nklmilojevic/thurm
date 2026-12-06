// Thurm in the browser (specs/web.md): the daemon's layout, panes drawn from local terminal
// copies, typing, scrollback and agent notices.
import {
  type AgentPaneMeta,
  ChatPaneController,
  MediaBlobCache,
  isAgentChatSupported,
  unwrapAgentStreamEvent,
} from "./chat";
import { Osc52Fallback } from "./clipboard";
import { Conn, type Hello, type Incoming } from "./conn";
import { formatCopyModePill, type CopyModeKeyResult, type CopyModeSnapshot } from "./copy-mode";
import { DEFAULT_UNSUBSCRIBE_GRACE_MS, UnsubscribeGrace } from "./grace";
import { Input, isMac } from "./input";
import { type Rect, type Tab, leaves, place, tabsOf } from "./layout";
import {
  type Notice,
  type PendingPromptPayload,
  type WebPermissionAction,
  addNotice,
  applyPendingPrompt,
  buildInterruptRequest,
  buildPermissionAnswerRequest,
  hasVerbatimRequest,
  isPaneAlive,
  isStalePermissionError,
  isolateControlEvents,
  renderNoticeElement,
  syncAllPanePermissionNotices,
  syncPanePermissionNotices,
  withdrawExitedPaneNotices,
  withdrawPaneReadNotices,
} from "./notices";
import {
  FONT_PRESETS,
  type FontPrefs,
  clampFontSize,
  loadFontPrefs,
  resetFontPrefs,
  saveFontPrefs,
} from "./prefs";
import { type DrawMeta, type Metrics, PaneView, cssColor, measure } from "./render";
import {
  TodoClientStore,
  fuzzyMatchIndices,
  todoDisplayLabel,
  todoGroupProgress,
  todoStorageKey,
  todoSummary,
  type TodoList,
  type TodoListKey,
} from "./todos";

declare const __CLOCK_URL__: string;

export type ProgramState = "idle" | "working" | "done" | "blocked" | "error";
export type BlockedKind = "permission" | "question" | "auth";
export type ProgramRecord = {
  id: string;
  state: ProgramState | string;
  kind?: BlockedKind | string | null;
  progress?: number | null;
  app?: string | null;
  title?: string | null;
  message?: string | null;
  seen?: boolean;
};

export type PaneInfo = AgentPaneMeta & {
  alive?: boolean;
  programs?: ProgramRecord[];
};

const PROGRAM_RANK: Record<string, number> = {
  blocked: 4,
  error: 3,
  working: 2,
  done: 1,
  idle: 0,
};

export function clampProgress(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  return Math.round(Math.min(100, Math.max(0, value)));
}

export function normalizeBlockedKind(kind: string | null | undefined): BlockedKind | null {
  return kind === "permission" || kind === "question" || kind === "auth" ? kind : null;
}

export function blockedKindLabel(kind: string | null | undefined): string | null {
  switch (normalizeBlockedKind(kind)) {
    case "permission":
      return "Needs permission";
    case "question":
      return "Question";
    case "auth":
      return "Authentication required";
    default:
      return null;
  }
}

export function programDisplayText(r: ProgramRecord): string | null {
  const title = r.title?.trim() || null;
  const message = r.message?.trim() || null;
  if (r.id && title && message) return `${title}: ${message}`;
  if (r.id && title) return title;
  return message ?? title;
}

export function leadProgram(p?: PaneInfo): ProgramRecord | null {
  const records = p?.programs ?? [];
  let best: { rank: number; index: number; record: ProgramRecord } | null = null;
  for (let i = 0; i < records.length; i++) {
    const record = records[i];
    if (record.seen) continue;
    const rank = PROGRAM_RANK[record.state];
    if (rank === undefined) continue;
    if (!best || rank > best.rank || (rank === best.rank && i > best.index)) {
      best = { rank, index: i, record };
    }
  }
  return best?.record ?? null;
}

export function programBlockedKind(p?: PaneInfo): BlockedKind | null {
  const lead = leadProgram(p);
  if (!lead || lead.state !== "blocked") return null;
  return normalizeBlockedKind(lead.kind);
}

export function formatProgramSummary(r: ProgramRecord): string {
  const parts: string[] = [];
  if (r.state === "blocked") {
    const label = blockedKindLabel(r.kind);
    if (label) parts.push(label);
  }
  const text = programDisplayText(r);
  if (text) {
    if (parts[parts.length - 1] !== text) parts.push(text);
  } else if (r.id) {
    parts.push(r.id);
  } else if (r.app) {
    parts.push(r.app);
  }
  const pct = clampProgress(r.progress);
  if (pct !== null) parts.push(`${pct}%`);
  return parts.join(" · ") || r.state;
}

export function formatProgramTooltip(p?: PaneInfo): string {
  const records = (p?.programs ?? []).filter((r) => !r.seen);
  if (records.length === 0) return "";
  return [...records]
    .reverse()
    .map((r) => {
      const scope = r.id || r.app || "program";
      const tags: string[] = [];
      const kind = r.state === "blocked" ? normalizeBlockedKind(r.kind) : null;
      tags.push(kind ? `blocked (${kind})` : r.state);
      const pct = clampProgress(r.progress);
      if (pct !== null) tags.push(`${pct}%`);
      const text = programDisplayText(r);
      return text ? `${scope} [${tags.join(", ")}] ${text}` : `${scope} [${tags.join(", ")}]`;
    })
    .join("\n");
}

export function tabDotClassName(state: { status: string | null; blockedKind: BlockedKind | null }): string {
  const effectiveStatus = state.blockedKind ? "NeedsInput" : state.status;
  return `agent ${effectiveStatus ? statusClass(effectiveStatus) : ""}${state.blockedKind ? ` blocked-${state.blockedKind}` : ""}`.trim();
}

export function tabAgentState(
  t: Tab,
  infoMap: Map<number, PaneInfo>,
): { status: string | null; blockedKind: BlockedKind | null; lead: ProgramRecord | null; tooltip: string } {
  let status: string | null = null;
  let bestPane: PaneInfo | undefined;
  let bestLead: ProgramRecord | null = null;
  let bestLeadRank = -1;
  const tips: string[] = [];
  for (const id of leaves(t.root)) {
    const info = infoMap.get(id);
    const s = info?.agent?.status;
    if (s && (status === null || STATUS_RANK[s] > STATUS_RANK[status])) status = s;
    const lead = leadProgram(info);
    if (lead) {
      const r = PROGRAM_RANK[lead.state] ?? -1;
      const isPermission = lead.state === "blocked" && normalizeBlockedKind(lead.kind) === "permission";
      const bestIsPermission =
        bestLead !== null && bestLead.state === "blocked" && normalizeBlockedKind(bestLead.kind) === "permission";
      if (r > bestLeadRank || (r === bestLeadRank && (isPermission || !bestIsPermission))) {
        bestLeadRank = r;
        bestLead = lead;
        bestPane = info;
      }
    }
    const tip = formatProgramTooltip(info);
    if (tip) tips.push(tip);
  }
  return {
    status,
    blockedKind: programBlockedKind(bestPane),
    lead: bestLead,
    tooltip: tips.join("\n"),
  };
}

const $ = (id: string) => document.getElementById(id)!;
let panesEl: HTMLElement;

let prefs: FontPrefs = loadFontPrefs();

let metrics: Metrics;
let tabs: Tab[] = [];
let selected = 0;
let focusedPane: number | null = null;
const views = new Map<number, { view: PaneView; el: HTMLElement; cols: number; rows: number; hidden: boolean }>();
const chatPanes = new Set<number>();
const chatControllers = new Map<number, { host: HTMLElement; ctrl: ChatPaneController }>();
const mediaBlobCache = new MediaBlobCache();
const infos = new Map<number, PaneInfo>();
let daemonCapabilities: string[] = [];
let capPendingPrompt = false;
let capPermissionActions = false;
let capAgentInterrupt = false;
let connEpoch = 0;
let notices: Notice[] = [];
const attemptedPromptHydrations = new Map<number, number>();
const inflightPromptHydrations = new Map<number, number>();
const interruptBusyPanes = new Set<number>();
const interruptErrors = new Map<number, string>();
const dirty = new Set<number>();
let frameQueued = false;
let connectedOnce = false;
let compatible = true;
let sessions = 0;

let conn: Conn;
let input: Input;
let osc52: Osc52Fallback;
const copyStates = new Map<number, CopyModeSnapshot>();
const unsubscribeGrace = new UnsubscribeGrace((pane) => {
  const v = views.get(pane);
  if (!v || !v.hidden) return;
  conn.with((c) => c.unsubscribe(pane));
  copyStates.delete(pane);
  v.el.remove();
  views.delete(pane);
  dirty.delete(pane);
}, DEFAULT_UNSUBSCRIBE_GRACE_MS);

let findOpen = false;
let findPane: number | null = null;
let findSeq = 0;
let fontSeq = 0;
let todoSupported = false;
let todoDrawerOpen = false;
let todoPinnedList: TodoListKey | null = null;
let todoFilter = "";
const todoStore = new TodoClientStore();

function banner(text: string | null) {
  const b = $("banner");
  b.hidden = !text;
  b.textContent = text ?? "";
}

function incoming(msg: Incoming) {
  switch (msg.kind) {
    case "hello":
      return hello(msg);
    case "frame":
      dirty.add(msg.pane);
      return queueFrame();
    case "event":
      return event(msg.event);
    case "error":
      return banner(msg.message);
  }
}

async function hello(h: Hello) {
  compatible = !!h.compatible && !h.error;
  if (!compatible) {
    banner(
      h.error
        ? `The daemon refused this page: ${h.error}`
        : h.newer
          ? "The daemon is newer than this page: reload it."
          : "The daemon is older than this page: update Thurm on this host.",
    );
    return;
  }
  banner(null);
  if (connectedOnce && (await newBundle())) {
    location.reload();
    return;
  }
  connectedOnce = true;
  const caps = Array.isArray(h.capabilities) ? h.capabilities : [];
  daemonCapabilities = [...caps];
  capPendingPrompt = caps.includes("pending-prompt");
  capPermissionActions = caps.includes("permission-actions");
  capAgentInterrupt = caps.includes("agent-interrupt");
  conn
    .request("Whoami")
    .then((r: any) => {
      const p = r?.Whoami;
      $("whoami").textContent = p ? (p.login_name ?? p.display) + (p.node ? ` · ${p.node}` : "") : "";
    })
    .catch(() => {});
  await loadPanes();
  await loadLayout();
  todoSupported = Array.isArray(h.capabilities) && h.capabilities.includes("todo");
  syncTodoToggle();
  if (todoSupported) {
    void loadTodos();
  } else {
    todoStore.clear();
    setTodoDrawerOpen(false);
  }
}

async function loadTodos() {
  try {
    const r = (await conn.request("TodoListAll")) as { TodoLists?: TodoList[] };
    todoStore.setAll(r.TodoLists ?? []);
    syncTodoToggle();
    renderTabs();
    renderTodoDrawer();
  } catch {
    // Ignore on disconnect or older daemons.
  }
}

function activeTodoListKey(): TodoListKey | null {
  if (todoPinnedList && !todoStore.get(todoPinnedList)) {
    todoPinnedList = null;
  }
  if (todoPinnedList) return todoPinnedList;
  if (focusedPane !== null) return { pane: focusedPane };
  return null;
}

function syncTodoToggle() {
  const btn = document.getElementById("todo-toggle");
  if (!btn) return;
  btn.hidden = !todoSupported;
  btn.setAttribute("aria-expanded", String(todoDrawerOpen));
  const key = activeTodoListKey();
  const sum = key ? todoSummary(todoStore.get(key)) : null;
  btn.classList.remove("has-items", "all-done");
  if (sum && sum.total > 0) {
    btn.textContent = `✓ ${sum.done}/${sum.total}`;
    btn.classList.add(sum.done === sum.total ? "all-done" : "has-items");
  } else {
    btn.textContent = "Tasks";
  }
}

function setTodoDrawerOpen(open: boolean) {
  todoDrawerOpen = open && todoSupported;
  const drawer = document.getElementById("todo-drawer");
  if (drawer) drawer.hidden = !todoDrawerOpen;
  syncTodoToggle();
  renderTodoDrawer();
  if (compatible) showTab();
}

function mutateTodo(list: TodoListKey, op: unknown) {
  void conn
    .request({ TodoMutate: { list, op } })
    .then((r: any) => {
      const updated = r?.TodoMutated?.list as TodoList | undefined;
      if (updated) {
        todoStore.applyChanged(updated.list, updated);
        syncTodoToggle();
        renderTabs();
        renderTodoDrawer();
      }
    })
    .catch(() => {});
}

function makeProgressRing(progress: number, done: boolean): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("class", "todo-ring");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  svg.setAttribute("viewBox", "0 0 18 18");
  svg.setAttribute("aria-hidden", "true");
  const r = 6.5;
  const c = 2 * Math.PI * r;
  const track = document.createElementNS(ns, "circle");
  track.setAttribute("class", "todo-ring-track");
  track.setAttribute("cx", "9");
  track.setAttribute("cy", "9");
  track.setAttribute("r", String(r));
  track.setAttribute("stroke-width", "2.2");
  const fill = document.createElementNS(ns, "circle");
  fill.setAttribute("class", `todo-ring-fill${done ? " done" : ""}`);
  fill.setAttribute("cx", "9");
  fill.setAttribute("cy", "9");
  fill.setAttribute("r", String(r));
  fill.setAttribute("stroke-width", "2.2");
  fill.setAttribute("stroke-dasharray", `${c}`);
  fill.setAttribute("stroke-dashoffset", `${c * (1 - Math.min(1, Math.max(0, progress)))}`);
  svg.append(track, fill);
  return svg;
}

function renderHighlighted(text: string, matched: Set<number>): DocumentFragment {
  const frag = document.createDocumentFragment();
  if (matched.size === 0) {
    frag.append(document.createTextNode(text));
    return frag;
  }
  const chars = [...text];
  let runStart = 0;
  let runMatch = matched.has(0);
  for (let i = 1; i <= chars.length; i++) {
    const isMatch = i < chars.length ? matched.has(i) : !runMatch;
    if (i === chars.length || isMatch !== runMatch) {
      const slice = chars.slice(runStart, i).join("");
      if (runMatch) {
        const mark = document.createElement("mark");
        mark.textContent = slice;
        frag.append(mark);
      } else {
        frag.append(document.createTextNode(slice));
      }
      runStart = i;
      runMatch = isMatch;
    }
  }
  return frag;
}

function renderTodoDrawer() {
  const drawer = document.getElementById("todo-drawer");
  if (!drawer || !todoDrawerOpen) return;
  const activeEl = document.activeElement as HTMLElement | null;
  const prevScrollTop = drawer.querySelector<HTMLElement>(".todo-body")?.scrollTop ?? 0;
  const focusRestore:
    | { kind: "id"; id: string }
    | { kind: "select" }
    | { kind: "checkbox"; itemId: string }
    | { kind: "row-btn"; itemId: string; action: string }
    | null =
    activeEl && drawer.contains(activeEl)
      ? activeEl.id === "todo-filter-input" || activeEl.id === "todo-add-input"
        ? { kind: "id", id: activeEl.id }
        : activeEl.classList.contains("todo-select")
          ? { kind: "select" }
          : activeEl.classList.contains("todo-checkbox") && activeEl.dataset.itemId
            ? { kind: "checkbox", itemId: activeEl.dataset.itemId }
            : activeEl.classList.contains("todo-row-btn") && activeEl.dataset.itemId && activeEl.dataset.action
              ? { kind: "row-btn", itemId: activeEl.dataset.itemId, action: activeEl.dataset.action }
              : null
      : null;
  const prevAddVal = (document.getElementById("todo-add-input") as HTMLInputElement | null)?.value ?? "";
  drawer.replaceChildren();

  if (todoPinnedList && !todoStore.get(todoPinnedList)) {
    todoPinnedList = null;
  }
  const key = activeTodoListKey();
  const list = key ? todoStore.get(key) : undefined;
  const sum = todoSummary(list);

  // Header
  const head = document.createElement("div");
  head.className = "todo-head";
  if (sum && sum.total > 0) head.append(makeProgressRing(sum.progress, sum.done === sum.total));

  const select = document.createElement("select");
  select.className = "todo-select";
  select.setAttribute("aria-label", "Select checklist");
  const followOpt = document.createElement("option");
  followOpt.value = "__follow__";
  const paneTitle = focusedPane !== null ? infos.get(focusedPane)?.title || `Pane ${focusedPane}` : "Focused Pane";
  followOpt.textContent = paneTitle;
  select.append(followOpt);
  for (const named of todoStore.namedLists()) {
    const opt = document.createElement("option");
    opt.value = todoStorageKey(named.list);
    const ns = todoSummary(named);
    opt.textContent = `${todoDisplayLabel(named.list)}${ns ? ` (${ns.done}/${ns.total})` : ""}`;
    select.append(opt);
  }
  select.value = todoPinnedList ? todoStorageKey(todoPinnedList) : "__follow__";
  select.onchange = () => {
    if (select.value === "__follow__") todoPinnedList = null;
    else if (select.value.startsWith("named:")) todoPinnedList = { named: select.value.slice(6) };
    syncTodoToggle();
    renderTodoDrawer();
  };
  head.append(select);

  if (sum && sum.total > 0) {
    const count = document.createElement("span");
    count.className = "todo-count";
    count.textContent = `${sum.done}/${sum.total}`;
    head.append(count);
  }
  const closeBtn = document.createElement("button");
  closeBtn.type = "button";
  closeBtn.className = "todo-icon-btn";
  closeBtn.textContent = "×";
  closeBtn.title = "Hide checklist";
  closeBtn.onclick = () => setTodoDrawerOpen(false);
  head.append(closeBtn);
  drawer.append(head);

  // Filter bar
  const filterWrap = document.createElement("div");
  filterWrap.className = "todo-filter-wrap";
  const filterInput = document.createElement("input");
  filterInput.id = "todo-filter-input";
  filterInput.className = "todo-input";
  filterInput.type = "search";
  filterInput.placeholder = "Filter tasks…";
  filterInput.value = todoFilter;
  filterInput.oninput = () => {
    todoFilter = filterInput.value;
    renderTodoDrawer();
  };
  filterWrap.append(filterInput);
  drawer.append(filterWrap);

  // Body
  const body = document.createElement("div");
  body.className = "todo-body";
  if (!list || list.groups.length === 0) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "No tasks yet. Add one below or run `thurm todo set` in this pane.";
    body.append(empty);
  } else {
    let renderedGroups = 0;
    for (const g of list.groups) {
      const matchedItems: Array<{ item: (typeof g.items)[number]; indices: Set<number> }> = [];
      for (const item of g.items) {
        const idx = fuzzyMatchIndices(todoFilter, item.text);
        if (idx !== null) matchedItems.push({ item, indices: idx });
      }
      if (todoFilter.trim() && matchedItems.length === 0) continue;
      renderedGroups++;

      const details = document.createElement("details");
      details.className = "todo-group";
      details.open = true;
      if (g.title) {
        const summary = document.createElement("summary");
        const prog = todoGroupProgress(g);
        const allDone = g.items.length > 0 && g.items.every((it) => it.status === "done");
        summary.append(makeProgressRing(prog, allDone));
        const gTitle = document.createElement("span");
        gTitle.className = "todo-group-title";
        gTitle.textContent = g.title;
        const gCount = document.createElement("span");
        gCount.className = "todo-group-count";
        const doneCount = g.items.filter((it) => it.status === "done").length;
        gCount.textContent = `${doneCount}/${g.items.length}`;
        summary.append(gTitle, gCount);
        details.append(summary);
      }

      const ul = document.createElement("ul");
      ul.className = "todo-items";
      for (const { item, indices } of matchedItems) {
        const li = document.createElement("li");
        li.className = `todo-item ${item.status}`;
        const label = document.createElement("label");
        label.className = "todo-label";
        const cb = document.createElement("input");
        cb.type = "checkbox";
        cb.className = "todo-checkbox";
        cb.dataset.itemId = String(item.id);
        cb.checked = item.status === "done";
        cb.onchange = () => {
          if (key) mutateTodo(key, { toggle_item: { id: item.id } });
        };
        const txt = document.createElement("span");
        txt.className = "todo-text";
        txt.append(renderHighlighted(item.text, indices));
        label.append(cb, txt);
        li.append(label);

        const actions = document.createElement("span");
        actions.className = "todo-row-actions";
        if (item.status === "pending" && key) {
          const startBtn = document.createElement("button");
          startBtn.type = "button";
          startBtn.className = "todo-row-btn";
          startBtn.dataset.itemId = String(item.id);
          startBtn.dataset.action = "start";
          startBtn.textContent = "▶";
          startBtn.title = "Start task";
          startBtn.onclick = () => mutateTodo(key, { set_status: { ids: [item.id], status: "active" } });
          actions.append(startBtn);
        }
        if (key) {
          const rmBtn = document.createElement("button");
          rmBtn.type = "button";
          rmBtn.className = "todo-row-btn";
          rmBtn.dataset.itemId = String(item.id);
          rmBtn.dataset.action = "remove";
          rmBtn.textContent = "×";
          rmBtn.title = "Remove task";
          rmBtn.onclick = () => mutateTodo(key, { remove_items: { ids: [item.id] } });
          actions.append(rmBtn);
        }
        li.append(actions);
        ul.append(li);
      }
      details.append(ul);
      body.append(details);
    }
    if (renderedGroups === 0) {
      const empty = document.createElement("div");
      empty.className = "todo-empty";
      empty.textContent = "No matching items.";
      body.append(empty);
    }
  }
  drawer.append(body);
  body.scrollTop = prevScrollTop;

  // Footer add form + Next button
  if (key) {
    const form = document.createElement("form");
    form.className = "todo-footer";
    const addInput = document.createElement("input");
    addInput.id = "todo-add-input";
    addInput.className = "todo-input";
    addInput.type = "text";
    addInput.placeholder = "Add task…";
    addInput.value = prevAddVal;
    form.onsubmit = (e) => {
      e.preventDefault();
      const text = addInput.value.trim();
      if (!text) return;
      addInput.value = "";
      mutateTodo(key, { add_item: { group: null, text } });
    };
    form.append(addInput);
    if (sum && sum.active > 0) {
      const nextBtn = document.createElement("button");
      nextBtn.type = "button";
      nextBtn.className = "todo-next-btn";
      nextBtn.textContent = "Next";
      nextBtn.title = "Finish active item and start next";
      nextBtn.onclick = () => mutateTodo(key, "next");
      form.append(nextBtn);
    }
    drawer.append(form);
  }

  if (focusRestore) {
    if (focusRestore.kind === "id") {
      const restore = document.getElementById(focusRestore.id) as HTMLInputElement | null;
      if (restore) {
        restore.focus();
        restore.setSelectionRange(restore.value.length, restore.value.length);
      }
    } else if (focusRestore.kind === "select") {
      drawer.querySelector<HTMLElement>(".todo-select")?.focus();
    } else if (focusRestore.kind === "checkbox") {
      drawer
        .querySelector<HTMLElement>(`.todo-checkbox[data-item-id="${CSS.escape(focusRestore.itemId)}"]`)
        ?.focus();
    } else if (focusRestore.kind === "row-btn") {
      drawer
        .querySelector<HTMLElement>(
          `.todo-row-btn[data-item-id="${CSS.escape(focusRestore.itemId)}"][data-action="${CSS.escape(focusRestore.action)}"]`,
        )
        ?.focus();
    }
  }
}

/** After a reconnect: the node may serve a newer bundle (the daemon was upgraded). */
async function newBundle(): Promise<boolean> {
  try {
    const html = await (await fetch("/", { cache: "no-store" })).text();
    const ours = document.querySelector<HTMLScriptElement>("script[type=module]")?.getAttribute("src");
    return !!ours && !html.includes(ours);
  } catch {
    return false;
  }
}

async function loadPanes() {
  try {
    const r = (await conn.request("ListPanes")) as { Panes?: PaneInfo[] };
    infos.clear();
    for (const p of r.Panes ?? []) infos.set(p.id, p);
    for (const pane of [...chatPanes]) {
      const info = infos.get(pane);
      if (!isAgentChatSupported(info, daemonCapabilities)) {
        chatPanes.delete(pane);
        const entry = chatControllers.get(pane);
        if (entry) {
          entry.ctrl.dispose(true);
          entry.host.remove();
          chatControllers.delete(pane);
        }
      } else {
        chatControllers.get(pane)?.ctrl.updatePaneInfo(info);
      }
    }
    for (const [pane, v] of views) syncPaneChatToggle(pane, v.el);
    notices = syncAllPanePermissionNotices(notices, infos);
    for (const p of infos.values()) {
      if (isPaneAlive(p) && p.agent?.permission != null) {
        const permId = p.agent.permission;
        if (!notices.some((x) => x.pane === p.id && x.permission === permId)) {
          notices = addNotice(
            notices,
            {
              pane: p.id,
              title: p.agent.name || "Agent",
              body: p.agent.message || "is waiting for your input",
              permission: permId,
              request: null,
            },
            permId,
          );
        }
        hydratePendingPromptIfNeeded(p.id, permId);
      }
      if (!isPaneAlive(p) || p.agent?.status !== "Working") {
        interruptBusyPanes.delete(p.id);
        interruptErrors.delete(p.id);
      }
    }
    renderNotices();
    renderWorkingAgents();
    renderProgramStatus();
  } catch {
    // Shown as a closed connection.
  }
}

async function loadLayout() {
  let next: Tab[] = [];
  try {
    const r = (await conn.request("GetLayout")) as { Layout?: string | null };
    if (r.Layout) next = tabsOf(JSON.parse(r.Layout));
  } catch {
    // No saved layout: one tab per pane.
  }
  if (next.length === 0) {
    next = [...infos.values()].map((p) => ({ workspace: "Panes", root: { type: "pane", id: p.id }, focused: p.id }));
  }
  const current = tabs[selected];
  tabs = next;
  const keep = current ? tabs.findIndex((t) => t.root && leaves(t.root).includes(current.focused)) : -1;
  selected = keep >= 0 ? keep : Math.min(selected, Math.max(tabs.length - 1, 0));
  renderTabs();
  showTab();
}

const STATUS_RANK: Record<string, number> = { NeedsInput: 4, Error: 3, Working: 2, Done: 1, Idle: 0 };
const statusClass = (s: string) => s.replace(/[A-Z]/g, (c, i) => (i ? "-" : "") + c.toLowerCase());

function tabTitle(t: Tab): string {
  return t.title || infos.get(t.focused)?.title || infos.get(leaves(t.root)[0])?.title || "Terminal";
}

function renderTabs() {
  const nav = $("tabs");
  nav.replaceChildren();
  let workspace = "";
  tabs.forEach((t, i) => {
    if (t.workspace !== workspace) {
      workspace = t.workspace;
      const h = document.createElement("div");
      h.className = "workspace";
      h.textContent = workspace;
      nav.append(h);
    }
    const b = document.createElement("button");
    b.type = "button";
    b.className = `tab${i === selected ? " selected" : ""}`;
    const state = tabAgentState(t, infos);
    const dot = document.createElement("span");
    dot.className = tabDotClassName(state);
    const title = document.createElement("span");
    title.className = "title";
    title.textContent = tabTitle(t);
    b.append(dot, title);
    if (state.lead) {
      const metaParts: string[] = [];
      if (state.blockedKind) {
        const label = blockedKindLabel(state.blockedKind);
        if (label) metaParts.push(label);
      }
      const pct = clampProgress(state.lead.progress);
      if (pct !== null) metaParts.push(`${pct}%`);
      if (metaParts.length > 0) {
        const meta = document.createElement("span");
        meta.className = "tab-meta";
        meta.textContent = metaParts.join(" · ");
        b.append(meta);
      }
    } else {
      const todo = todoStore.summaryForPanes(leaves(t.root));
      if (todo && todo.total > 0) {
        const meta = document.createElement("span");
        meta.className = "tab-meta";
        meta.textContent = `✓ ${todo.done}/${todo.total}`;
        b.append(meta);
      }
    }
    if (state.tooltip) b.title = state.tooltip;
    b.onclick = () => {
      selected = i;
      renderTabs();
      showTab();
    };
    nav.append(b);
  });
}

function renderProgramStatus() {
  const sidebar = document.getElementById("sidebar");
  const noticesEl = document.getElementById("notices");
  if (!sidebar || !noticesEl) return;
  let box = document.getElementById("program-status");
  const info = focusedPane === null ? undefined : infos.get(focusedPane);
  const records = (info?.programs ?? []).filter((r) => !r.seen);
  if (records.length === 0) {
    if (box) {
      box.replaceChildren();
      box.hidden = true;
    }
    return;
  }
  if (!box) {
    box = document.createElement("section");
    box.id = "program-status";
    box.setAttribute("aria-label", "Program status");
    sidebar.insertBefore(box, noticesEl);
  }
  box.hidden = false;
  box.replaceChildren();
  for (const r of [...records].reverse()) {
    const row = document.createElement("div");
    row.className = "program-record";
    row.dataset.programId = r.id;
    const head = document.createElement("div");
    head.className = "program-head";
    const idEl = document.createElement("span");
    idEl.className = "program-id";
    idEl.textContent = r.id || r.app || "program";
    const kind = r.state === "blocked" ? normalizeBlockedKind(r.kind) : null;
    const stateEl = document.createElement("span");
    stateEl.className = `program-kind${kind ? ` blocked-${kind}` : ""}`;
    stateEl.textContent = kind ? (blockedKindLabel(kind) ?? kind) : r.state;
    head.append(idEl, stateEl);
    const pct = clampProgress(r.progress);
    if (pct !== null) {
      const progEl = document.createElement("span");
      progEl.className = "program-progress";
      progEl.textContent = `${pct}%`;
      head.append(progEl);
    }
    row.append(head);
    const text = programDisplayText(r);
    if (text) {
      const textEl = document.createElement("div");
      textEl.className = "program-text";
      textEl.textContent = text;
      row.append(textEl);
    }
    box.append(row);
  }
}

function syncPaneChatToggle(pane: number, paneEl: HTMLElement) {
  const supported = isAgentChatSupported(infos.get(pane), daemonCapabilities);
  let pill = paneEl.querySelector<HTMLButtonElement>(".pane-chat-pill");
  if (!supported) {
    pill?.remove();
    return;
  }
  if (!pill) {
    pill = document.createElement("button");
    pill.type = "button";
    pill.className = "pane-chat-pill";
    pill.textContent = "Chat";
    pill.title = "Switch pane to Agent Chat view";
    pill.setAttribute("aria-pressed", "false");
    pill.addEventListener("pointerdown", (e) => e.stopPropagation());
    pill.onclick = (e) => {
      e.stopPropagation();
      togglePaneChat(pane);
    };
    paneEl.append(pill);
  }
}

function togglePaneChat(pane: number) {
  if (chatPanes.has(pane)) {
    chatPanes.delete(pane);
    const entry = chatControllers.get(pane);
    if (entry) {
      entry.ctrl.dispose(true);
      entry.host.remove();
      chatControllers.delete(pane);
    }
    if (compatible) showTab();
    if (focusedPane === pane) input.focus();
    return;
  }
  if (!isAgentChatSupported(infos.get(pane), daemonCapabilities)) return;
  if (findOpen && findPane === pane) closeFindBar(false);
  if (copyStates.has(pane)) {
    conn.with((c) => c.copy_mode_exit(pane));
    copyStates.delete(pane);
    syncCopyModeUi(focusedPane);
  }
  unsubscribeGrace.cancel(pane);
  const existingView = views.get(pane);
  if (existingView) {
    conn.with((c) => c.unsubscribe(pane));
    existingView.el.remove();
    views.delete(pane);
    dirty.delete(pane);
  }
  chatPanes.add(pane);
  if (compatible) showTab();
  if (focusedPane === pane) chatControllers.get(pane)?.ctrl.focus();
}

function makeChatEntry(pane: number): { host: HTMLElement; ctrl: ChatPaneController } {
  const host = document.createElement("div");
  host.className = "pane";
  host.dataset.pane = String(pane);
  const ctrl = new ChatPaneController({
    pane,
    transport: {
      request: (req) => conn.request(req),
      capabilities: () => daemonCapabilities,
    },
    mediaCache: mediaBlobCache,
    onToggleTerminal: () => togglePaneChat(pane),
    onFocusPane: () => focusPane(pane),
  });
  host.append(ctrl.root);
  panesEl.append(host);
  const entry = { host, ctrl };
  chatControllers.set(pane, entry);
  ctrl.updatePaneInfo(infos.get(pane));
  void ctrl.subscribe();
  return entry;
}

/** Lays the selected tab out, subscribing its panes and dropping the others' after a grace delay. */
function showTab() {
  const tab = tabs[selected];
  const rects = new Map<number, Rect>();
  const remote: Rect[] = [];
  const box = panesEl.getBoundingClientRect();
  if (tab) place(tab.root, { x: 0, y: 0, w: box.width, h: box.height }, rects, remote);
  panesEl.querySelectorAll(".remote").forEach((e) => e.remove());
  for (const r of remote) {
    const el = document.createElement("div");
    el.className = "pane remote";
    Object.assign(el.style, { left: `${r.x}px`, top: `${r.y}px`, width: `${r.w}px`, height: `${r.h}px` });
    el.textContent = "A pane on another host: open it from that host's page.";
    panesEl.append(el);
  }
  for (const [pane, v] of views) {
    if (chatPanes.has(pane)) {
      unsubscribeGrace.cancel(pane);
      conn.with((c) => c.unsubscribe(pane));
      v.el.remove();
      views.delete(pane);
      dirty.delete(pane);
      continue;
    }
    if (!rects.has(pane) && !v.hidden) {
      v.hidden = true;
      v.view.focused = false;
      v.el.classList.remove("focused");
      v.el.remove();
      unsubscribeGrace.schedule(pane);
    }
  }
  for (const [pane, entry] of chatControllers) {
    if (!rects.has(pane) || !chatPanes.has(pane)) {
      entry.ctrl.dispose(true);
      entry.host.remove();
      chatControllers.delete(pane);
    }
  }
  const { cw, ch, dpr } = metrics;
  for (const [pane, r] of rects) {
    unsubscribeGrace.cancel(pane);
    if (chatPanes.has(pane)) {
      let entry = chatControllers.get(pane);
      if (!entry) {
        entry = makeChatEntry(pane);
      } else if (!entry.host.isConnected) {
        panesEl.append(entry.host);
      }
      entry.host.classList.toggle("focused", pane === focusedPane);
      Object.assign(entry.host.style, { left: `${r.x}px`, top: `${r.y}px`, width: `${r.w}px`, height: `${r.h}px` });
      continue;
    }
    const cols = Math.max(2, Math.floor((r.w * dpr) / cw));
    const rows = Math.max(1, Math.floor((r.h * dpr) / ch));
    let v = views.get(pane);
    if (!v) {
      const view = new PaneView(metrics);
      const el = document.createElement("div");
      el.className = "pane";
      el.dataset.pane = String(pane);
      el.append(view.canvas);
      panesEl.append(el);
      input.attach(pane, view, () => focusPane(pane));
      v = { view, el, cols: 0, rows: 0, hidden: false };
      views.set(pane, v);
      conn.with((c) => c.subscribe(pane, cols, rows, Math.round(cw / dpr), Math.round(ch / dpr)));
    } else {
      if (v.hidden) {
        v.hidden = false;
        panesEl.append(v.el);
        dirty.add(pane);
        queueFrame();
      }
      if (v.cols !== cols || v.rows !== rows) {
        conn.with((c) => c.resize(pane, cols, rows, Math.round(cw / dpr), Math.round(ch / dpr)));
      }
    }
    v.cols = cols;
    v.rows = rows;
    syncPaneChatToggle(pane, v.el);
    Object.assign(v.el.style, { left: `${r.x}px`, top: `${r.y}px`, width: `${r.w}px`, height: `${r.h}px` });
  }
  const want = tab && rects.has(tab.focused) ? tab.focused : [...rects.keys()][0];
  if (want !== undefined && want !== focusedPane) focusPane(want);
  if (want === undefined) {
    focusedPane = null;
    syncCopyModeUi(null);
    renderProgramStatus();
  }
}

function focusPane(pane: number) {
  if (focusedPane === pane) return;
  const had = focusedPane;
  focusedPane = pane;
  const visible = document.visibilityState === "visible" && document.hasFocus();
  if (had !== null) {
    if (views.has(had)) {
      views.get(had)!.view.focused = false;
      views.get(had)!.el.classList.remove("focused");
      conn.with((c) => c.focus(had, false));
    } else if (chatControllers.has(had)) {
      chatControllers.get(had)!.host.classList.remove("focused");
      conn.with((c) => c.focus(had, false));
    }
  }
  const v = views.get(pane);
  const chatEntry = chatControllers.get(pane);
  if (v) {
    v.view.focused = visible;
    v.el.classList.add("focused");
    conn.with((c) => c.focus(pane, visible));
    document.title = infos.get(pane)?.title || "Thurm";
  } else if (chatEntry) {
    chatEntry.host.classList.add("focused");
    conn.with((c) => c.focus(pane, visible));
    document.title = infos.get(pane)?.title || "Thurm";
  }
  if (findOpen && findPane !== null && findPane !== pane) {
    if (chatPanes.has(pane)) {
      closeFindBar(false);
    } else {
      const prev = findPane;
      findPane = pane;
      void conn.request({ Search: { pane: prev, query: null, direction: "Backward" } }).catch(() => {});
      const q = (document.getElementById("find-input") as HTMLInputElement | null)?.value ?? "";
      if (q) void runSearch(pane, q, "Backward");
    }
  }
  syncCopyModeUi(pane);
  renderProgramStatus();
  syncTodoToggle();
  renderTodoDrawer();
  if (!chatPanes.has(pane)) {
    input.focus();
  }
}

function syncCopyModeUi(pane: number | null) {
  const toggleBtn = document.getElementById("copy-mode-toggle") as HTMLButtonElement | null;
  const findToggle = document.getElementById("find-toggle") as HTMLButtonElement | null;
  const inChat = pane !== null && chatPanes.has(pane);
  const activeSnap = pane !== null && !inChat ? copyStates.get(pane) : undefined;
  if (toggleBtn) {
    toggleBtn.disabled = pane === null || inChat;
    toggleBtn.setAttribute("aria-pressed", String(Boolean(activeSnap)));
  }
  if (findToggle) {
    findToggle.disabled = pane === null || inChat;
  }
  for (const [id, v] of views) {
    const snap = copyStates.get(id);
    let pill = v.el.querySelector<HTMLElement>(".copy-mode-pill");
    if (!snap) {
      pill?.remove();
      continue;
    }
    if (!pill) {
      pill = document.createElement("div");
      pill.className = "copy-mode-pill";
      pill.setAttribute("aria-live", "polite");
      v.el.append(pill);
    }
    pill.textContent = formatCopyModePill(snap);
  }
}

function toggleCopyMode(pane: number) {
  if (copyStates.has(pane)) {
    conn.with((c) => c.copy_mode_exit(pane));
    copyStates.delete(pane);
  } else {
    closeFindBar(false);
    const raw = conn.with((c) => c.copy_mode_enter(pane));
    if (raw) {
      copyStates.set(pane, JSON.parse(raw) as CopyModeSnapshot);
    }
  }
  syncCopyModeUi(focusedPane);
  input.focus();
}

function handleCopyModeResult(pane: number, res: CopyModeKeyResult) {
  if (res.outcome === "exit") {
    copyStates.delete(pane);
  } else if (res.outcome === "yank") {
    copyStates.delete(pane);
    if (res.yanked !== undefined) void osc52.handleStore(res.yanked);
  } else if (res.snapshot) {
    copyStates.set(pane, res.snapshot);
  }
  syncCopyModeUi(focusedPane);
}

async function runSearch(pane: number, query: string, direction: "Backward" | "Forward") {
  const seq = ++findSeq;
  const statusEl = document.getElementById("find-status");
  if (!query) {
    if (statusEl) {
      statusEl.textContent = "";
      statusEl.classList.remove("empty");
    }
    await conn.request({ Search: { pane, query: null, direction } }).catch(() => {});
    return;
  }
  try {
    const r = (await conn.request({ Search: { pane, query, direction } })) as { Search?: { found?: boolean } };
    if (seq !== findSeq) return;
    const found = Boolean(r?.Search?.found);
    if (statusEl) {
      statusEl.textContent = found ? "" : "No matches";
      statusEl.classList.toggle("empty", !found);
    }
  } catch {
    // Ignore on disconnect.
  }
}

function openFindBar(pane: number) {
  if (chatPanes.has(pane)) return;
  if (copyStates.has(pane)) {
    conn.with((c) => c.copy_mode_exit(pane));
    copyStates.delete(pane);
    syncCopyModeUi(focusedPane);
  }
  findOpen = true;
  findPane = pane;
  const bar = $("find-bar");
  const findInput = $("find-input") as HTMLInputElement;
  bar.hidden = false;
  $("find-toggle").setAttribute("aria-expanded", "true");
  findInput.focus();
  findInput.select();
  if (findInput.value) void runSearch(pane, findInput.value, "Backward");
}

function closeFindBar(restoreFocus = true) {
  if (!findOpen) return;
  const prevPane = findPane ?? focusedPane;
  findOpen = false;
  findPane = null;
  findSeq++;
  $("find-bar").hidden = true;
  $("find-toggle").setAttribute("aria-expanded", "false");
  const statusEl = document.getElementById("find-status");
  if (statusEl) {
    statusEl.textContent = "";
    statusEl.classList.remove("empty");
  }
  if (prevPane !== null) {
    void conn.request({ Search: { pane: prevPane, query: null, direction: "Backward" } }).catch(() => {});
  }
  if (restoreFocus) input.focus();
}

function applyChatFontVars(size: number) {
  const clamped = Math.min(28, Math.max(10, Math.round(Number.isFinite(size) ? size : 13)));
  const rootStyle = document.documentElement.style;
  rootStyle.setProperty("--chat-font-size", `${clamped}px`);
  rootStyle.setProperty("--chat-font-scale", String(clamped / 13));
}

async function applyFontPrefs(next: FontPrefs) {
  const seq = ++fontSeq;
  prefs = saveFontPrefs(next);
  applyChatFontVars(prefs.size);
  const familyInput = document.getElementById("font-family-input") as HTMLInputElement | null;
  const sizeInput = document.getElementById("font-size-input") as HTMLInputElement | null;
  if (familyInput) familyInput.value = prefs.family;
  if (sizeInput) sizeInput.value = String(prefs.size);
  const measured = await measure(prefs.family, prefs.size);
  if (seq !== fontSeq) return;
  metrics = measured;
  for (const [pane, v] of views) {
    v.view.metrics = metrics;
    conn.client?.invalidate(pane);
    if (!v.hidden) dirty.add(pane);
  }
  if (compatible) showTab();
  queueFrame();
}

/** The page gained or lost the user: the focused pane follows (and is read when it's back). */
function syncFocus() {
  if (focusedPane === null) return;
  const visible = document.visibilityState === "visible" && document.hasFocus();
  const pane = focusedPane;
  if (chatControllers.has(pane)) {
    conn.with((c) => c.focus(pane, visible));
    return;
  }
  const v = views.get(pane);
  if (!v || v.view.focused === visible) return;
  v.view.focused = visible;
  conn.with((c) => c.focus(pane, visible));
}

function queueFrame() {
  if (frameQueued) return;
  frameQueued = true;
  requestAnimationFrame(() => {
    frameQueued = false;
    const again: number[] = [];
    for (const pane of dirty) {
      const v = views.get(pane);
      const out = v && conn.client?.draw(pane);
      if (!v || !out) continue;
      const meta = JSON.parse(out.meta) as DrawMeta;
      const cells = out.take_cells();
      out.free();
      if (v.view.size(meta.cols, meta.rows) && meta.dirty.length < meta.rows) {
        // A new canvas is blank: everything again.
        conn.client?.invalidate(pane);
        again.push(pane);
        continue;
      }
      v.view.paint(meta, cells);
      v.el.style.backgroundColor = cssColor(meta.colors.background);
      if (copyStates.has(pane)) {
        const raw = conn.client?.copy_mode_state(pane);
        if (raw) copyStates.set(pane, JSON.parse(raw) as CopyModeSnapshot);
        else copyStates.delete(pane);
        syncCopyModeUi(focusedPane);
      }
      if (pane === focusedPane) {
        const c = v.view.cursorRect();
        const box = v.el.getBoundingClientRect();
        input.place(box.left + c.x, box.top + c.y, c.h);
        if (meta.title) document.title = meta.title;
      }
    }
    dirty.clear();
    for (const pane of again) dirty.add(pane);
    if (dirty.size) queueFrame();
  });
}

function showPreedit(text: string) {
  let el = document.getElementById("preedit");
  if (!text) {
    el?.remove();
    return;
  }
  if (!el) {
    el = document.createElement("span");
    el.id = "preedit";
    Object.assign(el.style, {
      position: "fixed",
      zIndex: "2",
      textDecoration: "underline",
      background: "var(--bg)",
      font: `${metrics.size}px ${metrics.family}`,
    });
    document.body.append(el);
  }
  const a = input.area.getBoundingClientRect();
  Object.assign(el.style, { left: `${a.left}px`, top: `${a.top}px` });
  el.textContent = text;
}

function event(ev: Record<string, any> | string) {
  if (ev === "LayoutChanged") {
    void loadLayout();
    return;
  }
  if (typeof ev !== "object") return;
  if (ev.PaneInfo) {
    const p = ev.PaneInfo as PaneInfo;
    const known = infos.has(p.id);
    infos.set(p.id, p);
    if (chatPanes.has(p.id) && !isAgentChatSupported(p, daemonCapabilities)) {
      togglePaneChat(p.id);
    } else {
      chatControllers.get(p.id)?.ctrl.updatePaneInfo(p);
    }
    const v = views.get(p.id);
    if (v) syncPaneChatToggle(p.id, v.el);
    notices = syncPanePermissionNotices(notices, p);
    if (!isPaneAlive(p) || p.agent?.permission == null) {
      attemptedPromptHydrations.delete(p.id);
      inflightPromptHydrations.delete(p.id);
    } else if (
      !notices.some(
        (x) => x.pane === p.id && x.permission === p.agent!.permission && hasVerbatimRequest(x.request),
      )
    ) {
      hydratePendingPromptIfNeeded(p.id, p.agent.permission);
    }
    if (!isPaneAlive(p) || p.agent?.status !== "Working") {
      interruptBusyPanes.delete(p.id);
      interruptErrors.delete(p.id);
    }
    renderNotices();
    renderWorkingAgents();
    // A pane new to this page: with no saved layout (no desktop app) it is a tab of its own.
    if (!known && !tabs.some((t) => leaves(t.root).includes(p.id))) void loadLayout();
    else {
      renderTabs();
      if (p.id === focusedPane) renderProgramStatus();
    }
  } else if (ev.PaneExited) {
    const exitedPane = ev.PaneExited.pane as number;
    const exitedInfo = infos.get(exitedPane);
    if (exitedInfo) {
      infos.set(exitedPane, { ...exitedInfo, alive: false });
    }
    attemptedPromptHydrations.delete(exitedPane);
    inflightPromptHydrations.delete(exitedPane);
    interruptBusyPanes.delete(exitedPane);
    interruptErrors.delete(exitedPane);
    notices = withdrawExitedPaneNotices(notices, exitedPane);
    renderNotices();
    renderWorkingAgents();
    renderTabs();
    if (exitedPane === focusedPane) renderProgramStatus();
  } else if (ev.PaneClosed) {
    const closedPane = ev.PaneClosed.pane as number;
    unsubscribeGrace.cancel(closedPane);
    copyStates.delete(closedPane);
    chatPanes.delete(closedPane);
    const closedChat = chatControllers.get(closedPane);
    if (closedChat) {
      closedChat.ctrl.dispose(false);
      closedChat.host.remove();
      chatControllers.delete(closedPane);
    }
    mediaBlobCache.revokePane(closedPane);
    const closedView = views.get(closedPane);
    if (closedView) {
      closedView.el.remove();
      views.delete(closedPane);
    }
    if (findPane === closedPane) closeFindBar(false);
    infos.delete(closedPane);
    attemptedPromptHydrations.delete(closedPane);
    inflightPromptHydrations.delete(closedPane);
    interruptBusyPanes.delete(closedPane);
    interruptErrors.delete(closedPane);
    notices = notices.filter((x) => x.pane !== closedPane);
    renderNotices();
    renderWorkingAgents();
    if (closedPane === focusedPane) renderProgramStatus();
    void loadLayout();
  } else if (ev.AgentStream || ev.AgentStreamV2) {
    const delta = unwrapAgentStreamEvent(ev);
    if (delta) chatControllers.get(delta.pane)?.ctrl.applyDelta(delta);
  } else if (ev.NotifyPrompt || ev.Notify) {
    const n = ev.NotifyPrompt ?? ev.Notify;
    const pending = infos.get(n.pane)?.agent?.permission ?? null;
    notices = addNotice(
      notices,
      {
        pane: n.pane,
        title: n.title,
        body: n.body,
        permission: n.permission ?? null,
        request: typeof n.request === "string" ? n.request : null,
      },
      pending,
    );
    renderNotices();
    if (document.visibilityState !== "visible" && "Notification" in window && Notification.permission === "granted") {
      new Notification(n.title, { body: n.body, tag: `thurm-${n.pane}` });
    }
  } else if (ev.PaneRead) {
    const readPane = ev.PaneRead.pane as number;
    notices = withdrawPaneReadNotices(notices, readPane, infos.get(readPane)?.agent?.permission ?? null);
    renderNotices();
  } else if (ev.TodoChanged) {
    todoStore.applyChanged(ev.TodoChanged.list, ev.TodoChanged.state ?? null);
    syncTodoToggle();
    renderTabs();
    renderTodoDrawer();
  } else if (ev.ClipboardStore) {
    // OSC 52 copy, allowed by the host's osc52 setting before it got here.
    void osc52.handleStore(ev.ClipboardStore.text);
  } else if (ev.ClipboardRequest) {
    // A page never hands the clipboard to a program unasked.
    void conn.request({ ClipboardReply: { pane: ev.ClipboardRequest.pane, text: "" } }).catch(() => {});
  }
}

function hydratePendingPromptIfNeeded(pane: number, promptId: number) {
  if (!capPendingPrompt) return;
  if (notices.some((x) => x.pane === pane && x.permission === promptId && hasVerbatimRequest(x.request))) {
    return;
  }
  if (inflightPromptHydrations.get(pane) === promptId || attemptedPromptHydrations.get(pane) === promptId) {
    return;
  }
  inflightPromptHydrations.set(pane, promptId);
  attemptedPromptHydrations.set(pane, promptId);
  const epoch = connEpoch;
  void conn
    .request({ GetPendingPrompt: { pane } })
    .then((r: any) => {
      if (inflightPromptHydrations.get(pane) === promptId) {
        inflightPromptHydrations.delete(pane);
      }
      if (connEpoch !== epoch) return;
      const cur = infos.get(pane);
      if (!isPaneAlive(cur) || (cur?.agent?.permission ?? null) !== promptId) return;
      const pending = (r?.PendingPrompt ?? null) as PendingPromptPayload | null;
      if (!pending) {
        notices = notices.filter((x) => !(x.pane === pane && x.permission === promptId));
        renderNotices();
        return;
      }
      if (pending.prompt !== promptId) return;
      notices = applyPendingPrompt(notices, pending);
      renderNotices();
    })
    .catch((err: Error) => {
      if (inflightPromptHydrations.get(pane) === promptId) {
        inflightPromptHydrations.delete(pane);
      }
      if (connEpoch !== epoch) return;
      if (isStalePermissionError(err.message)) {
        notices = notices.filter((x) => !(x.pane === pane && x.permission === promptId));
        renderNotices();
      } else if (err.message === "not connected" || err.message === "disconnected") {
        if (attemptedPromptHydrations.get(pane) === promptId) {
          attemptedPromptHydrations.delete(pane);
        }
      }
    });
}

function focusNoticePane(pane: number) {
  const i = tabs.findIndex((t) => leaves(t.root).includes(pane));
  if (i >= 0) {
    selected = i;
    tabs[i].focused = pane;
    renderTabs();
    showTab();
    focusPane(pane);
  }
}

function answerNoticePermission(n: Notice, action: WebPermissionAction, reason?: string) {
  if (n.permission === null || n.busy) return;
  const built = buildPermissionAnswerRequest({
    pane: n.pane,
    prompt: n.permission,
    action,
    reason,
    capPermissionActions,
    hasVerbatimRequest: hasVerbatimRequest(n.request),
  });
  if (!built.ok) {
    n.error = built.error;
    renderNotices();
    return;
  }
  const epoch = connEpoch;
  const paneId = n.pane;
  const promptId = n.permission;
  n.busy = true;
  n.error = null;
  renderNotices();
  conn
    .request(built.request)
    .then(() => {
      if (connEpoch !== epoch) return;
      notices = notices.filter((x) => !(x.pane === paneId && x.permission === promptId));
      renderNotices();
    })
    .catch((err: Error) => {
      if (connEpoch !== epoch) return;
      const cur = notices.find((x) => x.pane === paneId && x.permission === promptId);
      if (!cur) return;
      cur.busy = false;
      if (isStalePermissionError(err.message)) {
        notices = notices.filter((x) => !(x.pane === paneId && x.permission === promptId));
      } else {
        cur.error = err.message;
      }
      renderNotices();
    });
}

function interruptWorkingPane(pane: number) {
  if (interruptBusyPanes.has(pane)) return;
  const built = buildInterruptRequest(pane, capAgentInterrupt);
  if (!built.ok) {
    interruptErrors.set(pane, built.error);
    renderWorkingAgents();
    return;
  }
  const epoch = connEpoch;
  interruptBusyPanes.add(pane);
  interruptErrors.delete(pane);
  renderWorkingAgents();
  conn
    .request(built.request)
    .then(() => {
      if (connEpoch !== epoch) return;
      interruptBusyPanes.delete(pane);
      interruptErrors.delete(pane);
      renderWorkingAgents();
    })
    .catch((err: Error) => {
      if (connEpoch !== epoch) return;
      interruptBusyPanes.delete(pane);
      interruptErrors.set(pane, err.message);
      renderWorkingAgents();
    });
}

function renderWorkingAgents() {
  const sidebar = document.getElementById("sidebar");
  const noticesEl = document.getElementById("notices");
  if (!sidebar || !noticesEl) return;
  let box = document.getElementById("working-agents");
  const working = [...infos.values()].filter(
    (p) => isPaneAlive(p) && (p.agent?.status === "Working" || interruptErrors.has(p.id)),
  );
  if (!capAgentInterrupt || working.length === 0) {
    if (box) {
      box.replaceChildren();
      box.hidden = true;
    }
    return;
  }
  if (!box) {
    box = document.createElement("section");
    box.id = "working-agents";
    box.setAttribute("aria-label", "Working agents");
    sidebar.insertBefore(box, noticesEl);
  }
  box.hidden = false;
  box.replaceChildren();
  for (const p of working) {
    const row = document.createElement("div");
    row.className = "working-agent-row";
    row.dataset.pane = String(p.id);
    row.onclick = () => focusNoticePane(p.id);

    const head = document.createElement("div");
    head.className = "working-agent-head";
    const dot = document.createElement("span");
    dot.className = "agent working";
    const title = document.createElement("span");
    title.className = "working-agent-title";
    const agentName = p.agent?.name || "Agent";
    title.textContent = p.title ? `${agentName} · ${p.title}` : `${agentName} · Pane ${p.id}`;

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "working-interrupt-btn";
    btn.textContent = interruptBusyPanes.has(p.id) ? "Stopping…" : "Interrupt";
    btn.disabled = interruptBusyPanes.has(p.id) || p.agent?.status !== "Working";
    btn.title = "Interrupt working agent";
    isolateControlEvents(btn);
    btn.onclick = (e) => {
      e.stopPropagation();
      interruptWorkingPane(p.id);
    };

    head.append(dot, title, btn);
    row.append(head);

    const errText = interruptErrors.get(p.id);
    if (errText) {
      const err = document.createElement("div");
      err.className = "working-agent-error";
      err.setAttribute("role", "alert");
      err.textContent = errText;
      row.append(err);
    }
    box.append(row);
  }
}

function renderNotices(focusReasonPane?: number) {
  const box = $("notices");
  const activeEl = document.activeElement as HTMLElement | null;
  let restorePane: number | null = focusReasonPane ?? null;
  let selStart: number | null = null;
  let selEnd: number | null = null;
  if (restorePane === null && activeEl && box.contains(activeEl) && activeEl.classList.contains("notice-reason-input")) {
    const p = Number((activeEl as HTMLInputElement).dataset.pane);
    if (Number.isFinite(p)) {
      restorePane = p;
      selStart = (activeEl as HTMLInputElement).selectionStart;
      selEnd = (activeEl as HTMLInputElement).selectionEnd;
    }
  }
  box.replaceChildren();
  for (const n of notices) {
    box.append(
      renderNoticeElement(n, {
        capPermissionActions,
        onFocusPane: focusNoticePane,
        onAnswer: answerNoticePermission,
        onToggleReason: (notice, open) => {
          notice.reasonOpen = open;
          if (!open) notice.error = null;
          renderNotices(open ? notice.pane : undefined);
        },
        onValidationError: (notice, error) => {
          notice.error = error;
          renderNotices(notice.reasonOpen ? notice.pane : undefined);
        },
      }),
    );
  }
  if ("Notification" in window && Notification.permission === "default" && notices.length) {
    const b = document.createElement("button");
    b.type = "button";
    b.textContent = "Notify me when this tab is hidden";
    b.onclick = () => void Notification.requestPermission().then(() => renderNotices());
    box.append(b);
  }
  if (restorePane !== null) {
    const inputEl = box.querySelector<HTMLInputElement>(`.notice-reason-input[data-pane="${restorePane}"]`);
    if (inputEl) {
      inputEl.focus();
      if (selStart !== null && selEnd !== null) {
        inputEl.setSelectionRange(selStart, selEnd);
      } else {
        const len = inputEl.value.length;
        inputEl.setSelectionRange(len, len);
      }
    }
  }
}

async function main() {
  panesEl = $("panes");
  const clipToast = $("clipboard-toast");
  const clipCopyBtn = $("clipboard-copy-btn") as HTMLButtonElement;
  const clipDismissBtn = $("clipboard-dismiss-btn") as HTMLButtonElement;
  osc52 = new Osc52Fallback(
    {
      show: (onCopy, onDismiss) => {
        clipCopyBtn.onclick = onCopy;
        clipDismissBtn.onclick = onDismiss;
        clipToast.hidden = false;
      },
      hide: () => {
        clipCopyBtn.onclick = null;
        clipDismissBtn.onclick = null;
        clipToast.hidden = true;
      },
    },
    undefined,
    () => input?.focus(),
  );

  conn = new Conn(incoming, (state, detail) => {
    if (state === "connected") sessions++;
    const s = $("status");
    s.textContent = state === "connected" ? "connected" : state === "connecting" ? "connecting" : `offline${detail ? ` (${detail})` : ""}`;
    s.className = `status ${state === "connected" ? "ok" : state === "closed" ? "error" : ""}`;
    if (state === "closed") {
      // A new session subscribes again, and focuses again.
      unsubscribeGrace.cancelAll();
      copyStates.clear();
      closeFindBar(false);
      osc52.clear();
      for (const [pane, v] of views) {
        v.el.remove();
        views.delete(pane);
      }
      for (const [pane, entry] of chatControllers) {
        entry.ctrl.dispose(false);
        entry.host.remove();
        chatControllers.delete(pane);
      }
      mediaBlobCache.revokeAll();
      connEpoch++;
      attemptedPromptHydrations.clear();
      inflightPromptHydrations.clear();
      interruptBusyPanes.clear();
      interruptErrors.clear();
      daemonCapabilities = [];
      capPendingPrompt = false;
      capPermissionActions = false;
      capAgentInterrupt = false;
      notices = notices.filter((n) => n.permission === null);
      renderNotices();
      renderWorkingAgents();
      focusedPane = null;
      syncCopyModeUi(null);
      todoStore.clear();
      syncTodoToggle();
      renderProgramStatus();
      renderTodoDrawer();
    }
  });
  input = new Input(conn, {
    target: () => {
      if (focusedPane === null || chatPanes.has(focusedPane)) return null;
      const v = views.get(focusedPane);
      return v ? { pane: focusedPane, view: v.view } : null;
    },
    onActivity: () => {},
    preedit: (text) => showPreedit(text),
    isCopyMode: (pane) => copyStates.has(pane),
    onToggleCopyMode: (pane) => toggleCopyMode(pane),
    onCopyModeResult: (pane, res) => handleCopyModeResult(pane, res),
    onOpenFind: (pane) => openFindBar(pane),
  });
  await Conn.load();
  applyChatFontVars(prefs.size);
  metrics = await measure(prefs.family, prefs.size);
  const clock = new Worker(__CLOCK_URL__, { type: "module" });
  clock.onmessage = () => conn.tick();
  clock.postMessage(5000);

  // Font popover wiring
  const fontPresets = $("font-family-presets");
  for (const preset of FONT_PRESETS) {
    const opt = document.createElement("option");
    opt.value = preset;
    fontPresets.append(opt);
  }
  const fontToggle = $("font-toggle");
  const fontPopover = $("font-popover");
  const fontFamilyInput = $("font-family-input") as HTMLInputElement;
  const fontSizeInput = $("font-size-input") as HTMLInputElement;
  fontFamilyInput.value = prefs.family;
  fontSizeInput.value = String(prefs.size);
  const syncFontPopoverOpen = (open: boolean) => {
    fontToggle.setAttribute("aria-expanded", String(open));
    fontPopover.classList.toggle("open", open);
  };
  const closeFontPopover = () => {
    const pop = fontPopover as HTMLElement & { hidePopover?: () => void };
    if (typeof pop.hidePopover === "function") {
      try {
        pop.hidePopover();
      } catch {
        syncFontPopoverOpen(false);
      }
    } else {
      syncFontPopoverOpen(false);
    }
    input.focus();
  };
  fontPopover.addEventListener("toggle", (e) => {
    const open = (e as ToggleEvent).newState === "open";
    syncFontPopoverOpen(open);
    if (!open) input.focus();
  });
  fontToggle.onclick = () => {
    const pop = fontPopover as HTMLElement & { togglePopover?: () => void };
    if (typeof pop.togglePopover === "function") {
      pop.togglePopover();
    } else {
      syncFontPopoverOpen(!fontPopover.classList.contains("open"));
    }
  };
  fontFamilyInput.onchange = () => {
    void applyFontPrefs({ family: fontFamilyInput.value, size: prefs.size });
  };
  fontFamilyInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      void applyFontPrefs({ family: fontFamilyInput.value, size: prefs.size });
    } else if (e.key === "Escape") {
      e.preventDefault();
      closeFontPopover();
    }
  });
  fontSizeInput.onchange = () => {
    void applyFontPrefs({ family: prefs.family, size: clampFontSize(fontSizeInput.value) });
  };
  $("font-size-dec").onclick = () => {
    void applyFontPrefs({ family: prefs.family, size: clampFontSize(prefs.size - 1) });
  };
  $("font-size-inc").onclick = () => {
    void applyFontPrefs({ family: prefs.family, size: clampFontSize(prefs.size + 1) });
  };
  $("font-reset").onclick = () => {
    void applyFontPrefs(resetFontPrefs());
  };
  $("font-close").onclick = () => closeFontPopover();

  // Find bar wiring
  const findInput = $("find-input") as HTMLInputElement;
  $("find-toggle").onclick = () => {
    if (findOpen) closeFindBar(true);
    else if (focusedPane !== null) openFindBar(focusedPane);
  };
  $("copy-mode-toggle").onclick = () => {
    if (focusedPane !== null) toggleCopyMode(focusedPane);
  };
  findInput.oninput = () => {
    const targetPane = findPane ?? focusedPane;
    if (targetPane !== null) void runSearch(targetPane, findInput.value, "Backward");
  };
  findInput.addEventListener("keydown", (e) => {
    const k = e.key.toLowerCase();
    const targetPane = findPane ?? focusedPane;
    if (e.key === "Escape") {
      e.preventDefault();
      closeFindBar(true);
    } else if (e.key === "Enter" && targetPane !== null) {
      e.preventDefault();
      void runSearch(targetPane, findInput.value, e.shiftKey ? "Forward" : "Backward");
    } else if (((isMac && e.metaKey && !e.shiftKey) || (!isMac && e.ctrlKey && e.shiftKey)) && k === "f") {
      e.preventDefault();
      findInput.select();
    }
  });
  $("find-prev").onclick = () => {
    const targetPane = findPane ?? focusedPane;
    if (targetPane !== null) void runSearch(targetPane, findInput.value, "Backward");
  };
  $("find-next").onclick = () => {
    const targetPane = findPane ?? focusedPane;
    if (targetPane !== null) void runSearch(targetPane, findInput.value, "Forward");
  };
  $("find-close").onclick = () => closeFindBar(true);

  // Reactive light/dark appearance sync
  const darkMql = window.matchMedia?.("(prefers-color-scheme: dark)");
  if (darkMql) {
    document.documentElement.dataset.theme = darkMql.matches ? "dark" : "light";
    darkMql.addEventListener?.("change", (ev) => {
      document.documentElement.dataset.theme = ev.matches ? "dark" : "light";
      conn.with((c) => c.set_appearance(ev.matches));
    });
  }

  $("todo-toggle").onclick = () => setTodoDrawerOpen(!todoDrawerOpen);
  $("disconnect").onclick = () => {
    if (conn.open) {
      conn.disconnect();
      $("disconnect").textContent = "Connect";
    } else {
      conn.connect();
      $("disconnect").textContent = "Disconnect";
    }
  };
  // In fullscreen, Keyboard Lock (Chromium) gives the terminal Ctrl+W, Ctrl+T and the like.
  $("fullscreen").onclick = () => {
    if (document.fullscreenElement) void document.exitFullscreen();
    else void document.documentElement.requestFullscreen().catch(() => {});
  };
  document.addEventListener("fullscreenchange", () => {
    const keyboard = (navigator as any).keyboard;
    if (document.fullscreenElement) void keyboard?.lock?.().catch(() => {});
    else keyboard?.unlock?.();
    input.focus();
  });
  addEventListener("resize", () => {
    if (compatible) showTab();
  });
  addEventListener("focus", syncFocus);
  addEventListener("blur", syncFocus);
  document.addEventListener("visibilitychange", () => {
    syncFocus();
    if (document.visibilityState === "visible" && !conn.open) conn.connect();
  });
  // Ctrl+W (delete a word in a shell) would close the tab.
  addEventListener("beforeunload", (e) => {
    if (conn.open) e.preventDefault();
  });
  panesEl.addEventListener("pointerdown", (e) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest("#find-bar, .chat-pane, .pane-chat-pill")) return;
    input.focus();
  });
  conn.connect();
}

if (typeof document !== "undefined" && typeof window !== "undefined") {
  // For the end-to-end tests: what the page shows, without reading pixels.
  (window as any).__thurmTest = {
    text: (pane?: number) => views.get(pane ?? focusedPane ?? -1)?.view.text.join("\n") ?? "",
    focusedPane: () => focusedPane,
    panes: () => [...views.entries()].filter(([, v]) => !v.hidden).map(([id]) => id),
    chatPanes: () => [...chatPanes],
    activeChatPanes: () => [...chatControllers.keys()],
    toggleChat: (pane?: number) => {
      const target = pane ?? focusedPane;
      if (target !== null) togglePaneChat(target);
    },
    chatItems: (pane?: number) => chatControllers.get(pane ?? focusedPane ?? -1)?.ctrl.stream.items ?? [],
    notices: () => notices.map((n) => ({ ...n })),
    programs: (pane?: number) => infos.get(pane ?? focusedPane ?? -1)?.programs ?? [],
    connected: () => conn.open,
    sessions: () => sessions,
    selection: () => (focusedPane === null ? "" : (conn.client?.selection_text(focusedPane) ?? "")),
    copyMode: (pane?: number) => copyStates.get(pane ?? focusedPane ?? -1) ?? null,
    cell: () => ({ w: metrics.cw / metrics.dpr, h: metrics.ch / metrics.dpr }),
  };

  void main();
}
