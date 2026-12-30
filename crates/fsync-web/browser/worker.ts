// One engine and one IndexedDB writer per replica. A dedicated worker can
// run the identical protocol on platforms without shared workers.
import { BrowserClient, initSync } from "./wasm/sync";
import { compileModule } from "./helpers";
import { installHost, type Download } from "./host";
import { listen, shared, type Peer } from "./peers";
import { sleep } from "./network";
import { storage, supportsKeyStorage, type Replica } from "./store";
import { executeSql } from "./sqlite-worker";
import { Verifiers } from "./verify";
import {
  changesDatabase, replicaName, savesLocally,
  type Call, type DeviceConfig, type Failure, type FromWorker, type Result,
} from "./wire";

const peers = new Set<Peer>();
// Closing tabs that still wait for their saves, and why they were disconnected.
const leaving = new Map<Peer, Failure | undefined>();
// Unfinished local saves of every tab, including those that have closed.
const saves = new Set<Promise<void>>();
let engine: BrowserClient;
let replica: Replica;
let host: ReturnType<typeof installHost>;
let identity: string;
let initialized: Promise<void> | undefined;
let beginning: Promise<Result<unknown>> | undefined;
let ready: Result<unknown> | undefined;
let running: Promise<void> | undefined;
let closing = false;
let refusal: Failure = {name: "AbortError", message: "Sync is closing."};
let writes = Promise.resolve();
let upload: {peer: Peer; id: number; report(file: Blob, position: number): void} | undefined;

function failure(error: unknown) {
  return error instanceof Error ? {name: error.name, message: error.message} :
    {name: "SyncError", message: "Sync request failed"};
}
// Stop at once, exactly as if the browser had ended this worker. Every
// local commit is atomic and the outbox resumes on the next open.
function abandon(fatal: Failure, except?: Peer) {
  closing = true;
  for (const peer of peers) if (peer !== except) peer.send({fatal});
  self.close();
}
// A trap leaves the engine in an undefined state, and a shared worker does
// not report it to its documents. Requests would otherwise wait forever.
const crash = {name: "Error", message: "Sync worker stopped unexpectedly."};
self.addEventListener("error", () => abandon(crash));
self.addEventListener("unhandledrejection", ({reason}) => {
  if (reason instanceof WebAssembly.RuntimeError) abandon(crash);
});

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

// Any connected tab can lend an unlock worker. The first one may close
// while the replica is still opening.
async function unlock(origin: string, instance: string, user: string) {
  let failure: unknown = new Error("Could not unlock the local Sync device.");
  for (const peer of [...peers]) {
    try { return await peer.unlock(origin, instance, user); }
    catch (error) { failure = error; }
  }
  throw failure;
}

