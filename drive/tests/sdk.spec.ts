import { test } from "./benchmark/devices";
import { openDevices, visible } from "./benchmark/sdk";
import { expect } from "./fixtures";

test.skip(process.env.DRIVE_SDK_TEST !== "1", "Build the standalone SDK and run its integration tests");

test("an independent browser app syncs between devices, persists and checks versions", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup, reopen} = await openDevices(page, peer);
  try {
    const result = await page.evaluate(async () => {
      const {space} = window.example;
      const input = [{path: "/empty", file: new Blob()}, {path: "/hello", file: new Blob(["hello"])}];
      const counts: number[] = [];
      const {ids, write} = await space.putMany(input, {onProgress: n => counts.push(n)});
      return {count: ids.length, bytes: write.bytes, progress: counts.at(-1), receipt: !!write.intent};
    });
    expect(result).toEqual({count: 2, bytes: 5, progress: 5, receipt: true});
    await visible(peer, ["empty", "hello"], 15_000);
    const check = () => peer.evaluate(async () => {
      const {space} = window.example;
      return [(await space.read("/empty")).size, await (await space.read("/hello", {range: [1, 4]})).text()];
    });
    expect(await check()).toEqual([0, "ell"]);
    await reopen(peer);
    expect(await check()).toEqual([0, "ell"]);
    const current = await peer.evaluate(async () => {
      const {space} = window.example;
      const version = (await space.stat("/hello"))?.version;
      if (!version) throw new Error("Missing version");
      await space.put("/hello", new Blob(["new"]), {expectedVersion: version});
      await space.flush();
      const old = await (await space.read("/hello", {version})).text();
      const stale = await space.put("/hello", new Blob(["stale"]), {expectedVersion: version})
        .then(() => true, () => false);
      return {old, stale, current: await (await space.read("/hello")).text()};
    });
    expect(current).toEqual({old: "hello", stale: false, current: "new"});
    const blob = await peer.evaluate(async () => {
      const app = window.example;
      const {id, write} = await app.space.putBlob("art", new Blob(["paint"], {type: "text/plain"}));
      await app.sync.flush();
      if (write.bytes !== 5) throw new Error("Unexpected blob length");
      return id;
    });
    await page.evaluate(() => window.example.sync.flush());
    await expect.poll(() => page.evaluate(async id => {
      const space = window.example.space;
      if (!(await space.blobs()).some(b => b.id === id)) return "";
      return (await space.getBlob(id, {range: [2, 5]})).text();
    }, blob)).toBe("int");
  } finally { await cleanup(); }
});

test("an offline receipt survives reopening and can be discarded or sent after reconnect", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup, link} = await openDevices(page, peer);
  try {
    link.online(false);
    const durable = await page.evaluate(async () => {
      const {space} = window.example;
      const {write} = await space.put("/queued", new Blob(["offline payload"]));
      const failure = await space.flush().then(() => null, error => error.name);
      if (failure !== "OfflineError") throw new Error("An offline write appeared settled (" + failure + ")");
      return write;
    });
    await page.evaluate(() => window.example.sync.close());
    await page.reload();
    const offline = await page.evaluate(async write => {
      const app = window.example;
      const state = await app.open("sample", null, "First");
      if (state.phase !== "ready") throw new Error("Expected the registered device");
      await app.select();
      const pending = await app.space.pending();
      const queued = pending.some(p => p.intent === write.intent && p.space === write.space);
      const text = await (await app.space.read("/queued")).text();
      const other = await app.space.put("/discard", new Blob(["temporary"]));
      await app.sync.discard(other.write);
      return {queued, text, discarded: await app.space.stat("/discard") === null};
    }, durable);
    expect(offline).toEqual({queued: true, text: "offline payload", discarded: true});
    link.online(true);
    await page.evaluate(() => window.example.sync.flush());
    await visible(peer, ["queued"], 20_000);
    expect(await peer.evaluate(async () => (await window.example.space.read("/queued")).text())).toBe("offline payload");
    expect(await page.evaluate(async () => (await window.example.space.pending()).length)).toBe(0);
    await expect.poll(() => page.evaluate(write => window.example.events.some(e =>
      e.type === "committed" && e.space === write.space && e.intent === write.intent), durable)).toBe(true);
  } finally { await cleanup(); }
});

