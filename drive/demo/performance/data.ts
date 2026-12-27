import { median, sig, fmt } from "./format";
export { clock, fmt, median, profiles, sig, size } from "./format";

// Each download is the original table used to draw that part of the report.
import streaming from "../../../docs/impl/benchmarks/streaming.csv?raw";
import selections from "../../../docs/impl/benchmarks/selections.csv?raw";
import splitTransfers from "../../../docs/impl/benchmarks/split-transfers.csv?raw";
import splitSelections from "../../../docs/impl/benchmarks/split-selections.csv?raw";
import transfers from "../../../docs/impl/benchmarks/transfers.csv?raw";
import objects from "../../../docs/impl/benchmarks/object-transfers.csv?raw";
import drafts from "../../../docs/impl/benchmarks/office-saves.csv?raw";
import realtime from "../../../docs/impl/benchmarks/realtime.csv?raw";
import pushes from "../../../docs/impl/benchmarks/pushes.csv?raw";
import smallWrites from "../../../docs/impl/benchmarks/small-writes.csv?raw";
import writeLoad from "../../../docs/impl/benchmarks/write-load.csv?raw";
import api from "../../../docs/impl/benchmarks/api.csv?raw";
import bursts from "../../../docs/impl/benchmarks/bursts.csv?raw";
import reconnects from "../../../docs/impl/benchmarks/reconnects.csv?raw";
import cluster from "../../../docs/impl/benchmarks/clusters.csv?raw";
import recovery from "../../../docs/impl/benchmarks/recovery.csv?raw";
import encrypted from "../../../docs/impl/benchmarks/encrypted.csv?raw";
import libraries from "../../../docs/impl/benchmarks/libraries.csv?raw";
import storage from "../../../docs/impl/benchmarks/capacity.csv?raw";
import foundation from "../../../docs/impl/benchmarks/capacity-foundationdb.csv?raw";
import chunks from "../../../docs/impl/benchmarks/capacity-chunks.csv?raw";
import clients from "../../../docs/impl/benchmarks/clients.csv?raw";
import destinations from "../../../docs/impl/benchmarks/destinations.csv?raw";
import exportsTable from "../../../docs/impl/benchmarks/exports.csv?raw";
import servers from "../../../docs/impl/benchmarks/servers.csv?raw";

import spacePaired from "../../../docs/impl/benchmarks/space-paired.csv?raw";
import spacePairedBefore from "../../../docs/impl/benchmarks/space-paired-before.csv?raw";
import spaceZip from "../../../docs/impl/benchmarks/space-zip.csv?raw";
import spaceZipBefore from "../../../docs/impl/benchmarks/space-zip-before.csv?raw";
import spaceTransfers from "../../../docs/impl/benchmarks/space-transfers.csv?raw";
import references from "../../../docs/impl/benchmarks/references.csv?raw";
import referenceBaseline from "../../../docs/impl/benchmarks/reference-baseline.csv?raw";
import readerViews from "../../../docs/impl/benchmarks/reference-example.csv?raw";
import readerBefore from "../../../docs/impl/benchmarks/reference-reader-before.csv?raw";
import readerAfter from "../../../docs/impl/benchmarks/reference-reader.csv?raw";
import smallBefore from "../../../docs/impl/benchmarks/reference-small-before.csv?raw";
import smallAfter from "../../../docs/impl/benchmarks/reference-small.csv?raw";
import referenceIndex from "../../../docs/impl/benchmarks/reference-index.csv?raw";
import spaceBaseline from "../../../docs/impl/benchmarks/space-baseline.csv?raw";

export const sources = {
  references,
  "reference-baseline": referenceBaseline,
  "reference-example": readerViews,
  "reference-reader-before": readerBefore,
  "reference-reader": readerAfter,
  "reference-small-before": smallBefore,
  "reference-small": smallAfter,
  "reference-index": referenceIndex,
  "space-paired": spacePaired,
  "space-paired-before": spacePairedBefore,
  "space-zip": spaceZip,
  "space-zip-before": spaceZipBefore,
  "space-transfers": spaceTransfers,
  "space-baseline": spaceBaseline,
  clients,
  destinations,
  exports: exportsTable,
  servers,
  streaming,
  selections,
  "split-transfers": splitTransfers,
  "split-selections": splitSelections,
  transfers,
  "object-transfers": objects,
  "office-saves": drafts,
  realtime,
  pushes,
  api,
  "small-writes": smallWrites,
  "write-load": writeLoad,
  bursts,
  reconnects,
  clusters: cluster,
  libraries,
  encrypted,
  recovery,
  capacity: storage,
  "capacity-foundationdb": foundation,
  "capacity-chunks": chunks,
};

export type Source = keyof typeof sources;
type Row = Record<string, string>;

// These recorded tables have no escaped delimiters or line breaks.
export function rows(name: Source, count: number): Row[] {
  const raw = sources[name].trim();
  const [header, ...lines] = raw.split(/\r?\n/);
  const keys = header.split(",");
  if (lines.length !== count || raw.includes('"') || new Set(keys).size !== keys.length)
    throw new Error("Unexpected benchmark table " + name);
  return lines.map((line) => {
    const values = line.split(",");
    if (values.length !== keys.length) throw new Error("Incomplete row in " + name);
    return Object.fromEntries(keys.map((key, i) => [key, values[i]]));
  });
}

