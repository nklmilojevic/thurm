import { expect, test } from "bun:test";
import { Osc52Fallback } from "./clipboard";

test("direct clipboard write succeeds without showing fallback prompt", async () => {
  const written: string[] = [];
  let shown = 0;
  let hidden = 0;
  const osc = new Osc52Fallback(
    {
      show: () => shown++,
      hide: () => hidden++,
    },
    {
      writeText: async (text) => {
        written.push(text);
      },
    },
  );

  expect(await osc.handleStore("hello-secret")).toBe("copied");
  expect(written).toEqual(["hello-secret"]);
  expect(shown).toBe(0);
  expect(hidden).toBe(1);
  expect(osc.hasPending()).toBe(false);
});

test("rejected clipboard write buffers secret and copies on user-gesture click then clears", async () => {
  let shown = 0;
  let hidden = 0;
  let triggerCopy: (() => void) | null = null;
  let allowWrite = false;
  const written: string[] = [];
  let completed = 0;

  const osc = new Osc52Fallback(
    {
      show: (onCopy) => {
        shown++;
        triggerCopy = onCopy;
      },
      hide: () => {
        hidden++;
        triggerCopy = null;
      },
    },
    {
      writeText: async (text) => {
        if (!allowWrite) throw new Error("NotAllowedError");
        written.push(text);
      },
    },
    () => completed++,
  );

  expect(await osc.handleStore("top-secret-token")).toBe("prompt");
  expect(shown).toBe(1);
  expect(osc.hasPending()).toBe(true);

  allowWrite = true;
  triggerCopy!();
  await Promise.resolve();
  await Promise.resolve();

  expect(written).toEqual(["top-secret-token"]);
  expect(osc.hasPending()).toBe(false);
  expect(hidden).toBe(1);
  expect(completed).toBe(1);
});

test("dismiss clears buffered text without writing to clipboard", async () => {
  let triggerDismiss: (() => void) | null = null;
  let completed = 0;
  const written: string[] = [];

  const osc = new Osc52Fallback(
    {
      show: (_onCopy, onDismiss) => {
        triggerDismiss = onDismiss;
      },
      hide: () => {
        triggerDismiss = null;
      },
    },
    {
      writeText: async (text) => {
        if (written.length === 0) throw new Error("gesture required");
        written.push(text);
      },
    },
    () => completed++,
  );

  expect(await osc.handleStore("sensitive")).toBe("prompt");
  expect(osc.hasPending()).toBe(true);
  triggerDismiss!();
  expect(osc.hasPending()).toBe(false);
  expect(written).toEqual([]);
  expect(completed).toBe(1);
});

test("stale writeText rejection or resolution cannot resurrect cleared secret or wipe newer prompt", async () => {
  const events: string[] = [];
  const pendingWrites: { text: string; resolve: () => void; reject: (e: Error) => void }[] = [];
  const written: string[] = [];
  let triggerCopy: (() => void) | null = null;

  const osc = new Osc52Fallback(
    {
      show: (onCopy) => {
        events.push("show");
        triggerCopy = onCopy;
      },
      hide: () => {
        events.push("hide");
        triggerCopy = null;
      },
    },
    {
      writeText: (text) =>
        new Promise<void>((resolve, reject) => {
          pendingWrites.push({ text, resolve, reject });
        }),
    },
  );

  // 1. Stale rejection after clear() must not resurrect pendingText or show prompt.
  const stalePromise = osc.handleStore("stale-secret");
  osc.clear();
  pendingWrites.shift()!.reject(new Error("NotAllowedError"));
  await stalePromise;
  expect(osc.hasPending()).toBe(false);
  expect(events).toEqual(["hide"]);

  // 2. Stale resolution after a newer handleStore() rejected must not wipe the newer prompt.
  events.length = 0;
  const firstPromise = osc.handleStore("first-secret");
  const firstWrite = pendingWrites.shift()!;
  const secondPromise = osc.handleStore("second-secret");
  const secondWrite = pendingWrites.shift()!;

  secondWrite.reject(new Error("NotAllowedError"));
  await secondPromise;
  expect(osc.hasPending()).toBe(true);
  expect(events).toEqual(["show"]);

  firstWrite.resolve();
  await firstPromise;
  expect(osc.hasPending()).toBe(true);
  expect(events).toEqual(["show"]);

  triggerCopy!();
  const copyWrite = pendingWrites.shift()!;
  written.push(copyWrite.text);
  copyWrite.resolve();
  await Promise.resolve();
  expect(written).toEqual(["second-secret"]);
  expect(osc.hasPending()).toBe(false);
});
