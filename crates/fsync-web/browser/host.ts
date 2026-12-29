// Install once in the worker that owns the replica. Identity and UI
// decisions stay with the application. No user-supplied method dispatch.
import { TransferMeter, type Transfers } from "./meter";
import { network } from "./network";
import { Scans } from "./scan";
import type { Replica } from "./store";
import type { Verifiers, VerifyInput } from "./verify";

type Bytes = Uint8Array<ArrayBuffer>;
export type Download = {
  verifiers?: Verifiers;
  remaining?: number;
  progress?: (n: number) => void;
  chunks: Bytes[];
  writer?: Pick<WritableStreamDefaultWriter<Bytes>, "write">;
  signal?: AbortSignal;
};

type Token = string | null;
type Settings = {
  origin: string;
  store(): Replica;
  token(fresh: boolean): Token | Promise<Token>;
  sessionIdToken(): Token | Promise<Token>;
  closing(): boolean;
  initializing(): boolean;
  scanner(): MessagePort;
  stopScanners(): void;
  activity(data: Transfers): void;
  progress?(file: Blob, position: number): void;
  acknowledged?(file: Blob, position: number): void;
};

export function installHost(settings: Settings) {
  const { store, token, sessionIdToken } = settings;
  const scans = new Scans(settings.scanner);
  const meter = new TransferMeter(settings.activity);
  const host = {
    ...network(settings.origin, meter, settings),
    token, sessionIdToken,
    get: (key: string) => store().ordered(() => store().get(key)),
    scan: (start: string, end: string | undefined, limit: number) => store().ordered(() => store().scan(start, end, limit)),
    commit: (ops: Parameters<Replica["commit"]>[0]) => store().ordered(() => store().commit(ops)),
    blobPut: (kind: number, id: string, data: Bytes) => store().putBlob(kind, id, data),
    commitBlobs(kind: number, group: [string, Bytes][], ops: Parameters<Replica["commit"]>[0], evict?: string[]) {
      const replica = store();
      const write = () => replica.commitBlobs(kind, group, ops, evict);
      return ops.length ? replica.ordered(write) : write();
    },
    blobGet: (kind: number, id: string) => store().getBlob(kind, id),
    blobDeleteMany: (kind: number, ids: string[]) => store().deleteBlobs(kind,ids),
    blobDelete: (kind: number, id: string) => store().deleteBlob(kind, id),
    blobList: (kind: number) => store().listBlobs(kind),
    verifyChunk(pool:Verifiers,...input:VerifyInput) {
      return pool.verify(...input);
    },
    sealChunk(key:Bytes,nonce:Bytes,chunk:Bytes) {
      return scans.seal(key,nonce,chunk);
    },
    async scanBlock(...args: Parameters<Scans["read"]>) {
      const block=await scans.read(...args);
      settings.progress?.(args[0],args[1]+block[0].length);
      return block;
    },
    async slice(file: Blob, start: number, size: number) {
      const chunk = new Uint8Array(await file.slice(start, start + size).arrayBuffer());
      settings.progress?.(file,start+chunk.length);
      return chunk;
    },
    acknowledged(file: Blob, position: number) {
      settings.acknowledged?.(file, position);
    },
    releaseSource(file: Blob) {
      if (scans.release(file)) settings.stopScanners();
    },
    async receive(download: Download, bytes: Bytes) {
      download.signal?.throwIfAborted();
      if (download.remaining!==undefined) {
        if (bytes.byteLength>download.remaining) throw new Error("Download exceeded the expected size.");
        download.remaining-=bytes.byteLength;
      }
      const size = bytes.byteLength;
      if (download.writer) await download.writer.write(bytes);
      else download.chunks.push(bytes);
      download.progress?.(size);
    },
  };

  Object.assign(globalThis, {
    syncHost: async (op: keyof typeof host, args: unknown[]) => {
      if (!Object.hasOwn(host, op)) throw new Error("Unknown host operation.");
      return Reflect.apply(host[op], undefined, args);
    },
  });

  let staging = 0;
  async function stage<T>(source: Blob | Blob[], write: () => Promise<T>) {
    // WebKit may expose IndexedDB without StorageManager in workers.
    // Quota preflight is advisory. The durable write still checks errors.
    const size = Array.isArray(source) ? source.reduce((n,file)=>n+file.size,0) : source.size;
    const { usage, quota } = await navigator.storage?.estimate?.().catch(() => undefined) ?? {};
    // The estimate includes disposable cached copies. Let the writer
    // reclaim them on demand before rejecting a transfer that could fit.
    if (quota && usage != null && size > quota - usage &&
        (size > quota || !await store().hasCache()))
      throw new DOMException("There is not enough browser storage to stage this file.", "QuotaExceededError");
    if (staging++===0) meter.preparing(true);
    try { return await write(); }
    finally {
      if (--staging===0) { scans.close(); settings.stopScanners(); meter.preparing(false); }
    }
  }
  return { stage, meter, releaseSlots: () => scans.releaseSlots() };
}
