// One engine and one IndexedDB writer per replica. A dedicated worker can
// run the identical protocol on platforms without shared workers.
import { BrowserClient, initSync } from "./wasm/sync";
import { compileModule } from "./helpers";
import { installHost, type Download } from "./host";
import { listen, shared, type Peer } from "./peers";
import { storage, supportsKeyStorage } from "./store";
import { changesDatabase, executeSql } from "./sqlite-worker";
import { Verifiers } from "./verify";
import { replicaName, type Call, type DeviceConfig, type FromWorker, type Result } from "./wire";

const peers = new Set<Peer>();
let engine: BrowserClient;
let host: ReturnType<typeof installHost>;
let identity: string;
let initialized: Promise<void> | undefined;
let beginning: Promise<Result<unknown>> | undefined;
let ready: Result<unknown> | undefined;
let running: Promise<void> | undefined;
let closing = false;
let writes = Promise.resolve();
let upload: {peer: Peer; id: number; report(file: Blob, position: number): void} | undefined;

function failure(error: unknown) {
  return error instanceof Error ? {name: error.name, message: error.message} :
    {name: "SyncError", message: "Sync request failed"};
}
function broadcast(message: FromWorker) {
  for (const peer of peers) if (peer.joined) peer.send(message);
}
async function token(fresh: boolean) {
  let failed = false;
  for (const peer of [...peers]) {
    if (!peer.joined) continue;
    try {
      const value = await peer.token(fresh);
      if (value !== null) return value;
    } catch { failed = true; }
  }
  if (failed) throw new Error("Could not obtain a sign-in token.");
  return null;
}

async function initialize(peer: Peer, config: DeviceConfig, wasm: string) {
  const {origin, namespace, clientId, label, account, password} = config;
  initSync({module: await compileModule(new URL(wasm))});
  const {Replica} = storage("sync", origin);
  const instance = JSON.stringify([origin, namespace, clientId]);
  const user = "oidc:" + account;
  const delegated = shared && !await supportsKeyStorage();
  const replica = await Replica.open(
    delegated ? () => peer.unlock(origin, instance, user) :
      {mode: password ? "password" : "automatic", password},
    instance, user, async () => {},
  );
  host = installHost({
    origin, store: () => replica,
    token, sessionIdToken: () => token(false),
    closing: () => closing, initializing: () => !running,
    scanner() {
      if (!upload || upload.peer.closed) throw new Error("No upload worker available.");
      const {port1, port2} = new MessageChannel();
      upload.peer.helper(upload.id, port2);
      return port1;
    },
    stopScanners: () => upload?.peer.helper(upload.id, null),
    activity: activity => broadcast({activity}),
    progress: (file, position) => upload?.report(file, position),
  });
  engine = await BrowserClient.open(origin, namespace, clientId, label);
}

function start(result: Result<unknown>) {
  if (running || closing) return;
  ready = result;
  running = engine.run((raw: string) => broadcast({event: JSON.parse(raw)}))
    .catch(error => {
      if (!closing) {
        broadcast({fatal: failure(error)});
        self.close();
      }
    });
}

// An acknowledgement represents a completed destination write. Only one
// piece crosses the port at a time, even for non-transferable destinations.
function destination(port: MessagePort, signal: AbortSignal) {
  return {
    write(chunk: Uint8Array<ArrayBuffer>) {
      return new Promise<void>((resolve, reject) => {
        const finish = (error?: Error) => {
          signal.removeEventListener("abort", abort);
          port.onmessage = port.onmessageerror = null;
          if (error) reject(error);
          else resolve();
        };
        const abort = () => finish(new DOMException("Download cancelled", "AbortError"));
        if (signal.aborted) return abort();
        signal.addEventListener("abort", abort, {once: true});
        port.onmessage = ({data}) => finish(data === true ? undefined : new Error("Destination write failed"));
        port.onmessageerror = () => finish(new Error("Destination channel failed"));
        port.postMessage(chunk, [chunk.buffer]);
      });
    },
  };
}