test("aborting work and a failing writer leave the browser client usable", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const outcome = await page.evaluate(async () => {
      const {space} = window.example;
      const cancel = new AbortController();
      const data = new Blob([new Uint8Array(32 * 1024 * 1024)]);
      const result = await space.put("/cancel", data, {
        signal: cancel.signal, onProgress: () => cancel.abort(),
      }).then(() => "saved", e => e.name);
      const missing = await space.stat("/cancel") === null;
      const pending = await space.pending();
      await space.put("/keep", new Blob(["still works"]));
      return {result, missing, pending: pending.length};
    });
    expect(outcome).toEqual({result: "AbortError", missing: true, pending: 0});
    await visible(peer, ["keep"], 15_000);
    const reads = await peer.evaluate(async () => {
      const {space} = window.example;
      const sinkError = new Error("Sink failed");
      const same = await space.readTo("/keep", new WritableStream({write() { throw sinkError; }}))
        .then(() => false, e => e === sinkError);
      const controller = new AbortController();
      const stalled = new WritableStream({
        write() {
          controller.abort();
          return new Promise<void>(() => {});
        },
      });
      const aborted = await space.readTo("/keep", stalled, {signal: controller.signal})
        .then(() => "saved", e => e.name);
      const text = await (await space.read("/keep")).text();
      return {same, aborted, text, locked: stalled.locked};
    });
    expect(reads).toEqual({same: true, aborted: "AbortError", text: "still works", locked: false});
  } finally { await cleanup(); }
});

test("a cancelled selection releases pending pickers and aborts late destinations", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const result = await page.evaluate(async () => {
      const {space} = window.example;
      const path = "/song";
      await space.put(path, new Blob(["music"]));
      const outcomes = [];
      for (const cancel of [true, false]) {
        const controller = new AbortController();
        const failure = new Error("Picker dismissed");
        let late!: (stream: WritableStream) => void;
        const picker = new Promise<WritableStream>(resolve => { late = resolve; });
        const first = {path, open() {
          if (cancel) controller.abort(failure);
          return picker;
        }};
        const second = {path, open(): never { throw failure; }};
        const reason = await space.readManyTo([first, second], {signal: controller.signal})
          .then(() => false, error => error === failure);
        const aborted = new Promise<boolean>(resolve => {
          late(new WritableStream({
            abort(error) { resolve(error === failure); },
            write() { resolve(false); },
          }));
        });
        outcomes.push({reason, aborted: await aborted});
      }
      return {outcomes, text: await (await space.read(path)).text()};
    });
    expect(result).toEqual({
      outcomes: [{reason: true, aborted: true}, {reason: true, aborted: true}], text: "music",
    });
  } finally { await cleanup(); }
});

test("invalid ranges and closing with an open picker release the destination", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const result = await page.evaluate(async () => {
      const {sync, space} = window.example;
      const path = "/song";
      await space.put(path, new Blob(["music"]));
      let error: unknown;
      const sink = new WritableStream({abort(reason) { error = reason; }});
      const invalid = await space.readTo(path, sink, {range: [3, 1]})
        .then(() => false, e => e instanceof RangeError && e === error && !sink.locked);

      let opened!: () => void;
      let late!: (stream: WritableStream) => void;
      const opening = new Promise<void>(resolve => { opened = resolve; });
      const picker = new Promise<WritableStream>(resolve => { late = resolve; });
      const reading = space.readManyTo([{path, open() { opened(); return picker; }}])
        .then(() => "saved", e => e.name);
      await opening;
      await sync.close();
      // The caller should be free even if the system picker stays open.
      const closed = await Promise.race([reading, new Promise(resolve => setTimeout(() => resolve("waiting"), 500))]);
      const aborted = await new Promise<boolean>(resolve => {
        late(new WritableStream({
          abort(reason) { resolve(reason.name === "AbortError"); },
          write() { resolve(false); },
        }));
      });
      return {invalid, closed, aborted};
    });
    expect(result).toEqual({invalid: true, closed: "AbortError", aborted: true});
  } finally { await cleanup(); }
});

