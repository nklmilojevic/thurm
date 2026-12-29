import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import type { Client } from "../pkg/thurm_web.js";
import { Conn } from "./conn";
import {
  IROH_SEED_STORAGE_KEY,
  IrohTransportSocket,
  type IrohRuntime,
  type IrohWebClientHandle,
  classifyIrohCloseKind,
  createIrohConnDeps,
  defaultAcquireIdentityLock,
  defaultBrowserLabel,
  formatAuthorizeCommand,
  formatIrohLiveAnnouncement,
  irohBootstrapChanged,
  loadOrCreateBrowserSeed,
  parseIrohHash,
  validateIrohRelayUrl,
} from "./iroh-transport";

const VALID_ID = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
const OTHER_ID = "be58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b7";
const BROWSER_ID = "1111111111111111111111111111111111111111111111111111111111111111";
const BROWSER_ID_2 = "2222222222222222222222222222222222222222222222222222222222222222";

async function flushMicrotasks(n = 6) {
  for (let i = 0; i < n; i++) {
    await Promise.resolve();
  }
}

test("parseIrohHash returns none when #iroh is absent, even with malformed relay fragment", () => {
  expect(parseIrohHash("")).toEqual({ kind: "none" });
  expect(parseIrohHash("#pane=3")).toEqual({ kind: "none" });
  expect(parseIrohHash("#relay=%E0%A4%A")).toEqual({ kind: "none" });
  expect(parseIrohHash("#relay=http://insecure.example")).toEqual({ kind: "none" });
});

test("parseIrohHash validates endpoint ID, rejects all-zero ID, and enforces HTTPS relay parity", () => {
  expect(parseIrohHash(`#iroh=${VALID_ID}`)).toEqual({
    kind: "valid",
    target: { endpointId: VALID_ID, relayUrl: null },
  });

  const encodedRelay = encodeURIComponent("https://relay.example.com:8443");
  expect(parseIrohHash(`#iroh=${VALID_ID}&relay=${encodedRelay}`)).toEqual({
    kind: "valid",
    target: { endpointId: VALID_ID, relayUrl: "https://relay.example.com:8443" },
  });

  expect(parseIrohHash("#iroh=not-hex").kind).toBe("invalid");
  expect(parseIrohHash(`#iroh=${"0".repeat(64)}`).kind).toBe("invalid");
  expect(parseIrohHash(`#iroh=${VALID_ID.toUpperCase()}`).kind).toBe("invalid");
  expect(parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("http://relay.example.com")}`).kind).toBe(
    "invalid",
  );
  expect(
    parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("https://user:pass@relay.example.com")}`).kind,
  ).toBe("invalid");
  expect(
    parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("https://relay.example.com?token=1")}`).kind,
  ).toBe("invalid");
  // Bare trailing ? or # must also be rejected to match Rust's validate_iroh_relay_url.
  expect(parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("https://relay.example.com?")}`).kind).toBe(
    "invalid",
  );
  expect(parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("https://relay.example.com#")}`).kind).toBe(
    "invalid",
  );
  expect(parseIrohHash(`#iroh=%E0%A4%A`).kind).toBe("invalid");
});

