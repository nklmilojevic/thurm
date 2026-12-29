import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { join, resolve } from "node:path";
import { type Page, expect, test } from "@playwright/test";
import { type Harness, start } from "./harness";

let h: Harness;
let pane: number;
let guestDir = "";
let guestBin = "";

test.beforeAll(async () => {
  h = await start();
  pane = h.newPane();
  const repo = resolve(import.meta.dirname, "../..");
  guestDir = mkdtempSync("/tmp/thw-g-");
  guestBin = join(guestDir, "webtest");
  execFileSync("go", ["build", "-o", guestBin, "./cmd/thurm-webtest"], {
    cwd: join(repo, "tailnet"),
    env: { ...process.env, CGO_ENABLED: "0" },
  });
});

test.afterAll(() => {
  h?.stop();
  if (guestDir) rmSync(guestDir, { recursive: true, force: true });
});

// What the page says when it breaks, in the test's output.
test.beforeEach(({ page }) => {
  page.on("console", (m) => {
    if (m.type() === "error" || m.type() === "warning") console.log(`[page ${m.type()}] ${m.text()}`);
  });
  page.on("pageerror", (e) => console.log(`[page error] ${e.message}`));
});

const text = (page: Page) => page.evaluate(() => (window as any).__thurmTest.text() as string);

async function open(page: Page) {
  await page.goto(h.url);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBeGreaterThan(0);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.focusedPane())).not.toBeNull();
  await expect.poll(() => text(page)).toContain("$");
}

test("attaches to a pane and types into it", async ({ page }) => {
  await open(page);
  await page.keyboard.type("echo web-$((40+2))");
  await page.keyboard.press("Enter");
  await expect.poll(() => text(page)).toContain("web-42");
});

test("shows what another client types into the same pane", async ({ page }) => {
  await open(page);
  h.thurm("send", "--pane", String(pane), "echo from-cli-$((1+1))");
  await expect.poll(() => text(page)).toContain("from-cli-2");
});

test("pastes multi-line text", async ({ page }) => {
  await open(page);
  await page.evaluate(() => {
    const data = new DataTransfer();
    data.setData("text/plain", "echo one-$((0+1))\necho two-$((1+1))\n");
    document.getElementById("input")!.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true }));
  });
  await expect.poll(() => text(page)).toContain("one-1");
  await expect.poll(() => text(page)).toContain("two-2");
});

test("scrolls back through history with the wheel", async ({ page }) => {
  await open(page);
  await page.keyboard.type("seq 1 300");
  await page.keyboard.press("Enter");
  await expect.poll(() => text(page)).toContain("300");
  const canvas = page.locator(".pane canvas").first();
  await canvas.hover();
  for (let i = 0; i < 40; i++) await page.mouse.wheel(0, -400);
  await expect.poll(async () => (await text(page)).split("\n").includes("1")).toBe(true);
});

test("ends a selection on release", async ({ page }) => {
  await open(page);
  await page.keyboard.type("echo select-$((6*7))");
  await page.keyboard.press("Enter");
  await expect.poll(() => text(page)).toContain("select-42");
  const box = (await page.locator(".pane canvas").first().boundingBox())!;
  const metrics = await page.evaluate(() => (window as any).__thurmTest.cell());
  const row = (await text(page)).split("\n").indexOf("select-42");
  const y = box.y + (row + 0.5) * metrics.h;
  await page.mouse.move(box.x + 2, y);
  await page.mouse.down();
  await page.mouse.move(box.x + metrics.w * 5.6, y);
  await page.mouse.up();
  const selection = () => page.evaluate(() => (window as any).__thurmTest.selection() as string);
  // Where a drag ends inside a cell differs a little between engines; what it selected is
  // "select" or one cell either side.
  await expect.poll(selection).toMatch(/^sele/);
  const selected = await selection();
  // Moving after the release leaves the selection as it was.
  await page.mouse.move(box.x + metrics.w * 3, y + metrics.h * 2);
  await page.mouse.move(box.x + metrics.w * 1, y + metrics.h * 3);
  expect(await selection()).toBe(selected);
});