test("small reads overlap picker startup and save the revision selected before opening", async ({devices}) => {
  const {page, peer} = devices;
  const {link, cleanup} = await openDevices(page, peer);
  try {
    const expected = await page.evaluate(async () => {
      const bytes = crypto.getRandomValues(new Uint8Array(64_000));
      await window.example.space.put("/sample", new Blob([bytes]));
      return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", bytes)));
    });
    await visible(peer, ["sample"], 15_000);
    const start = link.down.bytes;
    // An implementation that waits for the picker before starting the
    // network read cannot satisfy this gate. No wall-clock race is needed.
    await peer.exposeFunction("waitForTransfer", async () => {
      await expect.poll(() => link.down.bytes - start, {timeout: 10_000}).toBeGreaterThanOrEqual(64_000);
    });
    const result = await peer.evaluate(async () => {
      const {space} = window.example;
      const chunks: BlobPart[] = [];
      const progress: number[] = [];
      let early = false;
      const saved = await space.readManyTo([{
        path: "/sample",
        async open(info) {
          await (window as typeof window & {waitForTransfer(): Promise<void>}).waitForTransfer();
          early = progress.length !== 0;
          if (!info.version) throw Error("Selection has no revision");
          await space.put("/sample", new Blob([new Uint8Array(320_000)]), {expectedVersion: info.version});
          return new WritableStream<Uint8Array<ArrayBuffer>>({write(data) { chunks.push(data); }});
        },
      }], {onProgress: total => progress.push(total)});
      const hash = await crypto.subtle.digest("SHA-256", await new Blob(chunks).arrayBuffer());
      return {early, saved, total: progress.at(-1), hash: Array.from(new Uint8Array(hash)),
        current: (await space.stat("/sample"))?.size};
    });
    expect(result).toEqual({early: false, saved: 64_000, total: 64_000, hash: expected, current: 320_000});
  } finally { await cleanup(); }
});

test("a failed small save releases its writer and any pending empty-file picker", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const result = await page.evaluate(async () => {
      const {space} = window.example;
      await space.putMany([{path: "/empty", file: new Blob()}, {path: "/file", file: new Blob(["data"])}]);
      const outcomes = [];
      for (const phase of ["open", "write", "close"]) {
        const failure = new Error(phase);
        let late!: (writer: WritableStream) => void;
        const picker = new Promise<WritableStream>(resolve => { late = resolve; });
        const sink = new WritableStream({
          write() { if (phase === "write") throw failure; },
          close() { if (phase === "close") throw failure; },
        });
        const original = await space.readManyTo([
          {path: "/empty", open: () => picker},
          {path: "/file", async open() {
            if (phase === "open") throw failure;
            return sink;
          }},
        ]).then(() => false, error => error === failure);
        const aborted = await new Promise<boolean>(resolve => late(new WritableStream({
          abort(reason) { resolve(reason === failure); },
          close() { resolve(false); },
        })));
        outcomes.push(original && aborted && !sink.locked);
      }
      return {outcomes, text: await (await space.read("/file")).text()};
    });
    expect(result).toEqual({outcomes: [true, true, true], text: "data"});
  } finally { await cleanup(); }
});

test("small download slots bound both open destinations and their declared bytes", async ({devices}) => {
  const {page, peer} = devices;
  const {cleanup} = await openDevices(page, peer);
  try {
    const result = await page.evaluate(async () => {
      const {space} = window.example;
      const sizes = [0, 64_000, 256 * 1024, 320 * 1024];
      await space.putMany(sizes.map(size => ({path: "/" + size, file: new Blob([new Uint8Array(size)])})));
      const results = [];
      for (const [size, slots] of [[0, 24], [64_000, 24], [256 * 1024, 6], [320 * 1024, 1]]) {
        let release!: () => void;
        const gate = new Promise<void>(resolve => { release = resolve; });
        let active = 0, peak = 0;
        const total = await space.readManyTo(Array.from({length: slots + 2}, () => ({
          path: "/" + size,
          async open() {
            peak = Math.max(peak, ++active);
            if (active === slots) release();
            await gate;
            return new WritableStream({close() { active--; }});
          },
        })));
        results.push([peak, active, total === size * (slots + 2)]);
      }
      return results;
    });
    expect(result).toEqual([[24, 0, true], [24, 0, true], [6, 0, true], [1, 0, true]]);
  } finally { await cleanup(); }
});