test("validateIrohRelayUrl rejects browser-normalized inputs and matches Rust hostname rules", () => {
  expect(validateIrohRelayUrl("https://relay.example.com").ok).toBe(true);
  expect(validateIrohRelayUrl("https://relay.example.com.").ok).toBe(true);
  expect(validateIrohRelayUrl("https://relay.example.com:8443/path").ok).toBe(true);
  expect(validateIrohRelayUrl("https://192.0.2.1:8443").ok).toBe(true);
  expect(validateIrohRelayUrl("https://[2001:db8::1]:8443").ok).toBe(true);
  expect(validateIrohRelayUrl("https://[::ffff:192.0.2.1]").ok).toBe(true);

  expect(validateIrohRelayUrl("http://relay.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("javascript:alert(1)").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com#frag").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com?").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com#").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com/path\n").ok).toBe(false);
  expect(validateIrohRelayUrl(" https://relay.example.com").ok).toBe(false);
  // Inputs that WHATWG URL would normalize but thurm_config::validate_iroh_relay_url rejects:
  expect(validateIrohRelayUrl("https://relay.example.com\\path").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay%2eexample.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com:0").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com/\u200b").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com/\u00ad").ok).toBe(false);
  expect(validateIrohRelayUrl(`https://relay.example.com/${"a".repeat(2048)}`).ok).toBe(false);
  // Hostname & IP parity with thurm_config::validate_relay_authority:
  expect(validateIrohRelayUrl("https://127.1").ok).toBe(false);
  expect(validateIrohRelayUrl("https://0177.0.0.1").ok).toBe(false);
  expect(validateIrohRelayUrl("https://2130706433").ok).toBe(false);
  expect(validateIrohRelayUrl("https://0x7f000001").ok).toBe(false);
  expect(validateIrohRelayUrl("https://my_relay.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://b\u00fccher.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://xn--bcher-kva.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://-relay.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay-.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay..example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://.relay.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://foo.123").ok).toBe(false);
  expect(validateIrohRelayUrl("https://foo.0x10").ok).toBe(false);
  expect(validateIrohRelayUrl("https://foo.0X").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay].example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("https://[1:2:3:4:5:6:7::8]").ok).toBe(false);
  expect(validateIrohRelayUrl("https://[::ffff:192.0.02.1]").ok).toBe(false);
  expect(validateIrohRelayUrl("https://[::1]extra").ok).toBe(false);
});

test("irohBootstrapChanged detects mode and target transitions while ignoring unrelated hashes", () => {
  const none = parseIrohHash("");
  const unrelated = parseIrohHash("#pane=2");
  const t1 = parseIrohHash(`#iroh=${VALID_ID}`);
  const t2 = parseIrohHash(`#iroh=${OTHER_ID}`);
  const t1Relay = parseIrohHash(`#iroh=${VALID_ID}&relay=${encodeURIComponent("https://relay.example.com")}`);

  expect(irohBootstrapChanged(none, unrelated)).toBe(false);
  expect(irohBootstrapChanged(none, t1)).toBe(true);
  expect(irohBootstrapChanged(t1, t1)).toBe(false);
  expect(irohBootstrapChanged(t1, t2)).toBe(true);
  expect(irohBootstrapChanged(t1, t1Relay)).toBe(true);
});

test("loadOrCreateBrowserSeed persists valid 32-byte seed, regenerates corrupt/zero, and handles throwing localStorage getter", () => {
  const store = new Map<string, string>();
  const storage = {
    getItem: (k: string) => store.get(k) ?? null,
    setItem: (k: string, v: string) => {
      store.set(k, v);
    },
  };

  let call = 0;
  const seed1 = loadOrCreateBrowserSeed(storage, (buf) => {
    call++;
    buf.fill(call === 1 ? 0 : 0x2a);
    return buf;
  });
  expect(seed1.length).toBe(32);
  expect(seed1[0]).toBe(0x2a);
  expect(store.get(IROH_SEED_STORAGE_KEY)).toBe("2a".repeat(32));

  // Second load reuses persisted seed without calling fillRandom.
  let calledAgain = false;
  const seed2 = loadOrCreateBrowserSeed(storage, (buf) => {
    calledAgain = true;
    return buf;
  });
  expect(calledAgain).toBe(false);
  expect(Array.from(seed2)).toEqual(Array.from(seed1));

  // Corrupt or all-zero persisted seed is replaced safely.
  store.set(IROH_SEED_STORAGE_KEY, "00".repeat(32));
  const seed3 = loadOrCreateBrowserSeed(storage, (buf) => {
    buf.fill(0x55);
    return buf;
  });
  expect(seed3[0]).toBe(0x55);

  // Explicit null skips storage cleanly.
  const seedNull = loadOrCreateBrowserSeed(null, (buf) => {
    buf.fill(0x77);
    return buf;
  });
  expect(seedNull[0]).toBe(0x77);

  // Throwing globalThis.localStorage getter falls back to in-memory seed instead of throwing.
  const origDesc = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    get() {
      throw new DOMException("Storage disabled", "SecurityError");
    },
  });
  try {
    const seedFallback = loadOrCreateBrowserSeed(undefined, (buf) => {
      buf.fill(0x99);
      return buf;
    });
    expect(seedFallback[0]).toBe(0x99);
  } finally {
    if (origDesc) {
      Object.defineProperty(globalThis, "localStorage", origDesc);
    } else {
      delete (globalThis as { localStorage?: unknown }).localStorage;
    }
  }
});

