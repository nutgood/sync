// Private typed messages between a browser application and its replica.
import type { Transfers } from "./meter.js";

export type DeviceConfig = {
  origin: string;
  namespace: string;
  clientId: string;
  account: string;
  label: string;
  password?: CryptoKey;
};

export const replicaName = (config: DeviceConfig) =>
  JSON.stringify([config.origin, config.namespace, config.clientId, config.account]);

export type Status = {
  online: boolean; realtime: boolean; pending: number; bytes: number; blocked: number; faults: number;
  /** Space IDs paused until the app updates, even when the local queue is empty. */
  updateRequired: string[];
  /** A local document read stopped. Older workers omit this field. */
  waitingForMemory?: string[];
  /** Space IDs where the document engine failed. The worker will retry. */
  documentErrors?: string[];
  /** Files still sync here, but this device cannot check or create checkpoints in these spaces. */
  historyIncomplete?: string[];
  /** Local storage has no room left. Sync is paused and the worker will retry. */
  storageFull?: boolean;
  /** Scheduled account reset in Unix milliseconds. Null when none is pending. */
  resetAt?: number | null;
};
export type WriteId = { space: string; intent: string };
export type Receipt = WriteId & { bytes: number; pendingBytes: number };
export type Result<T> = { value: T; write?: Receipt };
export type Change =
  | { type: "status"; status: Status }
  | { type: "changed"; space: string }
  | { type: "pins"; space: string }
  | { type: "conflict"; space: string; node: string }
  | { type: "enrollment" }
  | { type: "verificationFailed"; space: string | null }
  | ({ type: "committed"; seq: string } & WriteId)
  /** Server totals at a verified compact commit. Byte counts are decimal strings. */
  | { type: "usage"; space: string; seq: string; account: { used: string; reserved: string; quota: string; plan: string } }
  | ({ type: "blocked"; code: string } & WriteId);

export type Action = { op: string } & Record<string, unknown>;
export type Call = {
  id: number; action: Action; files?: Blob[] | Blob; sink?: MessagePort;
};

type SqlAction = {kind: string; read?: boolean; create?: boolean};
export function changesDatabase(request: unknown) {
  const action = request as SqlAction;
  switch (action.kind) {
    case "run": return !action.read;
    case "open": return !!action.create;
    case "commitMigration": case "resolve": case "adjust": case "publish": return true;
    default: return false;
  }
}
/** Requests with a durable local commit. A caller that repeats one of
 * these after losing the reply could apply the same change twice. */
export function savesLocally({op, action}: Action) {
  return op === "write" || op === "putBlob" || op === "discard" || op === "forgetRemoved" ||
    (op === "sql" && changesDatabase(action));
}

/** How long (ms) the application's token callback may take. */
export const tokenLimit = 30_000;

export type ToWorker = { init: DeviceConfig; wasm: string; lease?: string } | Call | { cancel: number } | { close: true };
export type Failure = { name: string; message: string };
export type FromWorker =
  /** First reply to a connection. False means that this worker is shutting
   * down. The document can connect again once it has exited. */
  | { joined: boolean }
  | { id: number; result: Result<unknown> }
  | { id: number; error: Failure }
  | { id: number; prepared: number }
  | { fatal: Failure }
  | { unlock: MessagePort }
  | { auth: MessagePort; fresh: boolean }
  | { helper: number; port: MessagePort | null }
  | { event: Change }
  | { activity: Transfers };