test("tabs share a replica while request numbers, cancellation and destinations stay private", async ({devices}) => {
  const {page, peer} = devices;
  const {app, cleanup} = await openDevices(page, peer);
  try {
    test.skip(!await page.evaluate(() => typeof SharedWorker === "function"), "Worker sharing unavailable");
    const tab = await page.context().newPage();
    await tab.goto(app);
    const first = await page.evaluate(async () => {
      const current = await window.example.sync.begin();
      return current.phase === "ready" ? current.device : null;
    });
    const attached = await tab.evaluate(async () => {
      const current = await window.example.open("sample", null, "Other tab");
      await window.example.select();
      return current.phase === "ready" ? current.device : null;
    });
    expect(!!first && attached === first).toBe(true);
    await Promise.all([page, tab].map((p, i) => p.evaluate(async name => {
      const {space} = window.example;
      await space.put("/" + name, new Blob([name]));
    }, "file-" + i)));
    await visible(peer, ["file-0", "file-1"], 20_000);
    expect(await tab.evaluate(async () => (await window.example.space.read("/file-0")).text())).toBe("file-0");

    // Close the original tab while a destination on it is stalled. Its
    // lease must release outstanding work without stopping the other tab.
    await page.evaluate(() => new Promise<void>(resolve => {
      void window.example.space.readTo("/file-1", new WritableStream({
        write() { resolve(); return new Promise<void>(() => {}); },
      })).catch(() => {});
    }));
    await page.close();
    await tab.evaluate(async () => {
      const {space, sync} = window.example;
      await space.put("/after", new Blob(["after"]));
      await sync.flush();
    });
    await visible(peer, ["after"], 20_000);
    await tab.evaluate(() => window.example.sync.close());
    await tab.close();
  } finally { await cleanup(); }
});

test("a dedicated worker handles batches and reads when tab sharing is unavailable", async ({devices}) => {
  const {page, peer} = devices;
  for (const tab of [page, peer]) await tab.addInitScript(() => {
    Object.defineProperty(window, "SharedWorker", {value: undefined});
  });
  const {cleanup} = await openDevices(page, peer);
  try {
    const sent = await page.evaluate(async () => {
      const {space, sync} = window.example;
      const file = new Blob(["again"]);
      const paths = ["/a", "/b"];
      const result = await space.putMany(paths.map(path => ({path, file})));
      await sync.flush();
      return result.write.bytes;
    });
    expect(sent).toBe(10);
    await visible(peer, ["a", "b"], 15_000);
    const received = await peer.evaluate(async () => {
      const {space} = window.example;
      const pieces: string[] = [];
      const counts: number[] = [];
      const outputs = ["/a", "/b"].map(path => ({path, open: () =>
        new WritableStream<Uint8Array<ArrayBuffer>>({write(data) { pieces.push(new TextDecoder().decode(data)); }})}));
      const total = await space.readManyTo(outputs, {onProgress: n => counts.push(n)});
      return {total, pieces, counts};
    });
    expect(received).toEqual({total: 10, pieces: ["again", "again"], counts: [5, 10]});
  } finally { await cleanup(); }
});