test("formatAuthorizeCommand derives full-EndpointId labels and POSIX single-quotes", () => {
  expect(defaultBrowserLabel(BROWSER_ID)).toBe(`browser-${BROWSER_ID}`);
  expect(defaultBrowserLabel(BROWSER_ID)).not.toBe(defaultBrowserLabel(BROWSER_ID_2));
  expect(formatAuthorizeCommand(BROWSER_ID)).toBe(`thurm iroh authorize -- 'browser-${BROWSER_ID}' ${BROWSER_ID}`);
  expect(formatAuthorizeCommand(BROWSER_ID_2)).toBe(
    `thurm iroh authorize -- 'browser-${BROWSER_ID_2}' ${BROWSER_ID_2}`,
  );
  expect(formatAuthorizeCommand(BROWSER_ID, "o'reilly $(rm -rf /)")).toBe(
    `thurm iroh authorize -- 'o'\\''reilly $(rm -rf /)' ${BROWSER_ID}`,
  );
});

test("classifyIrohCloseKind uses structured close kinds, never arbitrary error substrings", () => {
  expect(classifyIrohCloseKind("unauthorized")).toEqual({ code: 4403, authRequired: true, tabConflict: false });
  expect(classifyIrohCloseKind("revoked")).toEqual({ code: 4403, authRequired: true, tabConflict: false });
  expect(classifyIrohCloseKind("tab_conflict")).toEqual({ code: 4409, authRequired: false, tabConflict: true });
  expect(classifyIrohCloseKind("closed")).toEqual({ code: 1006, authRequired: false, tabConflict: false });
  // Arbitrary string containing "unauthorized" or "revoked" is NOT treated as an auth denial.
  expect(classifyIrohCloseKind("TLS certificate revoked by CA")).toEqual({
    code: 1006,
    authRequired: false,
    tabConflict: false,
  });
});

test("formatIrohLiveAnnouncement provides accessible status messages for auth, conflict, and error", () => {
  expect(formatIrohLiveAnnouncement({ kind: "hidden" })).toBe("");
  expect(
    formatIrohLiveAnnouncement({
      kind: "auth-required",
      targetEndpointId: VALID_ID,
      localEndpointId: BROWSER_ID,
      detail: "unauthorized",
    }),
  ).toContain("authorization required");
  expect(
    formatIrohLiveAnnouncement({
      kind: "tab-conflict",
      targetEndpointId: VALID_ID,
      localEndpointId: BROWSER_ID,
      detail: "Another tab holds this identity.",
    }),
  ).toContain("Another tab");
});

test("IrohTransportSocket bridges frames, copies slice cleanly, and stops reconnect on structured revoked close", async () => {
  const callbacks: {
    onMsg: ((bytes: Uint8Array) => void) | null;
    onClose: ((kind: string, detail: string) => void) | null;
  } = { onMsg: null, onClose: null };
  const sent: Uint8Array[] = [];
  let closedCount = 0;
  let freedCount = 0;
  let lockReleased = false;

  const fakeHandle: IrohWebClientHandle = {
    local_endpoint_id: () => BROWSER_ID,
    send: (data) => {
      sent.push(new Uint8Array(data));
    },
    close: () => {
      closedCount++;
    },
    free: () => {
      freedCount++;
    },
  };

  const fakeRuntime: IrohRuntime = {
    derive_endpoint_id: () => BROWSER_ID,
    IrohWebClient: {
      connect: async (_seed, _remote, _relay, msgCb, closeCb) => {
        callbacks.onMsg = msgCb;
        callbacks.onClose = closeCb;
        return fakeHandle;
      },
    },
  };

  const received: Uint8Array[] = [];
  const fakeClient = () =>
    ({
      free() {},
      receive: (bytes: Uint8Array) => received.push(bytes),
      take_events: () => "[]",
      take_outgoing: () => new Uint8Array([9, 8, 7]),
      next_deadline_ms: () => 15_000,
    }) as unknown as Client;

  const observed: { localId: string | null; authReason: string | null } = {
    localId: null,
    authReason: null,
  };
  const deps = createIrohConnDeps(
    {
      url: () => "ws://unused",
      socket: () => {
        throw new Error("unused");
      },
      client: fakeClient,
      now: () => 0,
    },
    {
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(7),
      loadRuntime: async () => fakeRuntime,
      acquireIdentityLock: async () => () => {
        lockReleased = true;
      },
      onLocalEndpointId: (id) => {
        observed.localId = id;
      },
      onAuthRequired: (r) => {
        observed.authReason = r;
      },
    },
  );

  const states: string[] = [];
  const conn = new Conn(
    () => {},
    (s) => states.push(s),
    deps,
  );
  conn.connect();
  await flushMicrotasks();

  expect(observed.localId).toBe(BROWSER_ID);
  expect(conn.open).toBe(true);
  expect(sent.length).toBe(1);
  expect(Array.from(sent[0])).toEqual([9, 8, 7]);
  expect(lockReleased).toBe(false);

  // Simulate a Uint8Array view into a larger WASM memory buffer (non-zero byteOffset).
  const backing = new Uint8Array([0, 0, 1, 2, 3, 4, 0, 0]);
  callbacks.onMsg?.(backing.subarray(2, 6));
  expect(received.length).toBe(1);
  expect(Array.from(received[0])).toEqual([1, 2, 3, 4]);

  // Peer revocation closes with structured ("revoked", ...) -> 4403 and halts Conn's auto-reconnect.
  callbacks.onClose?.("revoked", "revoked");
  await flushMicrotasks();
  expect(observed.authReason).toBe("revoked");
  expect(conn.isStopped()).toBe(true);
  expect(states.at(-1)).toBe("closed");
  expect(closedCount).toBe(1);
  expect(freedCount).toBe(1);
  expect(lockReleased).toBe(true);
});

