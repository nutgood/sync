import { shareWorker } from "./lease.js";
import { replicaName, type DeviceConfig, type FromWorker, type ToWorker } from "./wire.js";

type Link = {host: Worker | SharedWorker; port: Worker | MessagePort; lease?: string; name?: string; started?(): void; dispose(): void};

async function launch(config: DeviceConfig, silent: ReadonlySet<string>): Promise<Link> {
  // Password-protected replicas get an independent unlock every time.
  if (!config.password && typeof SharedWorker === "function" && navigator.locks) {
    const life = new AbortController();
    try {
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(replicaName(config)));
      const id = Array.from(new Uint8Array(digest), x => x.toString(16).padStart(2, "0")).join("");
      const {name, lease, started} = await shareWorker(id, life.signal, silent);
      const host = new SharedWorker(new URL("./worker.ts", import.meta.url), {type: "module", name});
      return {host, port: host.port, name, lease, started, dispose() { life.abort(); host.port.close(); }};
    } catch { life.abort(); } // Sharing may be unavailable in a private window.
  }
  const host = new Worker(new URL("./worker.ts", import.meta.url), {type: "module", name: "Sync"});
  return {host, port: host, lease: undefined, dispose() { host.terminate(); }};
}

const pause = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));

// Resolves to whether the worker accepted this document. Undefined means
// that it never replied.
function greet({host, port, lease}: Link, config: DeviceConfig, wasm: string,
  receive: (message: FromWorker) => void, patience: number) {
  return new Promise<boolean | undefined>((resolve, reject) => {
    const timer = setTimeout(() => resolve(undefined), patience);
    const fail = (message: string, name = "Error") => {
      clearTimeout(timer);
      reject(Object.assign(new Error(message), {name}));
    };
    host.onerror = () => fail("Sync worker stopped unexpectedly.");
    port.onmessageerror = () => fail("Could not receive a Sync response.");
    port.onmessage = ({data}: MessageEvent<FromWorker>) => {
      if ("fatal" in data) return fail(data.fatal.message, data.fatal.name);
      if (!("joined" in data)) return receive(data);
      clearTimeout(timer);
      port.onmessage = ({data}: MessageEvent<FromWorker>) => receive(data);
      resolve(data.joined);
    };
    port.postMessage({init: config, lease, wasm} satisfies ToWorker);
  });
}

// A shared worker outlives its last document while it finishes local saves.
// It refuses new documents until it exits. A connection made in the instant
// before that exit can also be lost without any event, so ask again.
export async function join(config: DeviceConfig, wasm: string, receive: (message: FromWorker) => void) {
  let leaving: number | undefined;
  let patience = 4000;
  let silent: Link | undefined;
  const unanswered = new Set<string>();
  for (let refused = 0; ;) {
    let link: Link | undefined;
    try {
      link = await launch(config, unanswered);
      // Keep the old lease through the election so overlapping tabs
      // can agree on a replacement before the old session disappears.
      silent?.dispose();
      silent = undefined;
      // A new script can be slow. Keep the original port for all three
      // initial waits (4 + 8 + 16 seconds). Reconnecting mid-download
      // leaves a worker trying to unlock through an abandoned port.
      if (link.started) patience = Math.max(patience, 28_000);
      // Try a dedicated worker only once. It has no peer to hand off to.
      const joined = await greet(link, config, wasm, receive, link.lease ? patience : 120_000);
      if (joined) {
        link.started?.();
        return link;
      }
      if (joined === false) {
        // Count only the time in which a worker says that it is closing.
        // A blocked worker can use up a long wait before its first reply.
        leaving ??= performance.now() + 10_000;
        if (performance.now() > leaving)
          throw Object.assign(new Error("This device is still closing in another tab."), {name: "DeviceBusyError"});
        link.dispose();
        await pause(Math.min(50 * 2 ** refused++, 500));
      } else {
        if (!link.lease || patience > 30_000) throw new DOMException("Sync did not start in time.", "TimeoutError");
        patience = Math.min(patience * 2, 32_000);
        leaving = undefined;
        if (link.name) unanswered.add(link.name);
        silent = link;
      }
    } catch (error) {
      silent?.dispose();
      link?.dispose();
      throw error;
    }
  }
}
