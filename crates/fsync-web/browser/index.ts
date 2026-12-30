/** Sync's browser client. Pass File/Blob handles directly, including for batches. */
import { connect, type Options, type TransferOptions, type Invoke } from "./connection.js";
import { Watches, type WatchOptions } from "./watch.js";
import { sqlite } from "./sqlite.js";
import type { DatabasePin } from "./sqlite-types.js";
import { smallFileLimit, smallReadBudget, smallReadWindow } from "./selection.js";
import type { Action, Result, Receipt, Status, WriteId } from "./wire.js";

export { fromLogin } from "./login.js";
export type { Database, SqlChanges, SqlParameter, SqlQuery, SqlReal, SqlValue } from "./sqlite.js";
export type { Schema, Descriptor, Snapshot, Rule, Merge } from "./sqlite-types.js";
export type { WatchOptions } from "./watch.js";
export type { Options, TransferOptions } from "./connection.js";
export type { Change, Receipt, Status, WriteId } from "./wire.js";
export type { Transfers } from "./meter.js";

/** Selected explicitly for new spaces and verified against each signed root. */
export type Confidentiality = "e2ee" | "plaintext";
/** Applies to enrolled people, including future sign-ups. Explicit grants take priority. */
export type ServerAccess = "off" | "reader" | "writer";
export interface ServerSharing {
  limit: ServerAccess;
  access: ServerAccess;
  can_manage: boolean;
}
/** Sync acknowledges durable commits before exporting the native copy.
 * Native plaintext uses an explicitly approved writer with history access. */
export interface StorageStatus {
  space_id: string;
  confidentiality: Confidentiality;
  layout: "managed" | "native";
  head: number;
  published: number | null;
  checked_ms: number | null;
  state: "managed" | "awaiting_approval" | "pending" | "published" | "paused" | "failed";
  reason: string | null;
  writer: string | null;
  can_activate: boolean;
  import?: string;
  /** Items in an imported tree cannot move into separately shared spaces. */
  imported?: boolean;
  server_sharing?: ServerSharing;
  /** Items that need attention, for the owner only. The list is limited
   * by the server and issue_count includes the rest. */
  issues?: StorageIssue[];
  issue_count?: number;
}
/** One item which stays unchanged on both sides while others sync. */
export interface StorageIssue { path: string; reason: string }
/** Exact listing returned by reviewNative. Keep the ticket unchanged. */
export interface ImportPlan {
  space_id: string;
  name: string;
  files: number;
  folders: number;
  bytes: number;
  ticket: string;
}
/** The server's check behind an ImportPlan. It continues without this page.
 * Read it about once a second while running. Start it again if interrupted. */
export interface ImportReview {
  space_id: string;
  name: string;
  id: string;
  state: "running" | "interrupted" | "ready" | "failed" | "cancelled";
  files: number;
  folders: number;
  bytes: number;
  /** Items left out, by the fixed name or pattern that matched. */
  skipped: { name: string; count: number }[];
  elapsed_ms: number;
  /** Present once ready. Pass it unchanged to adoptNative after approval. */
  plan?: ImportPlan;
  reason?: string;
}
/** Start joins a running check. Restart also discards the last result. */
export type ReviewCommand =
  | { action: "start" | "restart" }
  | { action: "cancel"; id: string };
export interface SpacePolicy {
  home: Confidentiality;
  allow_e2ee: boolean;
  allow_plaintext: boolean;
  plaintext_login: boolean;
}
export interface SignInOptions {
  registered: boolean;
  existing_home: Confidentiality | null;
  policy: SpacePolicy;
}
export type Phase =
  | { phase: "newDevice" | "removed" }
  // Display numbers are one-based, including the prefix as group one.
  | { phase: "backup"; text: string; groups: [number, number] }
  | { phase: "pairing"; code: string; fingerprint: string }
  | { phase: "ready"; account: string; device: string; access: Access };
/** What this device was given. The approving person decides, whatever was requested.
 * - `primary`: full account access. Opens every space of the account.
 * - `own`: a separate key. Opens only spaces created with it. To change this,
 *   remove the device in Drive, then clear it here and request approval again.
 * - `plaintext`: only server-readable spaces. Call requestEnrollment for the rest. */