test("IrohTransportSocket enforces exclusive browser tab ownership and stops reconnect with 4409", async () => {
  let connectCalled = false;
  const conflict: { msg: string | null } = { msg: null };

  const fakeRuntime: IrohRuntime = {
    derive_endpoint_id: () => BROWSER_ID,
    IrohWebClient: {
      connect: async () => {
        connectCalled = true;
        throw new Error("should not connect when another tab holds the identity lock");
      },
    },
  };

  const deps = createIrohConnDeps(
    {
      url: () => "ws://unused",
      socket: () => {
        throw new Error("unused");
      },
      client: () =>
        ({
          free() {},
          take_events: () => "[]",
          take_outgoing: () => new Uint8Array(),
          next_deadline_ms: () => 15_000,
        }) as unknown as Client,
      now: () => 0,
    },
    {
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(7),
      loadRuntime: async () => fakeRuntime,
      // Simulate another tab already owning the Web Lock.
      acquireIdentityLock: async () => null,
      onTabConflict: (msg) => {
        conflict.msg = msg;
      },
    },
  );

  const conn = new Conn(() => {}, () => {}, deps);
  conn.connect();
  await flushMicrotasks();

  expect(connectCalled).toBe(false);
  expect(conflict.msg).not.toBeNull();
  expect(conn.isStopped()).toBe(true);
});

test("IrohTransportSocket defers onclose via microtask when send throws during Conn.request", async () => {
  let clientFreed = false;
  let accessedAfterFree = false;
  let sendCount = 0;

  const fakeHandle: IrohWebClientHandle = {
    local_endpoint_id: () => BROWSER_ID,
    send: () => {
      sendCount++;
      if (sendCount === 2) {
        throw new Error("iroh send queue full");
      }
    },
    close: () => {},
    free: () => {},
  };

  const fakeClient = () =>
    ({
      free() {
        clientFreed = true;
      },
      request: () => 42,
      take_events: () => "[]",
      take_outgoing: () => new Uint8Array([1, 2, 3]),
      next_deadline_ms: () => {
        if (clientFreed) accessedAfterFree = true;
        return 15_000;
      },
    }) as unknown as Client;

  const deps = createIrohConnDeps(
    {
      url: () => "ws://unused",
      socket: () => {
        throw new Error("unused");
      },
      client: fakeClient,
      now: () => 0,
    },
    {
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(7),
      loadRuntime: async () => ({
        derive_endpoint_id: () => BROWSER_ID,
        IrohWebClient: {
          connect: async () => fakeHandle,
        },
      }),
      acquireIdentityLock: async () => () => {},
    },
  );

  const conn = new Conn(() => {}, () => {}, deps);
  conn.connect();
  await flushMicrotasks();
  expect(conn.open).toBe(true);

  // Trigger a Conn.request whose synchronous send throws inside Conn.pump().
  const reqPromise = conn.request({ Ping: null });
  await expect(reqPromise).rejects.toThrow("disconnected");
  expect(accessedAfterFree).toBe(false);
  expect(clientFreed).toBe(true);
});

