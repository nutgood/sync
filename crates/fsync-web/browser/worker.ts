// One engine and IndexedDB writer per dedicated worker. The application
// supplies identity tokens on demand. Keys stay on this side of the API.
import { BrowserClient, initSync } from "./wasm/sync";
import { Helpers, compileModule } from "./helpers";
import { installHost, type Download } from "./host";
import { storage } from "./store";
import { Verifiers } from "./verify";
import type { Call, DeviceConfig, FromWorker, Result, ToWorker } from "./wire";

const scope = self as unknown as DedicatedWorkerGlobalScope;
const send = (message: FromWorker, transfer: Transferable[] = []) => scope.postMessage(message, transfer);
const compile = () => compileModule(new URL("./wasm/sync_bg.wasm", import.meta.url));
const helpers = () => new Helpers(compile, () =>
  new Worker(new URL("./transfer.worker.ts", import.meta.url), {type: "module", name: "Sync transfer"}));
const scanners = helpers();
let engine: BrowserClient;
let host: ReturnType<typeof installHost>;
let running: Promise<void> | undefined;
let closing = false;
let writes = Promise.resolve();
const active = new Map<number, AbortController>();

function failure(error: unknown) {
  return error instanceof Error ? {name: error.name, message: error.message} :
    {name: "SyncError", message: "Sync request failed"};
}

function token(fresh: boolean) {
  const {port1, port2} = new MessageChannel();
  return new Promise<string | null>((resolve, reject) => {
    port1.onmessage = ({data}) => {
      port1.close();
      if (data === null || typeof data === "string") resolve(data);
      else reject(new Error("Could not obtain a sign-in token."));
    };
    send({auth: port2, fresh}, [port2]);
  });
}

let report: ((file: Blob, position: number) => void) | undefined;

async function initialize(config: DeviceConfig) {
  const {origin, namespace, clientId, label, account, password} = config;
  initSync({module: await compile()});
  const {Replica} = storage("sync", origin);
  // Never share a device across application IDs, accounts or API origins.
  const replica = await Replica.open(
    {mode: password ? "password" : "automatic", password},
    JSON.stringify([origin, namespace, clientId]), "oidc:" + account, async () => {},
  );
  host = installHost({
    origin, store: () => replica,
    token, sessionIdToken: () => token(false),
    closing: () => closing, initializing: () => !running,
    scanner: () => scanners.open(), stopScanners: () => scanners.close(),
    activity: activity => send({activity}),
    progress: (file, position) => report?.(file, position),
  });
  engine = await BrowserClient.open(origin, namespace, clientId, label);
  send({id: 0, result: {value: null}});
}

function start() {
  if (running) return;
  running = engine.run((raw: string) => send({event: JSON.parse(raw)}))
    .catch(error => { if (!closing) send({fatal: failure(error)}); });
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

async function execute({id, action, files, sink}: Call, signal: AbortSignal): Promise<Result<unknown>> {
  signal.throwIfAborted();
  const run = async (payload?: unknown) => JSON.parse(
    await engine.execute(id, JSON.stringify(action), payload),
  ) as Result<unknown>;

  if (files) {
    let prepared = 0;
    let previous = 0;
    const handles = Array.isArray(files) ? files : [files];
    let current = 0;
    const skipEmpty = () => { while (handles[current]?.size === 0) current++; };
    skipEmpty();
    report = (file, position) => {
      if (file !== handles[current]) return;
      prepared += position - previous;
      previous = position;
      if (position === file.size) { current++; skipEmpty(); previous = 0; }
      send({id, prepared});
    };
    try {
      return await host.stage(files, () => {
        signal.throwIfAborted();
        return run(files);
      });
    } finally { report = undefined; }
  }
  if (sink) {
    const group = helpers();
    const pool = new Verifiers({
      get closed() { return signal.aborted; },
      send: ({verify}) => verify ? group.connect(verify) : group.close(),
    }, signal);
    const target: Download = {chunks: [], signal, verifiers: pool, writer: destination(sink, signal)};
    try { return await run(target); }
    finally { pool.close(); group.close(); sink.close(); }
  }
  const result = action.op === "flush" ? await host.meter.check(() => run()) : await run();
  if ((result.value as {phase?: string} | null)?.phase === "ready") start();
  return result;
}

scope.onmessage = ({data}: MessageEvent<ToWorker>) => {
  if ("init" in data) {
    void initialize(data.init).catch(error => send({fatal: failure(error)}));
  } else if ("close" in data) {
    closing = true;
    engine?.shutdown();
    scanners.close();
    void Promise.resolve(running).finally(() => {
      send({id: 0, result: {value: null}});
      scope.close();
    });
  } else if ("cancel" in data) {
    const current = active.get(data.cancel);
    if (current) {
      engine.cancel(data.cancel);
      current.abort();
    }
  } else {
    const controller = new AbortController();
    active.set(data.id, controller);
    const task = async () => {
      try { send({id: data.id, result: await execute(data, controller.signal)}); }
      catch (error) { send({id: data.id, error: failure(error)}); }
      finally { active.delete(data.id); }
    };
    // Ordered local writes share a bounded scanner pool. Network delivery,
    // reads, status and cancellation remain independent of this queue.
    if (data.files) writes = writes.then(task, task);
    else void task();
  }
};