test("an application database syncs complete BLOBs and reconciles offline SQL changes", async ({devices}) => {
  test.skip(process.env.SYNC_WASM_SQLITE === "0", "File-only build");
  const {page, peer} = devices;
  const {link, cleanup, reopen} = await openDevices(page, peer);
  try {
    const sent = link.up.bytes;
    const expected = await page.evaluate(async () => {
      const app = window.example;
      await app.loadLibrary(true);
      const bytes = new Uint8Array(5_000_000);
      for (let i = 0; i < bytes.length; i += 65536) crypto.getRandomValues(bytes.subarray(i, i + 65536));
      await app.db.execute("INSERT INTO tracks VALUES (?,?,0,?),(?,?,0,?)", [
        1, "first", bytes.subarray(0, bytes.length / 2),
        9007199254740993n, "second", bytes.subarray(bytes.length / 2),
      ]);
      await app.sync.flush();
      return [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))];
    });
    expect(link.up.bytes - sent).toBeGreaterThanOrEqual(5_000_000);
    await expect.poll(() => peer.evaluate(async () => {
      const {space, sync} = window.example;
      await sync.flush();
      return (await space.sqlite.catalogue()).map(d => d.name);
    })).toContain("library");
    expect(await peer.evaluate(() => window.example.loadLibrary())).toBe(2);
    const actual = await peer.evaluate(async () => {
      const {db} = window.example;
      const {rows} = await db.query("SELECT id, cover FROM tracks ORDER BY id");
      const data = new Uint8Array(5_000_000);
      for (const [i, [id, bytes]] of rows.entries()) {
        if (id !== [1, 9007199254740993n][i] || !(bytes instanceof Uint8Array) || bytes.length !== 2_500_000)
          throw new Error("Incorrect SQLite result");
        data.set(bytes, i * bytes.length);
      }
      return [...new Uint8Array(await crypto.subtle.digest("SHA-256", data))];
    });
    expect(actual).toEqual(expected);
    link.online(false);
    for (const [i, tab] of [page, peer].entries()) {
      const local = await tab.evaluate(async n => {
        const {db} = window.example;
        await db.execute("UPDATE tracks SET plays = plays + ? WHERE id = 1", [n]);
        return (await db.query("SELECT plays FROM tracks WHERE id = 1")).rows[0][0];
      }, i + 2);
      expect(local).toBe(i + 2);
    }
    link.online(true);
    for (const tab of [page, peer]) await tab.evaluate(() => window.example.sync.flush());
    for (const tab of [page, peer]) {
      await expect.poll(() => tab.evaluate(async () => {
        const {db, sync} = window.example;
        await sync.flush();
        const {conflictCount, pending} = await db.refresh();
        const {rows} = await db.query("SELECT plays FROM tracks WHERE id = 1");
        return {conflictCount, pending, plays: rows[0][0]};
      }), {timeout: 30_000}).toEqual({conflictCount: 0, pending: 0, plays: 5});
    }
    await reopen(peer);
    const check = await peer.evaluate(async () => {
      const app = window.example;
      await app.loadLibrary();
      const {db} = app;
      const result = await db.query("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<350) SELECT x FROM n");
      const data = await db.export();
      const descriptor = await app.space.sqlite.inspect(data);
      const plays = (await db.query("SELECT plays FROM tracks WHERE id = 1")).rows[0][0];
      const blocked = await db.query("DELETE FROM tracks").then(() => false, () => true);
      await db.close();
      return {last: result.rows[349]?.[0], plays, blocked, full: data.size >= 5_000_000,
        table: descriptor.schema.ddl.includes("tracks")};
    });
    expect(check).toEqual({last: 350, plays: 5, blocked: true, full: true, table: true});
  } finally { await cleanup(); }
});

test("directory subscriptions deliver offline writes and discards and stop on abort", async ({devices}) => {
  const {page, peer} = devices;
  const {link, cleanup} = await openDevices(page, peer);
  try {
    link.online(false);
    const seen = await page.evaluate(async () => {
      const {space, sync} = window.example;
      const controller = new AbortController();
      const updates: string[][] = [];
      let next: () => void;
      const ready = () => new Promise<void>(resolve => { next = resolve; });
      let update = ready();
      const stop = space.watch("/", entries => {
        updates.push(entries.filter(e => !e.deleted).map(e => e.name));
        next();
      }, {signal: controller.signal});
      await update;
      update = ready();
      const {write} = await space.put("/new", new Blob(["x"]));
      await update;
      update = ready();
      await sync.discard(write);
      await update;
      controller.abort();
      const another = await space.put("/later", new Blob(["y"]));
      await sync.discard(another.write);
      stop();
      return updates;
    });
    expect(seen).toEqual([[], ["new"], []]);
  } finally { await cleanup(); }
});