export type Access = "primary" | "own" | "plaintext";

export type Enrollment = {
  enrollmentId: string;
  code: string;
  fingerprint: string;
  requestedKey: "primary" | "own";
  preselect: "primary" | "own";
  deviceLabel: string | null;
  clientId: string;
  namespace: string;
};
export type Pending = WriteId & {
  label: string;
  state: "queued" | "uploading" | "ready" | "sent" | "blocked";
  pendingBytes: number;
  blocked: string | null;
  /** Kept only for recovery. Later writes can sync past it. */
  recoveryOnly: boolean;
  /** Staged files that sync.exportPending can return. Zero for a change
   * without content, such as a new folder, a move or a deletion. */
  files: number;
};
export type Entry = {
  id: string;
  name: string;
  kind: "file" | "folder" | "mount" | "document" | "other";
  deleted: boolean;
};
export type Metadata = {
  id: string;
  name: string;
  size: number | null;
  media: string | null;
  version: string | null;
  conflict: boolean;
  pin: {direct: boolean; state: DatabasePin["state"]} | null;
};
export type Pin = {
  space: string; node: string; state: DatabasePin["state"];
  files: number; documents: number; bytes: number; skipped: number;
};
export type Pins = {
  items: Pin[];
  databases: (DatabasePin & {space: string; name: string; version: number})[];
  /** Deduplicated storage in bytes. Independent of the opportunistic cache. */
  used: number;
  limit: number;
};
export type BlobEntry = {id: string; name: string; size: number; media: string};
export type Input = {path: string; file: Blob};
export type PutOptions = TransferOptions & {expectedVersion?: string};
export type ReadOptions = TransferOptions & {
  /** Byte offsets [start, end). */
  range?: readonly [number, number];
};
export type FileReadOptions = ReadOptions & {version?: string};
type Destination = WritableStream<Uint8Array<ArrayBuffer>>;
export type Output = {
  path: string;
  /** Called when the file has a slot. Small reads can start while this
   * opens. The destination receives the revision described by info. */
  open(info: Metadata): Destination | Promise<Destination>;
};

function receipt(result: Result<unknown>): Receipt {
  if (!result.write) throw new Error("Sync did not return a local write receipt.");
  return result.write;
}

// An application-provided picker can stay open after a batch is cancelled.
// Reject promptly, then discard any writable it eventually returns.
function openOutput(output: Output, info: Metadata, signal: AbortSignal) {
  signal.throwIfAborted();
  const opening = output.open(info);
  if (!("then" in opening)) return opening;
  return new Promise<Destination>((resolve, reject) => {
    const cancel = () => reject(signal.reason);
    if (signal.aborted) cancel();
    else signal.addEventListener("abort", cancel, {once: true});
    opening.then(sink => {
      signal.removeEventListener("abort", cancel);
      if (signal.aborted) void sink.abort(signal.reason).catch(() => {});
      else resolve(sink);
    }, error => {
      signal.removeEventListener("abort", cancel);
      reject(error);
    });
  });
}

async function stream(
  invoke: Invoke, action: Action, destination: Destination | Promise<Destination>, options: ReadOptions,
) {
  const {range, signal, onProgress} = options;
  // Lock a supplied stream immediately. A small-file picker can resolve
  // during the read. The worker waits for each write acknowledgement.
  const ready = "then" in destination
    ? destination.then(sink => sink.getWriter())
    : Promise.resolve(destination.getWriter());
  const {port1, port2} = new MessageChannel();
  let written = 0;
  let cause: {error: unknown} | undefined;
  port1.onmessage = async ({data}: MessageEvent<Uint8Array<ArrayBuffer>>) => {
    try {
      const size = data.byteLength;
      const writer = await ready;
      signal?.throwIfAborted();
      await writer.write(data);
      written += size;
      if (!signal?.aborted) onProgress?.(written);
      port1.postMessage(true);
    } catch (error) {
      cause ??= {error};
      port1.postMessage(false);
    }
  };
  try {
    // The app may have opened a temporary file before calling us. Abort
    // that destination on validation failure just like a failed read.
    if (range && (range.length !== 2 || !Number.isSafeInteger(range[0]) ||
      !Number.isSafeInteger(range[1]) || range[0] < 0 || range[1] < range[0]))
      throw new RangeError("Expected [start, end) byte offsets.");
    // A picker failure must also stop a stalled read, even for empty files.
    const [result, writer] = await Promise.all([
      invoke<number>({...action, range}, {signal}, undefined, port2), ready,
    ]);
    if (result.value !== written) throw new Error("Incomplete Sync download.");
    await writer.close();
    return written;
  } catch (error) {
    cause ??= {error};
    throw cause.error;
  } finally {
    port1.close();
    port2.close();
    // A picker or write may still be pending. Never make cancellation
    // wait for the application, even when its abort handler is async.
    void ready.then(writer => {
      if (cause) void writer.abort(cause.error).catch(() => {});
      writer.releaseLock();
    }, () => {});
  }
}

