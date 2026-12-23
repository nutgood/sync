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
      const {space, sync} = window.example;
      const version = (await space.stat("/hello"))?.version;
      if (!version) throw new Error("Missing version");
      await space.put("/hello", new Blob(["new"]), {expectedVersion: version});
      await sync.flush();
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
