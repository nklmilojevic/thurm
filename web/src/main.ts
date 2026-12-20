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
import { Conn, type Hello, type Incoming, browserDeps } from "./conn";
import { formatCopyModePill, type CopyModeKeyResult, type CopyModeSnapshot } from "./copy-mode";
import {
  DIFF_PROMPT_TIMEOUT_MS,
  DiffSubmitGuard,
  PromptQueueManager,
  buildGitCommitsRequest,
  buildGitDiffRequest,
  buildLineRangeTarget,
  computeDiffCardKeys,
  computeDiffSelectionDelta,
  diffRefreshKey,
  extractHunkTarget,
  fileStatusBadge,
  fileStatusLabel,
  formatDiffReviewPrompt,
  formatDiffReviewSingleLine,
  formatRelativeTimestamp,
  formatTargetLabel,
  isAgentBusyStatus,
  isSelectableDiffLine,
  parseDiffPatch,
  reconcileDiffExpandedFiles,
  reconcileDiffReviewOnRefresh,
  registerDiffCopyButton,
  scopeKey,
  setAllDiffFilesExpanded,
  setDiffFileExpanded,
  syncDiffCopyButtonLabels,
  type DiffExpansionOverrides,
  type DiffHighlightRange,
  type DiffLine,
  type DiffLineSelection,
  type DiffReviewTarget,
  type GitCommitInfo,
  type GitDiff,
  type GitDiffFile,
  type GitDiffScope,
} from "./diff";
import { DEFAULT_UNSUBSCRIBE_GRACE_MS, UnsubscribeGrace } from "./grace";
import { Input, isMac } from "./input";
import {
  type InspectorTab,
  TabInspectorStore,
  resolveEffectiveTabPane,
  resolveRestoredInspectorState,
  resolveSupportedInspectorTab,
} from "./inspector";
import {
  type IrohBannerState,
  type IrohHashParseResult,
  createIrohConnDeps,
  createModuleIrohLoader,
  irohBootstrapChanged,
  loadOrCreateBrowserSeed,
  parseIrohHash,
  renderIrohBanner,
} from "./iroh-transport";
import {
  type PanePlacement,
  type PlacedPluginBlock,
  type RawLayout,
  type Rect,
  type SplitDir,
  type Tab,
  addTab,
  canonicalBlockHost,
  describePanePlacement,
  dividerRatioFromPointer,
  dividersOf,
  leaves,
  place,
  reinsertPane,
  removePane,
  resizeDivider,
  splitPane,
  synthesizeLayout,
  tabsOf,
  zoomPane,
} from "./layout";
import {
  type Notice,
  type PendingPromptPayload,
  type WebPermissionAction,
  PendingPromptHydrationTracker,
  addNotice,
  applyPaneInfoToNotices,
  buildInterruptRequest,
  buildPermissionAnswerRequest,
  ensurePanePermissionNotice,
  hasVerbatimRequest,
  hydratePendingPrompt,
  isPaneAlive,
  isStalePermissionError,
  isolateControlEvents,
  noticesRenderSignature,
  renderNoticeElement,
  syncAllPanePermissionNotices,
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
import {
  type FlowOverlayState,
  type WebFlowCard,
  applyFlowFrameUpdate,
  hideFlowOverlay,
  hideFlowOverlayForTab,
  syncFlowOverlayState,
} from "./flow-overlay";
import { type DrawMeta, type Metrics, PaneView, TERM_MODE_ALT_SCREEN, cssColor, measure } from "./render";
import {
  type PeerPresence,
  type ShareBootstrap,
  type ShareSessionState,
  buildWebSocketUrl,
  checkNewBundle,
  defaultOwnerShareState,
  isShareReadOnly,
  parseShareUrl,
  renderPresenceOverlay,
  renderShareBanner,
  resolveOwnerShareState,
  shouldVisibilityReconnect,
} from "./share";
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
import {
  WidgetClientStore,
  buildPanelActionRequest,
  decodeBlockInfo,
  decodeWidgetsSnapshot,
  panelSelectionKey,
  reconcilePluginInspectorTabs,
  renderBadgePill,
  renderPluginBlock,
  renderPluginPanel,
  type BlockInfo,
  type PanelActionInvoke,
  type PanelInfo,
} from "./widgets";

declare const __CLOCK_URL__: string;
declare const __IROH_MODULE_URL__: string;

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
  size?: { cols: number; rows: number; cell_width?: number; cell_height?: number } | null;
  programs?: ProgramRecord[];
  cwd?: string | null;
  git?: {
    root: string;
    branch: string;
    added: number;
    removed: number;
    dirty?: boolean;
    ahead?: number;
    behind?: number;
  } | null;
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

const views = new Map<
  number,
  {
    view: PaneView;
    el: HTMLElement;
    cols: number;
    rows: number;
    hidden: boolean;
    lastBg?: number;
  } & FlowOverlayState
>();

function flowSyncHosts() {
  return {
    outsideBar: document.getElementById("flow-card-bar"),
    drawer: document.getElementById("flow-card-drawer"),
  };
}

function syncWebFlowOverlay(
  v: FlowOverlayState,
  rows: number,
  liveSeqs: number[],
  cards: WebFlowCard[],
  isAltScreen: boolean,
  cursorY = v.flowCursorY ?? 0,
  cursorH = v.flowCursorH ?? Math.max(1, metrics.ch / metrics.dpr),
) {
  const fontSpec = `${Math.max(11, metrics.size - 1)}px ${metrics.family}`;
  syncFlowOverlayState(v, rows, liveSeqs, cards, isAltScreen, cursorY, cursorH, fontSpec, flowSyncHosts());
}
const chatPanes = new Set<number>();
const chatControllers = new Map<number, { host: HTMLElement; ctrl: ChatPaneController }>();
const mediaBlobCache = new MediaBlobCache();
const infos = new Map<number, PaneInfo>();
let daemonCapabilities: string[] = [];
let capPendingPrompt = false;
let capPermissionActions = false;
let capAgentInterrupt = false;
let capShare = false;
let capPresence = false;
let capLayoutSync = false;
let capUndoClose = false;
let capIdempotency = false;
let shareBootstrap: ShareBootstrap = { isShare: false, shareId: null, secret: null };
let shareState: ShareSessionState = defaultOwnerShareState();
let shareControlBusy = false;
let shareControlError: string | null = null;
let shareReasonDraft = "";
let shareCountdownTimer: ReturnType<typeof setInterval> | undefined;
let rawLayout: RawLayout | null = null;
let layoutRev = 0;
let idempCounter = 0;
const MAX_UNDO_STACK = 20;
let undoStack: Array<{ paneId: number; placement: PanePlacement | null }> = [];
const localZoomByTab = new Map<number, number>();
const panePresence = new Map<number, PeerPresence[]>();
const paneDaemonSizes = new Map<number, { cols: number; rows: number }>();
let lastPresenceSent: { pane: number; col: number | null; row: number | null; at: number } | null = null;
let dividerDragging = false;
let connEpoch = 0;
let notices: Notice[] = [];
const promptHydrations = new PendingPromptHydrationTracker();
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
  hideFlowOverlay(v, flowSyncHosts());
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
let gitDiffSupported = false;
let gitDiffScopesSupported = false;
let permissionsSupported = false;
let todoDrawerOpen = false;
let inspectorTab: InspectorTab = "tasks";
let activePluginPanelKey: string | null = null;
let todoPinnedList: TodoListKey | null = null;
const tabInspector = new TabInspectorStore();
let todoFilter = "";
const todoStore = new TodoClientStore();
const widgetStore = new WidgetClientStore();
let widgetFetchGen = 0;
let pluginBlocksFetchGen = 0;
let pluginBlockNoticeGen = 0;
const pluginBlocksById = new Map<string, BlockInfo>();
const pluginBlockClosedSeq = new Map<string, number>();
const pluginBlockLastNoticeGen = new Map<string, number>();
const pluginBlockSlots = new Map<string, { el: HTMLDivElement; renderedKey: string }>();
let widgetRefreshInFlight = false;
let widgetRefreshPending = false;
const widgetBusyButtons = new Set<string>();
const widgetPanelErrors = new Map<string, string>();
const pluginTabButtons = new Map<string, HTMLButtonElement>();

let diffScope: GitDiffScope = "working";
let diffData: GitDiff | null = null;
let diffLoading = false;
let diffError: string | null = null;
let diffGeneration = 0;
let diffLastKey = "";
let diffKnownFilesKey = "";
let diffRefreshTimer: ReturnType<typeof setTimeout> | undefined;
const diffExpandedFiles = new Set<string>();
const diffManualOverrides: DiffExpansionOverrides = { expanded: new Set(), collapsed: new Set() };
let diffCommitsOpen = false;
let diffCommitsLoading = false;
let diffCommitsError: string | null = null;
let diffCommits: GitCommitInfo[] = [];
let diffCommitsGeneration = 0;
let diffCommitsPane: number | null = null;
let diffSelection: DiffLineSelection | null = null;
let diffReviewTarget: DiffReviewTarget | null = null;
let diffReviewCardKey: string | null = null;
let diffReviewDraft = "";
let diffReviewNotice: string | null = null;
let diffCopiedPath: string | null = null;
let diffCopiedTimer: ReturnType<typeof setTimeout> | undefined;
const diffCopyButtons = new Map<string, HTMLButtonElement[]>();
const diffFileCards = new Map<string, { card: HTMLElement; lineRows: Map<number, HTMLElement> }>();
type DiffComposerElements = {
  el: HTMLElement;
  targetChip: HTMLElement;
  ta: HTMLTextAreaElement;
  hint: HTMLElement;
  sendBtn: HTMLButtonElement;
};
let diffActiveComposer: (DiffComposerElements & { cardKey: string }) | null = null;
let diffHighlightedRange: DiffHighlightRange | null = null;
const diffParsedCache = new Map<string, { patch: string; lines: DiffLine[] }>();
let lastTabsSignature: string | null = null;
let lastWorkingAgentsSignature: string | null = null;
let lastProgramStatusSignature: string | null = null;
const diffQueue = new PromptQueueManager(() => {
  if (todoDrawerOpen && inspectorTab === "diff") renderDiffPanel();
});
const diffSubmitGuard = new DiffSubmitGuard();

function isSessionReadOnly(): boolean {
  return isShareReadOnly(shareState);
}

function stopShareCountdown() {
  clearInterval(shareCountdownTimer);
  shareCountdownTimer = undefined;
}

function syncShareBanner() {
  const el = document.getElementById("share-banner");
  if (!el) return;
  renderShareBanner(el, shareState, {
    nowMs: Date.now(),
    requesting: shareControlBusy,
    error: shareControlError,
    reasonDraft: shareReasonDraft,
    onReasonChange: (val) => {
      shareReasonDraft = val;
    },
    onRequestControl: (reason) => void requestShareControl(reason),
  });
  if (shareState.is_share && shareState.expires_at_ms != null) {
    if (!shareCountdownTimer) {
      shareCountdownTimer = setInterval(() => {
        if (!shareState.is_share) {
          stopShareCountdown();
          return;
        }
        renderShareBanner(el, shareState, {
          nowMs: Date.now(),
          requesting: shareControlBusy,
          error: shareControlError,
          reasonDraft: shareReasonDraft,
          onReasonChange: (val) => {
            shareReasonDraft = val;
          },
          onRequestControl: (reason) => void requestShareControl(reason),
        });
      }, 1000);
    }
  } else {
    stopShareCountdown();
  }
}

function applyShareSessionState(next: ShareSessionState) {
  shareState = next;
  conn?.with((c) => c.set_read_only(isSessionReadOnly()));
  for (const entry of chatControllers.values()) {
    entry.ctrl.syncReadOnly();
  }
  syncShareBanner();
  syncCockpitBar();
  for (const pane of panePresence.keys()) syncPanePresence(pane);
  renderNotices();
  renderWorkingAgents();
  if (todoDrawerOpen) {
    if (inspectorTab === "diff") renderDiffPanel();
    else if (inspectorTab === "permissions") renderPermissionsPanel();
  }
}

async function requestShareControl(reason?: string) {
  if (!shareState.is_share || shareState.interactive || shareControlBusy) return;
  shareControlBusy = true;
  shareControlError = null;
  syncShareBanner();
  const epoch = connEpoch;
  try {
    const res = (await conn.request({ RequestShareControl: { reason: reason ?? null } })) as {
      ShareSession?: ShareSessionState;
    };
    if (connEpoch !== epoch) return;
    if (res?.ShareSession) {
      applyShareSessionState(res.ShareSession);
    }
  } catch (err) {
    if (connEpoch !== epoch) return;
    shareControlError = err instanceof Error ? err.message : String(err);
  } finally {
    if (connEpoch === epoch) {
      shareControlBusy = false;
      syncShareBanner();
    }
  }
}

function effectiveZoomedPane(tab: Tab | undefined, tabIndex: number): number | null {
  if (!tab) return null;
  const tabLeaves = leaves(tab.root);
  const localZ = localZoomByTab.get(tabIndex);
  if (localZ !== undefined && tabLeaves.includes(localZ)) return localZ;
  if (typeof tab.zoomed === "number" && tabLeaves.includes(tab.zoomed)) return tab.zoomed;
  return null;
}

function syncCockpitBar() {
  const bar = document.getElementById("cockpit-bar");
  if (!bar) return;
  const canEdit = compatible && !shareState.is_share && shareState.can_edit_layout;
  const tab = tabs[selected];
  const leafCount = tab ? leaves(tab.root).length : 0;
  const canLocalZoom = compatible && leafCount > 1;
  const canHasFocused = canEdit && focusedPane !== null;

  const setHidden = (id: string, hidden: boolean) => {
    const el = document.getElementById(id) as HTMLButtonElement | null;
    if (el) el.hidden = hidden;
  };
  setHidden("btn-new-tab", !canEdit);
  setHidden("btn-split-left", !canEdit);
  setHidden("btn-split-right", !canEdit);
  setHidden("btn-split-up", !canEdit);
  setHidden("btn-split-down", !canEdit);
  setHidden("btn-zoom", !canEdit);
  setHidden("btn-local-zoom", !canLocalZoom && !canEdit);
  setHidden("btn-close-pane", !canEdit);
  setHidden("btn-undo-close", !canEdit);

  const splitButtons = ["btn-split-left", "btn-split-right", "btn-split-up", "btn-split-down", "btn-close-pane"];
  for (const id of splitButtons) {
    const btn = document.getElementById(id) as HTMLButtonElement | null;
    if (btn) btn.disabled = !canHasFocused;
  }
  const zoomBtn = document.getElementById("btn-zoom") as HTMLButtonElement | null;
  if (zoomBtn) {
    const persistedZoomed = Boolean(tab && typeof tab.zoomed === "number");
    zoomBtn.disabled = !canHasFocused || leafCount <= 1;
    zoomBtn.setAttribute("aria-pressed", String(persistedZoomed));
  }
  const localZoomBtn = document.getElementById("btn-local-zoom") as HTMLButtonElement | null;
  if (localZoomBtn) {
    const localZoomed = localZoomByTab.has(selected);
    localZoomBtn.disabled = !canLocalZoom;
    localZoomBtn.setAttribute("aria-pressed", String(localZoomed));
  }
  const undoBtn = document.getElementById("btn-undo-close") as HTMLButtonElement | null;
  if (undoBtn) {
    undoBtn.disabled = !canEdit || !capUndoClose || undoStack.length === 0;
  }

  bar.hidden = !canEdit && !canLocalZoom;
}

async function commitLayout(mutator: (base: RawLayout) => RawLayout): Promise<boolean> {
  if (shareState.is_share || !shareState.can_edit_layout || !compatible) return false;
  let base = rawLayout ?? synthesizeLayout([...infos.keys()], focusedPane);
  for (let attempt = 0; attempt < 4; attempt++) {
    const next = mutator(base);
    const json = JSON.stringify(next);
    if (capLayoutSync) {
      const res = (await conn.request({
        SetLayoutIfMatch: { json, expected_rev: layoutRev },
      })) as { LayoutUpdate?: { applied: boolean; rev: number; json?: string | null } };
      const upd = res?.LayoutUpdate;
      if (!upd) return false;
      layoutRev = upd.rev;
      if (upd.applied) {
        rawLayout = next;
        applyLoadedLayout(rawLayout);
        return true;
      }
      base = upd.json ? (JSON.parse(upd.json) as RawLayout) : synthesizeLayout([...infos.keys()], focusedPane);
      rawLayout = base;
    } else {
      await conn.request({ SetLayout: { json } });
      rawLayout = next;
      applyLoadedLayout(rawLayout);
      return true;
    }
  }
  return false;
}

function createPanePayload(inheritFrom?: number | null) {
  return {
    command: null,
    cwd: null,
    env: [],
    size: {
      cols: 80,
      rows: 24,
      cell_width: Math.max(1, Math.round(metrics.cw / metrics.dpr)),
      cell_height: Math.max(1, Math.round(metrics.ch / metrics.dpr)),
    },
    agent_preset: null,
    inherit_cwd_from: inheritFrom ?? null,
    hold: false,
    fork_from: null,
  };
}

async function createPaneRequest(inheritFrom?: number | null): Promise<number> {
  const pane = createPanePayload(inheritFrom);
  const req = capIdempotency
    ? { CreatePaneIdempotent: { pane, idempotency_key: `web-${connEpoch}-${++idempCounter}` } }
    : { CreatePane: pane };
  const res = (await conn.request(req)) as { PaneCreated?: { pane: number } };
  if (typeof res?.PaneCreated?.pane !== "number") {
    throw new Error("failed to create pane");
  }
  return res.PaneCreated.pane;
}

async function cleanupOrphanPane(paneId: number) {
  try {
    await conn.request({ ClosePane: { pane: paneId } });
  } catch {
    try {
      if (capUndoClose) {
        await conn.request({ ClosePaneUndoable: { pane: paneId, undoable_for_secs: 0 } });
      }
    } catch {
      // Best-effort orphan cleanup.
    }
  }
  try {
    await loadLayout();
  } catch {
    // Best-effort layout re-sync.
  }
}

async function cockpitNewTab() {
  if (shareState.is_share || !shareState.can_edit_layout) return;
  try {
    const afterPane = focusedPane ?? undefined;
    const newPane = await createPaneRequest(null);
    let committed = false;
    try {
      committed = await commitLayout((base) => addTab(base, newPane, { afterPane }));
    } catch (err) {
      await cleanupOrphanPane(newPane);
      throw err;
    }
    if (!committed) {
      await cleanupOrphanPane(newPane);
      banner("Failed to add tab to layout; closed orphan pane.");
      return;
    }
    const idx = tabs.findIndex((t) => leaves(t.root).includes(newPane));
    if (idx >= 0) {
      selected = idx;
      renderTabs();
      showTab();
      focusPane(newPane);
    }
  } catch (err) {
    banner(err instanceof Error ? err.message : String(err));
  }
}

async function cockpitSplit(dir: SplitDir) {
  if (shareState.is_share || !shareState.can_edit_layout || focusedPane === null) return;
  const target = focusedPane;
  try {
    const newPane = await createPaneRequest(target);
    let committed = false;
    try {
      committed = await commitLayout((base) => splitPane(base, target, newPane, dir, 0.5));
    } catch (err) {
      await cleanupOrphanPane(newPane);
      throw err;
    }
    if (!committed) {
      await cleanupOrphanPane(newPane);
      banner("Failed to apply split to layout; closed orphan pane.");
      return;
    }
    const idx = tabs.findIndex((t) => leaves(t.root).includes(newPane));
    if (idx >= 0) {
      selected = idx;
      renderTabs();
      showTab();
      focusPane(newPane);
    }
  } catch (err) {
    banner(err instanceof Error ? err.message : String(err));
  }
}

async function cockpitTogglePersistedZoom() {
  if (shareState.is_share || !shareState.can_edit_layout || focusedPane === null) return;
  const target = focusedPane;
  localZoomByTab.delete(selected);
  try {
    await commitLayout((base) => zoomPane(base, target));
  } catch (err) {
    banner(err instanceof Error ? err.message : String(err));
  }
}

function cockpitToggleLocalZoom() {
  const tab = tabs[selected];
  if (!tab || focusedPane === null || leaves(tab.root).length <= 1) return;
  if (localZoomByTab.get(selected) === focusedPane) {
    localZoomByTab.delete(selected);
  } else {
    localZoomByTab.set(selected, focusedPane);
  }
  showTab();
  syncCockpitBar();
}

async function cockpitClosePane(targetPane: number | null = focusedPane) {
  if (shareState.is_share || !shareState.can_edit_layout || targetPane === null) return;
  const placement = describePanePlacement(rawLayout ?? synthesizeLayout([...infos.keys()], focusedPane), targetPane);
  try {
    if (capUndoClose) {
      await conn.request({ ClosePaneUndoable: { pane: targetPane, undoable_for_secs: 300 } });
      undoStack.push({ paneId: targetPane, placement });
      if (undoStack.length > MAX_UNDO_STACK) undoStack.shift();
    } else {
      await conn.request({ ClosePane: { pane: targetPane } });
    }
    await commitLayout((base) => removePane(base, targetPane));
    syncCockpitBar();
  } catch (err) {
    banner(err instanceof Error ? err.message : String(err));
  }
}

async function cockpitUndoClose() {
  if (shareState.is_share || !shareState.can_edit_layout || !capUndoClose) return;
  try {
    const res = (await conn.request("UndoClose")) as { UndoRestored?: { panes: PaneInfo[] } };
    const restored = res?.UndoRestored?.panes ?? [];
    if (restored.length === 0) return;
    for (const p of restored) {
      infos.set(p.id, p);
      if (p.size) paneDaemonSizes.set(p.id, { cols: p.size.cols, rows: p.size.rows });
    }
    // Refresh latest layout version from daemon before re-insertion.
    if (capLayoutSync) {
      try {
        const latest = (await conn.request("GetLayoutVersioned")) as {
          LayoutVersioned?: { json?: string | null; rev: number };
        };
        if (latest?.LayoutVersioned) {
          layoutRev = latest.LayoutVersioned.rev;
          rawLayout = latest.LayoutVersioned.json ? (JSON.parse(latest.LayoutVersioned.json) as RawLayout) : null;
        }
      } catch {
        // Commit helper will retry on conflict anyway.
      }
    }
    const primary = restored[0].id;
    let placement: PanePlacement | null = null;
    let matchIdx = -1;
    for (let i = undoStack.length - 1; i >= 0; i--) {
      if (undoStack[i].paneId === primary) {
        matchIdx = i;
        break;
      }
    }
    if (matchIdx >= 0) {
      placement = undoStack[matchIdx].placement;
      undoStack.splice(matchIdx, 1);
    } else if (undoStack.length > 0) {
      placement = undoStack.pop()!.placement;
    }
    await commitLayout((base) => {
      let next = reinsertPane(base, primary, placement);
      for (let i = 1; i < restored.length; i++) {
        next = addTab(next, restored[i].id);
      }
      return next;
    });
    const idx = tabs.findIndex((t) => leaves(t.root).includes(primary));
    if (idx >= 0) {
      selected = idx;
      renderTabs();
      showTab();
      focusPane(primary);
    }
    syncCockpitBar();
  } catch (err) {
    banner(err instanceof Error ? err.message : String(err));
  }
}

function sendPresence(pane: number, col: number | null, row: number | null) {
  if (!capPresence || !compatible || !conn.open) return;
  let clampedCol = col;
  let clampedRow = row;
  if (clampedCol !== null && clampedRow !== null) {
    const dSize = paneDaemonSizes.get(pane);
    const v = views.get(pane);
    const maxCols = dSize?.cols ?? v?.cols ?? 0;
    const maxRows = dSize?.rows ?? v?.rows ?? 0;
    if (maxCols <= 0 || maxRows <= 0) return;
    clampedCol = Math.min(Math.max(0, clampedCol), maxCols - 1);
    clampedRow = Math.min(Math.max(0, clampedRow), maxRows - 1);
  }
  const now = Date.now();
  if (
    lastPresenceSent &&
    lastPresenceSent.pane === pane &&
    lastPresenceSent.col === clampedCol &&
    lastPresenceSent.row === clampedRow
  ) {
    return;
  }
  if (clampedCol !== null && lastPresenceSent && lastPresenceSent.pane === pane && now - lastPresenceSent.at < 80) {
    return;
  }
  lastPresenceSent = { pane, col: clampedCol, row: clampedRow, at: now };
  void conn.request({ UpdatePresence: { pane, col: clampedCol, row: clampedRow } }).catch(() => {});
}

function syncPanePresence(pane: number) {
  const peers = panePresence.get(pane) ?? [];
  const v = views.get(pane);
  if (v && !v.hidden) {
    let overlay = v.el.querySelector<HTMLElement>(":scope > .presence-overlay");
    if (!overlay) {
      overlay = document.createElement("div");
      overlay.className = "presence-overlay";
      v.el.append(overlay);
    }
    const dSize = paneDaemonSizes.get(pane);
    renderPresenceOverlay(overlay, peers, {
      selfPeerId: shareState.peer_id || null,
      cellW: metrics.cw / metrics.dpr,
      cellH: metrics.ch / metrics.dpr,
      maxCols: dSize?.cols ?? v.cols,
      maxRows: dSize?.rows ?? v.rows,
    });
  }
  const chatEntry = chatControllers.get(pane);
  if (chatEntry) {
    let overlay = chatEntry.host.querySelector<HTMLElement>(":scope > .presence-overlay");
    if (!overlay) {
      overlay = document.createElement("div");
      overlay.className = "presence-overlay";
      chatEntry.host.append(overlay);
    }
    renderPresenceOverlay(overlay, peers, {
      selfPeerId: shareState.peer_id || null,
      cellW: 0,
      cellH: 0,
    });
  }
}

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

let loadingPanesEpoch: number | null = null;
let panesReceivedDuringLoad = new Map<number, PaneInfo>();

async function hello(h: Hello) {
  const epoch = connEpoch;
  compatible = !!h.compatible && !h.error;
  if (!compatible) {
    if (shareBootstrap.isShare) {
      shareTerminalError = true;
      conn.stopReconnect();
      conn.disconnect();
    }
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
  if (connectedOnce && !shareBootstrap.isShare && (await newBundle())) {
    if (connEpoch !== epoch) return;
    location.reload();
    return;
  }
  if (connEpoch !== epoch) return;
  connectedOnce = true;
  const caps = Array.isArray(h.capabilities) ? h.capabilities : [];
  daemonCapabilities = [...caps];
  capPendingPrompt = caps.includes("pending-prompt");
  capPermissionActions = caps.includes("permission-actions");
  capAgentInterrupt = caps.includes("agent-interrupt");
  capShare = caps.includes("share");
  capPresence = caps.includes("presence");
  capLayoutSync = caps.includes("layout-sync");
  capUndoClose = caps.includes("undo_close");
  capIdempotency = caps.includes("idempotency");
  permissionsSupported = true;

  if (shareBootstrap.isShare) {
    if (!capShare) {
      compatible = false;
      shareTerminalError = true;
      banner("Share authentication failed: host daemon does not support sharing.");
      conn.stopReconnect();
      conn.disconnect();
      return;
    }
    try {
      const authRes = (await conn.request({
        AuthenticateShare: {
          share_id: shareBootstrap.shareId,
          secret: shareBootstrap.secret ?? "",
        },
      })) as { ShareSession?: ShareSessionState };
      if (connEpoch !== epoch) return;
      if (!authRes?.ShareSession?.is_share) {
        throw new Error("invalid or expired share token");
      }
      applyShareSessionState(authRes.ShareSession);
    } catch (err) {
      if (connEpoch !== epoch) return;
      compatible = false;
      shareTerminalError = true;
      const msg = err instanceof Error ? err.message : String(err);
      banner(`Share authentication failed: ${msg}`);
      conn.stopReconnect();
      conn.disconnect();
      return;
    }
  } else {
    applyShareSessionState(defaultOwnerShareState());
    if (capShare) {
      const epoch = connEpoch;
      void resolveOwnerShareState(
        true,
        () => conn.request("ShareStatus") as Promise<{ ShareSession?: ShareSessionState }>,
      ).then((ownerState) => {
        if (connEpoch !== epoch || shareState.is_share) return;
        applyShareSessionState(ownerState);
      });
    }
  }

  conn
    .request("Whoami")
    .then((r: any) => {
      const p = r?.Whoami;
      $("whoami").textContent = p ? (p.login_name ?? p.display) + (p.node ? ` · ${p.node}` : "") : "";
    })
    .catch(() => {});
  await loadPanes();
  if (connEpoch !== epoch) return;
  await loadLayout();
  if (connEpoch !== epoch) return;
  todoSupported = !shareState.is_share && Array.isArray(h.capabilities) && h.capabilities.includes("todo");
  gitDiffSupported = Array.isArray(h.capabilities) && h.capabilities.includes("git-diff");
  gitDiffScopesSupported = Array.isArray(h.capabilities) && h.capabilities.includes("git-diff-scopes");
  if (!gitDiffScopesSupported && diffScope !== "working") {
    diffScope = "working";
  }
  syncInspectorChrome();
  syncCockpitBar();
  if (todoSupported) {
    void loadTodos();
  } else {
    todoStore.clear();
  }
  if (!shareState.is_share && caps.includes("ext")) {
    void loadWidgets();
    void loadPluginBlocks();
  } else {
    widgetStore.clear();
    syncWidgetUI();
  }
  const hasPlugins = widgetStore.panelsForPane(focusedPane).length > 0;
  if (!todoSupported && !gitDiffSupported && !permissionsSupported && !hasPlugins) {
    setInspectorDrawer(false);
  } else if (todoDrawerOpen) {
    if (inspectorTab === "tasks" && !todoSupported) {
      if (gitDiffSupported) setInspectorDrawer(true, "diff");
      else if (permissionsSupported) setInspectorDrawer(true, "permissions");
      else setInspectorDrawer(false);
    } else if (inspectorTab === "diff" && !gitDiffSupported) {
      if (todoSupported) setInspectorDrawer(true, "tasks");
      else if (permissionsSupported) setInspectorDrawer(true, "permissions");
      else setInspectorDrawer(false);
    } else if (inspectorTab === "diff" && gitDiffSupported) {
      scheduleDiffRefresh(0, true);
    } else if (inspectorTab === "permissions") {
      renderPermissionsPanel();
    } else if (inspectorTab === "plugin") {
      renderPluginInspectorPanel();
    }
  }
}

async function loadPluginBlocks() {
  if (!compatible || !conn.open) return;
  const epoch = connEpoch;
  const gen = ++pluginBlocksFetchGen;
  const fetchStartedAtNoticeGen = pluginBlockNoticeGen;
  try {
    const res = (await conn.request({ Ext: { method: "blocks.list", params: "{}" } })) as {
      Text?: string;
    };
    if (connEpoch !== epoch || gen !== pluginBlocksFetchGen) return;
    const rawText = res?.Text;
    if (typeof rawText === "string") {
      const parsed = JSON.parse(rawText);
      if (Array.isArray(parsed)) {
        const snapshotIds = new Set<string>();
        for (const item of parsed) {
          const decoded = decodeBlockInfo(item);
          if (!decoded || !decoded.id) continue;
          snapshotIds.add(decoded.id);
          const closedSeq = pluginBlockClosedSeq.get(decoded.id);
          if (closedSeq !== undefined && closedSeq >= decoded.updated_seq) continue;
          const prev = pluginBlocksById.get(decoded.id);
          if (!prev || decoded.updated_seq >= prev.updated_seq) {
            pluginBlocksById.set(decoded.id, decoded);
          }
        }
        for (const id of [...pluginBlocksById.keys()]) {
          if (
            !snapshotIds.has(id) &&
            (pluginBlockLastNoticeGen.get(id) ?? 0) <= fetchStartedAtNoticeGen
          ) {
            pluginBlocksById.delete(id);
          }
        }
        showTab();
      }
    }
  } catch {
    // Host may not support plugin blocks or disconnected.
  }
}

async function loadWidgets() {
  if (widgetRefreshInFlight) {
    widgetRefreshPending = true;
    return;
  }
  widgetRefreshInFlight = true;
  const epoch = connEpoch;
  const gen = ++widgetFetchGen;
  try {
    const res = (await conn.request({ Ext: { method: "ui.widgets.list", params: "{}" } })) as {
      Text?: string;
    };
    if (connEpoch !== epoch || gen !== widgetFetchGen) return;
    const rawText = res?.Text;
    if (typeof rawText === "string") {
      widgetStore.applySnapshot(decodeWidgetsSnapshot(JSON.parse(rawText)));
    }
  } catch {
    // Host does not support plugin widgets or disconnected: ignore without surfacing error banners.
  } finally {
    widgetRefreshInFlight = false;
    if (connEpoch === epoch) {
      syncWidgetUI();
      if (widgetRefreshPending) {
        widgetRefreshPending = false;
        void loadWidgets();
      }
    } else {
      widgetRefreshPending = false;
    }
  }
}

function resolveActivePluginPanel(): PanelInfo | null {
  const panels = widgetStore.panelsForPane(focusedPane);
  if (panels.length === 0) {
    activePluginPanelKey = null;
    return null;
  }
  if (activePluginPanelKey) {
    const matched = panels.find((p) => panelSelectionKey(p) === activePluginPanelKey);
    if (matched) return matched;
  }
  activePluginPanelKey = panelSelectionKey(panels[0]);
  return panels[0];
}

function currentInspectorCapabilities() {
  return {
    todo: todoSupported,
    diff: gitDiffSupported,
    permissions: permissionsSupported,
  };
}

function applyInspectorDrawerVisibility() {
  const drawer = document.getElementById("todo-drawer");
  if (drawer) {
    drawer.hidden = !todoDrawerOpen;
    drawer.classList.toggle("diff-mode", todoDrawerOpen && inspectorTab === "diff");
  }
}

function persistActiveTabInspector() {
  const tab = tabs[selected];
  if (!tab) return;
  tabInspector.set(tab, {
    open: todoDrawerOpen,
    tab: inspectorTab,
    pluginPanelKey: activePluginPanelKey,
    todoPinnedList,
  });
}

function loadActiveTabInspector(tab: Tab | undefined, incomingPane: number | null): boolean {
  const prevOpen = todoDrawerOpen;
  const prevTab = inspectorTab;
  const prevPluginKey = activePluginPanelKey;
  const prevPinned = todoPinnedList;
  const saved = tabInspector.get(tab);
  const panels = widgetStore.panelsForPane(incomingPane);
  const restored = resolveRestoredInspectorState(saved, currentInspectorCapabilities(), panels.map(panelSelectionKey));

  todoDrawerOpen = restored.open;
  inspectorTab = restored.tab;
  activePluginPanelKey = restored.pluginPanelKey;
  todoPinnedList = restored.todoPinnedList;

  if (tab && (todoDrawerOpen !== saved.open || inspectorTab !== saved.tab || activePluginPanelKey !== saved.pluginPanelKey)) {
    persistActiveTabInspector();
  }
  applyInspectorDrawerVisibility();
  return (
    prevOpen !== todoDrawerOpen ||
    prevTab !== inspectorTab ||
    prevPluginKey !== activePluginPanelKey ||
    prevPinned !== todoPinnedList
  );
}

function reconcileActivePluginPanel(resizeLayout = true) {
  const panels = widgetStore.panelsForPane(focusedPane);
  const wasOpen = todoDrawerOpen;
  if (activePluginPanelKey && !panels.some((p) => panelSelectionKey(p) === activePluginPanelKey)) {
    activePluginPanelKey = null;
    if (inspectorTab === "plugin") {
      if (todoSupported) {
        inspectorTab = "tasks";
      } else if (gitDiffSupported) {
        inspectorTab = "diff";
      } else if (panels.length > 0) {
        activePluginPanelKey = panelSelectionKey(panels[0]);
      } else {
        todoDrawerOpen = false;
      }
    }
  } else if (inspectorTab === "plugin" && panels.length === 0) {
    if (todoSupported) inspectorTab = "tasks";
    else if (gitDiffSupported) inspectorTab = "diff";
    else todoDrawerOpen = false;
  }
  persistActiveTabInspector();
  if (resizeLayout && wasOpen !== todoDrawerOpen && compatible) {
    showTab();
  }
}

function renderGlobalBadges() {
  const sidebar = document.getElementById("sidebar");
  const tabsEl = document.getElementById("tabs");
  if (!sidebar || !tabsEl) return;
  let strip = document.getElementById("global-badges");
  const globals = widgetStore.globalBadges();
  if (globals.length === 0) {
    if (strip) {
      strip.replaceChildren();
      strip.hidden = true;
    }
    return;
  }
  if (!strip) {
    strip = document.createElement("div");
    strip.id = "global-badges";
    strip.className = "widget-global-badges";
    strip.setAttribute("aria-label", "Plugin badges");
    sidebar.insertBefore(strip, tabsEl);
  }
  strip.hidden = false;
  strip.replaceChildren(...globals.map(renderBadgePill));
}

function syncPaneHeaderBadges(pane: number, paneEl: HTMLElement) {
  const badges = widgetStore.badgesForPane(pane, "header");
  const chatBar = paneEl.querySelector<HTMLElement>(".chat-pane-bar");
  const existingOverlay = paneEl.querySelector<HTMLElement>(":scope > .pane-widget-badges");
  const existingChat = chatBar?.querySelector<HTMLElement>(".pane-widget-badges") ?? null;

  if (badges.length === 0) {
    existingOverlay?.remove();
    existingChat?.remove();
    return;
  }

  if (chatBar) {
    existingOverlay?.remove();
    let strip = existingChat;
    if (!strip) {
      strip = document.createElement("div");
      strip.className = "pane-widget-badges in-chat-bar";
      const toggle = chatBar.querySelector(".pane-bar-toggle");
      if (toggle) chatBar.insertBefore(strip, toggle);
      else chatBar.append(strip);
    }
    strip.replaceChildren(...badges.map(renderBadgePill));
    return;
  }

  existingChat?.remove();
  let strip = existingOverlay;
  if (!strip) {
    strip = document.createElement("div");
    strip.className = "pane-widget-badges overlay";
    paneEl.append(strip);
  }
  strip.classList.toggle("has-chat-pill", Boolean(paneEl.querySelector(".pane-chat-pill")));
  strip.replaceChildren(...badges.map(renderBadgePill));
}

function syncAllPaneHeaderBadges() {
  for (const [pane, v] of views) {
    if (!v.hidden) syncPaneHeaderBadges(pane, v.el);
  }
  for (const [pane, entry] of chatControllers) {
    syncPaneHeaderBadges(pane, entry.host);
  }
}

function syncWidgetsToggle() {
  const sidebarHeader = document.querySelector<HTMLElement>("#sidebar > header");
  if (!sidebarHeader) return;
  let btn = document.getElementById("widgets-toggle") as HTMLButtonElement | null;
  const panels = widgetStore.panelsForPane(focusedPane);
  if (panels.length === 0 && !btn) return;
  if (!btn) {
    btn = document.createElement("button");
    btn.id = "widgets-toggle";
    btn.type = "button";
    btn.setAttribute("aria-controls", "todo-drawer");
    btn.onclick = () => toggleInspectorTab("plugin");
    const diffToggle = document.getElementById("diff-toggle");
    if (diffToggle?.nextSibling) sidebarHeader.insertBefore(btn, diffToggle.nextSibling);
    else sidebarHeader.append(btn);
  }
  btn.hidden = panels.length === 0;
  btn.setAttribute("aria-expanded", String(todoDrawerOpen && inspectorTab === "plugin"));
  btn.classList.toggle("has-items", panels.length > 0);
  btn.textContent = panels.length > 1 ? `Plugins (${panels.length})` : "Plugins";
  btn.title = panels.length > 0 ? panels.map((p) => p.title).join(", ") : "Toggle plugin inspector";
}

function syncWidgetUI() {
  reconcileActivePluginPanel(true);
  renderGlobalBadges();
  renderTabs();
  syncAllPaneHeaderBadges();
  syncInspectorChrome();
  if (todoDrawerOpen) {
    if (inspectorTab === "plugin") renderPluginInspectorPanel();
    else if (inspectorTab === "tasks") renderTodoDrawer();
    else if (inspectorTab === "diff") renderDiffPanel();
  }
}

async function invokePanelAction(panel: PanelInfo, invoke: PanelActionInvoke) {
  const pKey = panelSelectionKey(panel);
  const bKey = `${pKey}\0${invoke.button_id}`;
  if (widgetBusyButtons.has(bKey)) return;
  const epoch = connEpoch;
  widgetBusyButtons.add(bKey);
  widgetPanelErrors.delete(pKey);
  renderPluginInspectorPanel();
  try {
    await conn.request(buildPanelActionRequest(invoke));
  } catch (err) {
    if (connEpoch !== epoch) return;
    widgetPanelErrors.set(pKey, err instanceof Error ? err.message : String(err));
  } finally {
    if (connEpoch === epoch) {
      widgetBusyButtons.delete(bKey);
      renderPluginInspectorPanel();
    }
  }
}

function renderPluginInspectorPanel() {
  const drawer = document.getElementById("todo-drawer");
  if (!drawer) return;
  let panelEl = document.getElementById("plugin-panel");
  if (!panelEl) {
    panelEl = document.createElement("div");
    panelEl.id = "plugin-panel";
    panelEl.className = "inspector-panel widget-panel";
    panelEl.setAttribute("role", "tabpanel");
    drawer.append(panelEl);
  }
  panelEl.hidden = inspectorTab !== "plugin";
  if (!todoDrawerOpen || inspectorTab !== "plugin") return;

  const panel = resolveActivePluginPanel();
  if (!panel) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "No plugin panels active for this pane.";
    panelEl.replaceChildren(empty);
    return;
  }

  const pKey = panelSelectionKey(panel);
  const busyIds = new Set<string>();
  const prefix = `${pKey}\0`;
  for (const key of widgetBusyButtons) {
    if (key.startsWith(prefix)) busyIds.add(key.slice(prefix.length));
  }
  renderPluginPanel(panelEl, panel, {
    busyButtonIds: busyIds,
    errorMessage: widgetPanelErrors.get(pKey) ?? null,
    onAction: (invoke) => void invokePanelAction(panel, invoke),
  });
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
    persistActiveTabInspector();
  }
  if (todoPinnedList) return todoPinnedList;
  if (focusedPane !== null) return { pane: focusedPane };
  return null;
}

