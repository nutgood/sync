import { join } from "./tabs.js";
import { hasOtherWorker } from "./lease.js";
import { compileModule, Helpers } from "./helpers.js";
import { apiOrigin } from "./origin.js";
import { passwordKey } from "./password.js";
import type { Transfers } from "./meter.js";
import {
  savesLocally, tokenLimit, type Action, type Call, type Change, type DeviceConfig, type Failure, type FromWorker,
  type Result, type ToWorker,
} from "./wire.js";

// A bundler may rename the worker and Wasm independently. Pass the final
// module URL from the entry point so the worker sees the deployment prefix.
const moduleUrl = new URL("./wasm/sync_bg.wasm", import.meta.url);

export type Options = Omit<DeviceConfig, "password"> & {
  /** Optional local protection. Only a non-extractable key goes to the worker. */
  password?: string;
  /** Return a token for this account only. Refresh it when requested.
   * Return null or undefined within 30 seconds when none is available.
   * Sync rejects with SignInRequiredError if it cannot continue. */
  getToken(fresh: boolean): Promise<string | null | undefined> | string | null | undefined;
  /** Receives failures of getToken, including a call that takes too long.
   * Sync continues without an optional token. */
  onTokenError?(error: unknown): void;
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
  saves?: boolean;
};

function failure({name, message}: Failure) {
  return Object.assign(new Error(message), {name});
}

// Never let application event handlers disrupt pending RPCs.
function notify<T>(fn: ((value: T) => void) | undefined, value: T) {
  if (fn) queueMicrotask(() => fn(value));
}

export async function connect(options: Options) {
  const {account, clientId, label, namespace, getToken} = options;
  const origin = apiOrigin(options.origin);
  if (![account, clientId, label, namespace].every(part => typeof part === "string" && part.trim()) ||
      typeof getToken !== "function") throw new TypeError("Missing Sync identity or token provider.");
  if (options.password === "") throw new TypeError("A browser password cannot be empty.");
  const password = options.password === undefined ? undefined : await passwordKey(options.password);
  return attach({origin, namespace, clientId, account, label, password}, options, true);
}

type Connection = {invoke: Invoke; close(): Promise<void>; detach(): void};

async function attach(config: DeviceConfig, options: Options, mayRejoin: boolean): Promise<Connection> {
  const {getToken, onTokenError, onEvent, onActivity, onError} = options;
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

  let link: Awaited<ReturnType<typeof join>> | undefined;
  const done = new DOMException("Sync closed.", "AbortError");
  // A save that is still running when the connection ends may be complete.
  const unknown = Object.assign(
    new Error("Sync closed before confirming this change. Check the saved data before trying again."),
    {name: "UnknownOutcomeError"},
  );

  function stop(error: Error) {
    if (stopped) return;
    stopped = error;
    link?.dispose();
    for (const pool of helpers.values()) pool.close();
    helpers.clear();
    for (const p of pending.values()) p.reject(p.saves ? unknown : error);
    pending.clear();
  }
  let busyLease: string | undefined;
  function fail(error: Error) {
    if (stopped) return;
    // A fatal callback ends the app's watches. Defer it only for a busy
    // shared replica during the initial open, before any app request.
    if (mayRejoin && !closing && pending.has(0) && error.name === "DeviceBusyError") busyLease = link?.lease;
    stop(error);
    if (!closing && !busyLease) notify(onError, error);
  }
  async function authenticate({auth, fresh}: {auth: MessagePort; fresh: boolean}) {
    let timer: ReturnType<typeof setTimeout> | undefined;
    // The worker gives up at the same time, but cannot reach onTokenError.
    const late = new Promise<null>((resolve, reject) => {
      timer = setTimeout(() => stopped ? resolve(null) :
        reject(new DOMException("getToken did not finish in time.", "TimeoutError")), tokenLimit);
    });
    try {
      const token: unknown = await Promise.race([getToken(fresh), late]);
      if (token != null && typeof token !== "string") throw new TypeError("getToken must return a string or null.");
      auth.postMessage(token || null);
    } catch (error) {
      auth.postMessage(false);
      if (onTokenError) notify(onTokenError, error);
      else console.warn("Sync could not get a sign-in token.", error);
    } finally {
      clearTimeout(timer);
      auth.close();
    }
  }
  function receive(data: FromWorker) {
    if ("joined" in data) return;
    if ("helper" in data) assist(data.helper, data.port);
    else if ("unlock" in data) {
      try {
        const vault = new Worker(new URL("./unlock.worker.ts", import.meta.url), {type: "module", name: "Sync keys"});
        vault.postMessage(data.unlock, [data.unlock]);
      } catch { data.unlock.postMessage(false); data.unlock.close(); }
    } else if ("auth" in data) void authenticate(data);
    else if ("fatal" in data) fail(failure(data.fatal));
    else if ("event" in data) notify(onEvent, data.event);
    else if ("activity" in data) notify(onActivity, data.activity);
    else {
      const p = pending.get(data.id);
      if (!p) return;
      if ("prepared" in data) return notify(p.progress, data.prepared);
      pending.delete(data.id);
      if ("result" in data) p.resolve(data.result);
      // Closing can also make other requests fail in misleading ways.
      else p.reject(closing && !p.saves ? done : failure(data.error));
    }
  }

  function send(message: ToWorker, transfer: Transferable[] = []) {
    link!.port.postMessage(message, transfer);
  }
  function request(id: number, message: ToWorker, options?: TransferOptions, ports?: Transferable[]) {
    const signal = options?.signal;
    const abort = () => send({cancel: id});
    return new Promise<Result<unknown>>((resolve, reject) => {
      if (stopped) throw stopped;
      signal?.throwIfAborted();
      send(message, ports);
      pending.set(id, {
        resolve, reject, progress: options?.onProgress, saves: "action" in message && savesLocally(message.action),
      });
      signal?.addEventListener("abort", abort, {once: true});
    }).finally(() => signal?.removeEventListener("abort", abort));
  }
  let slow: ReturnType<typeof setTimeout> | undefined;
  try {
    // The worker can reply to the initial request as soon as it joins.
    const ready = new Promise<Result<unknown>>((resolve, reject) => pending.set(0, {resolve, reject}));
    ready.catch(() => {});
    link = await join(config, moduleUrl.href, receive);
    if (stopped) { link.dispose(); throw stopped; }
    link.host.onerror = () => fail(new Error("Sync worker stopped unexpectedly."));
    link.port.onmessageerror = () => fail(new Error("Could not receive a Sync response."));
    slow = setTimeout(() => stop(new DOMException("Sync did not start in time.", "TimeoutError")), 120_000);
    await ready;
  } catch (error) {
    stop(error as Error);
    if (busyLease) {
      // A late original worker and its replacement may both have answered.
      // Rejoin the winner once, after disposing the losing port and lease.
      if (await hasOtherWorker(busyLease).catch(() => false)) return attach(config, options, false);
      notify(onError, error as Error);
    }
    throw error;
  } finally { clearTimeout(slow); }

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
    // The worker first reports saves already in progress. A suspended token
    // provider or fetch must never hold the device lock indefinitely.
    // Durable outbox entries resume on the next open.
    const deadline = setTimeout(() => stop(done), 3000);
    closing = request(0, {close: true}).then(() => {}, error => {
      if (error !== done) throw error;
    }).finally(() => {
      clearTimeout(deadline);
      stop(done);
    });
    return closing;
  }
  return {invoke, close, detach: () => stop(done)};
}