test("IrohTransportSocket closes handle immediately if closed before connect resolves", async () => {
  const deferred: { resolve: ((h: IrohWebClientHandle) => void) | null } = { resolve: null };
  let closed = false;
  let freed = false;
  let opened = false;

  const sock = new IrohTransportSocket({
    target: { endpointId: VALID_ID, relayUrl: null },
    seed: new Uint8Array(32).fill(3),
    acquireIdentityLock: async () => () => {},
    loadRuntime: async () => ({
      derive_endpoint_id: () => BROWSER_ID,
      IrohWebClient: {
        connect: () =>
          new Promise<IrohWebClientHandle>((resolve) => {
            deferred.resolve = resolve;
          }),
      },
    }),
  });
  sock.onopen = () => {
    opened = true;
  };
  await flushMicrotasks();
  sock.close(1000, "cancelled");
  deferred.resolve?.({
    local_endpoint_id: () => BROWSER_ID,
    send: () => {},
    close: () => {
      closed = true;
    },
    free: () => {
      freed = true;
    },
  });
  await flushMicrotasks();

  expect(opened).toBe(false);
  expect(closed).toBe(true);
  expect(freed).toBe(true);
});

test("IrohTransportSocket holds the identity lock until async endpoint shutdown completes", async () => {
  const shutdownGate: { resolve: (() => void) | null } = { resolve: null };
  let lockReleased = false;
  let freed = false;

  const sock = new IrohTransportSocket({
    target: { endpointId: VALID_ID, relayUrl: null },
    seed: new Uint8Array(32).fill(5),
    acquireIdentityLock: async () => () => {
      lockReleased = true;
    },
    loadRuntime: async () => ({
      derive_endpoint_id: () => BROWSER_ID,
      IrohWebClient: {
        connect: async () => ({
          local_endpoint_id: () => BROWSER_ID,
          send: () => {},
          close: () => {},
          shutdown: () =>
            new Promise<void>((resolve) => {
              shutdownGate.resolve = resolve;
            }),
          free: () => {
            freed = true;
          },
        }),
      },
    }),
  });
  await flushMicrotasks();

  sock.close(1000, "done");
  await flushMicrotasks();
  expect(lockReleased).toBe(false);
  expect(freed).toBe(false);

  shutdownGate.resolve?.();
  await flushMicrotasks();
  expect(freed).toBe(true);
  expect(lockReleased).toBe(true);
});

