import { syncOrigin } from "./endpoint";

// Only an opaque, per-session id is discoverable. Neither user names nor
// credentials belong in lock names, URLs, storage or broadcast messages.
const prefix = "drive-open-v1:" + syncOrigin + "#";
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
export const canShareTabs = () => typeof SharedWorker === "function" && typeof navigator.locks?.query === "function";

export async function openSessions():Promise<string[]> {
  if (!canShareTabs()) return [];
  const sessions = new Set<string>();
  try {
    const { held } = await navigator.locks.query();
    for (const { name } of held ?? []) {
      if (!name?.startsWith(prefix)) continue;
      const [id, tab] = name.slice(prefix.length).split("/");
      if (uuid.test(id) && uuid.test(tab)) sessions.add(id);
    }
  } catch { /* Private profiles may not expose a lock directory. */ }
  return [...sessions];
}

// Each document holds a distinct lifetime lock. The worker can wait on
// that lock to notice a crashed tab even if pagehide never ran.
export function advertise(id:string, signal:AbortSignal):Promise<string> {
  const key = prefix + id + "/" + crypto.randomUUID();
  return new Promise((resolve,reject) => {
    navigator.locks.request(key,{signal},() => {
      if (signal.aborted) throw signal.reason;
      resolve(key);
      return new Promise<void>(release => signal.addEventListener("abort",() => release(),{once:true}));
    }).catch(reject);
  });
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

export function observeOpen(callback:()=>void) {
  const channel=events();
  if (!channel) return;
  channel.onmessage=()=>callback();
  return ()=>channel.close();
}

export function announceOpen() {
  const channel=events();
  channel?.postMessage("opened");
  channel?.close();
}
