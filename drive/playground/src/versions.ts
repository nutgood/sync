import type { Snapshot } from "./model";
import { signedBatches } from "./security";
import { fileLinks } from "./storage";
import { storedVersions, type StoredVersion } from "./visibility";
import { table, type Target } from "./guide/lesson";

export type VersionRecord = StoredVersion & {
  log?: string;
  epoch?: number;
  parts: { id: string; edge: string }[];
};

// Build both columns from public records. A client can know the name of
// the latest file long after the server has retired its earlier log rows.
export function versionRecords(snapshot: Snapshot, space: string): VersionRecord[] {
  const revisions = storedVersions(snapshot, space);
  const log = new Map(signedBatches(snapshot, space).map(b => [b.seq, b]));
  const files = new Map(fileLinks(snapshot)
    .filter(f => f.space === space)
    .map(f => [f.version.key, f.parts]));
  return revisions.map(version => {
    const batch = log.get(version.seq);
    const save = batch?.fields.ops.find(op =>
      op.kind === "Version" && op.tag === version.tag && op.version_id === version.version);
    const parts = files.get(version.row.key) ?? [];
    return {
      ...version, log: batch?.row.key, epoch: save?.epoch,
      parts: parts.slice().sort((a, b) => a.index - b.index),
    };
  });
}

type Field = { value: string; target: Target };
type FieldName = "tag" | "epoch" | "version" | "list" | "parts";

export function compareRecords(first: VersionRecord, second: VersionRecord) {
  const pair = (id: FieldName, name: string, explain: string, fields: (r: VersionRecord) => Field[]) => {
    const a = fields(first);
    const b = fields(second);
    // Compare complete values, including the order of parts. Only the
    // visual summary shortens IDs.
    const same = !a.length || !b.length ? undefined :
      a.length === b.length && a.every((field, i) => field.value === b[i].value);
    return { id, name, explain, columns: [a, b], same };
  };
  return [
    pair("tag", "File label",
      "The server uses this label to group saves of one file. A new name or a new space key leaves the label alone.",
      r => [{ value: r.tag, target: table("version", r.row.key) }]),
    pair("epoch", "Space key number",
      "The number tells a device which space key to use for this change. Each new key starts a period called an epoch. The first one is 0.",
      r => r.epoch == null ? [] : [{ value: String(r.epoch), target: table("log", r.log) }]),
    pair("version", "Version ID",
      "Each time you save a new version, it gets its own ID. Two versions can hold the same text.",
      r => [{ value: r.version, target: table("version", r.row.key) }]),
    pair("list", "List ID",
      "The list tells a reader how to open the file. Each new save uses a fresh file key to protect the list. Sync calls this list a manifest.",
      r => [{ value: r.manifest, target: table("version", r.row.key) }]),
    pair("parts", "Part IDs",
      "Each ID points to one stored part. Two files can use the same part if the data and the reuse key match. The server can see which IDs occur in both lists.",
      r => r.parts.map(part => ({ value: part.id, target: table("medge", part.edge) }))),
  ];
}