test("types through an input method", async ({ page, browserName }) => {
  test.skip(browserName !== "chromium", "IME composition through CDP");
  await open(page);
  const cdp = await page.context().newCDPSession(page);
  await page.keyboard.type("echo ");
  await cdp.send("Input.imeSetComposition", { text: "にほ", selectionStart: 2, selectionEnd: 2 });
  await cdp.send("Input.insertText", { text: "日本" });
  await page.keyboard.press("Enter");
  await expect.poll(() => text(page)).toContain("日本");
});

test("lists agent and program notices", async ({ page }) => {
  await open(page);
  h.thurm("send", "--pane", String(pane), "printf '\\033]777;notify;Build done;All green\\a'");
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.notices())).toContainEqual(
    expect.objectContaining({ pane, title: "Build done", body: "All green" }),
  );
  await expect(page.locator(".notice .title", { hasText: "Build done" })).toBeVisible();
});

test("keeps its connection while the page's own timers are throttled", async ({ page }) => {
  // A hidden tab's timers can be held back past the daemon's limit for a quiet client; the
  // worker clock's messages keep the pings going. Here the page's timers stop altogether.
  test.slow();
  await open(page);
  const sessions = () => page.evaluate(() => (window as any).__thurmTest.sessions() as number);
  const before = await sessions();
  await page.evaluate(() => {
    const stopped = (() => 0) as any;
    window.setTimeout = stopped;
    window.setInterval = stopped;
    window.requestAnimationFrame = stopped;
  });
  // Past the 25 s limit the harness gives the daemon: a dropped page could not reconnect now
  // (its retry is a timer), so it would show as disconnected.
  await page.waitForTimeout(35_000);
  expect(await page.evaluate(() => (window as any).__thurmTest.connected())).toBe(true);
  expect(await sessions()).toBe(before);
});

test("reconnects from the worker clock while the page's own timers are stopped", async ({ page }) => {
  // Whatever a browser does to a hidden tab's timers, a dropped page comes back: its retry is
  // also driven by the worker clock's messages, not only by a page timer.
  test.slow();
  await open(page);
  const sessions = () => page.evaluate(() => (window as any).__thurmTest.sessions() as number);
  const before = await sessions();
  await page.evaluate(() => {
    const stopped = (() => 0) as any;
    window.setTimeout = stopped;
    window.setInterval = stopped;
    window.requestAnimationFrame = stopped;
  });
  await h.restartDaemon();
  pane = h.newPane();
  await expect.poll(sessions, { timeout: 30_000 }).toBeGreaterThan(before);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.connected()), { timeout: 30_000 }).toBe(true);
});

test("reconnects when the daemon comes back", async ({ page }) => {
  await open(page);
  await h.restartDaemon();
  pane = h.newPane();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.connected()), { timeout: 30_000 }).toBe(true);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes()), { timeout: 30_000 }).toContain(pane);
  await expect.poll(() => text(page)).toContain("$");
});

