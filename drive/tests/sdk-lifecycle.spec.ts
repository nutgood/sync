import type { Page } from "@playwright/test";
import { test } from "./benchmark/devices";
import { openDevices, visible } from "./benchmark/sdk";
import { expect, inspectWorker } from "./fixtures";

test.skip(process.env.DRIVE_SDK_TEST !== "1", "Requires the standalone browser example");

const later = 10 * 60_000;
// Reopen the saved device without a new login.
const resume = (page: Page) => page.evaluate(async () => {
  const app = window.example;
  const {phase} = await app.open("sample", null, "First");
  if (phase === "ready") await app.select();
  return phase;
});
const failure = (page: Page) => page.evaluate(() => window.example.open("sample", null, "First")
  .then(state => state.phase, error => error.name));

for (const shared of [true, false]) {
  const mode = shared ? "shared" : "dedicated";
  test("a " + mode + " worker hands over its replica while the server is stalled", async ({devices}) => {
    const {page, peer} = devices;
    if (!shared) await inspectWorker(page);
    const {link, cleanup} = await openDevices(page, peer);
    try {
      const stall = async () => {
        // Requests arrive, but their responses never do.
        link.online(false);
        link.down.delay = later;
        link.online(true);
        const sent = link.up.bytes;
        await expect.poll(() => link.up.bytes - sent, {timeout: 20_000}).toBeGreaterThan(0);
      };
      await stall();
      const closed = await page.evaluate(async () => {
        const {space, sync} = window.example;
        await space.put("/first", new Blob(["first"]));
        const started = performance.now();
        await sync.close();
        return performance.now() - started;
      });
      expect(closed).toBeLessThan(4000);
      // Fail the connection attempt at once and use the local replica.
      link.online(false);
      link.down.delay = 0;
      expect(await resume(page)).toBe("ready");
      expect(await page.evaluate(async () => (await window.example.space.pending()).length)).toBe(1);
      await stall();
      await page.evaluate(() => window.example.space.put("/second", new Blob(["second"])));
      // An ordinary refresh gets no chance to close.
      await page.reload();
      link.online(false);
      link.down.delay = 0;
      expect(await resume(page)).toBe("ready");
      expect(await page.evaluate(async () => (await window.example.space.pending()).length)).toBe(2);
      link.online(true);
      await visible(peer, ["first", "second"], 30_000);
    } finally { await cleanup(); }
  });
}

test("a tab can take over while the previous one is opening or closing", async ({devices}) => {
  const {page, peer} = devices;
  const {app, cleanup} = await openDevices(page, peer);
  try {
    let current = page;
    for (const wait of [0, 20, 80, 300]) {
      const next = await page.context().newPage();
      await next.goto(app);
      if (current !== page) {
        // Navigation can end this call before it returns.
        void current.evaluate(() => { void window.example.open("sample", null, "First").catch(() => {}); }).catch(() => {});
        await current.waitForTimeout(wait);
      }
      await current.goto("about:blank");
      expect(await resume(next)).toBe("ready");
      await next.reload();
      current = next;
    }
    // Reopening on the same page does not need an artificial delay.
    for (let i = 0; i < 4; i++) {
      expect(await resume(current)).toBe("ready");
      await current.evaluate(() => window.example.sync.close());
    }
  } finally { await cleanup(); }
});

test("a replica in use elsewhere reports a distinct error and opens once released", async ({devices}) => {
  const {page, peer} = devices;
  await page.context().addInitScript(() => Object.defineProperty(window, "SharedWorker", {value: undefined}));
  const {app, cleanup} = await openDevices(page, peer);
  try {
    const tab = await page.context().newPage();
    await tab.goto(app);
    expect(await failure(tab)).toBe("DeviceBusyError");
    // The owner is unaffected, and can also leave during the wait.
    await page.evaluate(() => window.example.space.put("/kept", new Blob(["kept"])));
    const waiting = resume(tab);
    await tab.waitForTimeout(500);
    await page.close();
    expect(await waiting).toBe("ready");
    expect(await tab.evaluate(async () => (await window.example.space.read("/kept")).text())).toBe("kept");
  } finally { await cleanup(); }
});

