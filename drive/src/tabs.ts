import { holdTab } from "../../crates/fsync-web/browser/lease";
import { syncOrigin } from "./endpoint";

// Only an opaque, per-session id is discoverable. Neither user names nor
// credentials belong in lock names, URLs, storage or broadcast messages.
const prefix = "drive-open-v1:" + syncOrigin + "#";
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
export const canShareTabs = () => typeof SharedWorker === "function" && typeof navigator.locks?.query === "function";

async function openTabs() {
  const tabs: {id:string; name:string}[] = [];
  if (!canShareTabs()) return [];
  try {
    const { held } = await navigator.locks.query();
    for (const { name, mode } of held ?? []) {
      if (mode!=="exclusive" || !name?.startsWith(prefix)) continue;
      const id = name.slice(prefix.length).split("/")[0];
      if (isLease(name,id)) tabs.push({id,name});
    }
  } catch { /* Private profiles may not expose a lock directory. */ }
  return tabs;
}

export async function openSessions():Promise<string[]> {
  return [...new Set((await openTabs()).map(tab=>tab.id))];
}

// Snapshot the exact leases. A reloaded sibling gets a new lease for the
// same session, which must not keep this document waiting on the new worker.
export async function sessionLeases(id:string) {
  return (await openTabs()).filter(tab=>tab.id===id).map(tab=>tab.name);
}

export async function waitForTabs(leases:string[], signal:AbortSignal) {
  await Promise.all(leases.map(name=>navigator.locks.request(name,{signal,mode:"shared"},()=>{})));
}

// Each document holds a distinct lifetime lock. The worker can wait on
// that lock to notice a crashed tab even if pagehide never ran.
export function advertise(id:string, signal:AbortSignal):Promise<string> {
  const key = prefix + id + "/" + crypto.randomUUID();
  return holdTab(key, signal);
}

export function isLease(key:string, session:string) {
  const start = prefix + session + "/";
  return uuid.test(session) && key.startsWith(start) && uuid.test(key.slice(start.length));
}

function events() {
  if (!canShareTabs() || !globalThis.BroadcastChannel) return;
  try { return new BroadcastChannel(prefix); }
  catch { return; } // Optional in partitioned storage.
}

export function observeOpen(callback:(resumed?:string)=>void) {
  const channel=events();
  if (!channel) return;
  channel.onmessage=({data})=>{
    if (data==="opened") callback();
    else if (typeof data==="string" && uuid.test(data)) callback(data);
  };
  return ()=>channel.close();
}

export function announceOpen(resumed?:string) {
  const channel=events();
  channel?.postMessage(resumed ?? "opened");
  channel?.close();
}