function syncTodoToggle() {
  const btn = document.getElementById("todo-toggle");
  if (!btn) return;
  btn.hidden = !todoSupported;
  btn.setAttribute("aria-expanded", String(todoDrawerOpen && inspectorTab === "tasks"));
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

function syncDiffToggle() {
  const btn = document.getElementById("diff-toggle");
  if (!btn) return;
  btn.hidden = !gitDiffSupported;
  btn.setAttribute("aria-expanded", String(todoDrawerOpen && inspectorTab === "diff"));
  const git = focusedPane !== null ? infos.get(focusedPane)?.git : undefined;
  const hasChanges = Boolean(git && (git.added > 0 || git.removed > 0));
  btn.classList.toggle("has-changes", hasChanges);
  btn.textContent = hasChanges ? `Diff +${git!.added}/-${git!.removed}` : "Diff";
}

function syncPermissionsToggle() {
  const btn = document.getElementById("permissions-toggle");
  if (!btn) return;
  btn.hidden = !permissionsSupported;
  btn.setAttribute("aria-expanded", String(todoDrawerOpen && inspectorTab === "permissions"));
  const permCount = notices.filter((n) => n.permission !== null).length;
  btn.classList.toggle("has-items", permCount > 0);
  btn.textContent = permCount > 0 ? `Permissions (${permCount})` : "Permissions";
}

function renderPermissionsPanel() {
  const panel = document.getElementById("permissions-panel");
  if (!panel || !todoDrawerOpen || inspectorTab !== "permissions") return;
  panel.replaceChildren();
  const body = document.createElement("div");
  body.className = "permissions-body";
  const ro = isSessionReadOnly();

  const permNotices = notices.filter((n) => n.permission !== null);
  const permTitle = document.createElement("div");
  permTitle.className = "permissions-section-title";
  permTitle.textContent = "Pending Permissions";
  body.append(permTitle);

  if (permNotices.length === 0) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "No active permission prompts.";
    body.append(empty);
  } else {
    for (const n of permNotices) {
      body.append(
        renderNoticeElement(n, {
          capPermissionActions,
          readOnly: ro,
          onFocusPane: focusNoticePane,
          onAnswer: answerNoticePermission,
          onToggleReason: (notice, open) => {
            notice.reasonOpen = open;
            if (!open) notice.error = null;
            renderNotices(open ? notice.pane : undefined);
            renderPermissionsPanel();
          },
          onValidationError: (notice, error) => {
            notice.error = error;
            renderNotices(notice.reasonOpen ? notice.pane : undefined);
            renderPermissionsPanel();
          },
        }),
      );
    }
  }

  const working = [...infos.values()].filter(
    (p) => isPaneAlive(p) && (p.agent?.status === "Working" || interruptErrors.has(p.id)),
  );
  if (working.length > 0) {
    const workTitle = document.createElement("div");
    workTitle.className = "permissions-section-title";
    workTitle.textContent = "Working Agents";
    body.append(workTitle);
    for (const p of working) {
      const row = document.createElement("div");
      row.className = "working-agent-row";
      row.onclick = () => focusNoticePane(p.id);
      const head = document.createElement("div");
      head.className = "working-agent-head";
      const dot = document.createElement("span");
      dot.className = "agent working";
      const title = document.createElement("span");
      title.className = "working-agent-title";
      const agentName = p.agent?.name || "Agent";
      title.textContent = p.title ? `${agentName} · ${p.title}` : `${agentName} · Pane ${p.id}`;
      head.append(dot, title);
      if (!ro && capAgentInterrupt) {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "working-interrupt-btn";
        btn.textContent = interruptBusyPanes.has(p.id) ? "Stopping…" : "Interrupt";
        btn.disabled = interruptBusyPanes.has(p.id) || p.agent?.status !== "Working";
        isolateControlEvents(btn);
        btn.onclick = (e) => {
          e.stopPropagation();
          interruptWorkingPane(p.id);
        };
        head.append(btn);
      }
      row.append(head);
      body.append(row);
    }
  }

  panel.append(body);
}