test("closing reports the outcome of local saves already in progress", async ({devices}) => {
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const saved = await page.evaluate(async () => {
      const app = window.example;
      await app.loadLibrary(true);
      await app.db.execute("INSERT INTO tracks VALUES (1,'one',0,NULL)");
      const work = Array.from({length: 12}, () => app.db.execute("UPDATE tracks SET plays = plays + 1")
        .then(() => "saved", error => error.name));
      await work[0];
      await app.sync.close();
      return Promise.all(work);
    });
    expect(saved[0]).toBe("saved");
    // Requests that never started are cancelled. None has an unknown result.
    expect(saved.every(result => result === "saved" || result === "AbortError")).toBe(true);
    expect(await resume(page)).toBe("ready");
    const plays = await page.evaluate(async () => {
      await window.example.loadLibrary();
      return (await window.example.db.query("SELECT plays FROM tracks")).rows[0][0];
    });
    expect(plays).toBe(saved.filter(result => result === "saved").length);
  } finally { await cleanup(); }
});

test("a save that outlasts the shutdown limit has an unknown outcome instead of a cancellation", async ({devices}) => {
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => typeof indexedDB.databases === "function"), "Cannot find the database");
    const outcome = await page.evaluate(async () => {
      await window.example.loadLibrary(true);
      const {db, sync} = window.example;
      const name = (await indexedDB.databases()).map(db => db.name!).find(db => db.startsWith("sync-v1-"))!;
      const blocker = await new Promise<IDBDatabase>(resolve => {
        const request = indexedDB.open(name);
        request.onsuccess = () => resolve(request.result);
      });
      // Occupy the store, like a slow disk, so the commit stays queued.
      let held = true;
      const store = blocker.transaction(["rows", "blobs"], "readwrite").objectStore("rows");
      const hold = () => { if (held) store.count().onsuccess = hold; };
      hold();
      const saving = db.execute("INSERT INTO tracks VALUES (1,'slow',0,NULL)").then(() => "saved", error => error.name);
      await new Promise(resolve => setTimeout(resolve, 200));
      const started = performance.now();
      await sync.close();
      const elapsed = performance.now() - started;
      held = false;
      blocker.close();
      return {saving: await saving, bounded: elapsed < 4000};
    });
    expect(outcome).toEqual({saving: "UnknownOutcomeError", bounded: true});
    expect(await resume(page)).toBe("ready");
  } finally { await cleanup(); }
});

test("a crashed worker rejects outstanding requests and the replica reopens", async ({devices}) => {
  const {page, peer} = devices;
  await page.addInitScript(() => {
    const Native = window.SharedWorker;
    if (!Native) return;
    window.SharedWorker = class extends Native {
      constructor(url: string | URL, options?: string | WorkerOptions) {
        super(url, options);
        Object.assign(window, {workerPort: this.port});
      }
    };
  });
  const {link, cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => "workerPort" in window), "Worker sharing unavailable");
    link.down.delay = later;
    const outcome = await page.evaluate(async () => {
      const app = window.example;
      const pending = app.sync.enrollments().then(() => "done", error => error.message);
      // A malformed private message raises an uncaught error in the worker.
      (window as typeof window & {workerPort: MessagePort}).workerPort.postMessage({id: 12345});
      const message = await pending;
      await new Promise(resolve => setTimeout(resolve, 0));
      return {message, reported: app.error?.message};
    });
    const message = "Sync worker stopped unexpectedly.";
    expect(outcome).toEqual({message, reported: message});
    link.online(false);
    link.down.delay = 0;
    expect(await resume(page)).toBe("ready");
  } finally { await cleanup(); }
});

