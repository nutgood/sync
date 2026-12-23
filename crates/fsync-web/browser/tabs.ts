import { holdTab } from "./lease.js";
import { replicaName, type DeviceConfig } from "./wire.js";

export async function launch(config: DeviceConfig) {
  // Password-protected replicas get an independent unlock every time.
  if (!config.password && typeof SharedWorker === "function" && navigator.locks) {
    const life = new AbortController();
    try {
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(replicaName(config)));
      const name = "sync-v1-" + Array.from(new Uint8Array(digest), x => x.toString(16).padStart(2, "0")).join("");
      const lease = await holdTab("sync-tab-" + crypto.randomUUID(), life.signal);
      const host = new SharedWorker(new URL("./worker.ts", import.meta.url), {type: "module", name});
      return {host, port: host.port, lease, dispose() { life.abort(); host.port.close(); }};
    } catch { life.abort(); } // Sharing may be unavailable in a private window.
  }
  const host = new Worker(new URL("./worker.ts", import.meta.url), {type: "module", name: "Sync"});
  return {host, port: host, lease: undefined, dispose() { host.terminate(); }};
}
