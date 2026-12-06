import { expect, test } from "bun:test";
import type { Conn } from "./conn";
import { Input, isMac } from "./input";
import type { PaneView } from "./render";

type Listener = (ev: Record<string, unknown>) => void;

function makeTarget() {
  const listeners = new Map<string, Listener[]>();
  return {
    style: {} as Record<string, string>,
    value: "",
    focus: () => {},
    setPointerCapture: () => {},
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 160, height: 64 }),
    addEventListener: (type: string, fn: Listener) => {
      const list = listeners.get(type) ?? [];
      list.push(fn);
      listeners.set(type, list);
    },
    emit: (type: string, ev: Record<string, unknown>) => {
      for (const fn of listeners.get(type) ?? []) fn(ev);
    },
  };
}

test("Input clears pendingLinkClick on window pointerup and blur, and preserves Dead/Process in Copy Mode", () => {
  const area = makeTarget();
  const doc = makeTarget();
  const win = makeTarget();
  const canvas = makeTarget();

  const prevDoc = (globalThis as { document?: unknown }).document;
  const prevWin = (globalThis as { window?: unknown }).window;
  (globalThis as { document?: unknown }).document = {
    getElementById: () => area,
    addEventListener: doc.addEventListener,
  };
  (globalThis as { window?: unknown }).window = {
    addEventListener: win.addEventListener,
  };

  try {
    const mouseEvents: number[] = [];
    const copyModeKeys: string[] = [];
    const client = {
      mouse: (_pane: number, kind: number) => mouseEvents.push(kind),
      copy_mode_key: (_pane: number, _code: string, key: string) => {
        copyModeKeys.push(key);
        return JSON.stringify({ outcome: "ignored" });
      },
    };
    const conn = {
      client,
      with: <T>(f: (c: typeof client) => T) => f(client),
    } as unknown as Conn;

    let copyMode = false;
    const view = {
      canvas,
      metrics: { cw: 8, ch: 16, dpr: 1 },
      rows: 4,
      cellAt: () => ({ col: 2, row: 0, rightHalf: false }),
      linkAt: () => ({ url: "https://thurm.sh/", row: 0, startCol: 0, endCol: 16, linkId: 0 }),
      setHover: () => false,
    } as unknown as PaneView;

    const input = new Input(conn, {
      target: () => ({ pane: 1, view }),
      onActivity: () => {},
      preedit: () => {},
      isCopyMode: () => copyMode,
    });
    input.attach(1, view, () => {});

    // 1. Cmd/Ctrl-press on a link sets pendingLinkClick; off-canvas window pointerup clears it.
    canvas.emit("pointerdown", {
      button: 0,
      buttons: 1,
      clientX: 16,
      clientY: 8,
      detail: 1,
      pointerId: 1,
      ctrlKey: !isMac,
      metaKey: isMac,
      altKey: false,
      preventDefault: () => {},
    });
    // While pendingLinkClick is set, pointermove does not send mouse move (kind=2) to daemon.
    canvas.emit("pointermove", { clientX: 16, clientY: 8, buttons: 1, ctrlKey: !isMac, metaKey: isMac, altKey: false });
    expect(mouseEvents).toEqual([]);

    // Release happens outside canvas -> window pointerup clears pendingLinkClick.
    win.emit("pointerup", {});
    canvas.emit("pointermove", { clientX: 16, clientY: 8, buttons: 0, ctrlKey: false, metaKey: false, altKey: false });
    expect(mouseEvents).toEqual([2]);

    // Repeat with window blur clearing pendingLinkClick.
    mouseEvents.length = 0;
    canvas.emit("pointerdown", {
      button: 0,
      buttons: 1,
      clientX: 16,
      clientY: 8,
      detail: 1,
      pointerId: 1,
      ctrlKey: !isMac,
      metaKey: isMac,
      altKey: false,
      preventDefault: () => {},
    });
    win.emit("blur", {});
    canvas.emit("pointermove", { clientX: 16, clientY: 8, buttons: 0, ctrlKey: false, metaKey: false, altKey: false });
    expect(mouseEvents).toEqual([2]);

    // 2. Copy Mode keydown does not preventDefault on Dead or Process keys, allowing composition.
    copyMode = true;
    let deadPrevented = false;
    area.emit("keydown", {
      code: "Quote",
      key: "Dead",
      keyCode: 0,
      repeat: false,
      ctrlKey: false,
      altKey: true,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {
        deadPrevented = true;
      },
    });
    expect(deadPrevented).toBe(false);

    let processPrevented = false;
    area.emit("keydown", {
      code: "KeyA",
      key: "Process",
      keyCode: 0,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {
        processPrevented = true;
      },
    });
    expect(processPrevented).toBe(false);

    let arrowPrevented = false;
    area.emit("keydown", {
      code: "ArrowUp",
      key: "ArrowUp",
      keyCode: 38,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {
        arrowPrevented = true;
      },
    });
    expect(arrowPrevented).toBe(true);
    expect(copyModeKeys).toEqual(["Dead", "Process", "ArrowUp"]);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
    if (prevWin === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWin;
  }
});

test("Input document copy listener does not hijack copies from find bar or other editable inputs", () => {
  const area = { ...makeTarget(), tagName: "TEXTAREA", isContentEditable: false };
  const findInput = { tagName: "INPUT", isContentEditable: false };
  const doc = makeTarget();
  const win = makeTarget();

  const prevDoc = (globalThis as { document?: unknown }).document;
  const prevWin = (globalThis as { window?: unknown }).window;
  const fakeDoc = {
    activeElement: findInput as unknown,
    getElementById: () => area,
    addEventListener: doc.addEventListener,
  };
  (globalThis as { document?: unknown }).document = fakeDoc;
  (globalThis as { window?: unknown }).window = {
    addEventListener: win.addEventListener,
  };

  try {
    let copyMode = false;
    let copyModeYankCalls = 0;
    const client = {
      selection_text: () => "terminal-selection",
      copy_mode_key: () => {
        copyModeYankCalls++;
        return JSON.stringify({ outcome: "yank", yanked: "copy-mode-yank" });
      },
    };
    const conn = {
      client,
      with: <T>(f: (c: typeof client) => T) => f(client),
    } as unknown as Conn;

    const view = { canvas: makeTarget() } as unknown as PaneView;
    new Input(conn, {
      target: () => ({ pane: 1, view }),
      onActivity: () => {},
      preedit: () => {},
      isCopyMode: () => copyMode,
    });

    // 1. Copy targeting #find-input while terminal has a selection -> not hijacked.
    let prevented = false;
    const copiedData: string[] = [];
    doc.emit("copy", {
      target: findInput,
      clipboardData: { setData: (_t: string, v: string) => copiedData.push(v) },
      preventDefault: () => {
        prevented = true;
      },
    });
    expect(prevented).toBe(false);
    expect(copiedData).toEqual([]);

    // 2. Copy with target=document (no tagName) and activeElement=#find-input while Copy Mode is active -> not hijacked.
    copyMode = true;
    doc.emit("copy", {
      target: fakeDoc,
      clipboardData: { setData: (_t: string, v: string) => copiedData.push(v) },
      preventDefault: () => {
        prevented = true;
      },
    });
    expect(prevented).toBe(false);
    expect(copiedData).toEqual([]);
    expect(copyModeYankCalls).toBe(0);

    // 3. Copy from terminal's own textarea still works as expected.
    fakeDoc.activeElement = area;
    doc.emit("copy", {
      target: area,
      clipboardData: { setData: (_t: string, v: string) => copiedData.push(v) },
      preventDefault: () => {
        prevented = true;
      },
    });
    expect(prevented).toBe(true);
    expect(copiedData).toEqual(["copy-mode-yank"]);
    expect(copyModeYankCalls).toBe(1);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
    if (prevWin === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWin;
  }
});
