import { decodeKey } from "./records";
import { fullPath, space, type Snapshot } from "./model";
import { signedBatches } from "./security";

// Start from the server's index. A file name is only available on the
// client side of this comparison. Never infer one from a public label.
export function storedVersions(s: Snapshot, id: string) {
  const table = s.tables.version;
  return table.rows.flatMap(row => {
    const version = row.fields?.version_id;
    const manifest = row.fields?.manifest_id;
    if (!row.key.startsWith(id) || !version || !manifest) return [];
    const { node_tag, seq } = decodeKey(table, row.key);
    if (!node_tag) return [];
    return [{ version: String(version), manifest: String(manifest), tag: node_tag, seq: Number(seq), row }];
  }).sort((a, b) => b.seq - a.seq);
}

export type StoredVersion = ReturnType<typeof storedVersions>[number];

export function compareViews(s: Snapshot, id: string, file: StoredVersion) {
  const records = signedBatches(s, id).flatMap(b => b.fields.ops
    .filter(op => op.tag === file.tag)
    .map(op => ({ seq: b.seq, key: b.row.key, type: op.kind, device: b.fields.device_id })));
  const copies = s.devices.flatMap((device, index) => {
    if (!device.id) return [];
    const area = space(device, id);
    const item = area?.nodes.find(n => n.version === file.version);
    return [{
      index,
      label: device.label,
      path: item && area && fullPath(item, area.nodes),
      item,
      seq: area?.seq,
    }];
  });
  return {
    records,
    copies,
    author: records.find(r => r.seq === file.seq)?.device,
    stored: s.objects.find(o => o.key === file.manifest),
    namespace: s.tables.space.rows.find(row => row.key === id)?.fields?.namespace,
  };
}

// Only show text when an SDK action actually wrote or returned it. A
// version in a client's file tree doesn't imply it has the file contents.
export type NoteRead = { device: number; text: string; action: "wrote" | "fetched" | "offline" };