function syncInspectorChrome() {
  applyInspectorDrawerVisibility();
  const drawer = document.getElementById("todo-drawer");
  const tasksTab = document.getElementById("inspector-tab-tasks");
  if (tasksTab) {
    tasksTab.hidden = !todoSupported;
    tasksTab.setAttribute("aria-selected", String(inspectorTab === "tasks"));
  }
  const diffTab = document.getElementById("inspector-tab-diff");
  if (diffTab) {
    diffTab.hidden = !gitDiffSupported;
    diffTab.setAttribute("aria-selected", String(inspectorTab === "diff"));
  }
  const permTab = document.getElementById("inspector-tab-permissions");
  if (permTab) {
    permTab.hidden = !permissionsSupported;
    permTab.setAttribute("aria-selected", String(inspectorTab === "permissions"));
  }

  const tabsStrip = drawer?.querySelector<HTMLElement>(".inspector-tabs");
  const closeBtn = document.getElementById("inspector-close");
  const panels = widgetStore.panelsForPane(focusedPane);
  const activePanel = inspectorTab === "plugin" ? resolveActivePluginPanel() : null;
  const activeKey = activePanel ? panelSelectionKey(activePanel) : null;
  if (tabsStrip) {
    const { activeTabId } = reconcilePluginInspectorTabs({
      tabsStrip,
      closeBtn,
      tabButtons: pluginTabButtons,
      panels,
      inspectorTab: inspectorTab === "plugin" ? "plugin" : "tasks",
      activeKey,
      onSelectPanel: (key) => {
        activePluginPanelKey = key;
        setInspectorDrawer(true, "plugin");
      },
    });
    if (drawer) {
      let pluginPanel = document.getElementById("plugin-panel");
      if (!pluginPanel && panels.length > 0) {
        pluginPanel = document.createElement("div");
        pluginPanel.id = "plugin-panel";
        pluginPanel.className = "inspector-panel widget-panel";
        pluginPanel.setAttribute("role", "tabpanel");
        drawer.append(pluginPanel);
      }
      if (pluginPanel) {
        pluginPanel.hidden = inspectorTab !== "plugin";
        if (activeTabId) pluginPanel.setAttribute("aria-labelledby", activeTabId);
        else pluginPanel.removeAttribute("aria-labelledby");
      }
    }
  }

  const todoPanel = document.getElementById("todo-panel");
  if (todoPanel) todoPanel.hidden = inspectorTab !== "tasks";
  const diffPanel = document.getElementById("diff-panel");
  if (diffPanel) diffPanel.hidden = inspectorTab !== "diff";
  const permPanel = document.getElementById("permissions-panel");
  if (permPanel) permPanel.hidden = inspectorTab !== "permissions";
  syncTodoToggle();
  syncDiffToggle();
  syncPermissionsToggle();
  syncWidgetsToggle();
}

