// Tab-switch unsubscribe grace period so rapid tab switching stays instant without forcing
// full Attach replays while keeping hidden-tab memory bounded.

export const DEFAULT_UNSUBSCRIBE_GRACE_MS = 5000;

export type TimerAPI = {
  setTimeout: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimeout: (id: ReturnType<typeof setTimeout>) => void;
};

const defaultTimers: TimerAPI = {
  setTimeout: (fn, ms) => globalThis.setTimeout(fn, ms),
  clearTimeout: (id) => globalThis.clearTimeout(id),
};

export class UnsubscribeGrace {
  private timers = new Map<number, ReturnType<typeof setTimeout>>();

  constructor(
    private onExpire: (pane: number) => void,
    private graceMs = DEFAULT_UNSUBSCRIBE_GRACE_MS,
    private timerApi: TimerAPI = defaultTimers,
  ) {}

  schedule(pane: number) {
    this.cancel(pane);
    const id = this.timerApi.setTimeout(() => {
      this.timers.delete(pane);
      this.onExpire(pane);
    }, this.graceMs);
    this.timers.set(pane, id);
  }

  cancel(pane: number): boolean {
    const id = this.timers.get(pane);
    if (id === undefined) return false;
    this.timerApi.clearTimeout(id);
    this.timers.delete(pane);
    return true;
  }

  has(pane: number): boolean {
    return this.timers.has(pane);
  }

  pendingCount(): number {
    return this.timers.size;
  }

  cancelAll() {
    for (const id of this.timers.values()) {
      this.timerApi.clearTimeout(id);
    }
    this.timers.clear();
  }
}
