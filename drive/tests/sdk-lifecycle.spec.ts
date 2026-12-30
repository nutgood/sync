import type { Page } from "@playwright/test";
import { test } from "./benchmark/devices";
import { openAccount, openDevices, visible } from "./benchmark/sdk";
import { holdStore, trackWorker } from "./sdk-faults";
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

for (const mode of ["dedicated", "shared"]) {
  test("a " + mode + " worker reports a busy device and opens once released", async ({devices}) => {
    const {page, peer} = devices;
    await inspectWorker(page);
    const {app, cleanup} = await openDevices(page, peer);
    try {
      const tab = await page.context().newPage();
      if (mode === "dedicated") await inspectWorker(tab);
      await tab.goto(app);
      test.skip(mode === "shared" && !await tab.evaluate(() => typeof SharedWorker === "function"),
        "Requires worker sharing");
      const errors = await tab.evaluate(async () => {
        const reported: string[] = [];
        const outcome = await window.example.open("sample", null, "First", Date.now(), {
          onError: error => reported.push(error.name),
        }).then(state => state.phase, error => error.name);
        return {outcome, reported};
      });
      expect(errors).toEqual({outcome: "DeviceBusyError", reported: ["DeviceBusyError"]});
      // The owner is unaffected, and can also leave during the wait.
      await page.evaluate(() => window.example.space.put("/kept", new Blob(["kept"])));
      const waiting = resume(tab);
      await tab.waitForTimeout(500);
      await page.close();
      expect(await waiting).toBe("ready");
      expect(await tab.evaluate(async () => (await window.example.space.read("/kept")).text())).toBe("kept");
    } finally { await cleanup(); }
  });
}

