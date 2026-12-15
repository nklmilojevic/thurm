// Keyboard, IME, clipboard, links and mouse for the focused pane. Keys go to a hidden textarea
// at the cursor, so the browser's text input (layouts, dead keys, IME candidates) works as usual;
// the wasm session encodes keys like the apps do.
import type { Conn } from "./conn";
import type { CopyModeKeyResult } from "./copy-mode";
import { isLinkModifier, openSafeUrl } from "./links";
import type { PaneView } from "./render";

export const isMac = typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);

// thurm_proto::mods
const SHIFT = 1;
const ALT = 2;
const CTRL = 4;
const SUPER = 8;
const CAPS_LOCK = 64;
const NUM_LOCK = 128;

export function mods(e: KeyboardEvent | MouseEvent, mac = isMac): number {
  let m = 0;
  if (e.shiftKey) m |= SHIFT;
  if (e.altKey) m |= ALT;
  if (e.ctrlKey) m |= CTRL;
  if (e.metaKey && !mac) m |= SUPER;
  if (e.getModifierState?.("CapsLock")) m |= CAPS_LOCK;
  if (e.getModifierState?.("NumLock")) m |= NUM_LOCK;
  return m;
}

export type Target = { pane: number; view: PaneView } | null;

export type InputCallbacks = {
  target: () => Target;
  onActivity: () => void;
  preedit: (text: string) => void;
  readOnly?: () => boolean;
  isMac?: boolean;
  isCopyMode?: (pane: number) => boolean;
  onToggleCopyMode?: (pane: number) => void;
  onCopyModeResult?: (pane: number, result: CopyModeKeyResult) => void;
  onOpenFind?: (pane: number) => void;
  onPointerMoveCell?: (pane: number, col: number, row: number) => void;
  onPointerLeavePane?: (pane: number) => void;
};

// thurm_proto::MouseButton as the session takes it: left, middle, right, back, forward; 255 none.
const NO_BUTTON = 255;

/** The button a press or release is about (`PointerEvent.button`). */
export function pressedButton(button: number): number {
  return button >= 0 && button <= 4 ? button : NO_BUTTON;
}

/** The button held during a move (`PointerEvent.buttons` is a bitmask in another order). */
export function heldButton(buttons: number): number {
  const bits: [number, number][] = [
    [1, 0],
    [4, 1],
    [2, 2],
    [8, 3],
    [16, 4],
  ];
  for (const [bit, button] of bits) if (buttons & bit) return button;
  return NO_BUTTON;
}

export class Input {
  readonly area = document.getElementById("input") as HTMLTextAreaElement;
  private readonly mac: boolean;
  private composing = false;
  private wheelPx = 0;
  private hovered: { pane: number; view: PaneView; clientX: number; clientY: number } | null = null;
  private pendingLinkClick: { pane: number; url: string } | null = null;
  private forwardedCopyKeys = new Set<string>();
  private lastPlacedX = Number.NaN;
  private lastPlacedY = Number.NaN;
  private lastPlacedH = Number.NaN;

