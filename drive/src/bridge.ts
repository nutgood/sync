import { compileModule, Helpers } from "../../crates/fsync-web/browser/helpers";
import { advertise, canShareTabs } from "./tabs";
import { syncOrigin } from "./endpoint";
import { writable } from "svelte/store";
import { emptyTransfers } from "./transfers";
import type { CallMap, DriveEvent, Packet, Reply, RequestData, WorkerMessage } from "./types";

type Link = {port: Worker | MessagePort; host: Worker | SharedWorker};

export function message(err: unknown) {
  return err instanceof Error ? err.message : String(err);
}

export class OfflineError extends Error {}
// Someone stopped the operation, here or in another tab.
export class CancelledError extends Error {}
// The engine refused the request itself, so a retry can't help.
export class RejectedError extends Error {}

export class WorkerStartError extends Error {
  constructor() { super("Drive couldn’t start. Reload this page to get the current app."); }
}

const compileHelper = () => compileModule(new URL("./wasm/sync_bg.wasm",import.meta.url));

export class Bridge {
  readonly transfers = writable(emptyTransfers());
  readonly tabs = writable(1);
  private link?: Link;
  // Connections that no worker has answered yet.
  private dialing: Link[] = [];
  private redial?: ReturnType<typeof setTimeout>;
  private booted = false;
  private id?: string;
  private life = new AbortController();
  private helpers = new Helpers(compileHelper, () =>
    new Worker(new URL("./transfer.worker.ts",import.meta.url),{type:"module",name:"Drive file scanner"}));
  private verifiers = new Helpers(compileHelper, () =>
    new Worker(new URL("./transfer.worker.ts",import.meta.url),{type:"module",name:"Drive download verifier"}));
  private latest = new Map<string, DriveEvent>();
  private failure?: Error;
  private answered!: () => void;
  private refused!: (reason: Error) => void;
  // Settles once a worker answers. Nothing is sent before that, so a lost
  // connection can never swallow a request or a one-use reload pass.
  readonly connected = new Promise<void>((resolve, reject) => { this.answered = resolve; this.refused = reject; });
  private next = 0;
  private pending = new Map<number, { resolve: (value: unknown) => void; reject: (err: Error) => void; progress?:(n:number)=>void }>();
  private listeners = new Set<(event: DriveEvent) => void>();

  constructor(private options:{session?:string; viewer?:boolean}={}) {
    this.connected.catch(() => {});
    // Links are isolated, including when opened by an authenticated user.
    if (!options.viewer && canShareTabs()) {
      this.id = options.session ?? crypto.randomUUID();
      try { this.dial(1000); return; }
      catch { this.id = undefined; } // Some private browsers disable shared workers.
    }
    try {
      const host = new Worker(new URL("./worker.ts", import.meta.url), { type: "module", name: syncOrigin });
      this.listen({host,port:host});
    } catch { this.stop(new WorkerStartError()); }
  }

  // The last tab to leave ends its worker. A connection made just before that
  // is lost without any event. Connect again if nobody answers, but keep the
  // earlier connections: a worker that is still loading would otherwise lose
  // its only tab and start over.
  private dial(patience: number) {
    const host = new SharedWorker(new URL("./worker.ts", import.meta.url), { type:"module", name:syncOrigin+"#"+this.id });
    this.listen({host,port:host.port});
    this.redial = setTimeout(() => {
      if (patience >= 64_000) return this.stop(new WorkerStartError());
      try { this.dial(patience*2); }
      catch { this.stop(new WorkerStartError()); }
    },patience);
  }

  private listen(link: Link) {
    const {port,host} = link;
    this.dialing.push(link);
    port.onmessage = ({ data }: MessageEvent<Reply>) => {
      if ("hello" in data) this.adopt(link);
      else if (link === this.link) this.receive(data);
    };
    host.onerror = port.onmessageerror = () => {
      // A tab can outlive the hashed worker or WASM bundle on the server.
      // Distinguish failed startup from a crash while a draft is open.
      if (!this.booted) { this.stop(new WorkerStartError()); return; }
      this.listeners.forEach(fn => fn({ type: "fatal", message: "The drive worker stopped unexpectedly." }));
      this.stop();
    };
  }

  private adopt(link: Link) {
    if (this.failure || this.link) return;
    clearTimeout(this.redial);
    this.link = link;
    for (const other of this.dialing) if (other !== link) this.release(other);
    this.dialing = [];
    this.answered();
  }

  private release({port}: Link) {
    if ("terminate" in port) { port.terminate(); return; }
    port.postMessage({detach:true} satisfies WorkerMessage);
    port.close();
  }

