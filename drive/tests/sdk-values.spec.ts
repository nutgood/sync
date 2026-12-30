import { expect, test } from "@playwright/test";
import { executeSql } from "../../crates/fsync-web/browser/sqlite-worker";
import { hasOtherWorker, shareWorker, tabLease } from "../../crates/fsync-web/browser/lease";
import { join } from "../../crates/fsync-web/browser/tabs";
import type { SqlParameter } from "../../crates/fsync-web/browser/sqlite";
import type { ToWorker } from "../../crates/fsync-web/browser/wire";

// Capture what crosses from the replica worker into the engine.
async function bind(params: unknown[]) {
  const action = {kind: "run", params};
  await executeSql(action, async () => ({value: {query: {rows: []}}}));
  return action.params;
}

test("SQL numbers keep their exact value and only ambiguous integers are refused", async () => {
  const reals = [0.9452706955539223, -1.5, 5e-324, 6.02e23, Number.MAX_VALUE, 2 ** 63];
  const encoded = await bind(reals) as {real: string}[];
  expect(encoded.map(value => Number(value.real))).toEqual(reals);
  const explicit = await bind([{real: 2}, {real: 2 ** 60}, {real: -0}] satisfies SqlParameter[]) as {real: string}[];
  expect(explicit.map(value => Number(value.real))).toEqual([2, 2 ** 60, -0]);
  expect(await bind([1, -7, Number.MAX_SAFE_INTEGER, 1n, "x", null, true]))
    .toEqual([1, -7, Number.MAX_SAFE_INTEGER, {integer: "1"}, "x", null, true]);
  for (const value of [2 ** 53, 2 ** 60, -(2 ** 63)]) await expect(bind([value])).rejects.toThrow("bigint");
  for (const value of [NaN, Infinity, {real: Infinity}, {real: "1"}, {}]) await expect(bind([value])).rejects.toThrow(TypeError);
});

test("SQL conflict repairs encode values like parameters and keep the tagged forms", async () => {
  let buffers: unknown;
  const adjust = async (...values: unknown[]) => {
    const action = {kind: "adjust", values: values.map((value, i) => ["c" + i, value])};
    await executeSql(action, async payload => { buffers = payload; return {value: null}; });
    return action.values.map(([, value]) => value);
  };
  const bytes = new Uint8Array([1, 2]);
  expect(await adjust(1, "x", null, true, 1n, 2.5, {real: 2 ** 60}, bytes))
    .toEqual([1, "x", null, true, {integer: "1"}, {real: "2.5"}, {real: String(2 ** 60)}, {buffer: 0}]);
  expect(buffers).toEqual([bytes]);
  const tagged = [{integer: "9007199254740993"}, {real: "1e300"}, {blob: "0aff"}, {blob: "0aff", bytes: 900}];
  expect(await adjust(...tagged)).toEqual(tagged);
  for (const value of [NaN, Infinity, {real: NaN}, {}, undefined]) await expect(adjust(value)).rejects.toThrow(TypeError);
  await expect(adjust(2 ** 60)).rejects.toThrow("bigint");
});

test("live tabs agree on a worker and the next session gets a fresh name", async () => {
  const id = "a".repeat(64);
  const tabs = Array.from({length: 4}, () => new AbortController());
  try {
    const [one, two] = await Promise.all(tabs.slice(0, 2).map(tab => shareWorker(id, tab.signal)));
    expect(one.name).toBe(two.name);
    expect(one.lease).not.toBe(two.lease);
    expect(tabLease(one.lease)).toBe(true);
    tabs[0].abort();
    const three = await shareWorker(id, tabs[2].signal);
    expect(three.name).toBe(two.name);
    tabs[1].abort();
    tabs[2].abort();
    await expect.poll(async () => (await navigator.locks.query()).held!
      .filter(({name}) => name === two.lease || name === three.lease)).toHaveLength(0);
    const next = await shareWorker(id, tabs[3].signal);
    expect(next.name).not.toBe(one.name);
  } finally { for (const tab of tabs) tab.abort(); }
});

test("reopening avoids a silent session and later tabs prefer the connected worker", async () => {
  const id = "b".repeat(64);
  const life = new AbortController();
  try {
    const closed = await shareWorker(id, life.signal);
    const stale = await shareWorker(id, life.signal);
    const stillLoading = await shareWorker(id, life.signal);
    expect(stillLoading.name).toBe(closed.name);
    closed.started?.();
    stale.started?.();
    stillLoading.started?.();
    await expect.poll(async () => (await navigator.locks.query()).held!
      .filter(lock => lock.name?.startsWith("sync-load-"))).toHaveLength(0);
    const replacement = await shareWorker(id, life.signal, new Set([closed.name]));
    expect(stale.name).toBe(closed.name);
    expect(replacement.name).not.toBe(closed.name);
    expect(await hasOtherWorker(closed.lease)).toBe(false);
    // Model the worker waiting for its document to disconnect (Peer.watch).
    const watch = navigator.locks.request(replacement.lease, () => {});
    await expect.poll(async () => (await navigator.locks.query()).pending!
      .some(lock => lock.name === replacement.lease)).toBe(true);
    replacement.started?.();
    const peer = await shareWorker(id, life.signal);
    expect(peer.name).toBe(replacement.name);
    expect(await hasOtherWorker(closed.lease)).toBe(true);
    expect(await hasOtherWorker(peer.lease)).toBe(false);
    expect(await hasOtherWorker(closed.lease.replace(id, "c".repeat(64)))).toBe(false);
    life.abort();
    await watch;
  } finally { life.abort(); }
});