function setInspectorDrawer(open: boolean, tab?: InspectorTab) {
  const panels = widgetStore.panelsForPane(focusedPane);
  inspectorTab = resolveSupportedInspectorTab(tab ?? inspectorTab, currentInspectorCapabilities(), panels.length > 0);
  if (inspectorTab === "plugin") {
    resolveActivePluginPanel();
  }
  todoDrawerOpen = open && (todoSupported || gitDiffSupported || permissionsSupported || panels.length > 0);
  persistActiveTabInspector();
  syncInspectorChrome();
  if (todoDrawerOpen) {
    if (inspectorTab === "tasks") {
      renderTodoDrawer();
    } else if (inspectorTab === "diff") {
      renderDiffPanel();
      scheduleDiffRefresh(0);
    } else if (inspectorTab === "permissions") {
      renderPermissionsPanel();
    } else {
      renderPluginInspectorPanel();
    }
  }
  if (compatible) showTab();
}

function toggleInspectorTab(tab: "tasks" | "diff" | "permissions" | "plugin") {
  if (tab === "tasks" && !todoSupported) return;
  if (tab === "diff" && !gitDiffSupported) return;
  if (tab === "permissions" && !permissionsSupported) return;
  if (tab === "plugin" && widgetStore.panelsForPane(focusedPane).length === 0) return;
  if (todoDrawerOpen && inspectorTab === tab) {
    setInspectorDrawer(false);
  } else {
    setInspectorDrawer(true, tab);
  }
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
  const panel = document.getElementById("todo-panel");
  if (!panel || !todoDrawerOpen || inspectorTab !== "tasks") return;
  const activeEl = document.activeElement as HTMLElement | null;
  const prevScrollTop = panel.querySelector<HTMLElement>(".todo-body")?.scrollTop ?? 0;
  const focusRestore:
    | { kind: "id"; id: string }
    | { kind: "select" }
    | { kind: "checkbox"; itemId: string }
    | { kind: "row-btn"; itemId: string; action: string }
    | null =
    activeEl && panel.contains(activeEl)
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
  panel.replaceChildren();

  if (todoPinnedList && !todoStore.get(todoPinnedList)) {
    todoPinnedList = null;
    persistActiveTabInspector();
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
    persistActiveTabInspector();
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
  panel.append(head);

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
  panel.append(filterWrap);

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
  panel.append(body);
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
    panel.append(form);
  }

  if (focusRestore) {
    if (focusRestore.kind === "id") {
      const restore = document.getElementById(focusRestore.id) as HTMLInputElement | null;
      if (restore) {
        restore.focus();
        restore.setSelectionRange(restore.value.length, restore.value.length);
      }
    } else if (focusRestore.kind === "select") {
      panel.querySelector<HTMLElement>(".todo-select")?.focus();
    } else if (focusRestore.kind === "checkbox") {
      panel
        .querySelector<HTMLElement>(`.todo-checkbox[data-item-id="${CSS.escape(focusRestore.itemId)}"]`)
        ?.focus();
    } else if (focusRestore.kind === "row-btn") {
      panel
        .querySelector<HTMLElement>(
          `.todo-row-btn[data-item-id="${CSS.escape(focusRestore.itemId)}"][data-action="${CSS.escape(focusRestore.action)}"]`,
        )
        ?.focus();
    }
  }
}

function getParsedDiffLines(file: GitDiffFile, cacheKey: string): DiffLine[] {
  const cached = diffParsedCache.get(cacheKey);
  if (cached && cached.patch === file.patch) return cached.lines;
  const lines = parseDiffPatch(file.patch);
  if (diffParsedCache.size >= 200) {
    const firstKey = diffParsedCache.keys().next().value;
    if (firstKey !== undefined) diffParsedCache.delete(firstKey);
  }
  diffParsedCache.set(cacheKey, { patch: file.patch, lines });
  return lines;
}

async function sendAgentPromptToDaemon(pane: number, text: string): Promise<void> {
  await conn.request({
    AgentPrompt: {
      pane,
      text,
      wait: false,
      timeout_ms: DIFF_PROMPT_TIMEOUT_MS,
    },
  });
}

function syncDiffCopyButtons(prevPath: string | null, nextPath: string | null) {
  syncDiffCopyButtonLabels(diffCopyButtons, prevPath, nextPath);
}

function copyDiffText(text: string, markPath?: string) {
  if (!navigator.clipboard?.writeText) return;
  void navigator.clipboard
    .writeText(text)
    .then(() => {
      if (!markPath) return;
      const prev = diffCopiedPath;
      diffCopiedPath = markPath;
      syncDiffCopyButtons(prev, markPath);
      clearTimeout(diffCopiedTimer);
      diffCopiedTimer = setTimeout(() => {
        const old = diffCopiedPath;
        diffCopiedPath = null;
        syncDiffCopyButtons(old, null);
      }, 1500);
    })
    .catch(() => {});
}

function scheduleDiffRefresh(delayMs = 180, force = false) {
  clearTimeout(diffRefreshTimer);
  if (!todoDrawerOpen || inspectorTab !== "diff" || !gitDiffSupported || focusedPane === null) return;
  const caps = { gitDiff: gitDiffSupported, gitDiffScopes: gitDiffScopesSupported };
  const key = diffRefreshKey(focusedPane, infos.get(focusedPane), diffScope, caps);
  if (!force && key === diffLastKey && diffData !== null && !diffError) return;
  if (delayMs <= 0) {
    void fetchDiffNow(force);
  } else {
    diffRefreshTimer = setTimeout(() => void fetchDiffNow(force), delayMs);
  }
}

async function fetchDiffNow(force = false) {
  if (!gitDiffSupported || focusedPane === null) return;
  const pane = focusedPane;
  const scope = diffScope;
  const caps = { gitDiff: gitDiffSupported, gitDiffScopes: gitDiffScopesSupported };
  const key = diffRefreshKey(pane, infos.get(pane), scope, caps);
  if (!force && key === diffLastKey && diffData !== null && !diffError) return;

  const built = buildGitDiffRequest(pane, scope, caps);
  if (!built.ok) {
    diffLoading = false;
    diffError = built.error;
    renderDiffPanel();
    return;
  }

  const epoch = connEpoch;
  const gen = ++diffGeneration;
  diffLoading = true;
  diffError = null;
  renderDiffPanel();

  try {
    const r = (await conn.request(built.request)) as { GitDiff?: GitDiff };
    if (connEpoch !== epoch || gen !== diffGeneration || pane !== focusedPane) return;
    const prevDiff = diffData;
    const next = r?.GitDiff ?? null;
    diffLoading = false;
    diffData = next;
    diffLastKey = key;
    const scopeId = `${pane}|${scopeKey(scope)}|${next?.root ?? ""}`;
    if (next) {
      const scopeChanged = diffKnownFilesKey !== scopeId;
      if (scopeChanged) {
        diffKnownFilesKey = scopeId;
        diffSelection = null;
        diffReviewTarget = null;
        diffReviewCardKey = null;
      } else {
        const reconciled = reconcileDiffReviewOnRefresh(prevDiff?.files ?? null, next.files, {
          selection: diffSelection,
          reviewTarget: diffReviewTarget,
          reviewCardKey: diffReviewCardKey,
        });
        diffSelection = reconciled.selection;
        diffReviewTarget = reconciled.reviewTarget;
        diffReviewCardKey = reconciled.reviewCardKey;
      }
      const activeReviewPath = diffReviewCardKey !== null ? (diffReviewTarget?.path ?? null) : null;
      reconcileDiffExpandedFiles(next.files, diffExpandedFiles, diffManualOverrides, scopeChanged, activeReviewPath);
    }
    renderDiffPanel();
  } catch (err) {
    if (connEpoch !== epoch || gen !== diffGeneration || pane !== focusedPane) return;
    diffLoading = false;
    diffError = err instanceof Error ? err.message : String(err);
    renderDiffPanel();
  }
}

async function fetchCommitsNow() {
  if (focusedPane === null) return;
  const pane = focusedPane;
  const built = buildGitCommitsRequest(pane, 25, { gitDiffScopes: gitDiffScopesSupported });
  if (!built.ok) {
    diffCommitsLoading = false;
    diffCommitsError = built.error;
    diffCommits = [];
    renderDiffPanel();
    return;
  }
  const epoch = connEpoch;
  const gen = ++diffCommitsGeneration;
  diffCommitsPane = pane;
  diffCommitsLoading = true;
  diffCommitsError = null;
  renderDiffPanel();
  try {
    const r = (await conn.request(built.request)) as { GitCommits?: GitCommitInfo[] };
    if (connEpoch !== epoch || gen !== diffCommitsGeneration || pane !== focusedPane) return;
    diffCommitsLoading = false;
    diffCommits = Array.isArray(r?.GitCommits) ? r.GitCommits : [];
    renderDiffPanel();
  } catch (err) {
    if (connEpoch !== epoch || gen !== diffCommitsGeneration || pane !== focusedPane) return;
    diffCommitsLoading = false;
    diffCommitsError = err instanceof Error ? err.message : String(err);
    renderDiffPanel();
  }
}

async function submitDiffReview() {
  if (isSessionReadOnly() || diffSubmitGuard.inFlight || focusedPane === null || !diffReviewTarget) return;
  const pane = focusedPane;
  const target = diffReviewTarget;
  const promptText = formatDiffReviewPrompt(target, diffReviewDraft);
  const singleLine = formatDiffReviewSingleLine(target, diffReviewDraft);
  const runResult = await diffSubmitGuard.run(async () => {
    renderDiffPanel();
    return diffQueue.enqueueOrSend(
      pane,
      formatTargetLabel(target),
      promptText,
      singleLine,
      infos.get(pane),
      sendAgentPromptToDaemon,
    );
  });
  if (runResult.skipped || runResult.stale) return;
  const res = runResult.value;
  if (res.outcome === "sent" || res.outcome === "queued" || res.outcome === "failed") {
    if (diffReviewTarget === target) {
      diffReviewDraft = "";
      diffReviewTarget = null;
      diffReviewCardKey = null;
      diffSelection = null;
    }
    diffReviewNotice = null;
  } else {
    diffReviewNotice = res.error;
  }
  renderDiffPanel();
}

function syncDiffComposerState(composer: DiffComposerElements, target: DiffReviewTarget) {
  const pane = focusedPane;
  const paneInfo = pane !== null ? infos.get(pane) : undefined;
  const qState = pane !== null ? diffQueue.getState(pane) : undefined;
  const hasAgent = Boolean(paneInfo?.agent);
  const busyOrSending = Boolean(
    qState?.isSending || (qState && qState.queued.length > 0) || isAgentBusyStatus(paneInfo?.agent?.status),
  );
  composer.targetChip.textContent = formatTargetLabel(target);
  composer.ta.disabled = diffSubmitGuard.inFlight;
  composer.hint.textContent = !hasAgent
    ? "Start a coding agent in this pane to send review comments."
    : busyOrSending
      ? "Agent is busy — review will be queued."
      : "Shift+Click lines for range · Enter to send";
  composer.sendBtn.disabled = !hasAgent || diffSubmitGuard.inFlight;
  composer.sendBtn.textContent = diffSubmitGuard.inFlight
    ? "Sending…"
    : busyOrSending
      ? "Queue Review"
      : "Send Review";
}

function buildDiffComposer(target: DiffReviewTarget): DiffComposerElements {
  const composer = document.createElement("div");
  composer.className = "diff-composer";

  const cHead = document.createElement("div");
  cHead.className = "diff-composer-head";
  const targetChip = document.createElement("span");
  targetChip.className = "diff-composer-target";
  const cancelBtn = document.createElement("button");
  cancelBtn.type = "button";
  cancelBtn.className = "diff-mini-btn";
  cancelBtn.textContent = "×";
  cancelBtn.title = "Cancel review comment (Escape)";
  cancelBtn.onclick = () => {
    const hadNotice = diffReviewNotice !== null;
    diffReviewTarget = null;
    diffReviewCardKey = null;
    diffSelection = null;
    diffReviewNotice = null;
    if (hadNotice) renderDiffPanel();
    else syncDiffSelectionUi();
  };
  cHead.append(targetChip, cancelBtn);

  const ta = document.createElement("textarea");
  ta.id = "diff-review-input";
  ta.className = "diff-composer-input";
  ta.placeholder = "Write review comment… (Enter sends, Shift+Enter newline)";
  ta.value = diffReviewDraft;
  ta.oninput = () => {
    diffReviewDraft = ta.value;
  };
  ta.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      const hadNotice = diffReviewNotice !== null;
      diffReviewTarget = null;
      diffReviewCardKey = null;
      diffSelection = null;
      diffReviewNotice = null;
      if (hadNotice) renderDiffPanel();
      else syncDiffSelectionUi();
    } else if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      void submitDiffReview();
    }
  });

  const cFoot = document.createElement("div");
  cFoot.className = "diff-composer-foot";
  const hint = document.createElement("span");
  hint.className = "diff-composer-hint";

  const sendBtn = document.createElement("button");
  sendBtn.type = "button";
  sendBtn.className = "diff-composer-send";
  sendBtn.onclick = () => void submitDiffReview();

  cFoot.append(hint, sendBtn);
  composer.append(cHead, ta, cFoot);
  const built: DiffComposerElements = { el: composer, targetChip, ta, hint, sendBtn };
  syncDiffComposerState(built, target);
  return built;
}

function syncDiffSelectionUi() {
  const nextRange: DiffHighlightRange | null = diffSelection
    ? {
        cardKey: diffSelection.cardKey,
        lo: Math.min(diffSelection.anchorIndex, diffSelection.endIndex),
        hi: Math.max(diffSelection.anchorIndex, diffSelection.endIndex),
      }
    : null;
  const delta = computeDiffSelectionDelta(diffHighlightedRange, nextRange);
  for (const seg of delta.remove) {
    const prevCard = diffFileCards.get(seg.cardKey);
    if (!prevCard) continue;
    for (let i = seg.lo; i <= seg.hi; i++) {
      prevCard.lineRows.get(i)?.classList.remove("selected");
    }
  }
  for (const seg of delta.add) {
    const nextCard = diffFileCards.get(seg.cardKey);
    if (!nextCard) continue;
    for (let i = seg.lo; i <= seg.hi; i++) {
      nextCard.lineRows.get(i)?.classList.add("selected");
    }
  }
  diffHighlightedRange = nextRange;

  if (!isSessionReadOnly() && diffReviewTarget && diffReviewCardKey !== null) {
    if (diffActiveComposer && diffActiveComposer.cardKey === diffReviewCardKey) {
      syncDiffComposerState(diffActiveComposer, diffReviewTarget);
    } else {
      diffActiveComposer?.el.remove();
      diffActiveComposer = null;
      const targetCard = diffFileCards.get(diffReviewCardKey);
      if (targetCard) {
        const built = buildDiffComposer(diffReviewTarget);
        targetCard.card.append(built.el);
        diffActiveComposer = { cardKey: diffReviewCardKey, ...built };
      }
    }
  } else if (diffActiveComposer) {
    diffActiveComposer.el.remove();
    diffActiveComposer = null;
  }
}

