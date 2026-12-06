import { expect, test } from "bun:test";
import { DEFAULT_UNSUBSCRIBE_GRACE_MS, UnsubscribeGrace } from "./grace";

function fakeTimers() {
  let nextId = 1;
  let now = 0;
  const queue = new Map<number, { at: number; fn: () => void }>();
  const api = {
    setTimeout(fn: () => void, ms: number) {
      const id = nextId++;
      queue.set(id, { at: now + ms, fn });
      return id as unknown as ReturnType<typeof setTimeout>;
    },
    clearTimeout(id: ReturnType<typeof setTimeout>) {
      queue.delete(id as unknown as number);
    },
  };
  const advance = (ms: number) => {
    now += ms;
    for (const [id, item] of [...queue.entries()].sort((a, b) => a[1].at - b[1].at)) {
      if (item.at <= now && queue.has(id)) {
        queue.delete(id);
        item.fn();
      }
    }
  };
  return { api, advance };
}

test("default grace period is 5 seconds and expires when untouched", () => {
  expect(DEFAULT_UNSUBSCRIBE_GRACE_MS).toBe(5000);
  const { api, advance } = fakeTimers();
  const expired: number[] = [];
  const grace = new UnsubscribeGrace((pane) => expired.push(pane), DEFAULT_UNSUBSCRIBE_GRACE_MS, api);

  grace.schedule(7);
  expect(grace.has(7)).toBe(true);
  advance(4999);
  expect(expired).toEqual([]);
  advance(1);
  expect(expired).toEqual([7]);
  expect(grace.has(7)).toBe(false);
});

test("rapid tab switch cancels pending unsubscribe before expiry", () => {
  const { api, advance } = fakeTimers();
  const expired: number[] = [];
  const grace = new UnsubscribeGrace((pane) => expired.push(pane), 5000, api);

  grace.schedule(3);
  advance(3000);
  expect(grace.cancel(3)).toBe(true);
  advance(10_000);
  expect(expired).toEqual([]);
  expect(grace.pendingCount()).toBe(0);
});

test("rescheduling resets the timer and cancelAll drops all pending timers", () => {
  const { api, advance } = fakeTimers();
  const expired: number[] = [];
  const grace = new UnsubscribeGrace((pane) => expired.push(pane), 5000, api);

  grace.schedule(1);
  advance(4000);
  grace.schedule(1);
  advance(2000);
  expect(expired).toEqual([]);
  advance(3000);
  expect(expired).toEqual([1]);

  grace.schedule(2);
  grace.schedule(4);
  expect(grace.pendingCount()).toBe(2);
  grace.cancelAll();
  advance(10_000);
  expect(expired).toEqual([1]);
});
