import { tabLease } from "./lease";
import { BrowserPasswordError } from "./password";
import type { BrowserClient } from "./wasm/sync";
import { tokenLimit, type Failure, type FromWorker, type ToWorker } from "./wire";

type Port = MessagePort | DedicatedWorkerGlobalScope;
export const shared = "onconnect" in self;

export function listen(attach: (peer: Peer) => void) {
  if (shared) {
    (self as unknown as SharedWorkerGlobalScope).onconnect = ({ports}) => attach(new Peer(ports[0]));
  } else attach(new Peer(self as unknown as DedicatedWorkerGlobalScope));
}

// The worker owns the replica. A tab owns its request IDs, transfer workers,
// authentication callback, and cancellation scope.
export class Peer {
  readonly life = new AbortController();
  readonly jobs = new Map<number, () => void>();
  /** Unfinished requests that may already have reached the local store. */
  readonly saves = new Set<Promise<void>>();
  session?: BrowserClient;
  sql = Promise.resolve();
  get joined() { return !!this.session; }
  release() {
    if (this.jobs.size) return;
    this.session?.free();
    this.session = undefined;
  }

  constructor(private port: Port) {}
  receive(callback: (data: ToWorker) => void, disconnect: () => void, invalid: () => void) {
    this.port.onmessageerror = invalid;
    this.port.onmessage = ({data}: MessageEvent<ToWorker>) => callback(data);
    this.life.signal.addEventListener("abort", disconnect, {once: true});
  }
  watch(lease: string | undefined, failed: () => void) {
    if (!shared) return;
    if (!lease || !tabLease(lease)) throw new Error("Missing tab lock.");
    // The browser releases the lock when the tab dies, including after
    // crashes that cannot send an explicit close message.
    void navigator.locks.request(lease, {signal: this.life.signal}, () => this.life.abort())
      .catch(() => { if (!this.closed) failed(); });
  }
  get closed() { return this.life.signal.aborted; }
  send(message: FromWorker, transfer: Transferable[] = []) {
    if (!this.closed) this.port.postMessage(message, transfer);
  }
  close(fatal?: Failure) {
    this.send(fatal ? {fatal} : {id: 0, result: {value: null}});
    this.life.abort();
    this.release();
    this.port.onmessage = this.port.onmessageerror = null;
    if (shared) this.port.close();
  }
  helper(id: number, port: MessagePort | null) {
    if (this.closed) { port?.close(); return; }
    this.send({helper: id, port}, port ? [port] : []);
  }
  // Hand the remote end to a short-lived storage worker. The document
  // transfers the port before any request or key bytes are sent.
  unlock(origin: string, instance: string, user: string) {
    const {port1, port2} = new MessageChannel();
    return new Promise<Uint8Array<ArrayBuffer>>((resolve, reject) => {
      const finish = (value?: unknown) => {
        clearTimeout(timer);
        this.life.signal.removeEventListener("abort", fail);
        port1.close();
        if (value instanceof Uint8Array && value.buffer instanceof ArrayBuffer && value.byteLength === 32)
          resolve(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
        else if (value === "password") reject(new BrowserPasswordError());
        else reject(new Error("Could not unlock the local Sync device."));
      };
      const fail = () => finish();
      const timer = setTimeout(fail, 30_000);
      if (this.closed) return fail();
      this.life.signal.addEventListener("abort", fail, {once: true});
      port1.onmessage = ({data}) => finish(data);
      port1.onmessageerror = fail;
      this.send({unlock: port2}, [port2]);
      port1.postMessage({origin, instance, user});
    });
  }
  token(fresh: boolean) {
    const {port1, port2} = new MessageChannel();
    return new Promise<string | null>((resolve, reject) => {
      const finish = (data: unknown) => {
        clearTimeout(timer);
        this.life.signal.removeEventListener("abort", gone);
        port1.close();
        if (data === null || typeof data === "string") resolve(data);
        else reject(new Error("Could not obtain a sign-in token."));
      };
      const gone = () => finish(null);
      const timer = setTimeout(() => finish(false), tokenLimit);
      if (this.closed) return gone();
      this.life.signal.addEventListener("abort", gone, {once: true});
      port1.onmessage = ({data}) => finish(data);
      port1.onmessageerror = () => finish(false);
      this.send({auth: port2, fresh}, [port2]);
    });
  }
}