test("same-page retry via Conn.connect awaits previous endpoint shutdown and lock release without tab conflict", async () => {
  const shutdownGate: { resolve: (() => void) | null } = { resolve: null };
  const events: string[] = [];
  let lockHeld = false;
  let dialCount = 0;
  let tabConflicts = 0;
  const samePageTeardowns = new Map<string, Promise<void>>();

  const acquireStatefulLock = async () => {
    if (lockHeld) return null;
    lockHeld = true;
    events.push(`lock-acquired-${dialCount + 1}`);
    return () => {
      lockHeld = false;
      events.push(`lock-released-${dialCount}`);
    };
  };

  const firstHooks: { onClose: ((kind: string, detail: string) => void) | null } = { onClose: null };
  const fakeClient = () =>
    ({
      feed: () => {},
      take_events: () => "[]",
      take_outgoing: () => new Uint8Array(0),
      next_deadline_ms: () => 15_000,
      request: () => 1,
      send: () => {},
      tick: () => {},
      free: () => {},
    }) as unknown as Client;

  const deps = createIrohConnDeps(
    {
      url: () => "ws://unused",
      socket: () => {
        throw new Error("unused");
      },
      client: fakeClient,
      now: () => 0,
    },
    {
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(8),
      samePageTeardowns,
      acquireIdentityLock: acquireStatefulLock,
      onTabConflict: () => {
        tabConflicts++;
      },
      loadRuntime: async () => ({
        derive_endpoint_id: () => BROWSER_ID,
        IrohWebClient: {
          connect: async (_seed, _target, _relay, _onChunk, onClose) => {
            dialCount++;
            const idx = dialCount;
            events.push(`dial-${idx}`);
            if (idx === 1) {
              firstHooks.onClose = onClose;
              return {
                local_endpoint_id: () => BROWSER_ID,
                send: () => {},
                close: () => {},
                shutdown: () =>
                  new Promise<void>((resolve) => {
                    shutdownGate.resolve = resolve;
                  }),
                free: () => {
                  events.push("free-1");
                },
              };
            }
            return {
              local_endpoint_id: () => BROWSER_ID,
              send: () => {},
              close: () => {},
              shutdown: async () => {},
              free: () => {
                events.push("free-2");
              },
            };
          },
        },
      }),
    },
  );

  const conn = new Conn(() => {}, () => {}, deps);
  conn.connect();
  await flushMicrotasks();
  expect(conn.open).toBe(true);
  expect(dialCount).toBe(1);

  // Daemon closes first socket while its async `shutdown()` is still draining.
  firstHooks.onClose?.("closed", "network reset");
  await flushMicrotasks();
  expect(conn.open).toBe(false);
  expect(lockHeld).toBe(true);

  // User clicks Retry / Conn.connect() BEFORE first socket's shutdown finishes.
  conn.connect();
  await flushMicrotasks();
  // Must NOT hit 4409 tab conflict, and must NOT start second dial before first lock releases.
  expect(tabConflicts).toBe(0);
  expect(dialCount).toBe(1);
  expect(lockHeld).toBe(true);

  // Release first endpoint's shutdown -> free -> lock release -> second socket acquires & dials.
  shutdownGate.resolve?.();
  await flushMicrotasks(12);
  expect(tabConflicts).toBe(0);
  expect(dialCount).toBe(2);
  expect(conn.open).toBe(true);
  expect(events).toEqual([
    "lock-acquired-1",
    "dial-1",
    "free-1",
    "lock-released-1",
    "lock-acquired-2",
    "dial-2",
  ]);

  conn.disconnect();
  await flushMicrotasks(8);
  expect(lockHeld).toBe(false);
});

test("closing a replacement socket while waiting on same-page teardown cancels without dialing", async () => {
  const shutdownGate: { resolve: (() => void) | null } = { resolve: null };
  let lockHeld = false;
  let dialCount = 0;
  const samePageTeardowns = new Map<string, Promise<void>>();

  const acquireLock = async () => {
    if (lockHeld) return null;
    lockHeld = true;
    return () => {
      lockHeld = false;
    };
  };

  const makeRuntime = async (): Promise<IrohRuntime> => ({
    derive_endpoint_id: () => BROWSER_ID,
    IrohWebClient: {
      connect: async () => {
        dialCount++;
        return {
          local_endpoint_id: () => BROWSER_ID,
          send: () => {},
          close: () => {},
          shutdown: () =>
            new Promise<void>((resolve) => {
              shutdownGate.resolve = resolve;
            }),
          free: () => {},
        };
      },
    },
  });

  const sock1 = new IrohTransportSocket({
    target: { endpointId: VALID_ID, relayUrl: null },
    seed: new Uint8Array(32).fill(9),
    samePageTeardowns,
    acquireIdentityLock: acquireLock,
    loadRuntime: makeRuntime,
  });
  await flushMicrotasks();
  expect(dialCount).toBe(1);

  sock1.close(1000, "switching");
  const sock2 = new IrohTransportSocket({
    target: { endpointId: OTHER_ID, relayUrl: null },
    seed: new Uint8Array(32).fill(9),
    samePageTeardowns,
    acquireIdentityLock: acquireLock,
    loadRuntime: makeRuntime,
  });
  await flushMicrotasks();
  // Cancel sock2 before sock1 finishes shutting down.
  sock2.close(1000, "cancelled");
  shutdownGate.resolve?.();
  await flushMicrotasks(10);

  expect(dialCount).toBe(1);
  expect(lockHeld).toBe(false);
});

