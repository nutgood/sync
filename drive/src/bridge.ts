import { syncOrigin } from "./endpoint";
import { writable } from "svelte/store";
import { emptyTransfers } from "./transfers";
import type { CallMap, DriveEvent, Packet, Reply, RequestData, WorkerMessage } from "./types";

export function message(err: unknown) {
  return err instanceof Error ? err.message : String(err);
}

export class OfflineError extends Error {}

export class WorkerStartError extends Error {
  constructor() { super("Drive couldn’t start. Reload this page to get the current app."); }
}

export class Bridge {
  readonly transfers = writable(emptyTransfers());
  private worker: Worker | null = null;
  private failure: Error = new WorkerStartError();
  private next = 0;
  private pending = new Map<number, { resolve: (value: unknown) => void; reject: (err: Error) => void }>();
  private listeners = new Set<(event: DriveEvent) => void>();

  constructor() {
    try {
      this.worker = new Worker(new URL("./worker.ts", import.meta.url), { type: "module", name: syncOrigin });
    } catch { return; }
    // A tab can outlive the hashed worker or WASM bundle on the server.
    // Distinguish failed startup from a crash while a draft is open.
    let booted = false;
    this.worker.onmessage = ({ data }: MessageEvent<Reply>) => {
      if ("boot" in data) {
        booted = data.boot;
        if (!booted) this.stop(new WorkerStartError());
        return;
      }
      if ("transfers" in data) {
        this.transfers.set(data.transfers);
        return;
      }
      if ("event" in data) {
        this.listeners.forEach(fn => fn(data.event));
        return;
      }
      const waiter = this.pending.get(data.id);
      if (data.error) waiter?.reject(data.offline ? new OfflineError(data.error) : new Error(data.error));
      else waiter?.resolve(data.value);
    };
    this.worker.onerror = () => {
      if (!booted) { this.stop(new WorkerStartError()); return; }
      this.listeners.forEach(fn => fn({ type: "fatal", message: "The drive worker stopped unexpectedly." }));
      this.stop();
    };
  }

  on(fn: (event: DriveEvent) => void) {
    this.listeners.add(fn);
    return () => { this.listeners.delete(fn); };
  }

  call<K extends keyof CallMap>(op: K, ...args: keyof CallMap[K][0] extends never
    ? [] : [data: CallMap[K][0], blob?: Blob, stream?: WritableStream]): Promise<CallMap[K][1]> {
    const [data, blob, stream] = args;
    return this.send({request: { ...data, op } as RequestData, blob, stream});
  }

  preview(data: CallMap["read"][0], thumb: boolean, signal: AbortSignal): Promise<Blob> {
    return this.send({ request:{ ...data, op:"read" }, preview:thumb ? "thumbnails" : "previews" }, signal);
  }

  private async send<T>(packet: Omit<Packet,"id">, signal?: AbortSignal): Promise<T> {
    const worker = this.worker;
    if (!worker) throw this.failure;
    signal?.throwIfAborted();
    const id = ++this.next;
    const cancel = () => worker.postMessage({cancelPreview:id} satisfies WorkerMessage);
    signal?.addEventListener("abort",cancel);
    try {
      return await new Promise<T>((resolve, reject) => {
        this.pending.set(id, { resolve: value => resolve(value as T), reject });
        worker.postMessage({ id, ...packet } satisfies Packet, packet.stream ? [packet.stream] : []);
      });
    } finally {
      signal?.removeEventListener("abort",cancel);
      this.pending.delete(id);
    }
  }

  stop(reason = new Error("Drive is locked.")) {
    if (!this.worker) return;
    this.failure = reason;
    this.worker.terminate();
    this.worker = null;
    this.listeners.clear();
    for (const job of this.pending.values()) job.reject(reason);
    this.pending.clear();
  }

  async signOut() {
    // A stuck network must never keep keys alive after the user signs out.
    try {
      await Promise.race([this.call("signOut"), new Promise((_, reject) =>
        setTimeout(() => reject(new Error("Could not contact the host.")), 5000))]);
    } finally { this.stop(); }
  }
}