async function collect(read: (destination: Destination) => Promise<number>) {
  const chunks: BlobPart[] = [];
  await read(new WritableStream({write(chunk) { chunks.push(chunk); }}));
  return new Blob(chunks);
}

function openSpace(invoke: Invoke, space: string, watches: Watches, lifetime: AbortSignal) {
  const call = async <T>(op: string, args = {}) => (await invoke<T>({space, op, ...args})).value;
  const put = async (items: readonly Input[], options: TransferOptions, expected?: string) => {
    if (!items.length) throw new TypeError("Select at least one file.");
    const files = items.map(({path, file}) => ({
      path, media: file.type || undefined,
      modified: file instanceof File && file.lastModified >= 0 ? file.lastModified : undefined,
    }));
    const result = await invoke<string[]>({op: "write", space, files, expected}, options, items.map(i => i.file));
    return {ids: result.value, write: receipt(result)};
  };
  const list = (path = "/") => call<Entry[]>("list", {path});
  const stat = (path: string) => call<Metadata | null>("stat", {path});
  const readTo = (path: string, destination: Destination, options: FileReadOptions = {}) =>
    stream(invoke, {op: "read", space, path, version: options.version}, destination, options);
  const getBlobTo = (id: string, destination: Destination, options: ReadOptions = {}) =>
    stream(invoke, {op: "getBlob", space, id}, destination, options);
  return {
    id: space,
    confidentiality: () => call<Confidentiality>("spaceProfile"),
    storageStatus: () => call<StorageStatus>("storageStatus"),
    /** Ask for explicit owner consent before calling. Grants a long-lived service
     * write access and history, including use by external storage writers. */
    enableNative: () => call<StorageStatus>("enableNative"),
    /** Start, stop or read the check of the offered source. Imports nothing. */
    importReview: (command?: ReviewCommand) => call<ImportReview>("importReview", {command}),
    /** Present counts, label and two-way write access to the primary owner.
     * Waits for the whole check. Use importReview to show its progress. */
    reviewNative: () => call<ImportPlan>("reviewNative"),
    /** Call only after explicit approval of the reviewed source. */
    adoptNative: (plan: ImportPlan) => call<StorageStatus>("adoptNative", {plan}),
    /** Share a published plaintext import with everyone on this server, or revoke that grant. */
    setServerAccess: (access: ServerAccess) => call<StorageStatus>("setServerAccess", {access}),
    sqlite: sqlite(invoke, space),
    list,
    /** Deliver the current directory and re-read it after changes. Returns an unsubscribe function. */
    watch: (path: string, receive: (entries: Entry[]) => void, options?: WatchOptions) =>
      watches.watch(() => list(path), receive, options),
    stat,
    /** Keep a verified copy on this device. Pass false to remove an explicit selection. */
    pin: (path: string, offline = true) => call<Pin | null>("pin", {path, offline}),
    pending: () => call<Pending[]>("pending"),
    /** Wait for this space's writes. Reject on a blocked write or lost connection.
     * Already committed writes stay queued on the device until delivery. */
    flush: () => call<null>("flush"),
    /** Resolves at the durable local commit. Sync continues delivery in the background. */
    async put(path: string, file: Blob, options: PutOptions = {}) {
      const {ids, write} = await put([{path, file}], options, options.expectedVersion);
      return {id: ids[0], write};
    },
    /** One ordered local commit and one shared receipt for the entire selection. */
    putMany: (files: readonly Input[], options: TransferOptions = {}) => put(files, options),
    /** Closes on success and aborts on failure. Resolves to verified bytes written. */
    readTo,
    /** Small downloads overlap. Each destination closes independently. */
    async readManyTo(outputs: readonly Output[], options: TransferOptions = {}) {
      let bytes = 0;
      let reserved = 0;
      let failed: {reason: unknown} | undefined;
      const active = new Set<Promise<void>>();
      const batch = new AbortController();
      const stop = (reason: unknown) => {
        failed ??= {reason};
        batch.abort(reason);
      };
      // A picker can outlive the worker request, including for empty files.
      const abort = () => stop(lifetime.aborted ? lifetime.reason : options.signal?.reason);
      lifetime.throwIfAborted();
      options.signal?.throwIfAborted();
      lifetime.addEventListener("abort", abort, {once: true});
      options.signal?.addEventListener("abort", abort, {once: true});
      const check = () => batch.signal.throwIfAborted();
      const one = async (path: string, version: string, destination: Destination | Promise<Destination>) => {
        let prior = 0;
        await stream(invoke, {op: "read", space, path, version}, destination, {
          signal: batch.signal,
          onProgress: n => {
            bytes += n - prior;
            prior = n;
            options.onProgress?.(bytes);
          },
        });
      };
      const schedule = async (output: Output, info: Metadata | null) => {
        check();
        if (!info?.version) throw new DOMException("File not found", "NotFoundError");
        const size = info.size;
        if (size === null || size > smallFileLimit) {
          await Promise.all(active);
          check();
          await one(output.path, info.version, await openOutput(output, info, batch.signal));
          return;
        }
        while (active.size >= smallReadWindow || reserved + size > smallReadBudget)
          await Promise.race(active);
        check();
        reserved += size;
        const done = one(output.path, info.version, openOutput(output, info, batch.signal))
          .catch(stop)
          .finally(() => {
            reserved -= size;
            active.delete(done);
          });
        active.add(done);
      };
      try {
        // Look ahead by one window of local metadata. Bind every read to
        // its observed revision so a replacement cannot exceed the budget.
        for (let i = 0; i < outputs.length; i += smallReadWindow) {
          check();
          const group = outputs.slice(i, i + smallReadWindow);
          const details = await Promise.all(group.map(output => stat(output.path)));
          for (const [j, output] of group.entries()) await schedule(output, details[j]);
        }
      } catch (error) {
        stop(error);
      } finally {
        await Promise.all(active);
        lifetime.removeEventListener("abort", abort);
        options.signal?.removeEventListener("abort", abort);
      }
      if (failed) throw failed.reason;
      return bytes;
    },
    /** Collect a small result in memory. Use readTo for large files. */
    read: (path: string, options?: FileReadOptions) => collect(out => readTo(path, out, options)),
    async putBlob(name: string, data: Blob, options: TransferOptions = {}) {
      const media = data.type || "application/octet-stream";
      const result = await invoke<string>({op: "putBlob", space, name, media}, options, data);
      return {id: result.value, write: receipt(result)};
    },
    blobs: () => call<BlobEntry[]>("blobs"),
    getBlobTo,
    getBlob: (id: string, options?: ReadOptions) => collect(out => getBlobTo(id, out, options)),
  };
}