  constructor(
    private conn: Conn,
    private cb: InputCallbacks,
  ) {
    this.mac = cb.isMac ?? isMac;
    const a = this.area;
    a.addEventListener("keydown", (e) => this.keydown(e));
    a.addEventListener("keyup", (e) => {
      if (e.key === "Meta" && !e.metaKey) {
        this.forwardedCopyKeys.clear();
      }
      const t = this.cb.target();
      const wasForwardedCopy = t ? this.forwardedCopyKeys.delete(`${t.pane}:${e.code}`) : false;
      if (this.cb.readOnly?.()) return;
      if (!t || this.cb.isCopyMode?.(t.pane)) return;
      this.key(e, 2, wasForwardedCopy && e.metaKey ? SUPER : 0);
    });
    a.addEventListener("compositionstart", () => {
      this.composing = true;
    });
    a.addEventListener("compositionupdate", (e) => this.cb.preedit(e.data));
    a.addEventListener("compositionend", (e) => {
      this.composing = false;
      this.cb.preedit("");
      this.text(e.data);
    });
    a.addEventListener("input", (e) => {
      const ev = e as InputEvent;
      if (this.composing || ev.isComposing) return;
      if (ev.inputType === "insertText" || ev.inputType === "insertReplacementText") this.text(ev.data ?? a.value);
      a.value = "";
    });
    a.addEventListener("paste", (e) => {
      e.preventDefault();
      if (this.cb.readOnly?.()) return;
      const text = e.clipboardData?.getData("text/plain") ?? "";
      const t = this.cb.target();
      if (t && text && !this.cb.isCopyMode?.(t.pane)) this.conn.with((c) => c.paste(t.pane, text));
    });
    document.addEventListener("copy", (e) => {
      const target = e.target as HTMLElement | null;
      const active = document.activeElement as HTMLElement | null;
      const el = target && target.tagName ? target : active;
      if (el && el !== this.area && (el.tagName === "INPUT" || el.tagName === "TEXTAREA" || el.isContentEditable)) return;
      const t = this.cb.target();
      if (!t) return;
      if (this.cb.isCopyMode?.(t.pane)) {
        const raw = this.conn.with((c) => c.copy_mode_key(t.pane, "KeyY", "y", 0, 0));
        if (raw) {
          const parsed = JSON.parse(raw) as CopyModeKeyResult;
          if (parsed.outcome === "yank" && parsed.yanked !== undefined) {
            e.preventDefault();
            e.clipboardData?.setData("text/plain", parsed.yanked);
          }
          this.cb.onCopyModeResult?.(t.pane, parsed);
        }
        return;
      }
      const text = this.conn.client?.selection_text(t.pane) ?? "";
      if (!text) return;
      e.preventDefault();
      e.clipboardData?.setData("text/plain", text);
    });
    window.addEventListener("keydown", (e) => this.syncModifierHover(e));
    window.addEventListener("keyup", (e) => this.syncModifierHover(e));
    window.addEventListener("pointerup", () => {
      this.pendingLinkClick = null;
    });
    window.addEventListener("blur", () => {
      this.forwardedCopyKeys.clear();
      this.clearHover();
    });
  }

  focus() {
    this.area.focus({ preventScroll: true });
  }

  /** Keeps the textarea (and so the IME's candidate window) at the cursor. */
  place(x: number, y: number, h: number) {
    if (x !== this.lastPlacedX) {
      this.lastPlacedX = x;
      this.area.style.left = `${x}px`;
    }
    if (y !== this.lastPlacedY) {
      this.lastPlacedY = y;
      this.area.style.top = `${y}px`;
    }
    if (h !== this.lastPlacedH) {
      this.lastPlacedH = h;
      this.area.style.height = `${h}px`;
    }
  }

  private clearHover() {
    this.pendingLinkClick = null;
    if (this.hovered) {
      this.hovered.view.setHover(null);
      this.hovered = null;
    }
  }

  private syncModifierHover(e: KeyboardEvent) {
    if (!this.hovered) return;
    const { view, clientX, clientY } = this.hovered;
    this.updateViewHover(view, clientX, clientY, isLinkModifier(e, this.mac));
  }

  private updateViewHover(view: PaneView, clientX: number, clientY: number, modHeld: boolean) {
    if (!modHeld) {
      view.setHover(null);
      return;
    }
    const r = view.canvas.getBoundingClientRect();
    const cell = view.cellAt(clientX - r.left, clientY - r.top);
    view.setHover(view.linkAt(cell.col, cell.row));
  }

