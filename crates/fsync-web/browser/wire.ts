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
export type ToWorker = { init: DeviceConfig; wasm: string; lease?: string } | Call | { cancel: number } | { close: true };
export type Failure = { name: string; message: string };
export type FromWorker =
  | { id: number; result: Result<unknown> }
  | { id: number; error: Failure }
  | { id: number; prepared: number }
  | { fatal: Failure }
  | { unlock: MessagePort }
  | { auth: MessagePort; fresh: boolean }
  | { helper: number; port: MessagePort | null }
  | { event: Change }
  | { activity: Transfers };