async function execute(
  peer: Peer, {id, action, files, sink}: Call, signal: AbortSignal,
): Promise<Result<unknown>> {
  signal.throwIfAborted();
  const run = async (payload?: unknown) => JSON.parse(
    await peer.session!.execute(id, JSON.stringify(action), payload),
  ) as Result<unknown>;

  if (action.op === "sql") {
    const write = changesDatabase(action.action);
    if (write) upload = {peer, id, report() {}};
    try {
      const result = await executeSql(action.action, run, files);
      if (write) broadcast({event: {type: "changed", space: action.space as string}});
      return result;
    } finally {
      if (write) upload = undefined;
    }
  }
  if (files) {
    let prepared = 0;
    let previous = 0;
    const handles = Array.isArray(files) ? files : [files];
    let current = 0;
    upload = {peer, id, report(file, position) {
      while (handles[current]?.size === 0) current++;
      if (file !== handles[current]) return;
      prepared += position - previous;
      previous = position;
      if (position === file.size) { current++; previous = 0; }
      peer.send({id, prepared});
    }};
    try {
      return await host.stage(files, () => {
        signal.throwIfAborted();
        return run(files);
      });
    } finally { upload = undefined; }
  }
  if (sink) {
    const pool = new Verifiers({
      get closed() { return signal.aborted || peer.closed; },
      send: ({verify}) => peer.helper(id, verify),
    }, signal);
    const target: Download = {chunks: [], signal, verifiers: pool, writer: destination(sink, signal)};
    try { return await run(target); }
    finally { pool.close(); sink.close(); }
  }
  let result;
  if (action.op === "begin") {
    if (ready) return ready;
    beginning ??= run().finally(() => { beginning = undefined; });
    result = await beginning;
  } else {
    if (action.op === "space" && !ready) throw new Error("Call begin() and finish device setup first.");
    result = action.op === "flush" ? await host.meter.check(() => run()) : await run();
  }
  if ((result.value as {phase?: string} | null)?.phase === "ready") start(result);
  return result;
}

// The scanner handles one input at a time. Keep separate local receipts,
// progress and cancellation, but wake the sender once for a bounded run
// of small files already in the queue. No timer delays a single write.
let queuedFiles = 0;
let group: ReturnType<BrowserClient["group_file_writes"]> | undefined;
let groupSize = 0;
let deadline: ReturnType<typeof setTimeout> | undefined;
function endGroup() {
  clearTimeout(deadline);
  group?.free();
  group = undefined;
  groupSize = 0;
}
function schedule(peer: Peer, data: Call) {
  const id = data.id;
  const controller = new AbortController();
  let started = false;
  function finish() {
    peer.jobs.delete(id);
    if (peer.closed) peer.release();
  }
  peer.jobs.set(id, () => {
    if (started) peer.session?.cancel(id);
    controller.abort();
    if (!started) {
      data.files = undefined;
      peer.send({id, error: {name: "AbortError", message: "Upload cancelled"}});
      finish();
    }
  });
  const task = async () => {
    if (controller.signal.aborted) return;
    started = true;
    try {
      const result = await execute(peer, data, controller.signal);
      peer.send({id, result});
      if (result.write) broadcast({event: {type: "changed", space: result.write.space}});
      if (data.action.op === "discard") broadcast({event: {type: "changed", space: data.action.space as string}});
    } catch (error) {
      peer.send({id, error: failure(error)});
    } finally { finish(); }
  };
  // Serialize users of the scanner pool. Local queries need no scanner
  // and can run during a file upload. Preserve SQL order within a tab.
  const write = () => {
    const small = data.action.op === "write" && data.action.expected === undefined &&
      Array.isArray(data.files) && data.files.length === 1 && data.files[0].size <= 256*1024;
    if (small) queuedFiles++;
    const stage = async () => {
      if (!small) { endGroup(); return task(); }
      try {
        if (!group) {
          group = engine.group_file_writes();
          // Never starve background delivery if a host reader stalls.
          deadline = setTimeout(endGroup, 1000);
        }
        groupSize++;
        await task();
      } finally {
        if (--queuedFiles === 0 || groupSize >= 24) endGroup();
      }
    };
    return writes = writes.then(stage, stage);
  };
  if (data.action.op === "sql") {
    const work = changesDatabase(data.action.action) ? write : task;
    peer.sql = peer.sql.then(work, work);
  } else if (data.files) void write();
  else void task();
}

async function disconnect(peer: Peer) {
  if (!peers.delete(peer)) return;
  for (const cancel of peer.jobs.values()) cancel();
  if (upload?.peer === peer) host.releaseSlots();
  if (!peers.size) {
    closing = true;
    engine?.shutdown();
    await running;
    peer.close();
    self.close();
  } else peer.close();
}

listen(peer => {
  peers.add(peer);
  peer.receive(data => {
    if ("close" in data) return void disconnect(peer);
    if ("init" in data) {
      try {
        if (closing || peer.joined || (shared && data.init.password))
          throw new Error("Could not join this Sync worker.");
        const name = replicaName(data.init);
        if (initialized && name !== identity) throw new Error("Different Sync replica.");
        peer.watch(data.lease);
        identity = name;
        initialized ??= initialize(peer, data.init, data.wasm);
        void initialized.then(() => {
          if (!peers.has(peer)) return;
          peer.session = engine.session();
          peer.send({id: 0, result: {value: null}});
        }, error => {
          peer.send({fatal: failure(error)});
          void disconnect(peer);
        });
      } catch (error) {
        peer.send({fatal: failure(error)});
        void disconnect(peer);
      }
    } else if (peer.joined) {
      if ("cancel" in data) peer.jobs.get(data.cancel)?.();
      else schedule(peer, data);
    }
  }, () => void disconnect(peer));
});