export type Space = ReturnType<typeof openSpace>;
export type Sync = Awaited<ReturnType<typeof openSync>>;

export async function openSync(options: Options) {
  const watches = new Watches(options.onError);
  const lifetime = new AbortController();
  const {invoke, close, detach} = await connect({...options,
    onEvent(event) {
      watches.change(event);
      options.onEvent?.(event);
    },
    onError(error) {
      lifetime.abort(error);
      watches.close(error);
      options.onError?.(error);
    },
  });
  const call = async <T>(op: string, args = {}) => (await invoke<T>({op, ...args})).value;
  const phase = async (op: string, args = {}) => {
    const value = await call<Phase>(op, args);
    if (value.phase === "backup") {
      const [a, b] = value.groups;
      value.groups = [a + 1, b + 1];
    }
    return value;
  };
  return {
    begin: () => phase("begin"),
    storagePolicy: () => call<SpacePolicy>("storagePolicy"),
    signInOptions: () => call<SignInOptions | null>("storageOptions"),
    /** Request only the readable membership on a new OIDC device. */
    signInPlaintext: () => phase("signInPlaintext"),
    grantPlaintext: () => call<null>("grantPlaintext"),
    confirm: (answers: readonly (readonly [number, string])[]) =>
      phase("confirm", {answers: answers.map(([i, answer]) => [i - 1, answer])}),
    /** Ask for full account access. Show the code for `pairing`. If another device
     * approved a withdrawn request, the upgrade can return `ready` immediately. */
    requestEnrollment: () => phase("requestEnrollment"),
    /** Ends the request here and every awaitEnrollment call for it. */
    cancelEnrollment: () => phase("cancelEnrollment"),
    /** Resolves in every tab once another device approves. Check `access`: the person
     * may allow this app only its own data. Rejects if the request was declined or
     * expired. The wait continues through short network failures. If it rejects with an
     * OfflineError, call it again. */
    awaitEnrollment: () => phase("awaitEnrollment"),
    enrollments: () => call<Enrollment[]>("enrollments"),
    /** Show the requesting device's code and fingerprint for comparison first. Let the
     * person choose the key and preselect `request.preselect`. "primary" gives the app
     * full account access, including to other apps' data and devices. "own" gives it a
     * separate key for its own data. Without `key` this grants what was requested. */
    approve: (request: Enrollment, key?: Enrollment["requestedKey"]) => call<null>("approve", {request, key}),
    decline: ({enrollmentId}: Pick<Enrollment, "enrollmentId">) => call<null>("decline", {request: enrollmentId}),
    recover: (key: string) => phase("recover", {key}),
    status: () => call<Status>("status"),
    /** Cancel a pending reset from a device with the primary account key. */
    cancelReset: () => call<null>("cancelReset"),
    /** Drive the outbox to completion or a blocked write. Check the returned status. */
    flush: () => call<Status>("flush"),
    retry: () => call<null>("retry"),
    /** Read this device's offline selections without a network request. */
    pins: () => call<Pins>("pins"),
    refreshPins: () => call<Pins>("refreshPins"),
    /** Release a selection by ID even when its original path is unavailable. */
    unpin: ({space, node}: Pick<Pin, "space" | "node">) => call<null>("unpin", {space, node}),
    /** All unsettled writes on this device, including those in spaces you can
     * no longer open. Also works after this device was removed. */
    pending: () => call<Pending[]>("pendingWrites"),
    /** Copy the staged content of a write that cannot sync. Leaves the write in place.
     * Skip writes whose files count is zero. A blob comes back as unsynced-blob.bin.
     * A SQLite change comes back as unsynced-change.bin, an internal format that
     * the SDK cannot import. */
    exportPending: ({space, intent}: WriteId) =>
      call<{name: string; data: Blob}[]>("exportPending", {space, intent}),
    /** After begin() returns "removed", delete this device's local replica and
     * close the client in every tab. Export pending writes first. They cannot
     * be recovered afterwards. Then call openSync again to enroll a new device. */
    async forgetRemoved() {
      await call<null>("forgetRemoved");
      lifetime.abort();
      watches.close();
      detach();
    },
    discard: ({space, intent}: WriteId) => call<null>("discard", {space, intent}),
    space: async (name: string, confidentiality?: Confidentiality) =>
      openSpace(invoke, await call<string>("space", {name, confidentiality}), watches, lifetime.signal),
    home: async (name: string, confidentiality: Confidentiality) =>
      openSpace(invoke, await call<string>("openHome", {name, confidentiality}), watches, lifetime.signal),
    close() {
      lifetime.abort();
      watches.close();
      return close();
    },
  };
}