  private keydown(e: KeyboardEvent) {
    if (this.composing || e.isComposing || e.keyCode === 229) return;
    const t = this.cb.target();
    const k = e.key.toLowerCase();

    // Find bar: Cmd+F on Mac, Ctrl+Shift+F elsewhere.
    const findCombo = this.mac
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey
      : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey;
    if (findCombo && k === "f" && t) {
      e.preventDefault();
      this.cb.onOpenFind?.(t.pane);
      return;
    }

    // Copy Mode toggle: Cmd+Shift+C on Mac, Ctrl+Shift+C elsewhere (when no mouse selection is waiting to copy).
    const copyModeCombo = this.mac
      ? e.metaKey && e.shiftKey && !e.ctrlKey && !e.altKey
      : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey;
    if (copyModeCombo && k === "c" && t) {
      if (!this.mac && !this.cb.isCopyMode?.(t.pane)) {
        const text = this.conn.client?.selection_text(t.pane) ?? "";
        if (text) {
          e.preventDefault();
          void navigator.clipboard?.writeText(text).catch(() => document.execCommand("copy"));
          return;
        }
      }
      e.preventDefault();
      this.cb.onToggleCopyMode?.(t.pane);
      return;
    }

    const copyCombo = this.mac ? e.metaKey && !e.shiftKey && !e.ctrlKey && !e.altKey : e.ctrlKey && e.shiftKey;
    if (copyCombo && k === "c") {
      if (t && this.cb.isCopyMode?.(t.pane)) {
        const raw = this.conn.with((c) => c.copy_mode_key(t.pane, "KeyY", "y", 0, 0));
        if (raw) {
          e.preventDefault();
          this.cb.onCopyModeResult?.(t.pane, JSON.parse(raw) as CopyModeKeyResult);
        }
        return;
      }
      const text = t ? this.conn.client?.selection_text(t.pane) : "";
      if (text) {
        e.preventDefault();
        void navigator.clipboard?.writeText(text).catch(() => document.execCommand("copy"));
      } else if (this.mac && t && !this.cb.readOnly?.() && !window.getSelection?.()?.toString()) {
        const sent = this.conn.with((c) => c.key_if_encoded(t.pane, e.code, e.key, mods(e, this.mac) | SUPER, e.repeat ? 1 : 0));
        if (sent) {
          if (!e.repeat) this.forwardedCopyKeys.add(`${t.pane}:${e.code}`);
          e.preventDefault();
          this.cb.onActivity();
        }
      }
      return;
    }
    // Paste comes as a paste event; Cmd shortcuts belong to the browser on a Mac.
    if (copyCombo && k === "v") return;
    if (this.mac && e.metaKey) return;

    if (t && this.cb.isCopyMode?.(t.pane)) {
      const m = this.keyMods(e);
      const action = e.repeat ? 1 : 0;
      const raw = this.conn.with((c) => c.copy_mode_key(t.pane, e.code, e.key, m, action));
      if (raw) {
        const parsed = JSON.parse(raw) as CopyModeKeyResult;
        if (parsed.outcome !== "ignored") {
          e.preventDefault();
          this.cb.onCopyModeResult?.(t.pane, parsed);
          return;
        }
      }
      if (e.key === "Dead" || e.key === "Process") return;
      if (e.key.length > 1 || e.ctrlKey || e.altKey || e.metaKey) {
        e.preventDefault();
      }
      return;
    }

    if (this.cb.readOnly?.()) return;
    this.key(e, e.repeat ? 1 : 0);
  }

  private keyMods(e: KeyboardEvent, extraMods = 0): number {
    let m = mods(e, this.mac) | extraMods;
    // Option composes characters on a Mac (é, ∑): the character is the key, without Alt.
    if (this.mac && e.altKey && [...e.key].length === 1 && !e.ctrlKey) m &= ~ALT;
    return m;
  }

  private key(e: KeyboardEvent, action: number, extraMods = 0) {
    if (this.cb.readOnly?.()) return;
    const t = this.cb.target();
    if (!t || this.composing) return;
    const m = this.keyMods(e, extraMods);
    const sent = this.conn.with((c) => c.key(t.pane, e.code, e.key, m, action));
    if (sent) {
      e.preventDefault();
      if (action !== 2) this.cb.onActivity();
    }
  }

