import { expect, test } from "@playwright/test";
import { executeSql } from "../../crates/fsync-web/browser/sqlite-worker";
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

test("connecting waits for a closing worker and recovers from a lost connection", async () => {
  const locks = navigator.locks;
  const original = Object.getOwnPropertyDescriptor(globalThis, "SharedWorker");
  const replies = [false, false, undefined, true];
  const leases: string[] = [];
  const open = new Set<MessagePort>();
  class FakeWorker {
    port: MessagePort;
    constructor() {
      const {port1, port2} = new MessageChannel();
      this.port = port1;
      open.add(port1).add(port2);
      const joined = replies.shift();
      port2.onmessage = ({data}: MessageEvent<ToWorker>) => {
        if (!("init" in data)) return;
        leases.push(data.lease!);
        if (joined !== undefined) port2.postMessage({joined});
      };
    }
  }
  Object.defineProperty(globalThis, "SharedWorker", {value: FakeWorker, configurable: true});
  try {
    const config = {origin: "https://sync.example.com", namespace: "n", clientId: "c", account: "a", label: "l"};
    const link = await join(config, "sync.wasm", () => {});
    expect(leases).toHaveLength(4);
    expect(new Set(leases).size).toBe(4);
    // Every abandoned attempt released its lease. Only the last tab is live.
    await expect.poll(async () => (await locks.query()).held!.map(lock => lock.name)
      .filter(name => leases.includes(name!))).toEqual([leases[3]]);
    link.dispose();
  } finally {
    for (const port of open) port.close();
    if (original) Object.defineProperty(globalThis, "SharedWorker", original);
    else Reflect.deleteProperty(globalThis, "SharedWorker");
  }
});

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