test("a pin, the newest download and a pending file survive eviction and an offline restart", async ({devices}) => {
  const {page, peer} = devices;
  const {link, cleanup} = await openDevices(page, peer);
  try {
    await page.evaluate(async () => {
      await window.example.space.put("/favorite", new Blob(["keep offline"]));
    });
    await visible(peer, ["favorite"], 15_000);
    const pin = await peer.evaluate(async () => {
      const {space, sync} = window.example;
      const item = await space.pin("/favorite");
      if (!item) throw new Error("Missing selection");
      const pins = await sync.refreshPins();
      if (pins.items[0]?.node !== item.node || pins.used <= 0) throw new Error("Pin not retained");
      return item;
    });
    expect(pin).toMatchObject({state: "ready", files: 1, bytes: 12});
    expect(await page.evaluate(async () => (await window.example.sync.pins()).items)).toHaveLength(0);
    // Exercise eviction on both budgets. Each download must fit alone,
    // but the pair exceeds the cache even without any other activity.
    const size = await peer.evaluate(() =>
      (typeof navigator.storage?.estimate === "function" ? 70 : 5) * 1024 * 1024);
    let expected: number[] = [];
    for (const name of ["older", "current"]) {
      expected = await page.evaluate(async ({name, size}) => {
        const data = new Uint8Array(size);
        for (let i = 0; i < data.length; i += 65536) crypto.getRandomValues(data.subarray(i, i + 65536));
        const {space} = window.example;
        await space.put("/" + name, new Blob([data]));
        return [...new Uint8Array(await crypto.subtle.digest("SHA-256", data))];
      }, {name, size});
      await visible(peer, [name], 45_000);
      const digest = await peer.evaluate(async name => {
        const value = await window.example.space.read("/" + name);
        return [...new Uint8Array(await crypto.subtle.digest("SHA-256", await value.arrayBuffer()))];
      }, name);
      expect(digest).toEqual(expected);
    }
    link.online(false);
    await peer.evaluate(async () => {
      const {space, sync} = window.example;
      await space.put("/draft", new Blob(["stored offline"]));
      await sync.close();
    });
    await peer.reload();
    const check = await peer.evaluate(async () => {
      const app = window.example;
      if ((await app.open("sample", null, "Second")).phase !== "ready") throw new Error("Offline open failed");
      await app.select();
      const value = await app.space.read("/current");
      return {
        digest: [...new Uint8Array(await crypto.subtle.digest("SHA-256", await value.arrayBuffer()))],
        draft: await (await app.space.read("/draft")).text(),
        pending: (await app.space.pending()).length,
        evicted: await app.space.read("/older").then(() => false, error => error.name === "OfflineError"),
      };
    });
    expect(check).toEqual({digest: expected, draft: "stored offline", pending: 1, evicted: true});
    const saved = await peer.evaluate(async item => {
      const {space, sync} = window.example;
      const text = await (await space.read("/favorite")).text();
      // The draft changed the tree generation. Revalidate the saved
      // selection against the new local tree, still without a network.
      await sync.refreshPins();
      const pin = (await space.stat("/favorite"))?.pin;
      await sync.unpin(item);
      return {text, pin, remaining: (await sync.pins()).items.length};
    }, pin);
    expect(saved).toEqual({text: "keep offline", pin: {direct: true, state: "ready"}, remaining: 0});
  } finally { await cleanup(); }
});

test("a broken upload survives restart and an interrupted download delivers every byte once", async ({devices}) => {
  const {page, peer} = devices;
  const {link, cleanup, reopen} = await openDevices(page, peer);
  try {
    const size = 32 * 1024 * 1024;
    link.profile("home");
    const before = link.up.bytes;
    const upload = page.evaluate(async size => {
      const data = new Uint8Array(size);
      for (let i = 0; i < size; i += 65536) crypto.getRandomValues(data.subarray(i, i + 65536));
      const digest = [...new Uint8Array(await crypto.subtle.digest("SHA-256", data))];
      const {write} = await window.example.space.put("/resume", new Blob([data]));
      return {digest, write};
    }, size);
    await expect.poll(() => link.up.bytes - before, {timeout: 20_000, intervals: [20]}).toBeGreaterThan(1024 * 1024);
    link.online(false);
    const {digest, write} = await upload;
    expect(link.up.bytes - before).toBeLessThan(size);
    expect(write.bytes).toBe(size);
    expect(await page.evaluate(async () => (await window.example.space.pending()).map(i => i.intent)))
      .toContain(write.intent);
    await page.evaluate(() => window.example.sync.close());

    // Only reconnect the original replica. No second put, file picker, or
    // application retry. The existing outbox owns the whole operation.
    link.profile("local");
    link.online(true);
    await reopen(page);
    await visible(peer, ["resume"], 45_000);
    await expect.poll(() => page.evaluate(async () => (await window.example.space.pending()).length)).toBe(0);

    // Lose all sockets after a verified prefix has reached the destination.
    link.profile("mobile");
    let dropped = false;
    await peer.exposeFunction("interruptNetwork", () => {
      if (dropped) return;
      dropped = true;
      link.online(false);
      setTimeout(() => {
        link.profile("local");
        link.online(true);
      }, 350);
    });
    const received = await peer.evaluate(async size => {
      const output = new Uint8Array(size);
      let offset = 0;
      const written = await window.example.space.readTo("/resume", new WritableStream({
        async write(data) {
          output.set(data, offset);
          if (!offset) await (window as typeof window & {interruptNetwork(): Promise<void>}).interruptNetwork();
          offset += data.byteLength;
        },
      }));
      return {written, offset, digest: [...new Uint8Array(await crypto.subtle.digest("SHA-256", output))]};
    }, size);
    expect(dropped).toBe(true);
    expect(received).toEqual({written: size, offset: size, digest});
  } finally { await cleanup(); }
});