export const transferTables = {
  libraries: rows("libraries", 120),
  streaming: rows("streaming", 168),
  selections: rows("selections", 42),
  "split-transfers": rows("split-transfers", 120),
  "split-selections": rows("split-selections", 30),
  transfers: rows("transfers", 144),
  "object-transfers": rows("object-transfers", 72),
};
export type TransferSource = keyof typeof transferTables;
export const clientSamples = rows("clients", 1654);
export const destinationSamples = rows("destinations", 96);
export const exportSamples = rows("exports", 288);
export const serverSamples = rows("servers", 160);
export const docSamples = rows("office-saves", 6);
export const peakSamples = rows("realtime", 6);
export const pushSamples = rows("pushes", 27);
export const requests = rows("api", 216);
export const burstSamples = rows("bursts", 120);
export const reconnectSamples = rows("reconnects", 396);
export const clusterSamples = rows("clusters", 96);
export const encryptedSamples = rows("encrypted", 144);
export const recoverySamples = rows("recovery", 9);
export const studies = [
  {key: "libraries", label: "Native files", title: "Native library transfers", note: "Drive in Chromium · Ordinary files on a Linux host"},
  {key: "encrypted", label: "Encrypted files", title: "Encrypted transfers by storage", note: "Release d5b6b36 · Paired browsers · Four storage configurations"},
  {key: "clusters", label: "Cluster API", title: "Cluster throughput and latency", note: "Two APIs · Shared object store · One physical test host"},
  {key: "bursts", label: "One account", title: "FoundationDB account limits", note: "One signed session · 128 verified reads · S3 storage"},
  {key: "reconnects", label: "Reconnects", title: "Time to resume sync", note: "Two API replicas · Five timed trials · One physical host"},
  {key: "recovery", label: "Recovery", title: "Write availability during recovery", note: "Eight signed clients · Three trials per scenario · One physical test host"},
] as const;
const prices = { postgres: rows("capacity", 24), foundationdb: rows("capacity-foundationdb", 24) };
const pieces = rows("capacity-chunks", 9);
export const metrics = ["ops_per_sec", "median_ms", "p95_ms", "p99_ms"] as const;

export const files = [1, 10, 100, 1000];
export const fileSize = (n: number) => (n === 1000 ? "1 GB" : n === 0.1 ? "100 kB" : n + " MB");
export const sum = (xs: number[]) => xs.reduce((a, b) => a + b, 0);
export function values(
  source: Row[],
  key: string,
  where: Record<string, string | number>,
  count = 3,
) {
  const selected = source.filter((r) => Object.entries(where).every(([k, v]) => r[k] === String(v)));
  if (selected.length !== count || selected.some((r) => !r[key]))
    throw new Error("Unexpected sample for " + key);
  return selected.map((r) => Number(r[key]));
}
export const num = (n: number) =>
  n >= 1e12
    ? sig(n / 1e12) + "T"
    : n >= 1e9
      ? sig(n / 1e9) + "B"
      : n >= 1e6
        ? sig(n / 1e6) + "M"
        : fmt(n, 0);

export function driveSource(mb: number, upgrade: boolean): TransferSource {
  if (upgrade) return mb ? "split-transfers" : "split-selections";
  return mb ? "streaming" : "selections";
}

export function transferSet(source: TransferSource, profile: string, mb: number, field: string) {
  const sizeKey = source === "object-transfers" ? "mb" : "size_mb";
  const group = source === "selections" || source === "split-selections";
  return ["before", "after"].map((build) =>
    values(transferTables[source], field, {
      profile, build, ...(group ? {} : { [sizeKey]: mb }),
    }).map((ms) => ms / 1000),
  );
}

export function network(source: TransferSource | "encrypted", profile: string, compact = false) {
  const data = (source === "encrypted" ? encryptedSamples : transferTables[source]).find((r) => r.profile === profile);
  if (!data) throw new Error("Unknown network profile");
  const up = data.up_mbit_s ?? data.upload_mbps;
  const down = data.down_mbit_s ?? data.download_mbps;
  if (compact)
    return Number(data.rtt_ms) === 0 ? "Uncapped" : up + "/" + down + " · " + data.rtt_ms + " ms";
  return Number(data.rtt_ms) === 0
    ? "No added delay or bandwidth cap"
    : up + " Mbps up · " + down + " Mbps down · " + data.rtt_ms + " ms RTT";
}

export function estimate(
  backend: keyof typeof prices,
  pb: number,
  mb: number,
  gb: number,
  keep: number,
  copies: number,
) {
  const price = (sample: string) =>
    copies * median(values(prices[backend], "bytes_per_unit", { sample }));
  const bytes = pb * 1e15;
  const count = bytes / (mb * 1e6);
  const users = bytes / (gb * 1e9);
  const samples = mb === 0.1 ? [1] : pieces.map((p) => Number(p["data_chunks_at_" + mb + "_MB"]));
  const chunks = (sum(samples) / samples.length) * count;
  const costs = [
    { name: "Chunks", bytes: chunks * price("leaf" + median(samples)) },
    { name: "Files", bytes: count * price("file") },
    { name: "History", bytes: (count * price("log") * keep) / 100 },
    { name: "Accounts", bytes: users * price("account") },
  ];
  const total = sum(costs.map((c) => c.bytes));
  return { count, users, chunks, costs, total, percent: (total * 100) / bytes };
}