test("defaultAcquireIdentityLock waits for navigator.locks.request settlement before same-page retry", async () => {
  // Model W3C Web Locks (Chromium/Firefox): resolving the lock callback's returned promise
  // queues lock release asynchronously, and the lock is only free once `locks.request()` settles.
  const nav = globalThis as { navigator?: { locks?: unknown } };
  const originalNavigator = nav.navigator;
  let lockHeld = false;
  let releaseFinalizer: (() => void) | null = null;
  let requestCount = 0;

  const mockLocks = {
    request(_name: string, _opts: { ifAvailable?: boolean }, cb: (lock: object | null) => Promise<void> | void) {
      requestCount++;
      if (lockHeld) {
        cb(null);
        return Promise.resolve();
      }
      lockHeld = true;
      const callbackDone = Promise.resolve(cb({ name: _name }));
      return callbackDone.then(
        () =>
          new Promise<void>((finishBrowserRelease) => {
            releaseFinalizer = () => {
              lockHeld = false;
              finishBrowserRelease();
            };
          }),
      );
    },
  };

  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: { locks: mockLocks },
  });

  try {
    const samePageTeardowns = new Map<string, Promise<void>>();
    let dialCount = 0;
    let tabConflicts = 0;

    const makeRuntime = async (): Promise<IrohRuntime> => ({
      derive_endpoint_id: () => BROWSER_ID,
      IrohWebClient: {
        connect: async () => {
          dialCount++;
          return {
            local_endpoint_id: () => BROWSER_ID,
            send: () => {},
            close: () => {},
            shutdown: async () => {},
            free: () => {},
          };
        },
      },
    });

    const sock1 = new IrohTransportSocket({
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(11),
      samePageTeardowns,
      acquireIdentityLock: defaultAcquireIdentityLock,
      onTabConflict: () => {
        tabConflicts++;
      },
      loadRuntime: makeRuntime,
    });
    await flushMicrotasks(10);
    expect(dialCount).toBe(1);
    expect(requestCount).toBe(1);

    // Close sock1 and immediately create sock2 (Retry). sock1's shutdown() resolves, and the
    // callback's releaseLock() is invoked, but the browser LockManager has NOT finished releasing
    // the lock yet (`releaseFinalizer` is still pending).
    sock1.close(1000, "retry");
    const sock2 = new IrohTransportSocket({
      target: { endpointId: VALID_ID, relayUrl: null },
      seed: new Uint8Array(32).fill(11),
      samePageTeardowns,
      acquireIdentityLock: defaultAcquireIdentityLock,
      onTabConflict: () => {
        tabConflicts++;
      },
      loadRuntime: makeRuntime,
    });
    await flushMicrotasks(10);

    // sock2 MUST still be waiting for the browser's `locks.request()` settlement: no second
    // `locks.request()` call and no bogus 4409 tab conflict!
    expect(tabConflicts).toBe(0);
    expect(requestCount).toBe(1);
    expect(dialCount).toBe(1);
    expect(releaseFinalizer).not.toBeNull();

    // Now the browser LockManager completes releasing sock1's lock.
    const finishFirst = releaseFinalizer as (() => void) | null;
    releaseFinalizer = null;
    finishFirst?.();
    await flushMicrotasks(12);

    expect(tabConflicts).toBe(0);
    expect(requestCount).toBe(2);
    expect(dialCount).toBe(2);

    // Clean up sock2.
    sock2.close(1000, "done");
    await flushMicrotasks(10);
    const finishSecond = releaseFinalizer as (() => void) | null;
    finishSecond?.();
    await flushMicrotasks(10);
    expect(lockHeld).toBe(false);
  } finally {
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: originalNavigator,
    });
  }
});

test("thurm-web-iroh WASM artifact prefers X25519MLKEM768 and retains X25519 fallback", async () => {
  const pkgDir = join(import.meta.dir, "../pkg-iroh");
  const jsPath = join(pkgDir, "thurm_web_iroh.js");
  const wasmPath = join(pkgDir, "thurm_web_iroh_bg.wasm");
  if (!existsSync(jsPath) || !existsSync(wasmPath)) {
    if (process.env.CI) {
      throw new Error(
        `Missing built thurm-web-iroh WASM artifact in ${pkgDir}; run scripts/build-web.sh first`,
      );
    }
    return;
  }

  const mod = await import("../pkg-iroh/thurm_web_iroh.js");
  await mod.default({ module_or_path: readFileSync(wasmPath) });

  const endpointId = mod.derive_endpoint_id(new Uint8Array(32).fill(7));
  expect(endpointId).toMatch(/^[0-9a-f]{64}$/);

  const groups = mod.tls_key_exchange_groups();
  expect(groups[0]).toBe("X25519MLKEM768");
  expect(groups).toContain("X25519");
});
