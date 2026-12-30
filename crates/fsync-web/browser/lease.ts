// Web Locks release automatically after a tab crash, even if no detach
// message was delivered. The lock name never contains an account or token.
export function holdTab(name: string, signal: AbortSignal): Promise<string> {
  return new Promise((resolve, reject) => {
    navigator.locks.request(name, {signal}, () => {
      signal.throwIfAborted();
      resolve(name);
      return new Promise<void>(release => signal.addEventListener("abort", () => release(), {once: true}));
    }).catch(reject);
  });
}

// Firefox can keep routing connections for a closed SharedWorker name
// to the dead worker. Reuse a name only while another tab holds a lease
// for this replica. No session identifier needs to survive the last tab.
export function tabLease(name: string) {
  return /^sync-tab-(?:[0-9a-f]{64}\/[0-9a-f-]{36}\/)?[0-9a-f-]{36}$/.test(name);
}

// A second session can win the storage lock while a slow worker script
// is still loading. Only a worker watching another tab's lease counts.
// A waiting or suspended tab alone is no reason to try opening again.
export async function hasOtherWorker(lease: string) {
  const [replica, session] = lease.split("/");
  if (!session) return false;
  const {held, pending} = await navigator.locks.query();
  const watched = new Set(pending?.map(lock => lock.name));
  return held?.some(({mode, name}) => mode === "exclusive" && name?.startsWith(replica + "/")
    && tabLease(name) && name.split("/")[1] !== session && watched.has(name)) ?? false;
}

export async function shareWorker(id: string, signal: AbortSignal, silent: ReadonlySet<string> = new Set()) {
  const tab = crypto.randomUUID();
  if (!navigator.locks.query) {
    return {name: "sync-v1-" + id, lease: await holdTab("sync-tab-" + tab, signal)};
  }
  // Serialize just the election. Two tabs starting together must see
  // the same name. Storage still takes its own exclusive writer lock.
  return navigator.locks.request("sync-join-" + id, {signal: AbortSignal.timeout(5000)}, async () => {
    const prefix = "sync-tab-" + id + "/";
    const {held, pending} = await navigator.locks.query();
    // Peer.watch waits on the tab lease once a worker has answered.
    // Until then, the tabs starting a new session mark it as loading.
    // A leftover tab with neither is worth trying once (older clients),
    // but must not trap every retry on a dead Firefox worker.
    const watched = new Set(pending?.map(lock => lock.name));
    const active = new Set(held?.map(lock => lock.name));
    let connected: string | undefined;
    let starting: string | undefined;
    let other: string | undefined;
    for (const {name, mode} of held ?? []) {
      if (mode !== "exclusive" || !name?.startsWith(prefix) || !tabLease(name)) continue;
      const [, candidate, owner] = name.split("/");
      if (watched.has(name)) {
        connected = candidate;
        break;
      }
      // Only a worker watching a lease can overrule a full startup
      // timeout. Two waiting tabs cannot keep a silent session alive.
      if (silent.has("sync-v1-" + candidate)) continue;
      if (active.has("sync-load-" + owner)) starting ??= candidate;
      else other ??= candidate;
    }
    const session = connected ?? starting ?? other ?? crypto.randomUUID();
    const lease = await holdTab(prefix + session + "/" + tab, signal);
    if (!connected && (starting || !other)) {
      // Another tab can join the same download until we hear back or
      // give up. Keep both marks under the same election lock.
      const load = new AbortController();
      const started = () => load.abort();
      signal.throwIfAborted();
      signal.addEventListener("abort", started, {once: true, signal: load.signal});
      await holdTab("sync-load-" + tab, load.signal);
      return {name: "sync-v1-" + session, lease, started};
    }
    return {name: "sync-v1-" + session, lease};
  });
}
