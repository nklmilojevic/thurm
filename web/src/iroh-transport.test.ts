import { expect, test } from "bun:test";
import type { Client } from "../pkg/thurm_web.js";
import { Conn } from "./conn";
import {
  IROH_SEED_STORAGE_KEY,
  IrohTransportSocket,
  type IrohRuntime,
  type IrohWebClientHandle,
  classifyIrohCloseReason,
  createIrohConnDeps,
  formatAuthorizeCommand,
  loadOrCreateBrowserSeed,
  parseIrohHash,
  validateIrohRelayUrl,
} from "./iroh-transport";

const VALID_ID = "ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6";
const BROWSER_ID = "1111111111111111111111111111111111111111111111111111111111111111";

test("parseIrohHash returns none when #iroh is absent", () => {
  expect(parseIrohHash("")).toEqual({ kind: "none" });
  expect(parseIrohHash("#pane=3")).toEqual({ kind: "none" });
});

test("parseIrohHash validates endpoint ID and optional HTTPS relay URL", () => {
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
  expect(parseIrohHash(`#iroh=%E0%A4%A`).kind).toBe("invalid");
});

test("validateIrohRelayUrl rejects control chars, non-https, userinfo, query, and fragment", () => {
  expect(validateIrohRelayUrl("https://relay.example.com").ok).toBe(true);
  expect(validateIrohRelayUrl("http://relay.example.com").ok).toBe(false);
  expect(validateIrohRelayUrl("javascript:alert(1)").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com#frag").ok).toBe(false);
  expect(validateIrohRelayUrl("https://relay.example.com/path\n").ok).toBe(false);
});

test("loadOrCreateBrowserSeed persists valid 32-byte seed and regenerates corrupt/zero seeds", () => {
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
});

test("formatAuthorizeCommand uses -- and POSIX single-quoting", () => {
  expect(formatAuthorizeCommand(BROWSER_ID)).toBe(`thurm iroh authorize -- 'browser' ${BROWSER_ID}`);
  expect(formatAuthorizeCommand(BROWSER_ID, "o'reilly $(rm -rf /)")).toBe(
    `thurm iroh authorize -- 'o'\\''reilly $(rm -rf /)' ${BROWSER_ID}`,
  );
});

test("classifyIrohCloseReason maps unauthorized and revoked to 4403", () => {
  expect(classifyIrohCloseReason("unauthorized")).toEqual({ code: 4403, authRequired: true });
  expect(classifyIrohCloseReason("revoked")).toEqual({ code: 4403, authRequired: true });
  expect(classifyIrohCloseReason("network timeout")).toEqual({ code: 1006, authRequired: false });
});

test("IrohTransportSocket bridges frames, copies slice cleanly, and stops reconnect on 4403", async () => {
  const callbacks: {
    onMsg: ((bytes: Uint8Array) => void) | null;
    onClose: ((reason: string) => void) | null;
  } = { onMsg: null, onClose: null };
  const sent: Uint8Array[] = [];
  let closedCount = 0;
  let freedCount = 0;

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
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();

  expect(observed.localId).toBe(BROWSER_ID);
  expect(conn.open).toBe(true);
  expect(sent.length).toBe(1);
  expect(Array.from(sent[0])).toEqual([9, 8, 7]);

  // Simulate a Uint8Array view into a larger WASM memory buffer (non-zero byteOffset).
  const backing = new Uint8Array([0, 0, 1, 2, 3, 4, 0, 0]);
  callbacks.onMsg?.(backing.subarray(2, 6));
  expect(received.length).toBe(1);
  expect(Array.from(received[0])).toEqual([1, 2, 3, 4]);

  // Peer revocation closes with 4403 and halts Conn's auto-reconnect loop.
  callbacks.onClose?.("revoked");
  expect(observed.authReason).toBe("revoked");
  expect(conn.isStopped()).toBe(true);
  expect(states.at(-1)).toBe("closed");
  expect(closedCount).toBe(1);
  expect(freedCount).toBe(1);
});

test("IrohTransportSocket closes handle immediately if closed before connect resolves", async () => {
  const deferred: { resolve: ((h: IrohWebClientHandle) => void) | null } = { resolve: null };
  let closed = false;
  let freed = false;
  let opened = false;

  const sock = new IrohTransportSocket({
    target: { endpointId: VALID_ID, relayUrl: null },
    seed: new Uint8Array(32).fill(3),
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
  await Promise.resolve();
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
  await Promise.resolve();
  await Promise.resolve();

  expect(opened).toBe(false);
  expect(closed).toBe(true);
  expect(freed).toBe(true);
});