function renderDiffPanel() {
  const panel = document.getElementById("diff-panel");
  if (!panel || !todoDrawerOpen || inspectorTab !== "diff") return;
  const activeEl = document.activeElement as HTMLElement | null;
  const prevScrollTop = panel.querySelector<HTMLElement>(".diff-body")?.scrollTop ?? 0;
  let restoreReviewInput: { start: number | null; end: number | null } | null = null;
  if (activeEl && activeEl.id === "diff-review-input" && panel.contains(activeEl)) {
    const ta = activeEl as HTMLTextAreaElement;
    restoreReviewInput = { start: ta.selectionStart, end: ta.selectionEnd };
  }
  diffCopyButtons.clear();
  diffFileCards.clear();
  diffActiveComposer = null;
  diffHighlightedRange = null;
  panel.replaceChildren();

  const pane = focusedPane;
  const paneInfo = pane !== null ? infos.get(pane) : undefined;

  // Header & Scope bar
  const head = document.createElement("div");
  head.className = "diff-head";
  const top = document.createElement("div");
  top.className = "diff-head-top";
  const branchBadge = document.createElement("span");
  branchBadge.className = "diff-branch-badge";
  branchBadge.textContent = diffData?.branch || paneInfo?.git?.branch || "git";
  if (diffData?.root) branchBadge.title = diffData.root;

  const meta = document.createElement("span");
  meta.className = "diff-head-meta";
  if (diffData) {
    const totAdd = diffData.files.reduce((acc, f) => acc + (f.added || 0), 0);
    const totDel = diffData.files.reduce((acc, f) => acc + (f.removed || 0), 0);
    meta.textContent = `${diffData.files.length} file${diffData.files.length === 1 ? "" : "s"} · +${totAdd} -${totDel}`;
  } else if (diffLoading) {
    meta.textContent = "Loading…";
  } else {
    meta.textContent = paneInfo?.cwd ?? "";
  }

  const headActions = document.createElement("div");
  headActions.className = "diff-head-actions";
  if (diffData && diffData.files.length > 0) {
    const allExpanded = diffData.files.every((f) => diffExpandedFiles.has(f.path));
    const toggleAllBtn = document.createElement("button");
    toggleAllBtn.type = "button";
    toggleAllBtn.className = "diff-mini-btn";
    toggleAllBtn.textContent = allExpanded ? "Collapse" : "Expand";
    toggleAllBtn.title = allExpanded ? "Collapse all files" : "Expand all files";
    toggleAllBtn.onclick = () => {
      if (!diffData) return;
      setAllDiffFilesExpanded(diffExpandedFiles, diffManualOverrides, diffData.files, !allExpanded);
      renderDiffPanel();
    };
    headActions.append(toggleAllBtn);
  }
  const refreshBtn = document.createElement("button");
  refreshBtn.type = "button";
  refreshBtn.className = "diff-mini-btn";
  refreshBtn.textContent = "↻";
  refreshBtn.title = "Refresh diff";
  refreshBtn.disabled = pane === null || !gitDiffSupported || diffLoading;
  refreshBtn.onclick = () => void fetchDiffNow(true);
  headActions.append(refreshBtn);

  top.append(branchBadge, meta, headActions);
  head.append(top);

  const scopes = document.createElement("div");
  scopes.className = "diff-scopes";
  const selectScope = (next: GitDiffScope) => {
    if (!gitDiffScopesSupported && next !== "working") return;
    diffScope = next;
    diffCommitsOpen = false;
    diffSelection = null;
    diffReviewTarget = null;
    diffReviewCardKey = null;
    void fetchDiffNow(true);
  };
  const scopeButtons: Array<{ label: string; scope: "working" | "staged" | "unstaged"; needsScopes: boolean }> = [
    { label: "Working", scope: "working", needsScopes: false },
    { label: "Staged", scope: "staged", needsScopes: true },
    { label: "Unstaged", scope: "unstaged", needsScopes: true },
  ];
  for (const sb of scopeButtons) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = `diff-scope-btn${diffScope === sb.scope ? " active" : ""}`;
    btn.textContent = sb.label;
    if (sb.needsScopes && !gitDiffScopesSupported) {
      btn.disabled = true;
      btn.title = "Requires newer thurmd (git-diff-scopes)";
    }
    btn.onclick = () => selectScope(sb.scope);
    scopes.append(btn);
  }
  const isCommitScope = typeof diffScope === "object" && "commit" in diffScope;
  const commitRev = typeof diffScope === "object" && "commit" in diffScope ? diffScope.commit.rev : null;
  const commitBtn = document.createElement("button");
  commitBtn.type = "button";
  commitBtn.className = `diff-scope-btn${isCommitScope ? " active" : ""}`;
  commitBtn.textContent = isCommitScope ? `Commit ${commitRev ? commitRev.slice(0, 7) : "HEAD"} ▾` : "Commit ▾";
  if (!gitDiffScopesSupported) {
    commitBtn.disabled = true;
    commitBtn.title = "Requires newer thurmd (git-diff-scopes)";
  }
  commitBtn.onclick = () => {
    diffCommitsOpen = !diffCommitsOpen;
    if (diffCommitsOpen && (diffCommitsPane !== pane || diffCommits.length === 0)) {
      void fetchCommitsNow();
    } else {
      renderDiffPanel();
    }
  };
  scopes.append(commitBtn);
  head.append(scopes);
  panel.append(head);

  // Commit picker dropdown
  if (diffCommitsOpen && gitDiffScopesSupported) {
    const box = document.createElement("div");
    box.className = "diff-commits-box";
    const headCommitBtn = document.createElement("button");
    headCommitBtn.type = "button";
    headCommitBtn.className = `diff-commit-row${isCommitScope && !commitRev ? " active" : ""}`;
    const hcTitle = document.createElement("span");
    hcTitle.className = "diff-commit-summary";
    hcTitle.textContent = "HEAD (Latest Commit)";
    headCommitBtn.append(hcTitle);
    headCommitBtn.onclick = () => selectScope({ commit: { rev: null } });
    box.append(headCommitBtn);

    if (diffCommitsLoading) {
      const msg = document.createElement("div");
      msg.className = "diff-file-note";
      msg.textContent = "Loading recent commits…";
      box.append(msg);
    } else if (diffCommitsError) {
      const err = document.createElement("div");
      err.className = "diff-banner error";
      err.textContent = diffCommitsError;
      box.append(err);
    } else if (diffCommits.length === 0) {
      const empty = document.createElement("div");
      empty.className = "diff-file-note";
      empty.textContent = "No commits found.";
      box.append(empty);
    } else {
      for (const c of diffCommits) {
        const row = document.createElement("button");
        row.type = "button";
        row.className = `diff-commit-row${isCommitScope && commitRev === c.oid ? " active" : ""}`;
        const rowTop = document.createElement("div");
        rowTop.className = "diff-commit-top";
        const oid = document.createElement("span");
        oid.className = "diff-commit-oid";
        oid.textContent = c.short_oid;
        const sum = document.createElement("span");
        sum.className = "diff-commit-summary";
        sum.textContent = c.summary;
        rowTop.append(oid, sum);
        const rowMeta = document.createElement("div");
        rowMeta.className = "diff-commit-meta";
        const rel = formatRelativeTimestamp(c.timestamp);
        rowMeta.textContent = rel ? `${c.author} · ${rel}` : c.author;
        row.append(rowTop, rowMeta);
        row.onclick = () => selectScope({ commit: { rev: c.oid } });
        box.append(row);
      }
    }
    panel.append(box);
  }

  // Queue / Failure / Status banners
  const qState = pane !== null ? diffQueue.getState(pane) : null;
  if (
    pane !== null &&
    qState &&
    (diffReviewNotice || qState.failedPrompt || qState.queued.length > 0 || qState.lastStatusMessage)
  ) {
    const qArea = document.createElement("div");
    qArea.className = "diff-queue-area";

    if (diffReviewNotice) {
      const bannerEl = document.createElement("div");
      bannerEl.className = "diff-banner error";
      const row = document.createElement("div");
      row.className = "diff-banner-row";
      const txt = document.createElement("span");
      txt.textContent = diffReviewNotice;
      const close = document.createElement("button");
      close.type = "button";
      close.className = "diff-mini-btn";
      close.textContent = "×";
      close.onclick = () => {
        diffReviewNotice = null;
        renderDiffPanel();
      };
      row.append(txt, close);
      bannerEl.append(row);
      qArea.append(bannerEl);
    }

    if (qState.failedPrompt) {
      const fp = qState.failedPrompt;
      const bannerEl = document.createElement("div");
      bannerEl.className = "diff-banner error";
      const msg = document.createElement("div");
      msg.textContent = `${fp.item.locationLabel}: ${fp.errorMessage}`;
      bannerEl.append(msg);
      const acts = document.createElement("div");
      acts.className = "diff-banner-actions";
      if (fp.kind === "bracketed_paste") {
        const singleBtn = document.createElement("button");
        singleBtn.type = "button";
        singleBtn.className = "diff-banner-primary";
        singleBtn.textContent = "Send Single-Line";
        singleBtn.disabled = qState.isSending;
        singleBtn.onclick = async () => {
          const res = await diffQueue.sendSingleLineFailed(pane, infos.get(pane), sendAgentPromptToDaemon);
          if (res.outcome === "rejected") {
            diffReviewNotice = res.error;
            renderDiffPanel();
          }
        };
        acts.append(singleBtn);
      } else {
        const retryBtn = document.createElement("button");
        retryBtn.type = "button";
        retryBtn.className = "diff-banner-primary";
        retryBtn.textContent = "Retry";
        retryBtn.disabled = qState.isSending;
        retryBtn.onclick = async () => {
          const res = await diffQueue.retryFailed(pane, infos.get(pane), sendAgentPromptToDaemon);
          if (res.outcome === "rejected") {
            diffReviewNotice = res.error;
            renderDiffPanel();
          }
        };
        acts.append(retryBtn);
      }
      const copyBtn = document.createElement("button");
      copyBtn.type = "button";
      copyBtn.textContent = fp.kind === "bracketed_paste" ? "Copy Full Review" : "Copy";
      copyBtn.onclick = () => copyDiffText(fp.item.promptText);
      const discardBtn = document.createElement("button");
      discardBtn.type = "button";
      discardBtn.textContent = "Discard";
      discardBtn.onclick = () => diffQueue.discardFailed(pane);
      acts.append(copyBtn, discardBtn);
      bannerEl.append(acts);
      qArea.append(bannerEl);
    }

    if (qState.queued.length > 0) {
      const qHead = document.createElement("div");
      qHead.className = "diff-banner-row";
      const qTitle = document.createElement("span");
      qTitle.textContent = `Queued reviews (${qState.queued.length})`;
      const clearBtn = document.createElement("button");
      clearBtn.type = "button";
      clearBtn.className = "diff-mini-btn";
      clearBtn.textContent = "Clear";
      clearBtn.onclick = () => diffQueue.clearPane(pane);
      qHead.append(qTitle, clearBtn);
      qArea.append(qHead);

      for (const item of qState.queued) {
        const row = document.createElement("div");
        row.className = "diff-queue-item";
        const lbl = document.createElement("span");
        lbl.className = "diff-queue-label";
        lbl.textContent = item.locationLabel;
        lbl.title = item.promptText;
        const sendNowBtn = document.createElement("button");
        sendNowBtn.type = "button";
        sendNowBtn.className = "diff-mini-btn";
        sendNowBtn.textContent = "Send";
        sendNowBtn.disabled = qState.isSending;
        sendNowBtn.onclick = async () => {
          const res = await diffQueue.sendNow(pane, item.id, infos.get(pane), sendAgentPromptToDaemon);
          if (res?.outcome === "rejected") {
            diffReviewNotice = res.error;
            renderDiffPanel();
          }
        };
        const rmBtn = document.createElement("button");
        rmBtn.type = "button";
        rmBtn.className = "diff-mini-btn";
        rmBtn.textContent = "×";
        rmBtn.title = "Remove from queue";
        rmBtn.onclick = () => diffQueue.remove(pane, item.id);
        row.append(lbl, sendNowBtn, rmBtn);
        qArea.append(row);
      }
    }

    if (qState.lastStatusMessage && !qState.failedPrompt) {
      const okEl = document.createElement("div");
      okEl.className = "diff-banner ok";
      const row = document.createElement("div");
      row.className = "diff-banner-row";
      const txt = document.createElement("span");
      txt.textContent = qState.lastStatusMessage;
      const dismiss = document.createElement("button");
      dismiss.type = "button";
      dismiss.className = "diff-mini-btn";
      dismiss.textContent = "×";
      dismiss.onclick = () => diffQueue.clearStatus(pane);
      row.append(txt, dismiss);
      okEl.append(row);
      qArea.append(okEl);
    }

    panel.append(qArea);
  }

  // Diff body
  const body = document.createElement("div");
  body.className = "diff-body";

  if (diffError) {
    const errEl = document.createElement("div");
    errEl.className = "diff-banner error";
    const row = document.createElement("div");
    row.className = "diff-banner-row";
    const msg = document.createElement("span");
    msg.textContent = diffError;
    const retry = document.createElement("button");
    retry.type = "button";
    retry.className = "diff-mini-btn";
    retry.textContent = "Retry";
    retry.onclick = () => void fetchDiffNow(true);
    row.append(msg, retry);
    errEl.append(row);
    body.append(errEl);
  }

  if (pane === null) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "Select a pane to inspect git changes.";
    body.append(empty);
  } else if (!gitDiffSupported) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "Update host Thurm to inspect git diffs.";
    body.append(empty);
  } else if (diffLoading && !diffData) {
    const empty = document.createElement("div");
    empty.className = "todo-empty";
    empty.textContent = "Loading diff…";
    body.append(empty);
  } else if (diffData) {
    if (diffData.truncated && diffData.files.length === 0) {
      const warn = document.createElement("div");
      warn.className = "diff-banner warn";
      warn.textContent = "Diff unavailable: repository filter drivers or size limits prevented diffing.";
      body.append(warn);
    } else if (diffData.files.length === 0) {
      const empty = document.createElement("div");
      empty.className = "todo-empty";
      empty.textContent = "No changes in this scope.";
      body.append(empty);
    } else {
      if (diffData.truncated) {
        const warn = document.createElement("div");
        warn.className = "diff-banner warn";
        warn.textContent = "Diff output was truncated due to size or file limits.";
        body.append(warn);
      }

      const cardKeys = computeDiffCardKeys(diffData.files);
      for (let fileIdx = 0; fileIdx < diffData.files.length; fileIdx++) {
        const file = diffData.files[fileIdx];
        const cardKey = cardKeys[fileIdx];
        const expanded = diffExpandedFiles.has(file.path);
        const card = document.createElement("section");
        card.className = `diff-file${expanded ? " expanded" : ""}`;
        const lineRows = new Map<number, HTMLElement>();
        diffFileCards.set(cardKey, { card, lineRows });

        const fHead = document.createElement("div");
        fHead.className = "diff-file-head";

        const toggle = document.createElement("button");
        toggle.type = "button";
        toggle.className = "diff-file-toggle";
        toggle.setAttribute("aria-expanded", String(expanded));
        toggle.onclick = () => {
          setDiffFileExpanded(diffExpandedFiles, diffManualOverrides, file.path, !expanded);
          renderDiffPanel();
        };

        const chev = document.createElement("span");
        chev.className = "diff-chevron";
        chev.textContent = expanded ? "▾" : "▸";

        const badge = document.createElement("span");
        badge.className = `diff-status-badge ${file.status}`;
        badge.textContent = fileStatusBadge(file.status);
        badge.title = fileStatusLabel(file.status);

        const pathEl = document.createElement("span");
        pathEl.className = "diff-file-path";
        const displayPath = file.old_path ? `${file.old_path} → ${file.path}` : file.path;
        pathEl.textContent = displayPath;
        pathEl.title = displayPath;

        const counts = document.createElement("span");
        counts.className = "diff-file-counts";
        if (file.binary) {
          counts.textContent = "BIN";
        } else {
          if (file.added > 0) {
            const a = document.createElement("span");
            a.className = "diff-cnt-add";
            a.textContent = `+${file.added}`;
            counts.append(a);
          }
          if (file.removed > 0) {
            const d = document.createElement("span");
            d.className = "diff-cnt-del";
            d.textContent = `-${file.removed}`;
            counts.append(d);
          }
        }
        toggle.append(chev, badge, pathEl, counts);

        const fActions = document.createElement("div");
        fActions.className = "diff-file-actions";
        const copyBtn = document.createElement("button");
        copyBtn.type = "button";
        copyBtn.className = "diff-mini-btn";
        copyBtn.textContent = diffCopiedPath === file.path ? "Copied" : "Copy";
        copyBtn.title = "Copy relative file path";
        copyBtn.onclick = () => copyDiffText(file.path, file.path);
        registerDiffCopyButton(diffCopyButtons, file.path, copyBtn);

        const reviewBtn = document.createElement("button");
        reviewBtn.type = "button";
        reviewBtn.className = "diff-mini-btn";
        reviewBtn.textContent = "Review";
        reviewBtn.title = "Write inline review comment for file";
        reviewBtn.hidden = isSessionReadOnly();
        reviewBtn.onclick = () => {
          if (isSessionReadOnly()) return;
          const hadNotice = diffReviewNotice !== null;
          const wasExpanded = diffExpandedFiles.has(file.path);
          diffSelection = null;
          diffReviewTarget = { kind: "file", path: file.path };
          diffReviewCardKey = cardKey;
          diffReviewNotice = null;
          if (!wasExpanded) setDiffFileExpanded(diffExpandedFiles, diffManualOverrides, file.path, true);
          if (!wasExpanded || hadNotice) renderDiffPanel();
          else syncDiffSelectionUi();
          document.getElementById("diff-review-input")?.focus();
        };

        fActions.append(copyBtn);
        if (!isSessionReadOnly()) fActions.append(reviewBtn);
        fHead.append(toggle, fActions);
        card.append(fHead);

        if (expanded) {
          if (file.binary) {
            const note = document.createElement("div");
            note.className = "diff-file-note";
            note.textContent = "Binary file changed.";
            card.append(note);
          } else if (!file.patch && file.truncated) {
            const note = document.createElement("div");
            note.className = "diff-file-note";
            note.textContent = "Diff omitted (file too large).";
            card.append(note);
          } else if (!file.patch) {
            const note = document.createElement("div");
            note.className = "diff-file-note";
            note.textContent = "No text changes.";
            card.append(note);
          } else {
            const lines = getParsedDiffLines(file, cardKey);
            const wrap = document.createElement("div");
            wrap.className = "diff-patch-wrap";
            const selLo =
              diffSelection?.cardKey === cardKey
                ? Math.min(diffSelection.anchorIndex, diffSelection.endIndex)
                : -1;
            const selHi =
              diffSelection?.cardKey === cardKey
                ? Math.max(diffSelection.anchorIndex, diffSelection.endIndex)
                : -1;
            if (selLo >= 0 && selHi >= 0) {
              diffHighlightedRange = { cardKey, lo: selLo, hi: selHi };
            }

            for (const line of lines) {
              if (line.kind === "meta") {
                const row = document.createElement("div");
                row.className = "diff-line meta";
                row.textContent = line.text;
                wrap.append(row);
              } else if (line.kind === "hunk") {
                const row = document.createElement("div");
                row.className = "diff-line hunk";
                const hText = document.createElement("span");
                hText.className = "diff-hunk-text";
                hText.textContent = line.text;
                const hBtn = document.createElement("button");
                hBtn.type = "button";
                hBtn.className = "diff-hunk-btn";
                hBtn.textContent = "Review hunk";
                hBtn.onclick = () => {
                  if (isSessionReadOnly() || line.hunkIndex === null) return;
                  const target = extractHunkTarget(file.path, lines, line.hunkIndex);
                  if (!target) return;
                  const hadNotice = diffReviewNotice !== null;
                  diffSelection = null;
                  diffReviewTarget = target;
                  diffReviewCardKey = cardKey;
                  diffReviewNotice = null;
                  if (hadNotice) renderDiffPanel();
                  else syncDiffSelectionUi();
                  document.getElementById("diff-review-input")?.focus();
                };
                row.append(hText);
                if (!isSessionReadOnly()) row.append(hBtn);
                wrap.append(row);
              } else {
                const isSelected = selLo >= 0 && line.index >= selLo && line.index <= selHi;
                const row = document.createElement("div");
                row.className = `diff-line ${line.kind}${isSelected ? " selected" : ""}`;
                lineRows.set(line.index, row);
                const oldEl = document.createElement("span");
                oldEl.className = "diff-ln-num";
                oldEl.textContent = line.oldLine !== null ? String(line.oldLine) : "";
                const newEl = document.createElement("span");
                newEl.className = "diff-ln-num";
                newEl.textContent = line.newLine !== null ? String(line.newLine) : "";
                const codeEl = document.createElement("span");
                codeEl.className = "diff-ln-code";
                codeEl.textContent = line.text;
                row.append(oldEl, newEl, codeEl);
                if (isSelectableDiffLine(line) && !isSessionReadOnly()) {
                  row.onclick = (e) => {
                    if (e.shiftKey && diffSelection && diffSelection.cardKey === cardKey) {
                      diffSelection = {
                        cardKey,
                        filePath: file.path,
                        anchorIndex: diffSelection.anchorIndex,
                        endIndex: line.index,
                      };
                    } else if (
                      diffSelection &&
                      diffSelection.cardKey === cardKey &&
                      diffSelection.anchorIndex === line.index &&
                      diffSelection.endIndex === line.index &&
                      diffReviewTarget?.kind === "lineRange" &&
                      diffReviewCardKey === cardKey
                    ) {
                      diffSelection = null;
                      diffReviewTarget = null;
                      diffReviewCardKey = null;
                      syncDiffSelectionUi();
                      return;
                    } else {
                      diffSelection = {
                        cardKey,
                        filePath: file.path,
                        anchorIndex: line.index,
                        endIndex: line.index,
                      };
                    }
                    const hadNotice = diffReviewNotice !== null;
                    diffReviewTarget = buildLineRangeTarget(
                      file.path,
                      lines,
                      diffSelection.anchorIndex,
                      diffSelection.endIndex,
                    );
                    diffReviewCardKey = cardKey;
                    diffReviewNotice = null;
                    if (hadNotice) renderDiffPanel();
                    else syncDiffSelectionUi();
                    document.getElementById("diff-review-input")?.focus();
                  };
                }
                wrap.append(row);
              }
            }
            card.append(wrap);
          }
        }

        if (!isSessionReadOnly() && diffReviewTarget && diffReviewCardKey === cardKey) {
          const built = buildDiffComposer(diffReviewTarget);
          card.append(built.el);
          diffActiveComposer = { cardKey, ...built };
        }

        body.append(card);
      }
    }
  }

  panel.append(body);
  body.scrollTop = prevScrollTop;

  if (restoreReviewInput) {
    const ta = document.getElementById("diff-review-input") as HTMLTextAreaElement | null;
    if (ta) {
      ta.focus();
      if (restoreReviewInput.start !== null && restoreReviewInput.end !== null) {
        ta.setSelectionRange(restoreReviewInput.start, restoreReviewInput.end);
      }
    }
  }
}