  private text(text: string) {
    const t = this.cb.target();
    if (!t || !text) return;
    if (this.cb.isCopyMode?.(t.pane)) {
      const raw = this.conn.with((c) => c.copy_mode_text(t.pane, text));
      this.area.value = "";
      if (raw) {
        this.cb.onCopyModeResult?.(t.pane, JSON.parse(raw) as CopyModeKeyResult);
      }
      return;
    }
    if (this.cb.readOnly?.()) {
      this.area.value = "";
      return;
    }
    this.conn.with((c) => c.text(t.pane, text));
    this.area.value = "";
    this.cb.onActivity();
  }

  /** Mouse handling on a pane's canvas. */
  attach(pane: number, view: PaneView, focus: () => void) {
    const c = view.canvas;
    const send = (e: PointerEvent, kind: number) => {
      const r = c.getBoundingClientRect();
      const x = e.clientX - r.left;
      const y = e.clientY - r.top;
      const cell = view.cellAt(x, y);
      const button = kind === 2 ? heldButton(e.buttons) : pressedButton(e.button);
      this.conn.with((cl) =>
        cl.mouse(pane, kind, button, mods(e, this.mac), Math.min(Math.max(e.detail, 1), 3), cell.col, cell.row, cell.rightHalf, Math.round(x), Math.round(y)),
      );
    };
    c.addEventListener("pointerdown", (e) => {
      this.hovered = { pane, view, clientX: e.clientX, clientY: e.clientY };
      if (e.button === 0 && isLinkModifier(e, this.mac)) {
        const r = c.getBoundingClientRect();
        const cell = view.cellAt(e.clientX - r.left, e.clientY - r.top);
        const hit = view.linkAt(cell.col, cell.row);
        if (hit) {
          this.pendingLinkClick = { pane, url: hit.url };
          focus();
          e.preventDefault();
          this.focus();
          return;
        }
      }
      this.pendingLinkClick = null;
      focus();
      c.setPointerCapture(e.pointerId);
      send(e, 0);
      e.preventDefault();
      this.focus();
    });
    c.addEventListener("pointermove", (e) => {
      this.hovered = { pane, view, clientX: e.clientX, clientY: e.clientY };
      this.updateViewHover(view, e.clientX, e.clientY, isLinkModifier(e, this.mac));
      const r = c.getBoundingClientRect();
      const cell = view.cellAt(e.clientX - r.left, e.clientY - r.top);
      this.cb.onPointerMoveCell?.(pane, cell.col, cell.row);
      if (this.pendingLinkClick?.pane === pane) return;
      send(e, 2);
    });
    c.addEventListener("pointerup", (e) => {
      const pending = this.pendingLinkClick;
      if (pending?.pane === pane) {
        this.pendingLinkClick = null;
        if (isLinkModifier(e, this.mac)) {
          const r = c.getBoundingClientRect();
          const cell = view.cellAt(e.clientX - r.left, e.clientY - r.top);
          const hit = view.linkAt(cell.col, cell.row);
          if (hit && hit.url === pending.url) {
            openSafeUrl(hit.url);
          }
        }
        e.preventDefault();
        return;
      }
      send(e, 1);
    });
    c.addEventListener("pointerleave", () => {
      if (this.hovered?.pane === pane) {
        this.hovered = null;
      }
      view.setHover(null);
      this.cb.onPointerLeavePane?.(pane);
    });
    c.addEventListener("contextmenu", (e) => e.preventDefault());
    c.addEventListener(
      "wheel",
      (e) => {
        e.preventDefault();
        const lineCss = view.metrics.ch / view.metrics.dpr;
        this.wheelPx += e.deltaMode === 1 ? e.deltaY * lineCss : e.deltaMode === 2 ? e.deltaY * lineCss * view.rows : e.deltaY;
        const lines = Math.trunc(this.wheelPx / lineCss);
        if (lines === 0) return;
        this.wheelPx -= lines * lineCss;
        const r = c.getBoundingClientRect();
        const cell = view.cellAt(e.clientX - r.left, e.clientY - r.top);
        // Positive is up, toward history.
        this.conn.with((cl) => cl.wheel(pane, -lines, cell.col, cell.row, mods(e, this.mac)));
      },
      { passive: false },
    );
  }
}