async function initialize(config: DeviceConfig, wasm: string) {
  const {origin, namespace, clientId, label, account, password} = config;
  initSync({module: await compileModule(new URL(wasm))});
  // After a reload or an update another worker may still be shutting down.
  // Allow longer than its shutdownLimit before reporting a busy device.
  const {Replica} = storage("sync", origin, undefined, 5000);
  const instance = JSON.stringify([origin, namespace, clientId]);
  const user = "oidc:" + account;
  const delegated = shared && !await supportsKeyStorage();
  const opened = replica = await Replica.open(
    delegated ? () => unlock(origin, instance, user) :
      {mode: password ? "password" : "automatic", password},
    instance, user, async () => {},
  );
  host = installHost({
    origin, store: () => opened,
    // A device proof can renew the session by itself. A failing callback
    // must not block that, or the local replica of an offline device.
    token, sessionIdToken: () => token(false).catch(() => null),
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
  if (closing) return;
  ready = result; // An approval can raise the access of a running device.
  if (running) return;
  running = engine.run((raw: string) => broadcast({event: JSON.parse(raw)}))
    .catch(error => {
      if (closing) return;
      if (error instanceof WebAssembly.RuntimeError) abandon(crash);
      else void end(failure(error));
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
  if (action.op === "exportPending") {
    const target: Download = {chunks: [], signal};
    const {value} = await run(target) as Result<[string, number][]>;
    const body = new Blob(target.chunks);
    let offset = 0;
    const exported = value.map(([name, size]) => ({name, data: body.slice(offset, offset += size)}));
    if (offset !== body.size) throw new Error("The local file export was incomplete.");
    return {value: exported};
  }
  if (action.op === "forgetRemoved") {
    const result = await run(); // Confirms the removal.
    if (running || closing) throw new Error("This device is still active.");
    closing = true;
    try { await replica.ordered(() => replica.forgetRemoved()); }
    catch (error) { closing = false; throw error; }
    return result;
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
  let saved: (() => void) | undefined;
  if (savesLocally(data.action)) {
    const save = new Promise<void>(resolve => { saved = resolve; });
    for (const set of [saves, peer.saves]) {
      set.add(save);
      void save.then(() => set.delete(save));
    }
  }
  function finish() {
    peer.jobs.delete(id);
    saved?.();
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
      if (data.action.op === "forgetRemoved")
        abandon({name: "DeviceRemovedError", message: "This device was cleared in another tab. Open Sync again."}, peer);
      if (data.action.op === "discard") broadcast({event: {type: "changed", space: data.action.space as string}});
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError) abandon(crash);
      else peer.send({id, error: failure(error)});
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

// Keep this below the document's own deadline in connection.ts.
const shutdownLimit = 2000;
let limit: Promise<unknown> | undefined;
// Stop this worker once the saves of every tab and the engine have finished.
// Never let a stalled request or token provider hold the writer lock.
// Ending early is as safe as a browser crash.
async function end(fatal?: Failure) {
  closing = true;
  if (fatal) refusal = fatal;
  limit = sleep(shutdownLimit);
  await Promise.race([Promise.all([...saves, running]), limit]);
  for (const [peer, reason] of leaving) peer.close(reason);
  if (fatal) for (const peer of peers) peer.send({fatal});
  self.close();
}
async function disconnect(peer: Peer, fatal?: Failure) {
  if (!peers.delete(peer)) {
    // A port can close or send a bad greeting before it has a lease.
    if (!peer.closed && !leaving.has(peer)) peer.close(fatal);
    return;
  }
  leaving.set(peer, fatal);
  for (const cancel of peer.jobs.values()) cancel();
  if (upload?.peer === peer) host.releaseSlots();
  if (!peers.size && !limit) {
    engine?.shutdown();
    return end();
  }
  // Report saves that were past cancellation. Other tabs keep the engine.
  await Promise.race([Promise.all(peer.saves), limit ?? sleep(shutdownLimit)]);
  peer.close(fatal);
  leaving.delete(peer);
}

// The page cannot tell which request was lost, so none may stay pending.
const unusable = {name: "SyncError", message: "Sync could not read a request from this page. Open Sync again."};
listen(peer => {
  peer.receive(data => {
    if ("close" in data) return void disconnect(peer);
    if ("init" in data) {
      if (closing) {
        peers.delete(peer);
        peer.send({joined: false});
        peer.close();
        return;
      }
      try {
        if (peers.has(peer) || (shared && data.init.password))
          throw new Error("Could not join this Sync worker.");
        const name = replicaName(data.init);
        if (initialized && name !== identity) throw new Error("Different Sync replica.");
        // A tab can give up while the worker script is loading. Until it
        // sends init, its port cannot help unlock or keep this worker alive.
        peer.watch(data.lease, () => void disconnect(peer, unusable));
        peers.add(peer);
        identity = name;
        peer.send({joined: true});
        initialized ??= initialize(data.init, data.wasm);
        void initialized.then(() => {
          if (!peers.has(peer)) return;
          peer.session = engine.session();
          peer.send({id: 0, result: {value: null}});
        }, error => void disconnect(peer, failure(error)));
      } catch (error) { void disconnect(peer, failure(error)); }
    } else if (peer.joined) {
      if ("cancel" in data) peer.jobs.get(data.cancel)?.();
      else if (closing || !peers.has(peer)) peer.send({id: data.id, error: leaving.get(peer) ?? refusal});
      else schedule(peer, data);
    }
  }, () => void disconnect(peer), () => void disconnect(peer, unusable));
});