/** After a reconnect: the node may serve a newer bundle (the daemon was upgraded). */
async function newBundle(): Promise<boolean> {
  const ours = document.querySelector<HTMLScriptElement>("script[type=module]")?.getAttribute("src") ?? null;
  return checkNewBundle(shareBootstrap.isShare || irohBootstrap.kind !== "none", ours);
}

async function loadPanes() {
  const epoch = connEpoch;
  loadingPanesEpoch = epoch;
  panesReceivedDuringLoad = new Map();
  try {
    const prevInfos = new Map(infos);
    const r = (await conn.request("ListPanes")) as { Panes?: PaneInfo[] };
    if (connEpoch !== epoch) return;
    infos.clear();
    for (const p of r.Panes ?? []) {
      infos.set(p.id, p);
      if (p.size) {
        paneDaemonSizes.set(p.id, { cols: p.size.cols, rows: p.size.rows });
      }
    }
    for (const [id, p] of panesReceivedDuringLoad) {
      infos.set(id, p);
      if (p.size) {
        paneDaemonSizes.set(id, { cols: p.size.cols, rows: p.size.rows });
      }
    }
    loadingPanesEpoch = null;
    panesReceivedDuringLoad = new Map();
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
      diffQueue.onPaneStatusChanged(
        p.id,
        prevInfos.get(p.id)?.agent?.status,
        p.agent?.status,
        p,
        sendAgentPromptToDaemon,
      );
      if (isPaneAlive(p) && p.agent?.permission != null) {
        notices = ensurePanePermissionNotice(notices, p);
        hydratePendingPromptIfNeeded(p.id, p.agent.permission);
      }
      if (!isPaneAlive(p) || p.agent?.status !== "Working") {
        interruptBusyPanes.delete(p.id);
        interruptErrors.delete(p.id);
      }
    }
    renderNotices();
    renderWorkingAgents();
    renderProgramStatus();
    syncDiffToggle();
    syncPermissionsToggle();
    if (todoDrawerOpen && inspectorTab === "diff") scheduleDiffRefresh(0);
    else if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
  } catch {
    // Shown as a closed connection.
  } finally {
    if (loadingPanesEpoch === epoch) {
      loadingPanesEpoch = null;
      panesReceivedDuringLoad = new Map();
    }
  }
}

function applyLoadedLayout(parsed: RawLayout | null) {
  let next: Tab[] = parsed ? tabsOf(parsed) : [];
  if (next.length === 0) {
    next = [...infos.values()].map((p) => ({ workspace: "Panes", root: { type: "pane", id: p.id }, focused: p.id }));
  }
  const current = tabs[selected];
  tabs = next;
  tabInspector.reconcile(tabs);
  const keep = current ? tabs.findIndex((t) => t.root && leaves(t.root).includes(current.focused)) : -1;
  selected = keep >= 0 ? keep : Math.min(selected, Math.max(tabs.length - 1, 0));
  renderTabs();
  showTab();
  syncCockpitBar();
}

async function loadLayout() {
  if (dividerDragging) return;
  const epoch = connEpoch;
  let parsed: RawLayout | null = null;
  try {
    if (capLayoutSync) {
      const r = (await conn.request("GetLayoutVersioned")) as {
        LayoutVersioned?: { json?: string | null; rev: number };
      };
      if (r?.LayoutVersioned) {
        layoutRev = r.LayoutVersioned.rev;
        parsed = r.LayoutVersioned.json ? (JSON.parse(r.LayoutVersioned.json) as RawLayout) : null;
      }
    } else {
      const r = (await conn.request("GetLayout")) as { Layout?: string | null };
      if (r.Layout) parsed = JSON.parse(r.Layout) as RawLayout;
    }
  } catch {
    // No saved layout: one tab per pane.
  }
  if (connEpoch !== epoch || !conn.open || !compatible) return;
  rawLayout = parsed;
  applyLoadedLayout(parsed);
}

const STATUS_RANK: Record<string, number> = { NeedsInput: 4, Error: 3, Working: 2, Done: 1, Idle: 0 };
const statusClass = (s: string) => s.replace(/[A-Z]/g, (c, i) => (i ? "-" : "") + c.toLowerCase());

function tabTitleFor(t: Tab, infoMap: Map<number, PaneInfo>): string {
  return t.title || infoMap.get(t.focused)?.title || infoMap.get(leaves(t.root)[0])?.title || "Terminal";
}

function tabTitle(t: Tab): string {
  return tabTitleFor(t, infos);
}

export function tabsRenderSignature(
  tabList: readonly Tab[],
  selectedIdx: number,
  infoMap: Map<number, PaneInfo>,
  todos: TodoClientStore = todoStore,
  widgets: WidgetClientStore = widgetStore,
): string {
  const rows: unknown[] = [selectedIdx];
  for (let i = 0; i < tabList.length; i++) {
    const t = tabList[i];
    const paneIds = leaves(t.root);
    const state = tabAgentState(t, infoMap);
    let metaText = "";
    if (state.lead) {
      const metaParts: string[] = [];
      if (state.blockedKind) {
        const label = blockedKindLabel(state.blockedKind);
        if (label) metaParts.push(label);
      }
      const pct = clampProgress(state.lead.progress);
      if (pct !== null) metaParts.push(`${pct}%`);
      metaText = metaParts.join(" · ");
    } else {
      const todo = todos.summaryForPanes(paneIds);
      if (todo && todo.total > 0) metaText = `✓ ${todo.done}/${todo.total}`;
    }
    const badges = widgets.badgesForTab(paneIds, "sidebar");
    rows.push([
      t.workspace,
      tabTitleFor(t, infoMap),
      tabDotClassName(state),
      metaText,
      state.tooltip,
      badges.map((b) => [b.plugin, b.id, b.tone, b.icon ?? null, b.text, b.tooltip ?? null]),
    ]);
  }
  return JSON.stringify(rows);
}

export function workingAgentsRenderSignature(
  infoMap: Map<number, PaneInfo>,
  interruptCap: boolean,
  readOnly: boolean,
  busyPanes: ReadonlySet<number>,
  errors: ReadonlyMap<number, string>,
): string {
  if (!interruptCap) return "off";
  const rows: unknown[] = [readOnly];
  for (const p of infoMap.values()) {
    if (!isPaneAlive(p)) continue;
    const isWorking = p.agent?.status === "Working";
    const err = errors.get(p.id) ?? "";
    if (!isWorking && !err) continue;
    rows.push([
      p.id,
      p.agent?.name ?? null,
      p.agent?.status ?? null,
      p.title ?? null,
      busyPanes.has(p.id),
      err,
    ]);
  }
  return rows.length === 1 ? "empty" : JSON.stringify(rows);
}