test("a password protects a replica and hands over after a reload", async ({devices}) => {
  const {page, peer} = devices;
  const {app, cleanup} = await openDevices(page, peer);
  const unlock = (tab: Page, password?: string) => tab.evaluate(password => window.example.open(
    "sample", null, "First", Date.now(), {password}).then(state => state.phase, error => error.name + ": " + error.message), password);
  try {
    const tab = await page.context().newPage();
    await tab.goto(app);
    // An automatic session in another tab still owns the replica.
    expect(await unlock(tab, "first")).toContain("DeviceBusyError");
    await page.evaluate(() => window.example.space.put("/kept", new Blob(["kept"])));
    await page.goto("about:blank");
    expect(await unlock(tab, "first")).toBe("ready");
    await tab.reload();
    expect(await unlock(tab, "second")).toContain("Check your browser password");
    expect(await unlock(tab)).toContain("Check your browser password");
    expect(await unlock(tab, "first")).toBe("ready");
    expect(await tab.evaluate(async () => {
      await window.example.select();
      return (await window.example.space.read("/kept")).text();
    })).toBe("kept");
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

for (const order of ["together", "original first", "replacement first"]) {
  test("two tabs opening while the shared worker loads get one replica, " + order, async ({devices}) => {
    const {page} = devices;
    const {app, cleanup} = await openAccount(page);
    try {
      test.skip(!await page.evaluate(() => typeof SharedWorker === "function" && !!navigator.locks.query),
        "Requires worker sharing and lock inspection");
      await page.evaluate(() => window.example.sync.close());
      const other = await page.context().newPage();
      await Promise.all([page.goto(app), other.goto(app)]);
      // Hold each connection's first message. The worker hasn't started
      // watching either lease yet, as when its script is still downloading.
      const hold = (tab: Page) => tab.evaluateHandle(() => {
        const waiting: (() => void)[] = [];
        let released = false;
        window.SharedWorker = class extends SharedWorker {
          constructor(url: string | URL, options?: string | WorkerOptions) {
            super(url, options);
            if (released) return;
            const port = this.port;
            const send = port.postMessage;
            port.postMessage = message => {
              port.postMessage = send;
              waiting.push(() => port.postMessage(message));
            };
          }
        };
        return {
          waiting,
          release() {
            released = true;
            // A replaced port is already closed. Only its successor can send.
            waiting.at(-1)!();
          },
        };
      });
      await page.clock.install();
      const a = await hold(page);
      const b = await hold(other);
      const first = failure(page);
      await expect.poll(() => a.evaluate(h => h.waiting.length)).toBe(1);
      await page.clock.fastForward(order === "together" ? 2000 : 16_000);
      const second = failure(other);
      await expect.poll(() => b.evaluate(h => h.waiting.length)).toBe(1);
      if (order === "together") {
        // A slow download still has both original ports after four seconds.
        await page.clock.fastForward(4100);
        expect(await a.evaluate(h => h.waiting.length)).toBe(1);
        await Promise.all([a, b].map(tab => tab.evaluate(h => h.release())));
      } else {
        // Only the first tab has reached 28 seconds. Its replacement and
        // the second tab's original worker can now finish in either order.
        await page.clock.fastForward(13_000);
        await expect.poll(() => a.evaluate(h => h.waiting.length)).toBe(2);
        expect(await b.evaluate(h => h.waiting.length)).toBe(1);
        const original = order === "original first";
        await (original ? b : a).evaluate(h => h.release());
        expect(await (original ? second : first)).toBe("ready");
        await (original ? a : b).evaluate(h => h.release());
      }
      expect(await Promise.all([first, second])).toEqual(["ready", "ready"]);
      for (const tab of [page, other]) {
        expect(await tab.evaluate(() => window.example.error?.name)).toBeUndefined();
        await tab.evaluate(() => window.example.select());
      }
      await page.evaluate(() => window.example.space.put("/shared", new Blob(["one replica"])));
      expect(await other.evaluate(async () => (await window.example.space.read("/shared")).text())).toBe("one replica");
      const sessions = await page.evaluate(async () => (await navigator.locks.query()).held!
        .filter(lock => lock.name?.startsWith("sync-tab-")).map(lock => lock.name!.split("/")[1]));
      expect(sessions).toHaveLength(2);
      expect(sessions[0]).toBe(sessions[1]);
      await expect.poll(() => page.evaluate(async () => (await navigator.locks.query()).held!
        .filter(lock => lock.name?.startsWith("sync-load-")))).toHaveLength(0);
      // A port abandoned before sending its first message must not keep
      // the storage writer alive after both real tabs have closed.
      await Promise.all([page, other].map(tab => tab.evaluate(() => window.example.sync.close())));
      expect(await resume(page)).toBe("ready");
    } finally { await cleanup(); }
  });
}

test("a stalled tab cannot keep the replica on a dead worker after a crash", async ({devices}) => {
  const {page, peer} = devices;
  await trackWorker(page);
  const {app, cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => typeof SharedWorker === "function" && !!navigator.locks.query),
      "Requires worker sharing and lock inspection");
    const tab = await page.context().newPage();
    await tab.goto(app);
    // Reproduce a busy second tab. It keeps its lease for the same
    // session until reload, even after the worker has stopped.
    await tab.evaluate(async () => {
      const {held} = await navigator.locks.query();
      const lease = held!.find(lock => lock.name?.startsWith("sync-tab-"))!.name!;
      const name = lease.slice(0, lease.lastIndexOf("/") + 1) + crypto.randomUUID();
      await new Promise<void>((resolve, reject) => {
        navigator.locks.request(name, () => {
          resolve();
          return new Promise<void>(() => {});
        }).catch(reject);
      });
    });
    await page.evaluate(() => window.workerPort.postMessage({id: 12345}));
    await expect.poll(() => page.evaluate(() => window.example.error?.message)).toBe("Sync worker stopped unexpectedly.");
    const sessions = () => page.evaluate(async () => (await navigator.locks.query()).held!
      .filter(lock => lock.name?.startsWith("sync-tab-")).map(lock => lock.name!.split("/")[1]));
    await expect.poll(sessions).toHaveLength(1);
    expect(await resume(page)).toBe("ready");
    await tab.reload();
    expect(await resume(tab)).toBe("ready");
    const live = await sessions();
    expect(live).toHaveLength(2);
    expect(live[0]).toBe(live[1]);
  } finally { await cleanup(); }
});

test("a crashed worker rejects outstanding requests and the replica reopens", async ({devices}) => {
  const {page, peer} = devices;
  await trackWorker(page);
  const {link, cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => typeof SharedWorker === "function"), "Worker sharing unavailable");
    link.down.delay = later;
    const outcome = await page.evaluate(async () => {
      const app = window.example;
      const pending = app.sync.enrollments().then(() => "done", error => error.message);
      // A malformed private message raises an uncaught error in the worker.
      window.workerPort.postMessage({id: 12345});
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

for (const shared of [true, false]) for (const operation of ["execute", "put"] as const) {
  test("a " + (shared ? "shared" : "dedicated") + " worker crash during " + operation + " leaves an unknown outcome", async ({devices}) => {
    test.skip(operation === "execute" && process.env.SYNC_WASM_SQLITE === "0", "File-only build");
    const {page, peer} = devices;
    if (!shared) await inspectWorker(page);
    await trackWorker(page);
    const {cleanup} = await openDevices(page, peer);
    try {
      if (operation === "execute") await page.evaluate(() => window.example.loadLibrary(true));
      const release = await holdStore(page);
      const outcome = await page.evaluate(async operation => {
        const {db, space, sync} = window.example;
        const name = (work: Promise<unknown>) => work.then(() => "done", error => error.name);
        const saving = name(operation === "put" ? space.put("/crash", new Blob(["x"])) :
          db.execute("INSERT INTO tracks VALUES (1,'crash',0,NULL)"));
        await new Promise(resolve => setTimeout(resolve, 200));
        window.workerPort.postMessage({id: 12345});
        return {saving: await saving, later: await name(sync.status())};
      }, operation);
      expect(outcome).toEqual({saving: "UnknownOutcomeError", later: "Error"});
      await release();
      // The commit is atomic. Either result is valid, and the replica works.
      expect(await resume(page)).toBe("ready");
      const count = await page.evaluate(async operation => {
        const app = window.example;
        if (operation === "execute") return app.loadLibrary();
        return (await app.space.list()).length;
      }, operation);
      expect([0, 1]).toContain(count);
      await page.evaluate(async () => {
        await window.example.space.put("/after", new Blob(["after"]));
        await window.example.space.flush();
      });
    } finally { await cleanup(); }
  });
}

test("the last tab to close waits for a save from a tab that closed before it", async ({devices}) => {
  // A file write can still be cancelled at this point. A statement cannot.
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {app, link, cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => typeof SharedWorker === "function"), "Worker sharing unavailable");
    const tab = await page.context().newPage();
    await tab.goto(app);
    expect(await resume(tab)).toBe("ready");
    await page.evaluate(async () => {
      await window.example.loadLibrary(true);
      await window.example.sync.flush();
    });
    // An engine with no work of its own stops at once and cannot hide this.
    link.online(false);
    await expect.poll(() => page.evaluate(async () => (await window.example.sync.status()).online)).toBe(false);
    await page.waitForTimeout(500);
    const release = await holdStore(page);
    await page.evaluate(async () => {
      const {db, sync} = window.example;
      const saving = db.execute("INSERT INTO tracks VALUES (1,'kept',0,NULL)").then(() => "saved", error => error.name);
      await new Promise(resolve => setTimeout(resolve, 200));
      window.closing = Promise.all([saving, sync.close()]).then(([result]) => result);
    });
    const other = tab.evaluate(async () => {
      const started = performance.now();
      await window.example.sync.close();
      return performance.now() - started;
    });
    await page.waitForTimeout(500);
    await release();
    expect(await page.evaluate(() => window.closing)).toBe("saved");
    expect(await other).toBeLessThan(3000);
    expect(await resume(tab)).toBe("ready");
    expect(await tab.evaluate(() => window.example.loadLibrary())).toBe(1);
  } finally { await cleanup(); }
});

test("a request that the worker cannot read rejects every pending call", async ({devices, browserName}) => {
  test.skip(browserName !== "chromium", "Requires a cross-origin isolated page with a shared worker");
  const {page, peer} = devices;
  await trackWorker(page);
  // The browser cannot tell that a rewritten page came from this computer.
  await page.context().grantPermissions(["local-network-access"]);
  await page.context().route("**/", async route => {
    const response = await route.fetch();
    await route.fulfill({response, headers: {...response.headers(), "cross-origin-embedder-policy": "credentialless"}});
  });
  const {link, cleanup} = await openDevices(page, peer);
  try {
    expect(await page.evaluate(() => crossOriginIsolated && typeof SharedWorker === "function")).toBe(true);
    if (process.env.SYNC_WASM_SQLITE !== "0") {
      // The SDK copies shared memory in the page before sending it.
      expect(await page.evaluate(async () => {
        const app = window.example;
        await app.loadLibrary(true);
        const bytes = new Uint8Array(new SharedArrayBuffer(8), 2, 3);
        bytes.set([1, 2, 3]);
        await app.db.execute("INSERT INTO tracks VALUES (1,'shared',0,?)", [bytes]);
        return [...(await app.db.query("SELECT cover FROM tracks")).rows[0][0] as Uint8Array];
      })).toEqual([1, 2, 3]);
    }
    link.down.delay = later;
    const outcome = await page.evaluate(async () => {
      const app = window.example;
      const pending = app.sync.enrollments().then(() => "done", error => error.message);
      window.workerPort.postMessage({id: 12345, action: {op: "status"}, extra: new SharedArrayBuffer(8)});
      const settled = await Promise.race([pending, new Promise(resolve => setTimeout(() => resolve("waiting"), 5000))]);
      await new Promise(resolve => setTimeout(resolve, 0));
      return {settled, reported: app.error?.message, next: await app.sync.status().then(() => "done", error => error.name)};
    });
    expect(outcome.settled).not.toBe("waiting");
    expect(outcome.reported).toContain("could not read a request");
    expect(outcome.next).toBe("SyncError");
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

test("a missing sign-in is distinct from a cancelled request and from a broken callback", async ({devices}) => {
  const {page, peer} = devices;
  const {app, cleanup} = await openDevices(page, peer);
  try {
    const tab = await page.context().newPage();
    // Reach the limit of a callback that never finishes without waiting for it.
    await tab.addInitScript(() => {
      window.setTimeout = new Proxy(window.setTimeout, {apply(target, receiver, args) {
        if (args[1] === 30_000) args[1] = 100;
        return Reflect.apply(target, receiver, args);
      }});
    });
    await tab.goto(app);
    const open = (kind: string) => tab.evaluate(async kind => {
      const reported: string[] = [];
      const name = await window.example.open("nobody", null, "New", Date.now(), {
        getToken: (() => {
          if (kind === "never") return new Promise(() => {});
          return kind === "number" ? 5 : kind === "null" ? null : undefined;
        }) as () => null,
        onTokenError: error => { reported.push((error as Error).name); },
      }).then(state => state.phase, error => error.name);
      await window.example.sync.close();
      return {name, reported: [...new Set(reported)]};
    }, kind);
    expect(await open("null")).toEqual({name: "SignInRequiredError", reported: []});
    expect(await open("undefined")).toEqual({name: "SignInRequiredError", reported: []});
    expect(await open("number")).toEqual({name: "SyncError", reported: ["TypeError"]});
    expect(await open("never")).toEqual({name: "SyncError", reported: ["TimeoutError"]});
  } finally { await cleanup(); }
});

test("a pending reset leaves an enrolled browser ready to sync and cancel it", async ({devices}) => {
  const {page, peer} = devices;
  const {requestReset, open, cleanup} = await openDevices(page, peer);
  try {
    await page.evaluate(async () => {
      const {sync, space} = window.example;
      await space.put("/before", new Blob(["saved"]));
      await sync.flush();
      await sync.close();
    });
    await requestReset();
    expect(await open(page)).toBe("ready");
    const when = await page.evaluate(async () => {
      await window.example.select();
      const {sync, space} = window.example;
      await space.put("/during", new Blob(["still working"]));
      return (await sync.flush()).resetAt;
    });
    expect(when).toBeGreaterThan(Date.now());
    await visible(page, ["before", "during"], 10_000);
    await visible(peer, ["before", "during"], 10_000);
    await page.evaluate(() => window.example.sync.cancelReset());
    for (const tab of [page, peer]) {
      await expect.poll(() => tab.evaluate(async () => (await window.example.sync.status()).resetAt)).toBeNull();
    }
    await page.evaluate(() => window.example.sync.close());
    expect(await open(page)).toBe("ready");
    expect(await page.evaluate(async () => (await window.example.sync.status()).resetAt)).toBeNull();
  } finally {
    await cleanup();
  }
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
    // A missing chain alone is inconclusive. Keep the local device and drafts
    // until Sync confirms the reset. The next attempt must still be able to export.
    await context.route("**/v1/me", route => route.fulfill({
      status: 401, headers: {"access-control-allow-origin": link.web}, body: "",
    }));
    await context.route("**/v1/accounts/*/chain**", route => route.fulfill({
      status: 404, headers: {"access-control-allow-origin": link.web}, body: "",
    }));
    link.online(true);
    const removed = (tab: Page) => tab.evaluate(async () => (await window.example.open(
      "sample", {token: "unused", lifetime: 900_000}, "Second")).phase);
    expect(await peer.evaluate(() => window.example.open("sample", {token: "unused", lifetime: 900_000}, "Second")
      .then(() => "opened", error => error.name))).toBe("SignInRequiredError");
    await peer.evaluate(() => window.example.sync.close());
    await context.route("**/v1/accounts/*/chain**", route => route.fulfill({
      status: 401, contentType: "application/problem+json", headers: {"access-control-allow-origin": link.web},
      json: {type: "urn:fsync:error:unauthorized:account_reset", code: "unauthorized", status: 401, title: "Account reset"},
    }));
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

test("a constraint conflict can be repaired with every kind of SQL value", async ({devices}) => {
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {link, cleanup} = await openDevices(page, peer);
  try {
    await page.evaluate(async () => {
      const app = window.example;
      app.db = await app.space.sqlite.create("stock", {version: 1,
        ddl: "CREATE TABLE stock (id INTEGER PRIMARY KEY, n INTEGER CHECK (n >= 0), note)",
        rules: [{table: "stock", column: "n", merge: "counter"}]});
      await app.db.execute("INSERT INTO stock VALUES (1,1,NULL),(2,1,NULL),(3,1,NULL),(4,1,NULL),(5,1,NULL)");
      await app.sync.flush();
    });
    await expect.poll(() => peer.evaluate(async () => {
      await window.example.sync.flush();
      return (await window.example.space.sqlite.catalogue()).length;
    })).toBe(1);
    await peer.evaluate(async () => {
      const {sqlite} = window.example.space;
      const [found] = await sqlite.catalogue();
      window.example.db = await sqlite.open(found.name, found.schema);
      await window.example.db.refresh();
    });
    // Each device takes the last item. Together they break the constraint.
    link.online(false);
    for (const tab of [page, peer]) await tab.evaluate(() => window.example.db.execute("UPDATE stock SET n = n - 1"));
    link.online(true);
    for (const tab of [page, peer]) await expect.poll(() => tab.evaluate(async () => {
      await window.example.sync.flush();
      return (await window.example.db.refresh()).conflictCount;
    }), {timeout: 30_000}).toBe(5);
    const repaired = await page.evaluate(async () => {
      const {db} = window.example;
      const refused: string[] = [];
      const repair = async (note: Parameters<typeof db.adjust>[2][number][1]) => {
        const [{guard}] = db.state.conflicts;
        await db.adjust(0, guard, [["n", 0], ["note", note]]).catch(error => refused.push(error.name));
      };
      for (const note of [NaN, 2 ** 60]) await repair(note);
      const unchanged = db.state.conflictCount;
      for (const note of [1n, 2n ** 60n, {real: 2 ** 60}, 6.02e23, new Uint8Array([7, 8])]) await repair(note);
      const {rows} = await db.query("SELECT note, typeof(note) FROM stock ORDER BY typeof(note), note");
      return {refused, unchanged, left: db.state.conflictCount,
        rows: rows.map(([note, type]) => [note instanceof Uint8Array ? [...note].join() : String(note), type])};
    });
    expect(repaired).toEqual({
      refused: ["TypeError", "TypeError"], unchanged: 5, left: 0,
      rows: [["7,8", "blob"], ["1", "integer"], [String(2n ** 60n), "integer"], [String(2 ** 60), "real"], ["6.02e+23", "real"]],
    });
  } finally { await cleanup(); }
});