test("cockpit creates tabs, splits, resizes dividers, zooms locally/persisted, closes and undoes close", async ({
  page,
}) => {
  await open(page);
  const initialPane = await page.evaluate(() => (window as any).__thurmTest.focusedPane() as number);
  const initialTabs = await page.evaluate(() => (window as any).__thurmTest.tabs().length as number);

  // 1. New Tab
  await page.locator("#btn-new-tab").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.tabs().length)).toBe(initialTabs + 1);
  const tabPane = await page.evaluate(() => (window as any).__thurmTest.focusedPane() as number);
  expect(tabPane).not.toBe(initialPane);
  await page.locator(".pane canvas").first().click();
  await page.keyboard.type("echo cockpit-tab-ok");
  await page.keyboard.press("Enter");
  await expect.poll(() => text(page)).toContain("cockpit-tab-ok");

  // 2. Split Right
  const revBeforeSplit = await page.evaluate(() => (window as any).__thurmTest.layoutRev() as number);
  await page.locator("#btn-split-right").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(2);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.layoutRev())).toBeGreaterThan(revBeforeSplit);

  // Verify two panes sit side-by-side
  const boxesBefore = await page.locator(".pane").evaluateAll((els) =>
    els.map((el) => {
      const r = el.getBoundingClientRect();
      return { left: r.left, width: r.width };
    }),
  );
  expect(boxesBefore.length).toBe(2);
  const leftWidthBefore = Math.min(...boxesBefore.map((b) => b.width));
  expect(leftWidthBefore).toBeGreaterThan(50);

  // 3. Divider Resize
  const divider = page.locator(".split-divider.horizontal").first();
  await expect(divider).toBeVisible();
  const divBox = (await divider.boundingBox())!;
  const revBeforeDrag = await page.evaluate(() => (window as any).__thurmTest.layoutRev() as number);
  await page.mouse.move(divBox.x + divBox.width / 2, divBox.y + divBox.height / 2);
  await page.mouse.down();
  await page.mouse.move(divBox.x - 100, divBox.y + divBox.height / 2, { steps: 5 });
  await page.mouse.up();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.layoutRev())).toBeGreaterThan(revBeforeDrag);

  const boxesAfter = await page.locator(".pane").evaluateAll((els) =>
    els.map((el) => {
      const r = el.getBoundingClientRect();
      return { left: r.left, width: r.width };
    }),
  );
  const sortedAfter = [...boxesAfter].sort((a, b) => a.left - b.left);
  expect(sortedAfter[0].width).toBeLessThan(boxesBefore.sort((a, b) => a.left - b.left)[0].width - 40);

  // 4. Local vs Persisted Zoom
  const revBeforeLocalZoom = await page.evaluate(() => (window as any).__thurmTest.layoutRev() as number);
  await page.locator("#btn-local-zoom").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(1);
  expect(await page.evaluate(() => (window as any).__thurmTest.layoutRev())).toBe(revBeforeLocalZoom);
  await page.locator("#btn-local-zoom").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(2);

  await page.locator("#btn-zoom").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(1);
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.layoutRev())).toBeGreaterThan(revBeforeLocalZoom);
  await page.locator("#btn-zoom").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(2);

  // 5. Close + Undo Close (SetLayoutIfMatch re-insertion)
  const panesBeforeClose = await page.evaluate(() => (window as any).__thurmTest.panes() as number[]);
  const closingPane = await page.evaluate(() => (window as any).__thurmTest.focusedPane() as number);
  await page.locator("#btn-close-pane").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(1);
  expect(await page.evaluate(() => (window as any).__thurmTest.panes())).not.toContain(closingPane);

  await page.locator("#btn-undo-close").click();
  await expect.poll(() => page.evaluate(() => (window as any).__thurmTest.panes().length)).toBe(2);
  const restoredPanes = await page.evaluate(() => (window as any).__thurmTest.panes() as number[]);
  expect(new Set(restoredPanes)).toEqual(new Set(panesBeforeClose));

  // 6. Permissions Drawer Tab
  await page.locator("#permissions-toggle").click();
  await expect(page.locator("#permissions-panel")).toBeVisible();
});

