import { launch } from "./tabs.js";
import { compileModule, Helpers } from "./helpers.js";
import { apiOrigin } from "./origin.js";
import { passwordKey } from "./password.js";
import type { Transfers } from "./meter.js";
import type { Action, Call, Change, DeviceConfig, Failure, FromWorker, Result, ToWorker } from "./wire.js";

// A bundler may rename the worker and Wasm independently. Pass the final
// module URL from the entry point so the worker sees the deployment prefix.
const moduleUrl = new URL("./wasm/sync_bg.wasm", import.meta.url);

export type Options = Omit<DeviceConfig, "password"> & {
  /** Optional local protection. Only a non-extractable key goes to the worker. */
  password?: string;
  /** Return a token for this account only. Refresh it when requested. */
  getToken(fresh: boolean): Promise<string | null> | string | null;
  onEvent?(event: Change): void;
  onActivity?(activity: Transfers): void;
  onError?(error: Error): void;
};

export type TransferOptions = {
  signal?: AbortSignal;
  /** Cumulative plaintext bytes prepared locally or written to the sink. */
  onProgress?(bytes: number): void;
};
export type Invoke = <T>(
  action: Action, transfer?: TransferOptions, files?: Call["files"], sink?: MessagePort,
) => Promise<Result<T>>;

type Waiter = {
  resolve(result: Result<unknown>): void;
  reject(error: Error): void;
  progress?: (bytes: number) => void;
};

function failure({name, message}: Failure) {
  return Object.assign(new Error(message), {name});
}

// Never let application event handlers disrupt pending RPCs.
function notify<T>(fn: ((value: T) => void) | undefined, value: T) {
  if (fn) queueMicrotask(() => fn(value));
}

export async function connect(options: Options) {
  const {account, clientId, label, namespace, getToken, onEvent, onActivity, onError} = options;
  const origin = apiOrigin(options.origin);
  if (![account, clientId, label, namespace].every(part => typeof part === "string" && part.trim()) ||
      typeof getToken !== "function") throw new TypeError("Missing Sync identity or token provider.");
  if (options.password === "") throw new TypeError("A browser password cannot be empty.");
  const password = options.password === undefined ? undefined : await passwordKey(options.password);
  const config = {origin, namespace, clientId, account, label, password};
  const {host, port: worker, lease, dispose} = await launch(config);
  // Shared workers cannot always spawn other workers. Lend each operation
  // its own ports. No file bodies pass through the UI during preparation.
  const helpers = new Map<number, Helpers>();
  function assist(id: number, port: MessagePort | null) {
    let pool = helpers.get(id);
    if (!port) {
      pool?.close();
      helpers.delete(id);
      return;
    }
    if (!pool) {
      pool = new Helpers(
        () => compileModule(moduleUrl),
        () => new Worker(new URL("./transfer.worker.ts", import.meta.url), {type: "module", name: "Sync transfer"}),
      );
      helpers.set(id, pool);
    }
    pool.connect(port);
  }
  const pending = new Map<number, Waiter>();
  let next = 0;
  let stopped: Error | undefined;
  let closing: Promise<void> | undefined;

  function stop(error: Error) {
    if (stopped) return;
    stopped = error;
    dispose();
    for (const pool of helpers.values()) pool.close();
    helpers.clear();
    for (const p of pending.values()) p.reject(error);
    pending.clear();
  }
  function fail(error: Error) {
    stop(error);
    if (!closing) notify(onError, error);
  }
  host.onerror = () => fail(new Error("Sync worker stopped unexpectedly."));
  worker.onmessageerror = () => fail(new Error("Could not receive a Sync response."));
  worker.onmessage = async ({data}: MessageEvent<FromWorker>) => {
    if ("helper" in data) assist(data.helper, data.port);
    else if ("unlock" in data) {
      try {
        const vault = new Worker(new URL("./unlock.worker.ts", import.meta.url), {type: "module", name: "Sync keys"});
        vault.postMessage(data.unlock, [data.unlock]);
      } catch { data.unlock.postMessage(false); data.unlock.close(); }
    } else if ("auth" in data) {
      try { data.auth.postMessage(await getToken(data.fresh)); }
      catch { data.auth.postMessage(false); }
      finally { data.auth.close(); }
    } else if ("fatal" in data) fail(failure(data.fatal));
    else if ("event" in data) notify(onEvent, data.event);
    else if ("activity" in data) notify(onActivity, data.activity);
    else {
      const p = pending.get(data.id);
      if (!p) return;
      if ("prepared" in data) return notify(p.progress, data.prepared);
      pending.delete(data.id);
      if ("error" in data) p.reject(failure(data.error));
      else p.resolve(data.result);
    }
  };

  function send(message: ToWorker, transfer: Transferable[] = []) {
    worker.postMessage(message, transfer);
  }
  function request(id: number, message: ToWorker, options?: TransferOptions, ports?: Transferable[]) {
    const signal = options?.signal;
    const abort = () => send({cancel: id});
    return new Promise<Result<unknown>>((resolve, reject) => {
      if (stopped) throw stopped;
      signal?.throwIfAborted();
      send(message, ports);
      pending.set(id, {resolve, reject, progress: options?.onProgress});
      signal?.addEventListener("abort", abort, {once: true});
    }).finally(() => signal?.removeEventListener("abort", abort));
  }
  try {
    await request(0, {init: config, lease, wasm: moduleUrl.href});
  } catch (error) {
    stop(error as Error);
    throw error;
  }

  const invoke: Invoke = async <T>(
    action: Action, options?: TransferOptions, files?: Call["files"], sink?: MessagePort,
  ) => {
    if (closing || stopped) throw stopped ?? new Error("Sync is closing.");
    do { next = (next + 1) >>> 0; } while (!next || pending.has(next));
    return await request(next, {id: next, action, files, sink}, options, sink ? [sink] : []) as Result<T>;
  };
  function close() {
    if (closing) return closing;
    if (stopped) return Promise.resolve();
    const done = new DOMException("Sync closed.", "AbortError");
    // A suspended token provider or fetch must never hold the device lock
    // indefinitely. Durable outbox entries resume on the next open.
    const deadline = setTimeout(() => stop(done), 3000);
    closing = request(0, {close: true}).then(() => {}, error => {
      if (error !== done) throw error;
    }).finally(() => {
      clearTimeout(deadline);
      stop(done);
    });
    return closing;
  }
  return {invoke, close};
}
