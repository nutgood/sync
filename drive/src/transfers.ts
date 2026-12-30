import type { Pending, SyncStatus } from "./types";
import type { Transfers } from "../../crates/fsync-web/browser/meter";
export { emptyTransfers, transferTime, type Transfers } from "../../crates/fsync-web/browser/meter";

export function needsAttention(status: SyncStatus | null) {
  return !!(status && (status.faults || status.blocked || status.updateRequired.length || status.waitingForMemory?.length || status.documentErrors?.length || status.historyIncomplete?.length || status.storageFull));
}

export function syncSummary(status: SyncStatus | null, paused: boolean, t: Transfers) {
  if (paused) return "Paused";
  if (!status) return "Connecting…";
  if (status.faults || status.blocked) return "Needs attention";
  if (status.updateRequired.length) return "Update Drive";
  if (status.storageFull) return "Storage full";
  if (status.documentErrors?.length) return "Document error";
  if (status.waitingForMemory?.length) return "Low memory";
  if (!status.online) return "Offline";
  if (t.uploading && t.downloading) return "Transferring";
  if (t.uploading) return "Uploading";
  if (t.publishing) return "Publishing";
  if (t.downloading) return "Downloading";
  if (t.preparing) return "Preparing file";
  if (status.pending) {
    if (t.delay) return "Retry pending";
    if (t.checking) return "Checking changes";
    return status.pending + " queued";
  }
  if (t.checking) return "Checking…";
  if (status.historyIncomplete?.length) return "History incomplete";
  return "Synced";
}

export function writeStage(p: Pending, previous: Pending | undefined,
  status: SyncStatus | null, paused: boolean, t: Transfers, encrypted = true) {
  if (status?.updateRequired.includes(p.space)) return "Saved on this device · update Drive to resume sync";
  if (status?.storageFull) return "Saved on this device · waiting for free storage";
  if (status?.documentErrors?.includes(p.space)) return "Saved on this device · waiting for a document to sync";
  if (status?.waitingForMemory?.includes(p.space)) return "Saved on this device · waiting for memory";
  if (paused) return "Paused until you sign in";
  if (status?.online === false) return p.state === "sent"
    ? "Offline · confirmation pending" : "Saved locally · waiting for connection";
  if (previous?.blocked) return "Queued behind a blocked change";
  if (previous) return "Queued behind an earlier change";
  if (t.delay && !t.uploading && !t.publishing) return t.delay + " · retry pending";
  switch (p.state) {
    case "sent": return "Waiting for confirmation";
    case "uploading":
      if (!encrypted) return t.uploading ? "Uploading data" : "Preparing data";
      return t.uploading ? "Uploading encrypted data" : "Preparing encrypted data";
    case "ready": return t.publishing ? "Publishing change" : "Ready to publish";
    default: return "Queued on this device";
  }
}
