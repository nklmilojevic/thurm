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

test("Input gates key/text/paste when readOnly is true while preserving Find, Copy Mode, and local mouse/wheel", () => {
  const area = { ...makeTarget(), tagName: "TEXTAREA", isContentEditable: false };
  const doc = makeTarget();
  const win = makeTarget();
  const canvas = makeTarget();

  const prevDoc = (globalThis as { document?: unknown }).document;
  const prevWin = (globalThis as { window?: unknown }).window;
  (globalThis as { document?: unknown }).document = {
    activeElement: area,
    getElementById: () => area,
    addEventListener: doc.addEventListener,
  };
  (globalThis as { window?: unknown }).window = {
    addEventListener: win.addEventListener,
  };

  try {
    const calls: string[] = [];
    const client = {
      key: () => {
        calls.push("key");
        return true;
      },
      text: () => calls.push("text"),
      paste: () => calls.push("paste"),
      mouse: () => calls.push("mouse"),
      wheel: () => calls.push("wheel"),
      copy_mode_key: () => {
        calls.push("copy_mode_key");
        return JSON.stringify({ outcome: "handled" });
      },
    };
    const conn = {
      client,
      with: <T>(f: (c: typeof client) => T) => f(client),
    } as unknown as Conn;
    const view = {
      canvas,
      metrics: { cw: 8, ch: 16, dpr: 1 },
      rows: 24,
      cellAt: () => ({ col: 1, row: 2, rightHalf: false }),
      linkAt: () => null,
      setHover: () => false,
    } as unknown as PaneView;

    let readOnly = true;
    let copyMode = false;
    let findOpened = 0;
    const input = new Input(conn, {
      target: () => ({ pane: 1, view }),
      onActivity: () => {},
      preedit: () => {},
      readOnly: () => readOnly,
      isCopyMode: () => copyMode,
      onOpenFind: () => {
        findOpened++;
      },
    });
    input.attach(1, view, () => {});

    // Read-only blocks key, text, and paste.
    area.emit("keydown", {
      code: "KeyA",
      key: "a",
      keyCode: 65,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    area.emit("input", { inputType: "insertText", data: "a", isComposing: false });
    area.emit("paste", {
      clipboardData: { getData: () => "hello" },
      preventDefault: () => {},
    });
    expect(calls).toEqual([]);

    // Find shortcut and local mouse/wheel still work in read-only mode.
    area.emit("keydown", {
      code: "KeyF",
      key: "f",
      keyCode: 70,
      repeat: false,
      ctrlKey: !isMac,
      altKey: false,
      metaKey: isMac,
      shiftKey: !isMac,
      isComposing: false,
      preventDefault: () => {},
    });
    expect(findOpened).toBe(1);

    canvas.emit("pointerdown", {
      button: 0,
      buttons: 1,
      clientX: 8,
      clientY: 32,
      detail: 1,
      pointerId: 1,
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      preventDefault: () => {},
    });
    canvas.emit("wheel", {
      deltaMode: 0,
      deltaY: -32,
      clientX: 8,
      clientY: 32,
      ctrlKey: false,
      metaKey: false,
      altKey: false,
      shiftKey: false,
      preventDefault: () => {},
    });
    expect(calls).toEqual(["mouse", "wheel"]);

    // Copy Mode still receives keys when read-only.
    copyMode = true;
    area.emit("keydown", {
      code: "KeyJ",
      key: "j",
      keyCode: 74,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    expect(calls).toEqual(["mouse", "wheel", "copy_mode_key"]);

    // Unlocking readOnly allows typing again.
    copyMode = false;
    readOnly = false;
    area.emit("keydown", {
      code: "KeyA",
      key: "a",
      keyCode: 65,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: false,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    expect(calls).toEqual(["mouse", "wheel", "copy_mode_key", "key"]);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
    if (prevWin === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWin;
  }
});

test("Input forwards Cmd+C with SUPER when no terminal or DOM selection is active on macOS", () => {
  const area = makeTarget();
  const doc = makeTarget();
  const win = makeTarget();

  const prevDoc = (globalThis as { document?: unknown }).document;
  const prevWin = (globalThis as { window?: unknown }).window;
  let domSelection = "";
  (globalThis as { document?: unknown }).document = {
    getElementById: () => area,
    addEventListener: doc.addEventListener,
  };
  (globalThis as { window?: unknown }).window = {
    addEventListener: win.addEventListener,
    getSelection: () => ({ toString: () => domSelection }),
  };

  try {
    let selectionText = "";
    let keyReturn = true;
    let readOnly = false;
    let activity = 0;
    const keys: Array<{ method: string; pane: number; code: string; key: string; mods: number; action: number }> = [];
    const client = {
      selection_text: () => selectionText,
      key_if_encoded: (pane: number, code: string, key: string, mods: number, action: number) => {
        keys.push({ method: "key_if_encoded", pane, code, key, mods, action });
        return keyReturn;
      },
      key: (pane: number, code: string, key: string, mods: number, action: number) => {
        keys.push({ method: "key", pane, code, key, mods, action });
        return keyReturn;
      },
    };
    const conn = {
      client,
      with: <T>(f: (c: typeof client) => T) => f(client),
    } as unknown as Conn;

    const view = { canvas: makeTarget() } as unknown as PaneView;
    new Input(conn, {
      target: () => ({ pane: 7, view }),
      onActivity: () => {
        activity += 1;
      },
      preedit: () => {},
      readOnly: () => readOnly,
      isMac: true,
    });

    const fireCmdC = () => {
      let prevented = false;
      area.emit("keydown", {
        code: "KeyC",
        key: "c",
        keyCode: 67,
        repeat: false,
        ctrlKey: false,
        altKey: false,
        metaKey: true,
        shiftKey: false,
        isComposing: false,
        preventDefault: () => {
          prevented = true;
        },
      });
      return prevented;
    };

    expect(fireCmdC()).toBe(true);
    expect(keys).toEqual([{ method: "key_if_encoded", pane: 7, code: "KeyC", key: "c", mods: 8, action: 0 }]);
    expect(activity).toBe(1);

    area.emit("keyup", {
      code: "MetaRight",
      key: "Meta",
      keyCode: 93,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: true,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    area.emit("keyup", {
      code: "KeyC",
      key: "c",
      keyCode: 67,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: true,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    expect(keys).toEqual([
      { method: "key_if_encoded", pane: 7, code: "KeyC", key: "c", mods: 8, action: 0 },
      { method: "key", pane: 7, code: "MetaRight", key: "Meta", mods: 0, action: 2 },
      { method: "key", pane: 7, code: "KeyC", key: "c", mods: 8, action: 2 },
    ]);

    keys.length = 0;
    area.emit("keyup", {
      code: "KeyK",
      key: "k",
      keyCode: 75,
      repeat: false,
      ctrlKey: false,
      altKey: false,
      metaKey: true,
      shiftKey: false,
      isComposing: false,
      preventDefault: () => {},
    });
    expect(keys).toEqual([{ method: "key", pane: 7, code: "KeyK", key: "k", mods: 0, action: 2 }]);

    keys.length = 0;
    keyReturn = false;
    expect(fireCmdC()).toBe(false);
    expect(keys).toEqual([{ method: "key_if_encoded", pane: 7, code: "KeyC", key: "c", mods: 8, action: 0 }]);
    expect(activity).toBe(1);

    keys.length = 0;
    keyReturn = true;
    domSelection = "selected ui text";
    expect(fireCmdC()).toBe(false);
    expect(keys).toEqual([]);

    domSelection = "";
    readOnly = true;
    expect(fireCmdC()).toBe(false);
    expect(keys).toEqual([]);

    readOnly = false;
    selectionText = "terminal text";
    expect(fireCmdC()).toBe(true);
    expect(keys).toEqual([]);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
    if (prevWin === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWin;
  }
});

test("Input.place writes styles on first call, skips duplicate coordinates, and writes again on x/y/h change", () => {
  const writes: Array<[string, string]> = [];
  let left = "";
  let top = "";
  let height = "";
  const styleSpy = {
    get left() {
      return left;
    },
    set left(v: string) {
      left = v;
      writes.push(["left", v]);
    },
    get top() {
      return top;
    },
    set top(v: string) {
      top = v;
      writes.push(["top", v]);
    },
    get height() {
      return height;
    },
    set height(v: string) {
      height = v;
      writes.push(["height", v]);
    },
  };
  const area = { ...makeTarget(), style: styleSpy };
  const doc = makeTarget();
  const win = makeTarget();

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
    const conn = { client: null, with: () => undefined } as unknown as Conn;
    const input = new Input(conn, {
      target: () => null,
      onActivity: () => {},
      preedit: () => {},
    });

    // First call at (0, 0, 16) must write styles (sentinel initialized to NaN).
    input.place(0, 0, 16);
    expect(writes).toEqual([
      ["left", "0px"],
      ["top", "0px"],
      ["height", "16px"],
    ]);

    // Duplicate call with identical coordinates skips style writes.
    writes.length = 0;
    input.place(0, 0, 16);
    expect(writes).toEqual([]);

    // Changing x writes again.
    input.place(8, 0, 16);
    expect(writes).toEqual([
      ["left", "8px"],
      ["top", "0px"],
      ["height", "16px"],
    ]);

    // Changing y writes again.
    writes.length = 0;
    input.place(8, 32, 16);
    expect(writes).toEqual([
      ["left", "8px"],
      ["top", "32px"],
      ["height", "16px"],
    ]);

    // Changing h writes again.
    writes.length = 0;
    input.place(8, 32, 20);
    expect(writes).toEqual([
      ["left", "8px"],
      ["top", "32px"],
      ["height", "20px"],
    ]);

    // Repeating new coordinates skips writes again.
    writes.length = 0;
    input.place(8, 32, 20);
    expect(writes).toEqual([]);
  } finally {
    if (prevDoc === undefined) delete (globalThis as { document?: unknown }).document;
    else (globalThis as { document?: unknown }).document = prevDoc;
    if (prevWin === undefined) delete (globalThis as { window?: unknown }).window;
    else (globalThis as { window?: unknown }).window = prevWin;
  }
});
