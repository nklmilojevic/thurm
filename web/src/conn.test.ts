// One socket and one session at a time, however connect() is called (reconnect timer, a tab
// coming back, the Connect button).
import { expect, test } from "bun:test";
import type { Client } from "../pkg/thurm_web.js";
import { Conn, type ConnState } from "./conn";

class FakeSocket {
  static all: FakeSocket[] = [];
  readyState: number = WebSocket.CONNECTING;
  binaryType = "blob";
  closed = false;
  sent: Uint8Array[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: ArrayBuffer }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;

  constructor() {
    FakeSocket.all.push(this);
  }
  open() {
    this.readyState = WebSocket.OPEN;
    this.onopen?.();
  }
  close() {
    if (this.closed) return;
    this.closed = true;
    this.readyState = WebSocket.CLOSED;
    this.onclose?.({ code: 1000, reason: "" });
  }
  send(b: Uint8Array) {
    this.sent.push(b);
  }
}

let clients = 0;
const fakeClient = () => {
  clients++;
  return {
    free() {},
    take_events: () => "[]",
    take_outgoing: () => new Uint8Array([1]),
    next_deadline_ms: () => 15_000,
  } as unknown as Client;
};

function setup() {
  FakeSocket.all = [];
  clients = 0;
  const states: ConnState[] = [];
  const clock = { now: 0 };
  const conn = new Conn(
    () => {},
    (s) => states.push(s),
    {
      url: () => "ws://test/v1/connect",
      socket: () => new FakeSocket() as unknown as WebSocket,
      client: fakeClient,
      now: () => clock.now,
    },
  );
  return { conn, states, clock };
}

test("a connect while the socket is opening opens no second one", () => {
  const { conn } = setup();
  conn.connect();
  conn.connect();
  expect(FakeSocket.all.length).toBe(1);
  FakeSocket.all[0].open();
  expect(clients).toBe(1);
  expect(conn.open).toBe(true);
});

test("a connect while open keeps the session", () => {
  const { conn } = setup();
  conn.connect();
  FakeSocket.all[0].open();
  const session = conn.client;
  conn.connect();
  expect(FakeSocket.all.length).toBe(1);
  expect(conn.client).toBe(session);
});

test("a socket given up on that opens late is closed, not made the session", () => {
  const { conn } = setup();
  conn.connect();
  const first = FakeSocket.all[0];
  // Closing (the user pressed Disconnect, then Connect at once): a new socket replaces it.
  first.readyState = WebSocket.CLOSING;
  conn.connect();
  const second = FakeSocket.all[1];
  second.open();
  const session = conn.client;
  // The first one's open arrives after all.
  first.onopen?.();
  expect(first.closed).toBe(true);
  expect(conn.client).toBe(session);
  expect(clients).toBe(1);
  expect(second.sent.length).toBe(1);
});

test("the session ends with its socket, and the next socket starts a new one", () => {
  const { conn, states } = setup();
  conn.connect();
  FakeSocket.all[0].open();
  conn.disconnect();
  expect(conn.client).toBeNull();
  expect(conn.open).toBe(false);
  expect(conn.isStopped()).toBe(true);
  expect(states.at(-1)).toBe("closed");
  // Passive reconnect (e.g. visibilitychange) does not override disconnect/stopped.
  conn.connect();
  expect(FakeSocket.all.length).toBe(1);
  // Explicit user Connect resets stopped and opens a new socket.
  conn.connect({ resetStopped: true });
  expect(conn.isStopped()).toBe(false);
  expect(FakeSocket.all.length).toBe(2);
  FakeSocket.all[1].open();
  expect(clients).toBe(2);
});

test("the clock's ticks retry a dropped connection when its timer is held back", () => {
  const { conn, clock } = setup();
  conn.connect();
  FakeSocket.all[0].open();
  // The daemon dropped it (a hidden tab's pings were late, say).
  FakeSocket.all[0].readyState = WebSocket.CLOSED;
  FakeSocket.all[0].onclose?.({ code: 1006, reason: "" });
  conn.tick();
  expect(FakeSocket.all.length).toBe(1);
  // Past the 1 s backoff, though the page's retry timer never fired.
  clock.now += 1_000;
  conn.tick();
  expect(FakeSocket.all.length).toBe(2);
  conn.tick();
  expect(FakeSocket.all.length).toBe(2);
});

test("no retry after Disconnect", () => {
  const { conn, clock } = setup();
  conn.connect();
  FakeSocket.all[0].open();
  conn.disconnect();
  clock.now += 60_000;
  conn.tick();
  expect(FakeSocket.all.length).toBe(1);
});

test("stops reconnect loop on share revocation, auth close codes, or stopReconnect", () => {
  const { conn, clock } = setup();
  conn.connect();
  FakeSocket.all[0].open();
  FakeSocket.all[0].readyState = WebSocket.CLOSED;
  FakeSocket.all[0].onclose?.({ code: 1001, reason: "share revoked" });
  expect(conn.isStopped()).toBe(true);
  clock.now += 60_000;
  conn.tick();
  conn.connect(); // Passive connect (e.g. visibilitychange) must stay stopped.
  expect(FakeSocket.all.length).toBe(1);

  for (const closeEv of [
    { code: 1008, reason: "" },
    { code: 4403, reason: "" },
    { code: 1000, reason: "access changed" },
  ]) {
    const before = FakeSocket.all.length;
    conn.connect({ resetStopped: true });
    expect(FakeSocket.all.length).toBe(before + 1);
    FakeSocket.all[before].open();
    FakeSocket.all[before].readyState = WebSocket.CLOSED;
    FakeSocket.all[before].onclose?.(closeEv);
    expect(conn.isStopped()).toBe(true);
    clock.now += 60_000;
    conn.tick();
    conn.connect();
    expect(FakeSocket.all.length).toBe(before + 1);
  }

  const beforeManual = FakeSocket.all.length;
  conn.connect({ resetStopped: true });
  FakeSocket.all[beforeManual].open();
  conn.stopReconnect();
  expect(conn.isStopped()).toBe(true);
  FakeSocket.all[beforeManual].readyState = WebSocket.CLOSED;
  FakeSocket.all[beforeManual].onclose?.({ code: 1006, reason: "" });
  clock.now += 60_000;
  conn.tick();
  conn.connect();
  expect(FakeSocket.all.length).toBe(beforeManual + 1);
});

test("isStopped is already true when onState closed fires for terminal share close", () => {
  let stoppedAtClose = false;
  FakeSocket.all = [];
  const conn = new Conn(
    () => {},
    (s) => {
      if (s === "closed") stoppedAtClose = conn.isStopped();
    },
    {
      url: () => "ws://test/v1/connect",
      socket: () => new FakeSocket() as unknown as WebSocket,
      client: fakeClient,
      now: () => 0,
    },
  );
  conn.connect();
  FakeSocket.all[0].open();
  FakeSocket.all[0].readyState = WebSocket.CLOSED;
  FakeSocket.all[0].onclose?.({ code: 4403, reason: "" });
  expect(stoppedAtClose).toBe(true);
});
