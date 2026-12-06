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