function renderTabs() {
  const sig = tabsRenderSignature(tabs, selected, infos, todoStore, widgetStore);
  if (sig === lastTabsSignature) return;
  lastTabsSignature = sig;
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
    const paneIds = leaves(t.root);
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
      const todo = todoStore.summaryForPanes(paneIds);
      if (todo && todo.total > 0) {
        const meta = document.createElement("span");
        meta.className = "tab-meta";
        meta.textContent = `✓ ${todo.done}/${todo.total}`;
        b.append(meta);
      }
    }
    if (state.tooltip) b.title = state.tooltip;
    const paneBadges = widgetStore.badgesForTab(paneIds, "sidebar");
    if (paneBadges.length > 0) {
      const badgeRow = document.createElement("span");
      badgeRow.className = "tab-widget-badges";
      badgeRow.append(...paneBadges.map(renderBadgePill));
      b.append(badgeRow);
    }
    b.onclick = () => {
      selected = i;
      renderTabs();
      showTab();
      syncCockpitBar();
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
  const sig =
    records.length === 0
      ? "empty"
      : JSON.stringify([
          focusedPane,
          records.map((r) => [
            r.id,
            r.app ?? null,
            r.state,
            r.kind ?? null,
            clampProgress(r.progress),
            programDisplayText(r) ?? null,
          ]),
        ]);
  if (sig === lastProgramStatusSignature) return;
  lastProgramStatusSignature = sig;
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
    if (pill) {
      pill.remove();
      syncPaneHeaderBadges(pane, paneEl);
    }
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
    syncPaneHeaderBadges(pane, paneEl);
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
    hideFlowOverlay(existingView, flowSyncHosts());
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
    readOnly: () => isSessionReadOnly(),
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
  if (!compatible || !conn.open) return;
  const tab = tabs[selected];
  const zoomed = effectiveZoomedPane(tab, selected);
  const incomingPane = resolveEffectiveTabPane(tab, zoomed);
  const inspectorChanged = loadActiveTabInspector(tab, incomingPane);
  const rects = new Map<number, Rect>();
  const remote: Rect[] = [];
  const pluginBlocks: PlacedPluginBlock[] = [];
  const box = panesEl.getBoundingClientRect();
  if (tab && zoomed !== null) {
    rects.set(zoomed, { x: 0, y: 0, w: box.width, h: box.height });
  } else if (tab) {
    place(tab.root, { x: 0, y: 0, w: box.width, h: box.height }, rects, remote, pluginBlocks);
  }
  panesEl.querySelectorAll(".remote:not(.plugin-block-slot), .split-divider").forEach((e) => e.remove());
  for (const r of remote) {
    const el = document.createElement("div");
    el.className = "pane remote";
    Object.assign(el.style, { left: `${r.x}px`, top: `${r.y}px`, width: `${r.w}px`, height: `${r.h}px` });
    el.textContent = "A pane on another host: open it from that host's page.";
    panesEl.append(el);
  }
  const nextBlockSlotKeys = new Set<string>();
  for (const pb of pluginBlocks) {
    const blockHost = canonicalBlockHost(pb.node.host);
    const slotKey = `${blockHost ?? ""}\0${pb.node.id}`;
    nextBlockSlotKeys.add(slotKey);
    let slot = pluginBlockSlots.get(slotKey);
    if (!slot) {
      const el = document.createElement("div");
      el.className = "pane plugin-block-slot";
      el.dataset.blockId = pb.node.id;
      slot = { el, renderedKey: "" };
      pluginBlockSlots.set(slotKey, slot);
      panesEl.append(el);
    }
    const { el } = slot;
    Object.assign(el.style, {
      left: `${pb.rect.x}px`,
      top: `${pb.rect.y}px`,
      width: `${pb.rect.w}px`,
      height: `${pb.rect.h}px`,
    });
    const title = pb.node.title || "Plugin block";
    const live = blockHost ? undefined : pluginBlocksById.get(pb.node.id);
    // Tailscale web sessions are currently rejected by the daemon for blocks.event; fail closed.
    const canInteract = false;
    const renderedKey = blockHost
      ? `remote:${blockHost}:${title}`
      : live
        ? `live:${live.updated_seq}:${canInteract ? "rw" : "ro"}:${live.init_failed ? "err" : "ok"}`
        : pluginBlockClosedSeq.has(pb.node.id)
          ? `disconnected:${title}`
          : `waiting:${title}`;
    if (slot.renderedKey !== renderedKey) {
      const active = document.activeElement;
      let focusSelector: string | null = null;
      let selStart: number | null = null;
      let selEnd: number | null = null;
      if (active instanceof HTMLElement && el.contains(active)) {
        if (active.dataset.inputId) {
          focusSelector = `[data-input-id="${CSS.escape(active.dataset.inputId)}"]`;
          if (active instanceof HTMLInputElement) {
            selStart = active.selectionStart;
            selEnd = active.selectionEnd;
          }
        } else if (active.dataset.buttonId) {
          focusSelector = `[data-button-id="${CSS.escape(active.dataset.buttonId)}"]`;
        }
      }
      if (blockHost) {
        el.classList.add("remote");
        el.classList.remove("plugin-block-live");
        el.textContent = `${title} (${blockHost})`;
      } else if (live) {
        el.classList.remove("remote");
        el.classList.add("plugin-block-live");
        renderPluginBlock(el, live, {
          readOnly: !canInteract,
          onAction: () => {},
        });
      } else {
        el.classList.add("remote");
        el.classList.remove("plugin-block-live");
        el.textContent = pluginBlockClosedSeq.has(pb.node.id)
          ? `${title} (disconnected)`
          : title;
      }
      if (focusSelector) {
        const nextFocus = el.querySelector<HTMLElement>(focusSelector);
        if (nextFocus) {
          nextFocus.focus();
          if (nextFocus instanceof HTMLInputElement && selStart !== null && selEnd !== null) {
            try {
              nextFocus.setSelectionRange(selStart, selEnd);
            } catch {
              // Ignore selection restore failures on non-selectable inputs.
            }
          }
        }
      }
      slot.renderedKey = renderedKey;
    }
  }
  for (const [key, slot] of pluginBlockSlots) {
    if (!nextBlockSlotKeys.has(key)) {
      slot.el.remove();
      pluginBlockSlots.delete(key);
    }
  }
  if (tab && zoomed === null && !shareState.is_share && shareState.can_edit_layout && compatible) {
    const dividers = dividersOf(tab.root, { x: 0, y: 0, w: box.width, h: box.height });
    for (const div of dividers) {
      const handle = document.createElement("div");
      handle.className = `split-divider ${div.horizontal ? "horizontal" : "vertical"}`;
      handle.setAttribute("role", "separator");
      handle.setAttribute("aria-orientation", div.horizontal ? "vertical" : "horizontal");
      if (div.horizontal) {
        Object.assign(handle.style, {
          left: `${div.dividerPos}px`,
          top: `${div.rect.y}px`,
          height: `${div.rect.h}px`,
        });
      } else {
        Object.assign(handle.style, {
          left: `${div.rect.x}px`,
          top: `${div.dividerPos}px`,
          width: `${div.rect.w}px`,
        });
      }
      handle.addEventListener("pointerdown", (e) => {
        if (e.button !== 0 || shareState.is_share || dividerDragging) return;
        e.preventDefault();
        e.stopPropagation();
        dividerDragging = true;
        handle.classList.add("dragging");
        try {
          handle.setPointerCapture(e.pointerId);
        } catch {
          // Synthetic or detached pointers may fail capture; window fallback listeners cover completion.
        }
        let latestRatio = div.ratio;
        let finished = false;
        const previewAt = (clientX: number, clientY: number) => {
          const curBox = panesEl.getBoundingClientRect();
          const lx = clientX - curBox.left;
          const ly = clientY - curBox.top;
          latestRatio = dividerRatioFromPointer(div.dir, div.rect, lx, ly);
          const pos = div.horizontal
            ? div.rect.x + Math.round(div.rect.w * (div.dir === "left" ? 1 - latestRatio : latestRatio))
            : div.rect.y + Math.round(div.rect.h * (div.dir === "up" ? 1 - latestRatio : latestRatio));
          if (div.horizontal) handle.style.left = `${pos}px`;
          else handle.style.top = `${pos}px`;
          const base = rawLayout ?? synthesizeLayout([...infos.keys()], focusedPane);
          const previewLayout = resizeDivider(base, div.anchorPane, div.path, latestRatio);
          const previewTabs = tabsOf(previewLayout);
          const previewTab = previewTabs[selected] ?? tab;
          const pRects = new Map<number, Rect>();
          place(previewTab.root, { x: 0, y: 0, w: curBox.width, h: curBox.height }, pRects, []);
          for (const [pId, pr] of pRects) {
            const pv = views.get(pId);
            if (pv && !pv.hidden) {
              Object.assign(pv.el.style, { left: `${pr.x}px`, top: `${pr.y}px`, width: `${pr.w}px`, height: `${pr.h}px` });
            }
            const pc = chatControllers.get(pId);
            if (pc) {
              Object.assign(pc.host.style, { left: `${pr.x}px`, top: `${pr.y}px`, width: `${pr.w}px`, height: `${pr.h}px` });
            }
          }
        };
        const finishDrag = (commit: boolean) => {
          if (finished) return;
          finished = true;
          handle.classList.remove("dragging");
          dividerDragging = false;
          handle.removeEventListener("pointermove", onMove);
          handle.removeEventListener("pointerup", onUp);
          handle.removeEventListener("pointercancel", onCancel);
          handle.removeEventListener("lostpointercapture", onLostCapture);
          removeEventListener("pointerup", onWinUp);
          removeEventListener("pointercancel", onWinCancel);
          removeEventListener("blur", onWinBlur);
          try {
            if (handle.hasPointerCapture?.(e.pointerId)) handle.releasePointerCapture(e.pointerId);
          } catch {
            // Capture already released.
          }
          if (commit) {
            const finalRatio = latestRatio;
            void commitLayout((base) => resizeDivider(base, div.anchorPane, div.path, finalRatio)).catch((err) => {
              banner(err instanceof Error ? err.message : String(err));
            });
          } else if (compatible) {
            showTab();
          }
        };
        const onMove = (ev: PointerEvent) => {
          if (ev.pointerId === e.pointerId) previewAt(ev.clientX, ev.clientY);
        };
        const onUp = (ev: PointerEvent) => {
          if (ev.pointerId !== e.pointerId) return;
          previewAt(ev.clientX, ev.clientY);
          finishDrag(true);
        };
        const onWinUp = (ev: PointerEvent) => {
          if (ev.pointerId !== e.pointerId) return;
          previewAt(ev.clientX, ev.clientY);
          finishDrag(true);
        };
        const onCancel = () => finishDrag(false);
        const onLostCapture = () => finishDrag(false);
        const onWinCancel = (ev: PointerEvent) => {
          if (ev.pointerId === e.pointerId) finishDrag(false);
        };
        const onWinBlur = () => finishDrag(false);
        handle.addEventListener("pointermove", onMove);
        handle.addEventListener("pointerup", onUp);
        handle.addEventListener("pointercancel", onCancel);
        handle.addEventListener("lostpointercapture", onLostCapture);
        addEventListener("pointerup", onWinUp);
        addEventListener("pointercancel", onWinCancel);
        addEventListener("blur", onWinBlur);
      });
      panesEl.append(handle);
    }
  }
  for (const [pane, v] of views) {
    if (chatPanes.has(pane)) {
      unsubscribeGrace.cancel(pane);
      conn.with((c) => c.unsubscribe(pane));
      hideFlowOverlay(v, flowSyncHosts());
      v.el.remove();
      views.delete(pane);
      dirty.delete(pane);
      continue;
    }
    if (!rects.has(pane) && !v.hidden) {
      v.hidden = true;
      hideFlowOverlayForTab(v, flowSyncHosts());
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
  const ro = isSessionReadOnly();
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
      syncPaneHeaderBadges(pane, entry.host);
      syncPanePresence(pane);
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
      v = { view, el, cols: 0, rows: 0, hidden: false, paneId: pane };
      views.set(pane, v);
      conn.with((c) => c.subscribe(pane, cols, rows, Math.round(cw / dpr), Math.round(ch / dpr)));
    } else {
      if (v.hidden) {
        v.hidden = false;
        panesEl.append(v.el);
        dirty.add(pane);
        queueFrame();
      }
      if (!ro && (v.cols !== cols || v.rows !== rows)) {
        conn.with((c) => c.resize(pane, cols, rows, Math.round(cw / dpr), Math.round(ch / dpr)));
      }
    }
    v.cols = cols;
    v.rows = rows;
    syncPaneChatToggle(pane, v.el);
    syncPaneHeaderBadges(pane, v.el);
    syncPanePresence(pane);
    Object.assign(v.el.style, { left: `${r.x}px`, top: `${r.y}px`, width: `${r.w}px`, height: `${r.h}px` });
    if (v.flowOverlay || v.flowOutsidePill) {
      syncWebFlowOverlay(
        v,
        v.flowRows ?? rows,
        v.flowLiveSeqs ?? [],
        v.flowCards ?? [],
        false,
        v.flowCursorY,
        v.flowCursorH,
      );
    }
  }
  const want = incomingPane !== null && rects.has(incomingPane) ? incomingPane : [...rects.keys()][0];
  if (want !== undefined && want !== focusedPane) {
    focusPane(want);
  } else if (want !== undefined) {
    syncInspectorChrome();
    if (inspectorChanged && todoDrawerOpen) {
      if (inspectorTab === "tasks") renderTodoDrawer();
      else if (inspectorTab === "diff") {
        renderDiffPanel();
        scheduleDiffRefresh(0);
      } else if (inspectorTab === "permissions") renderPermissionsPanel();
      else renderPluginInspectorPanel();
    }
  }
  if (want === undefined) {
    focusedPane = null;
    syncCopyModeUi(null);
    renderProgramStatus();
    syncDiffToggle();
    syncPermissionsToggle();
    reconcileActivePluginPanel(false);
    syncInspectorChrome();
    if (todoDrawerOpen && inspectorTab === "diff") renderDiffPanel();
    else if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    else if (todoDrawerOpen && inspectorTab === "plugin") renderPluginInspectorPanel();
  }
  syncCockpitBar();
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
  syncDiffToggle();
  syncPermissionsToggle();
  syncCockpitBar();
  reconcileActivePluginPanel(true);
  syncInspectorChrome();
  if (todoDrawerOpen) {
    if (inspectorTab === "tasks") renderTodoDrawer();
    else if (inspectorTab === "permissions") renderPermissionsPanel();
    else if (inspectorTab === "plugin") renderPluginInspectorPanel();
    else {
      diffCommitsOpen = false;
      diffSelection = null;
      diffReviewTarget = null;
      diffReviewCardKey = null;
      diffReviewNotice = null;
      renderDiffPanel();
      scheduleDiffRefresh(0, true);
    }
  }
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
    // Read layout once before mutating any pane or input styles to avoid forced synchronous reflow.
    const focusedBox =
      focusedPane !== null && dirty.has(focusedPane)
        ? (views.get(focusedPane)?.el.getBoundingClientRect() ?? null)
        : null;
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
      if (v.lastBg !== meta.colors.background) {
        v.lastBg = meta.colors.background;
        v.el.style.backgroundColor = cssColor(meta.colors.background);
      }
      const cursorRect = v.view.cursorRect();
      const isAltScreen = (meta.modes & TERM_MODE_ALT_SCREEN) !== 0;
      const attachRev = meta.attach_rev ?? 0;
      const flowGen = meta.flow_generation ?? 0;
      applyFlowFrameUpdate(
        v,
        meta.rows,
        isAltScreen,
        attachRev,
        flowGen,
        cursorRect.y,
        cursorRect.h,
        `${Math.max(10, metrics.size - 1)}px ${metrics.family}`,
        () => (!isAltScreen && flowGen > 0 ? conn.client?.flow_cards(pane) : undefined),
        flowSyncHosts(),
      );
      if (copyStates.has(pane)) {
        const raw = conn.client?.copy_mode_state(pane);
        if (raw) copyStates.set(pane, JSON.parse(raw) as CopyModeSnapshot);
        else copyStates.delete(pane);
        syncCopyModeUi(focusedPane);
      }
      if (pane === focusedPane) {
        if (focusedBox) {
          const c = v.view.cursorRect();
          input.place(focusedBox.left + c.x, focusedBox.top + c.y, c.h);
        }
        if (meta.title && document.title !== meta.title) document.title = meta.title;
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
    const prevStatus = infos.get(p.id)?.agent?.status;
    const known = infos.has(p.id);
    infos.set(p.id, p);
    if (loadingPanesEpoch === connEpoch) {
      panesReceivedDuringLoad.set(p.id, p);
    }
    if (p.size) {
      paneDaemonSizes.set(p.id, { cols: p.size.cols, rows: p.size.rows });
    }
    diffQueue.onPaneStatusChanged(p.id, prevStatus, p.agent?.status, p, sendAgentPromptToDaemon);
    if (chatPanes.has(p.id) && !isAgentChatSupported(p, daemonCapabilities)) {
      togglePaneChat(p.id);
    } else {
      chatControllers.get(p.id)?.ctrl.updatePaneInfo(p);
    }
    const v = views.get(p.id);
    if (v) syncPaneChatToggle(p.id, v.el);
    const synced = applyPaneInfoToNotices(notices, p);
    notices = synced.notices;
    if (!isPaneAlive(p) || p.agent?.permission == null) {
      promptHydrations.clearPane(p.id);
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
    if (synced.changed) {
      renderNotices();
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    }
    renderWorkingAgents();
    // A pane new to this page: with no saved layout (no desktop app) it is a tab of its own.
    if (!known && !tabs.some((t) => leaves(t.root).includes(p.id))) void loadLayout();
    else {
      renderTabs();
      if (p.id === focusedPane) {
        renderProgramStatus();
        syncDiffToggle();
        if (todoDrawerOpen && inspectorTab === "diff") {
          scheduleDiffRefresh(180);
        }
      }
    }
  } else if (ev.PaneExited) {
    const exitedPane = ev.PaneExited.pane as number;
    const exitedInfo = infos.get(exitedPane);
    if (exitedInfo) {
      infos.set(exitedPane, { ...exitedInfo, alive: false });
    }
    promptHydrations.clearPane(exitedPane);
    interruptBusyPanes.delete(exitedPane);
    interruptErrors.delete(exitedPane);
    const nextNotices = withdrawExitedPaneNotices(notices, exitedPane);
    const noticesChanged = noticesRenderSignature(nextNotices) !== noticesRenderSignature(notices);
    notices = nextNotices;
    if (noticesChanged) {
      renderNotices();
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    }
    renderWorkingAgents();
    renderTabs();
    if (exitedPane === focusedPane) renderProgramStatus();
  } else if (ev.PaneClosed) {
    const closedPane = ev.PaneClosed.pane as number;
    panePresence.delete(closedPane);
    paneDaemonSizes.delete(closedPane);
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
      hideFlowOverlay(closedView, flowSyncHosts());
      closedView.el.remove();
      views.delete(closedPane);
    }
    if (findPane === closedPane) closeFindBar(false);
    infos.delete(closedPane);
    promptHydrations.clearPane(closedPane);
    diffQueue.clearPane(closedPane);
    if (diffCommitsPane === closedPane) {
      diffCommitsPane = null;
      diffCommits = [];
      diffCommitsOpen = false;
    }
    interruptBusyPanes.delete(closedPane);
    interruptErrors.delete(closedPane);
    const nextNotices = notices.filter((x) => x.pane !== closedPane);
    const noticesChanged = noticesRenderSignature(nextNotices) !== noticesRenderSignature(notices);
    notices = nextNotices;
    if (noticesChanged) {
      renderNotices();
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    }
    renderWorkingAgents();
    if (closedPane === focusedPane) {
      renderProgramStatus();
      diffSubmitGuard.reset();
      diffData = null;
      diffError = null;
      diffSelection = null;
      diffReviewTarget = null;
      diffReviewCardKey = null;
      syncDiffToggle();
      if (todoDrawerOpen && inspectorTab === "diff") renderDiffPanel();
    }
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
    syncPermissionsToggle();
    if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    if (document.visibilityState !== "visible" && "Notification" in window && Notification.permission === "granted") {
      new Notification(n.title, { body: n.body, tag: `thurm-${n.pane}` });
    }
  } else if (ev.PaneRead) {
    const readPane = ev.PaneRead.pane as number;
    const nextNotices = withdrawPaneReadNotices(notices, readPane, infos.get(readPane)?.agent?.permission ?? null);
    if (noticesRenderSignature(nextNotices) !== noticesRenderSignature(notices)) {
      notices = nextNotices;
      renderNotices();
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    } else {
      notices = nextNotices;
    }
  } else if (ev.TodoChanged) {
    todoStore.applyChanged(ev.TodoChanged.list, ev.TodoChanged.state ?? null);
    syncTodoToggle();
    renderTabs();
    renderTodoDrawer();
  } else if (ev.PanePresence) {
    const pp = ev.PanePresence as { pane: number; peers: PeerPresence[] };
    panePresence.set(pp.pane, pp.peers ?? []);
    syncPanePresence(pp.pane);
  } else if (ev.ShareControlUpdated) {
    const upd = ev.ShareControlUpdated as {
      share_id: string;
      peer_id: number;
      interactive: boolean;
      approved_by_host: boolean;
    };
    if (shareState.is_share && shareState.peer_id > 0 && shareState.peer_id === upd.peer_id) {
      applyShareSessionState({
        ...shareState,
        interactive: upd.interactive,
        control_requested: false,
      });
      if (compatible) showTab();
    }
  } else if (ev.ShareRevoked) {
    const rev = ev.ShareRevoked as { share_id?: string; reason?: string };
    shareTerminalError = true;
    stopShareCountdown();
    banner(`Share ended: ${rev.reason || "share revoked"}`);
    conn.stopReconnect();
    conn.disconnect();
  } else if (ev.ClipboardStore) {
    // OSC 52 copy, allowed by the host's osc52 setting before it got here.
    void osc52.handleStore(ev.ClipboardStore.text);
  } else if (ev.ClipboardRequest) {
    // A page never hands the clipboard to a program unasked.
    void conn.request({ ClipboardReply: { pane: ev.ClipboardRequest.pane, text: "" } }).catch(() => {});
  } else if (ev.Ext && typeof ev.Ext === "object") {
    if (ev.Ext.name === "ui.widgets_changed") {
      void loadWidgets();
    } else if (ev.Ext.name === "block_updated") {
      try {
        const raw = typeof ev.Ext.payload === "string" ? JSON.parse(ev.Ext.payload) : ev.Ext.payload;
        const decoded = decodeBlockInfo(raw);
        if (decoded && decoded.id) {
          const closedSeq = pluginBlockClosedSeq.get(decoded.id);
          if (closedSeq !== undefined && closedSeq >= decoded.updated_seq) return;
          const prev = pluginBlocksById.get(decoded.id);
          if (!prev || decoded.updated_seq >= prev.updated_seq) {
            pluginBlocksById.set(decoded.id, decoded);
            pluginBlockLastNoticeGen.set(decoded.id, ++pluginBlockNoticeGen);
            showTab();
          }
        }
      } catch {
        // Ignore malformed notice payloads.
      }
    } else if (ev.Ext.name === "block_closed") {
      try {
        const raw = typeof ev.Ext.payload === "string" ? JSON.parse(ev.Ext.payload) : ev.Ext.payload;
        if (raw && typeof raw.id === "string") {
          const prev = pluginBlocksById.get(raw.id);
          const closeSeq = typeof raw.seq === "number" ? raw.seq : undefined;
          if (prev && closeSeq !== undefined && closeSeq < prev.updated_seq) return;
          if (closeSeq !== undefined) {
            const prevClosed = pluginBlockClosedSeq.get(raw.id);
            if (prevClosed === undefined || closeSeq > prevClosed) {
              pluginBlockClosedSeq.set(raw.id, closeSeq);
            }
          }
          // Evict live content for both permanent closes and plugin reloads (`reloading: true`)
          // without deleting the saved LayoutNode; a newer block_updated restores live content.
          pluginBlocksById.delete(raw.id);
          pluginBlockLastNoticeGen.set(raw.id, ++pluginBlockNoticeGen);
          showTab();
        }
      } catch {
        // Ignore malformed notice payloads.
      }
    }
  }
}