test("a failing token callback blocks neither offline access nor renewal by device proof", async ({devices, browserName}) => {
  test.skip(browserName !== "chromium", "Requires routing dedicated worker requests");
  const {page, peer} = devices;
  await inspectWorker(page);
  let expiry = 0;
  const renewals: unknown[] = [];
  await page.context().route("**/v1/sessions**", async route => {
    const request = route.request();
    if (request.method() !== "POST") return route.fallback();
    if (new URL(request.url()).pathname === "/v1/sessions") renewals.push(request.postDataJSON().id_token);
    const response = await route.fetch().catch(() => undefined);
    if (!response) return route.abort();
    if (!new URL(request.url()).pathname.endsWith("/prove") || !response.ok()) return route.fulfill({response});
    // Report a session that needs renewal on the next open.
    expiry = Math.ceil(Date.now() / 1000 + 5) * 1000;
    const expires_at = new Date(expiry).toISOString().replace(".000", "");
    await route.fulfill({response, json: {...await response.json(), expires_at}});
  });
  const {link, cleanup} = await openDevices(page, peer);
  try {
    await page.evaluate(async () => {
      await window.example.space.put("/local", new Blob(["on this device"]));
      await window.example.sync.flush();
      await window.example.sync.close();
    });
    await expect.poll(() => Date.now() > expiry, {timeout: 10_000}).toBe(true);
    link.online(false);
    const open = () => page.evaluate(async () => {
      const app = window.example;
      const failures: string[] = [];
      const {phase} = await app.open("sample", null, "First", Date.now(), {
        getToken: () => Promise.reject(new TypeError("Failed to fetch")),
        onTokenError: error => failures.push((error as Error).message),
      });
      if (phase !== "ready") return {phase, text: "", failures};
      await app.select();
      const text = await (await app.space.read("/local")).text();
      return {phase, text, failures: [...new Set(failures)]};
    });
    expect(await open()).toEqual({phase: "ready", text: "on this device", failures: ["Failed to fetch"]});
    await page.evaluate(() => window.example.sync.close());
    link.online(true);
    renewals.length = 0;
    expect((await open()).phase).toBe("ready");
    await page.evaluate(async () => {
      await window.example.space.put("/renewed", new Blob(["x"]));
      await window.example.space.flush();
    });
    expect(renewals.length).toBeGreaterThan(0);
    expect(renewals.every(token => token == null)).toBe(true);
    await visible(peer, ["renewed"], 15_000);
  } finally { await cleanup(); }
});

test("a missing sign-in is distinct from a cancelled request", async ({devices}) => {
  const {page, peer} = devices;
  const {app, cleanup} = await openDevices(page, peer);
  try {
    const tab = await page.context().newPage();
    await tab.goto(app);
    expect(await tab.evaluate(() => window.example.open("nobody", null, "New")
      .then(state => state.phase, error => error.name))).toBe("SignInRequiredError");
  } finally { await cleanup(); }
});