  private receive(data: Reply) {
    if ("hello" in data) return;
    if ("boot" in data) {
      this.booted = data.boot;
      if (!this.booted) this.stop(new WorkerStartError());
      return;
    }
    if ("tabs" in data) { this.tabs.set(data.tabs); return; }
    if ("storage" in data) {
      const vault = new Worker(new URL("./keys.worker.ts",import.meta.url),{type:"module",name:syncOrigin});
      vault.postMessage(data.storage,[data.storage]);
      return;
    }
    if ("scan" in data) {
      if (data.scan) this.helpers.connect(data.scan);
      else this.helpers.close();
      return;
    }
    if ("verify" in data) {
      if (data.verify) this.verifiers.connect(data.verify);
      else this.verifiers.close();
      return;
    }
    if ("transfers" in data) {
      this.transfers.set(data.transfers);
      return;
    }
    if ("event" in data) {
      const e = data.event;
      if (e.type==="status" || e.type==="staging" || e.type==="progress") this.latest.set(e.type,e);
      if (e.type === "paused" || e.type === "reauth") this.latest.set("paused",e);
      if (e.type === "resumed") this.latest.delete("paused");
      if (e.type === "fatal" || e.type === "signedOut") this.latest.set("fatal",e);
      this.listeners.forEach(fn => fn(e));
      // The worker has already let go of this tab and won't answer it again.
      if (e.type === "signedOut") this.stop(new Error(e.message));
      return;
    }
    const waiter = this.pending.get(data.id);
    if ("transferred" in data) { waiter?.progress?.(data.transferred); return; }
    if (data.error) {
      const {retryAfter} = data;
      waiter?.reject(Object.assign(data.offline ? new OfflineError(data.error) : data.rejected ? new RejectedError(data.error) : data.cancelled ? new CancelledError(data.error) : new Error(data.error),{retryAfter}));
    }
    else waiter?.resolve(data.value);
  }

  static async describe(id:string) {
    const bridge=new Bridge({session:id});
    try { return {id,...await bridge.call("describe")}; }
    finally { bridge.stop(); }
  }

  async publish() {
    if (!this.id) return;
    const lease = await advertise(this.id,this.life.signal);
    this.link?.port.postMessage({lease} satisfies WorkerMessage);
  }

  async handoff() {
    const pass = await this.call("handoff");
    if (pass && this.id) pass.session = this.id;
    return pass;
  }

  on(fn: (event: DriveEvent) => void) {
    this.listeners.add(fn);
    for (const e of this.latest.values()) fn(e);
    return () => { this.listeners.delete(fn); };
  }

  call<K extends keyof CallMap>(op: K, ...args: keyof CallMap[K][0] extends never
    ? [] : [data: CallMap[K][0], blob?: Blob, stream?: WritableStream]): Promise<CallMap[K][1]> {
    const [data, blob, stream] = args;
    return this.send({request: { ...data, op } as RequestData, blob, stream});
  }

  filesystemRead(data:CallMap["filesystemRead"][0],signal:AbortSignal,progress?:(n:number)=>void,
    stream?:WritableStream<Uint8Array>):Promise<Blob>{
    return this.send({request:{...data,op:"filesystemRead"},stream,preview:progress?undefined:"previews"},signal,progress);
  }

  filesystemPart(data:CallMap["filesystemPart"][0],blob:Blob,signal:AbortSignal,progress:(n:number)=>void,libraryEdit:boolean):Promise<number>{
    return this.send({request:{...data,op:"filesystemPart"},blob,libraryEdit},signal,progress);
  }

  readPreview(data: CallMap["readPreview"][0], signal?: AbortSignal): Promise<Blob|null> {
    return this.send({request:{...data, op:"readPreview"}, preview:data.part==="cover"?"thumbnails":"previews"},signal);
  }

  trashPlan(data: CallMap["trashPlan"][0], signal: AbortSignal): Promise<CallMap["trashPlan"][1]> {
    return this.send({request:{...data, op:"trashPlan"}},signal);
  }

  preview(data: CallMap["read"][0], thumb: boolean, signal: AbortSignal): Promise<Blob> {
    // A link can seek within a given version, but reads only the current
    // one in full. It has no history and no editor that could save over it.
    if (this.options.viewer && !data.range) data = {...data,version:undefined};
    return this.send({ request:{ ...data, op:"read" }, preview:thumb ? "thumbnails" : "previews" }, signal);
  }

  private async send<T>(packet: Omit<Packet,"id">, signal?: AbortSignal, progress?:(n:number)=>void): Promise<T> {
    if (!this.link) await this.connected;
    const worker = this.link?.port;
    if (!worker) throw this.failure;
    signal?.throwIfAborted();
    const id = ++this.next;
    const cancel = () => {
      worker.postMessage({cancelPreview:id} satisfies WorkerMessage);
      // An upload can be queued behind another tab. The worker checks the
      // same signal before starting and a cancelled stage cannot publish.
      if(packet.request.op==="filesystemPart" || packet.request.op==="filesystemRead")
        this.pending.get(id)?.reject(signal?.reason ?? new DOMException("Transfer stopped.","AbortError"));
    };
    signal?.addEventListener("abort",cancel);
    try {
      return await new Promise<T>((resolve, reject) => {
        this.pending.set(id, { resolve: value => resolve(value as T), reject, progress });
        worker.postMessage({ id, ...packet } satisfies Packet, packet.stream ? [packet.stream] : []);
      });
    } finally {
      signal?.removeEventListener("abort",cancel);
      this.pending.delete(id);
    }
  }

  stop(reason = new Error("Drive is locked.")) {
    if (this.failure) return;
    this.failure = reason;
    this.life.abort();
    clearTimeout(this.redial);
    for (const link of this.link ? [this.link] : this.dialing) this.release(link);
    this.helpers.close();
    this.verifiers.close();
    this.link = undefined;
    this.dialing = [];
    this.refused(reason);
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