function hydratePendingPromptIfNeeded(pane: number, promptId: number) {
  void hydratePendingPrompt(pane, promptId, {
    capPendingPrompt,
    tracker: promptHydrations,
    getEpoch: () => connEpoch,
    getNotices: () => notices,
    setNotices: (next) => {
      notices = next;
    },
    getPaneInfo: (id) => infos.get(id),
    requestPendingPrompt: (id) =>
      conn.request({ GetPendingPrompt: { pane: id } }) as Promise<{ PendingPrompt?: PendingPromptPayload | null }>,
    renderNotices: () => renderNotices(),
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
  if (isSessionReadOnly() || n.permission === null || n.busy) return;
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
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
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
      syncPermissionsToggle();
      if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
    });
}

function interruptWorkingPane(pane: number) {
  if (isSessionReadOnly() || interruptBusyPanes.has(pane)) return;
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
  const sig = workingAgentsRenderSignature(
    infos,
    capAgentInterrupt,
    isSessionReadOnly(),
    interruptBusyPanes,
    interruptErrors,
  );
  if (sig === lastWorkingAgentsSignature) return;
  lastWorkingAgentsSignature = sig;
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
    btn.disabled = isSessionReadOnly() || interruptBusyPanes.has(p.id) || p.agent?.status !== "Working";
    btn.hidden = isSessionReadOnly();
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
        readOnly: isSessionReadOnly(),
        onFocusPane: focusNoticePane,
        onAnswer: answerNoticePermission,
        onToggleReason: (notice, open) => {
          notice.reasonOpen = open;
          if (!open) notice.error = null;
          renderNotices(open ? notice.pane : undefined);
          if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
        },
        onValidationError: (notice, error) => {
          notice.error = error;
          renderNotices(notice.reasonOpen ? notice.pane : undefined);
          if (todoDrawerOpen && inspectorTab === "permissions") renderPermissionsPanel();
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

let shareTerminalError = false;
let irohBootstrap: IrohHashParseResult = { kind: "none" };
let irohLocalEndpointId: string | null = null;
let irohAuthRequired = false;
let irohTabConflict = false;

function syncIrohBanner(state: IrohBannerState) {
  const el = document.getElementById("iroh-banner");
  const liveRegionEl = document.getElementById("iroh-live-status");
  renderIrohBanner(el, state, {
    liveRegionEl,
    onCopyCommand: (cmd) => {
      if (!navigator.clipboard?.writeText) {
        banner("Select and copy the authorize command from the banner.");
        return;
      }
      void navigator.clipboard.writeText(cmd).then(
        () => banner("Copied authorize command."),
        () => banner("Select and copy the authorize command from the banner."),
      );
    },
    onRetry: () => {
      irohAuthRequired = false;
      irohTabConflict = false;
      if (irohBootstrap.kind === "valid") {
        syncIrohBanner({
          kind: "connecting",
          targetEndpointId: irohBootstrap.target.endpointId,
          localEndpointId: irohLocalEndpointId,
          detail: "Reconnecting…",
        });
        conn.connect({ resetStopped: true });
      }
    },
  });
}

async function main() {
  shareBootstrap = parseShareUrl(location, history);
  irohBootstrap = shareBootstrap.isShare ? { kind: "none" } : parseIrohHash(location.hash);
  if (!shareBootstrap.isShare) {
    // Register hashchange before async WASM/font startup so fragment-only daemon switches during
    // startup are never missed.
    addEventListener("hashchange", () => {
      const next = parseIrohHash(location.hash);
      if (irohBootstrapChanged(irohBootstrap, next)) {
        conn?.disconnect();
        location.reload();
      }
    });
  }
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

  const connDeps =
    irohBootstrap.kind === "valid"
      ? (() => {
          const target = irohBootstrap.target;
          const seed = loadOrCreateBrowserSeed();
          const moduleUrl = typeof __IROH_MODULE_URL__ === "string" ? __IROH_MODULE_URL__ : "";
          return createIrohConnDeps(browserDeps, {
            target,
            seed,
            loadRuntime: createModuleIrohLoader(moduleUrl),
            onLocalEndpointId: (endpointId) => {
              irohLocalEndpointId = endpointId;
              if (!conn.open) {
                syncIrohBanner({
                  kind: irohAuthRequired ? "auth-required" : "connecting",
                  targetEndpointId: target.endpointId,
                  localEndpointId: endpointId,
                  detail: irohAuthRequired ? "unauthorized" : `Connecting to ${target.endpointId.slice(0, 12)}…`,
                });
              }
            },
            onAuthRequired: (reason) => {
              irohAuthRequired = true;
              irohTabConflict = false;
              syncIrohBanner({
                kind: "auth-required",
                targetEndpointId: target.endpointId,
                localEndpointId: irohLocalEndpointId,
                detail: reason,
              });
            },
            onTabConflict: (reason) => {
              irohTabConflict = true;
              irohAuthRequired = false;
              syncIrohBanner({
                kind: "tab-conflict",
                targetEndpointId: target.endpointId,
                localEndpointId: irohLocalEndpointId,
                detail: reason,
              });
            },
          });
        })()
      : {
          ...browserDeps,
          url: () => buildWebSocketUrl(browserDeps.url(), shareBootstrap.isShare ? shareBootstrap.shareId : null),
        };

  conn = new Conn(incoming, (state, detail) => {
    if (state === "connected") {
      sessions++;
      irohAuthRequired = false;
      irohTabConflict = false;
      if (irohBootstrap.kind === "valid") {
        syncIrohBanner({ kind: "hidden" });
      }
    } else if (state === "connecting" && irohBootstrap.kind === "valid") {
      syncIrohBanner({
        kind: "connecting",
        targetEndpointId: irohBootstrap.target.endpointId,
        localEndpointId: irohLocalEndpointId,
        detail: `Connecting to ${irohBootstrap.target.endpointId.slice(0, 12)}…`,
      });
    }
    const s = $("status");
    s.textContent = state === "connected" ? "connected" : state === "connecting" ? "connecting" : `offline${detail ? ` (${detail})` : ""}`;
    s.className = `status ${state === "connected" ? "ok" : state === "closed" ? "error" : ""}`;
    if (state === "closed") {
      if (irohBootstrap.kind === "valid") {
        syncIrohBanner({
          kind: irohTabConflict ? "tab-conflict" : irohAuthRequired ? "auth-required" : "error",
          targetEndpointId: irohBootstrap.target.endpointId,
          localEndpointId: irohLocalEndpointId,
          detail: detail || "Iroh connection closed.",
        });
      }
      // A new session subscribes again, and focuses again.
      unsubscribeGrace.cancelAll();
      copyStates.clear();
      closeFindBar(false);
      osc52.clear();
      for (const [pane, v] of views) {
        hideFlowOverlay(v, flowSyncHosts());
        v.el.remove();
        views.delete(pane);
      }
      for (const [pane, entry] of chatControllers) {
        entry.ctrl.dispose(false);
        entry.host.remove();
        chatControllers.delete(pane);
      }
      panesEl.querySelectorAll(".remote, .plugin-block-slot, .split-divider").forEach((e) => e.remove());
      mediaBlobCache.revokeAll();
      connEpoch++;
      promptHydrations.clearAll();
      interruptBusyPanes.clear();
      interruptErrors.clear();
      daemonCapabilities = [];
      capPendingPrompt = false;
      capPermissionActions = false;
      capAgentInterrupt = false;
      capShare = false;
      capPresence = false;
      capLayoutSync = false;
      capUndoClose = false;
      capIdempotency = false;
      permissionsSupported = false;
      todoSupported = false;
      gitDiffSupported = false;
      gitDiffScopesSupported = false;
      rawLayout = null;
      layoutRev = 0;
      compatible = false;
      dirty.clear();
      infos.clear();
      tabs = [];
      selected = 0;
      loadingPanesEpoch = null;
      panesReceivedDuringLoad = new Map();
      dividerDragging = false;
      localZoomByTab.clear();
      panePresence.clear();
      paneDaemonSizes.clear();
      lastPresenceSent = null;
      shareControlBusy = false;
      shareControlError = null;
      stopShareCountdown();
      shareState = defaultOwnerShareState();
      syncShareBanner();
      syncCockpitBar();
      clearTimeout(diffRefreshTimer);
      diffGeneration++;
      diffCommitsGeneration++;
      diffLoading = false;
      diffCommitsLoading = false;
      diffData = null;
      diffError = null;
      diffCommits = [];
      diffCommitsOpen = false;
      diffQueue.onDisconnected();
      diffSubmitGuard.reset();
      notices = notices.filter((n) => n.permission === null);
      renderNotices();
      renderWorkingAgents();
      focusedPane = null;
      syncCopyModeUi(null);
      todoStore.clear();
      widgetStore.clear();
      widgetFetchGen++;
      pluginBlocksFetchGen++;
      pluginBlockNoticeGen = 0;
      pluginBlocksById.clear();
      pluginBlockClosedSeq.clear();
      pluginBlockLastNoticeGen.clear();
      pluginBlockSlots.clear();
      widgetRefreshInFlight = false;
      widgetRefreshPending = false;
      activePluginPanelKey = null;
      todoPinnedList = null;
      inspectorTab = "tasks";
      tabInspector.clear();
      widgetBusyButtons.clear();
      widgetPanelErrors.clear();
      todoDrawerOpen = false;
      renderGlobalBadges();
      renderTabs();
      syncInspectorChrome();
      renderProgramStatus();
      renderTodoDrawer();
      renderDiffPanel();
      renderPermissionsPanel();
      renderPluginInspectorPanel();
    }
  }, connDeps);
  input = new Input(conn, {
    target: () => {
      if (focusedPane === null || chatPanes.has(focusedPane)) return null;
      const v = views.get(focusedPane);
      return v ? { pane: focusedPane, view: v.view } : null;
    },
    onActivity: () => {},
    preedit: (text) => showPreedit(text),
    readOnly: () => isSessionReadOnly(),
    isCopyMode: (pane) => copyStates.has(pane),
    onToggleCopyMode: (pane) => toggleCopyMode(pane),
    onCopyModeResult: (pane, res) => handleCopyModeResult(pane, res),
    onOpenFind: (pane) => openFindBar(pane),
    onPointerMoveCell: (pane, col, row) => sendPresence(pane, col, row),
    onPointerLeavePane: (pane) => sendPresence(pane, null, null),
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

  $("todo-toggle").onclick = () => toggleInspectorTab("tasks");
  $("diff-toggle").onclick = () => toggleInspectorTab("diff");
  $("permissions-toggle").onclick = () => toggleInspectorTab("permissions");
  $("inspector-tab-tasks").onclick = () => setInspectorDrawer(true, "tasks");
  $("inspector-tab-diff").onclick = () => setInspectorDrawer(true, "diff");
  $("inspector-tab-permissions").onclick = () => setInspectorDrawer(true, "permissions");
  $("inspector-close").onclick = () => setInspectorDrawer(false);

  $("btn-new-tab").onclick = () => void cockpitNewTab();
  $("btn-split-left").onclick = () => void cockpitSplit("left");
  $("btn-split-right").onclick = () => void cockpitSplit("right");
  $("btn-split-up").onclick = () => void cockpitSplit("up");
  $("btn-split-down").onclick = () => void cockpitSplit("down");
  $("btn-zoom").onclick = () => void cockpitTogglePersistedZoom();
  $("btn-local-zoom").onclick = () => cockpitToggleLocalZoom();
  $("btn-close-pane").onclick = () => void cockpitClosePane();
  $("btn-undo-close").onclick = () => void cockpitUndoClose();

  if (typeof ResizeObserver !== "undefined") {
    let resizeRaf = false;
    const ro = new ResizeObserver(() => {
      if (resizeRaf) return;
      resizeRaf = true;
      requestAnimationFrame(() => {
        resizeRaf = false;
        if (compatible && !dividerDragging) showTab();
      });
    });
    ro.observe(panesEl);
  }
  $("disconnect").onclick = () => {
    if (conn.open) {
      conn.disconnect();
      $("disconnect").textContent = "Connect";
    } else if (!shareTerminalError) {
      conn.connect({ resetStopped: true });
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
    if (
      shouldVisibilityReconnect({
        visibilityState: document.visibilityState,
        open: conn.open,
        stopped: conn.isStopped(),
        shareTerminalError,
      })
    ) {
      conn.connect();
    }
  });
  // Ctrl+W (delete a word in a shell) would close the tab.
  addEventListener("beforeunload", (e) => {
    if (conn.open) e.preventDefault();
  });
  panesEl.addEventListener("pointerdown", (e) => {
    const target = e.target as HTMLElement | null;
    if (target?.closest("#find-bar, #flow-card-drawer, .chat-pane, .pane-chat-pill, .split-divider")) return;
    input.focus();
  });
  if (irohBootstrap.kind === "invalid") {
    shareTerminalError = true;
    const s = $("status");
    s.textContent = "invalid iroh link";
    s.className = "status error";
    syncIrohBanner({ kind: "invalid", error: irohBootstrap.error });
  } else {
    conn.connect();
  }
}

if (typeof document !== "undefined" && typeof window !== "undefined") {
  // For the end-to-end tests: what the page shows, without reading pixels.
  (window as any).__thurmTest = {
    text: (pane?: number) => views.get(pane ?? focusedPane ?? -1)?.view.text.join("\n") ?? "",
    focusedPane: () => focusedPane,
    panes: () => [...views.entries()].filter(([, v]) => !v.hidden).map(([id]) => id),
    tabs: () => tabs.map((t) => ({ ...t })),
    selectedTab: () => selected,
    layoutRev: () => layoutRev,
    zoomedPane: () => effectiveZoomedPane(tabs[selected], selected),
    shareState: () => ({ ...shareState }),
    isReadOnly: () => isSessionReadOnly(),
    presence: (pane?: number) => panePresence.get(pane ?? focusedPane ?? -1) ?? [],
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