// Script the first reply of each successive worker. Undefined never replies.
async function handoff(replies: (boolean | undefined)[] | "silent first session", count = 1) {
  const names: string[] = [];
  const locks = navigator.locks;
  const original = Object.getOwnPropertyDescriptor(globalThis, "SharedWorker");
  const leases: string[] = [];
  const open = new Set<MessagePort>();
  class FakeWorker {
    port: MessagePort;
    constructor(_: URL, {name}: WorkerOptions) {
      names.push(name!);
      const {port1, port2} = new MessageChannel();
      this.port = port1;
      open.add(port1).add(port2);
      const joined = Array.isArray(replies) ? replies.shift() : name === names[0] ? undefined : true;
      port2.onmessage = ({data}: MessageEvent<ToWorker>) => {
        if (!("init" in data)) return;
        leases.push(data.lease!);
        if (joined === undefined) return;
        if (joined) void locks.request(data.lease!, () => {});
        port2.postMessage({joined});
      };
    }
  }
  Object.defineProperty(globalThis, "SharedWorker", {value: FakeWorker, configurable: true});
  try {
    const config = {origin: "https://sync.example.com", namespace: "n", clientId: "c", account: "a", label: "l"};
    const results = await Promise.allSettled(Array.from({length: count}, () => join(config, "sync.wasm", () => {})));
    try {
      const live = results.map(result => {
        if (result.status === "rejected") throw result.reason;
        return result.value;
      });
      if (Array.isArray(replies)) expect(replies).toHaveLength(0);
      else {
        expect(new Set(names).size).toBe(2);
        for (const link of live) expect(link.name).not.toBe(names[0]);
      }
      expect(new Set(leases).size).toBe(leases.length);
      // Every abandoned attempt released its lease.
      await expect.poll(async () => (await locks.query()).held!.map(lock => lock.name)
        .filter(name => leases.includes(name!)).sort()).toEqual(live.map(link => link.lease).sort());
    } finally {
      for (const result of results) if (result.status === "fulfilled") result.value.dispose();
    }
  } finally {
    for (const port of open) port.close();
    if (original) Object.defineProperty(globalThis, "SharedWorker", original);
    else Reflect.deleteProperty(globalThis, "SharedWorker");
  }
}

async function fastStart(run: (elapsed: () => number) => Promise<void>) {
  const schedule = globalThis.setTimeout;
  const now = performance.now;
  let elapsed = 0;
  // Shorten the silent waits, but let the clock show that they passed. Leave
  // time for a real reply, which arrives through a message channel.
  globalThis.setTimeout = new Proxy(schedule, {apply(target, receiver, args) {
    const [callback, ms] = args;
    if (ms >= 4000) args.splice(0, 2, () => { elapsed += ms; callback(); }, 100);
    return Reflect.apply(target, receiver, args);
  }});
  performance.now = () => now.call(performance) + elapsed;
  try { await run(() => elapsed); }
  finally {
    globalThis.setTimeout = schedule;
    performance.now = now;
  }
}

test("connecting waits for a closing worker and recovers from a lost connection", () =>
  fastStart(() => handoff([false, false, undefined, true])));

for (const count of [1, 2]) test("a silent loading worker cannot trap " + (count === 1 ? "one tab" : "two tabs"), () =>
  fastStart(() => handoff("silent first session", count)));

test("a worker that is slow to answer still gets its full time to close", () =>
  fastStart(async elapsed => {
    await handoff([undefined, false, true]);
    expect(elapsed()).toBe(28_000);
    // A worker that keeps refusing is still reported.
    let clock = 0;
    performance.now = () => (clock += 6000);
    await expect(handoff([false, false, false, false])).rejects.toMatchObject({name: "DeviceBusyError"});
  }));

test("a dedicated worker that never loads its script is terminated", async () => {
  const original = Object.getOwnPropertyDescriptor(globalThis, "Worker");
  const schedule = globalThis.setTimeout;
  let terminated = 0;
  class SilentWorker {
    postMessage() {}
    terminate() { terminated++; }
  }
  Object.defineProperty(globalThis, "Worker", {value: SilentWorker, configurable: true});
  // Advance just the startup deadline and leave the test runner's clock alone.
  globalThis.setTimeout = new Proxy(schedule, {apply(target, receiver, args) {
    if (args[1] === 120_000) args[1] = 0;
    return Reflect.apply(target, receiver, args);
  }});
  try {
    const config = {origin: "https://sync.example.com", namespace: "n", clientId: "c",
      account: "a", label: "l", password: {} as CryptoKey};
    await expect(join(config, "sync.wasm", () => {})).rejects.toMatchObject({name:"TimeoutError"});
    expect(terminated).toBe(1);
  } finally {
    globalThis.setTimeout = schedule;
    if (original) Object.defineProperty(globalThis, "Worker", original);
    else Reflect.deleteProperty(globalThis, "Worker");
  }
});