test("a removed device exports pending writes, refuses enrollment and starts over once cleared", async ({devices, browserName}) => {
  test.skip(browserName !== "chromium", "Requires routing dedicated worker requests");
  const {page, peer} = devices;
  await inspectWorker(peer);
  const {app, link, open, cleanup} = await openDevices(page, peer);
  const context = peer.context();
  try {
    const before = await peer.evaluate(async () => {
      const {phase, ...state} = await window.example.sync.begin();
      return phase === "ready" && "device" in state ? state.device : null;
    });
    expect(await peer.evaluate(() => window.example.sync.forgetRemoved().then(() => "cleared", error => error.message)))
      .toContain("still active");
    link.online(false);
    await peer.evaluate(async () => {
      const {space, sync} = window.example;
      await space.putMany([
        {path: "/draft", file: new Blob(["unsent"])}, {path: "/empty", file: new Blob()},
      ]);
      await sync.close();
    });
    // The server no longer knows this device or, after a reset, its account.
    await context.route("**/v1/me", route => route.fulfill({
      status: 401, headers: {"access-control-allow-origin": link.web}, body: "",
    }));
    await context.route("**/v1/accounts/*/chain**", route => route.fulfill({
      status: 404, headers: {"access-control-allow-origin": link.web}, body: "",
    }));
    link.online(true);
    const removed = (tab: Page) => tab.evaluate(async () => (await window.example.open(
      "sample", {token: "unused", lifetime: 900_000}, "Second")).phase);
    expect(await removed(peer)).toBe("removed");
    const recovery = await peer.evaluate(async () => {
      const {sync} = window.example;
      const name = (work: Promise<unknown>) => work.then(() => "allowed", error => error.name);
      const refused = [await name(sync.requestEnrollment()), await name(sync.recover("FSMK1")),
        await name(sync.signInPlaintext())];
      const [write] = await sync.pending();
      const files = await sync.exportPending(write);
      const text = await Promise.all(files.map(async file => [file.name, await file.data.text()]));
      const again = await sync.pending();
      await sync.close();
      return {refused, count: write.files, text, kept: again.length};
    });
    expect(recovery).toEqual({
      refused: ["DeviceRemovedError", "DeviceRemovedError", "DeviceRemovedError"],
      count: 2, text: [["draft", "unsent"], ["empty", ""]], kept: 1,
    });
    await context.unrouteAll();

    // Two ordinary tabs that share the removed replica.
    const tabs = [await context.newPage(), await context.newPage()];
    for (const tab of tabs) {
      await tab.goto(app);
      expect(await removed(tab)).toBe("removed");
    }
    await tabs[0].evaluate(() => window.example.sync.forgetRemoved());
    await expect.poll(() => tabs[1].evaluate(() => window.example.error?.name)).toBe("DeviceRemovedError");
    expect(await tabs[0].evaluate(() => window.example.sync.begin().then(() => "open", error => error.name)))
      .toBe("AbortError");

    expect(await open(tabs[0])).toBe("newDevice");
    const pair = await tabs[0].evaluate(async () => {
      const phase = await window.example.sync.requestEnrollment();
      if (phase.phase !== "pairing") throw new Error("Expected device approval");
      return phase;
    });
    await page.evaluate(async code => {
      const {sync} = window.example;
      const request = (await sync.enrollments()).find(item => item.code === code);
      if (!request) throw new Error("No matching request");
      await sync.approve(request);
    }, pair.code);
    const after = await tabs[0].evaluate(async () => {
      const {sync} = window.example;
      const state = await sync.awaitEnrollment();
      return {phase: state.phase, device: "device" in state ? state.device : null, pending: (await sync.pending()).length};
    });
    expect(after.phase).toBe("ready");
    expect(after.pending).toBe(0);
    expect(!!before && !!after.device && after.device !== before).toBe(true);
  } finally { await cleanup(); }
});

test("SQL REAL values survive a write, a read and synchronization bit for bit", async ({devices}) => {
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    // A fixed seed reproduces the same values. A build without serde_json's
    // float_roundtrip feature would change about one in ten of them.
    let seed = 0x2545f491;
    const random = () => {
      seed = Math.imul(seed ^ (seed >>> 15), seed | 1);
      seed ^= seed + Math.imul(seed ^ (seed >>> 7), seed | 61);
      return ((seed ^ (seed >>> 14)) >>> 0) / 2 ** 32;
    };
    const values = [0.9452706955539223, 6.02e23, -1e300, 5e-324, 2 ** 63,
      ...Array.from({length: 400}, () => (random() + random() / 2 ** 32) * 360 - 180)];
    const local = await page.evaluate(async values => {
      const app = window.example;
      await app.loadLibrary(true);
      const {db} = app;
      // An untyped column keeps the storage class of each parameter.
      const places = values.map((_, i) => "(" + i + ",0,?)").join(",");
      await db.execute("INSERT INTO tracks (id,plays,cover) VALUES " + places, values);
      await db.execute("INSERT INTO tracks (id,plays,cover) VALUES (-1,0,?),(-2,0,?)", [{real: 2}, 2]);
      await app.sync.flush();
      const types = (await db.query("SELECT typeof(cover) FROM tracks WHERE id < 0 ORDER BY id")).rows.flat();
      const {rows} = await db.query("SELECT cover, typeof(cover) FROM tracks WHERE id >= 0 ORDER BY id");
      return {types, wrong: rows.filter(([value, type], i) => value !== values[i] || type !== "real").length, count: rows.length};
    }, values);
    expect(local).toEqual({types: ["integer", "real"], wrong: 0, count: values.length});
    await expect.poll(() => peer.evaluate(async () => {
      await window.example.sync.flush();
      return (await window.example.space.sqlite.catalogue()).length;
    })).toBe(1);
    expect(await peer.evaluate(async values => {
      await window.example.loadLibrary();
      const {rows} = await window.example.db.query("SELECT cover FROM tracks WHERE id >= 0 ORDER BY id");
      return rows.length === values.length && rows.every(([value], i) => value === values[i]);
    }, values)).toBe(true);
  } finally { await cleanup(); }
});