test("guest share lifecycle enforces 403 on /, 200 on /s/<id>, read-only isolation, control approval, and revoke", async ({
  browser,
}) => {
  test.slow();
  const repo = resolve(import.meta.dirname, "../..");
  const dist = join(repo, "tailnet/internal/web/dist");
  const guestProc = spawn(guestBin, ["--socket", h.env.THURM_SOCKET!, "--dist", dist, "--guest"], {
    env: h.env,
    stdio: ["ignore", "pipe", "inherit"],
  });
  const guestUrl = await new Promise<string>((ok, fail) => {
    let buf = "";
    guestProc.stdout!.on("data", (d) => {
      buf += d;
      const m = buf.match(/listening on (http:\/\/\S+)/);
      if (m) ok(m[1]);
    });
    guestProc.on("exit", (code) => fail(new Error(`guest thurm-webtest exited (${code})`)));
  });

  const sharedPane = h.newPane();
  const privatePane = h.newPane();
  let shareId = "";
  const ctx = await browser.newContext();
  const guestPage = await ctx.newPage();
  try {
    // Non-owner caller gets 403 on / and invalid /s/<id>
    const rootRes = await ctx.request.get(`${guestUrl}/`);
    expect(rootRes.status()).toBe(403);
    const badShareRes = await ctx.request.get(`${guestUrl}/s/AbCdEf0123456789_-abcd`);
    expect(badShareRes.status()).toBe(403);

    // Host creates a read-only share scoped to sharedPane
    const created = JSON.parse(h.thurm("share", "--json", "--pane", String(sharedPane), "--read-only")) as {
      id: string;
      secret: string;
    };
    shareId = created.id;

    // Guest opens /s/<id>#<secret> -> 200 and scrubs #secret immediately
    await guestPage.goto(`${guestUrl}/s/${created.id}#${created.secret}`);
    await expect.poll(() => guestPage.evaluate(() => (window as any).__thurmTest.connected())).toBe(true);
    await expect.poll(() => guestPage.evaluate(() => (window as any).__thurmTest.panes())).toEqual([sharedPane]);
    expect(guestPage.url()).not.toContain(created.secret);
    expect(guestPage.url()).not.toContain("#");

    // Read-only share UI assertions: Tasks and cockpit edit controls hidden, banner shows Read-Only
    await expect(guestPage.locator("#share-banner")).toContainText("Read-Only");
    await expect(guestPage.locator("#todo-toggle")).toBeHidden();
    await expect(guestPage.locator("#btn-new-tab")).toBeHidden();
    await expect(guestPage.locator("#btn-split-right")).toBeHidden();
    await expect(guestPage.locator("#btn-close-pane")).toBeHidden();
    expect(await guestPage.evaluate(() => (window as any).__thurmTest.panes())).not.toContain(privatePane);
    expect(await guestPage.evaluate(() => (window as any).__thurmTest.isReadOnly())).toBe(true);

    // Read-only isolation: typing into guest does NOT reach PTY
    await guestPage.locator(".pane canvas").first().click();
    await guestPage.keyboard.type("echo guest-ro-blocked");
    await guestPage.keyboard.press("Enter");
    await guestPage.waitForTimeout(300);
    expect(await text(guestPage)).not.toContain("guest-ro-blocked");

    // Request Keyboard Control -> CLI approves -> Interactive typing works
    await guestPage.locator(".share-request-control-btn").click();
    await expect(guestPage.locator(".share-control-pending")).toBeVisible();

    let reqId: number | undefined;
    await expect
      .poll(() => {
        const list = JSON.parse(h.thurm("share", "list", "--json")) as Array<{
          id: string;
          pending_control_requests: Array<{ request_id: number }>;
        }>;
        const found = list.find((s) => s.id === shareId);
        reqId = found?.pending_control_requests?.[0]?.request_id;
        return reqId ?? null;
      })
      .not.toBeNull();

    h.thurm("share", "approve", String(reqId!));
    await expect(guestPage.locator("#share-banner")).toContainText("Interactive");
    await expect.poll(() => guestPage.evaluate(() => (window as any).__thurmTest.isReadOnly())).toBe(false);

    await guestPage.locator(".pane canvas").first().click();
    await guestPage.keyboard.type("echo guest-rw-$((20+22))");
    await guestPage.keyboard.press("Enter");
    await expect.poll(() => text(guestPage)).toContain("guest-rw-42");

    // CLI revoke disconnects guest immediately without reconnecting
    h.thurm("share", "revoke", shareId);
    shareId = "";
    await expect.poll(() => guestPage.evaluate(() => (window as any).__thurmTest.connected())).toBe(false);
    await expect(guestPage.locator("#banner")).toContainText(/Share ended|disconnected|revoked/i);
  } finally {
    if (shareId) {
      try {
        h.thurm("share", "revoke", shareId);
      } catch {
        // Already revoked.
      }
    }
    await ctx.close();
    guestProc.kill("SIGKILL");
  }
});
