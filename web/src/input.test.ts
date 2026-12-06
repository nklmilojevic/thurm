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
