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

export async function shareWorker(id: string, signal: AbortSignal) {
  const tab = crypto.randomUUID();
  if (!navigator.locks.query) {
    return {name: "sync-v1-" + id, lease: await holdTab("sync-tab-" + tab, signal)};
  }
  // Serialize just the election. Two tabs starting together must see
  // the same name. Storage still takes its own exclusive writer lock.
  return navigator.locks.request("sync-join-" + id, {signal: AbortSignal.timeout(5000)}, async () => {
    const prefix = "sync-tab-" + id + "/";
    const {held} = await navigator.locks.query();
    const peer = held?.find(({name, mode}) => mode === "exclusive" && name?.startsWith(prefix) && tabLease(name));
    const session = peer?.name?.split("/")[1] ?? crypto.randomUUID();
    const lease = await holdTab(prefix + session + "/" + tab, signal);
    return {name: "sync-v1-" + session, lease};
  });
}
