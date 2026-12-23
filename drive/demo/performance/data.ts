// Each download is the original table used to draw that part of the report.
import streaming from "../../../docs/impl/benchmarks/streaming.csv?raw";
import selections from "../../../docs/impl/benchmarks/selections.csv?raw";
import transfers from "../../../docs/impl/benchmarks/transfers.csv?raw";
import objects from "../../../docs/impl/benchmarks/object-transfers.csv?raw";
import drafts from "../../../docs/impl/benchmarks/office-saves.csv?raw";
import realtime from "../../../docs/impl/benchmarks/realtime.csv?raw";
import pushes from "../../../docs/impl/benchmarks/pushes.csv?raw";
import api from "../../../docs/impl/benchmarks/api.csv?raw";
import storage from "../../../docs/impl/benchmarks/capacity.csv?raw";
import chunks from "../../../docs/impl/benchmarks/capacity-chunks.csv?raw";

export const sources = {
  streaming,
  selections,
  transfers,
  "object-transfers": objects,
  "office-saves": drafts,
  realtime,
  pushes,
  api,
  capacity: storage,
  "capacity-chunks": chunks,
};

export type Source = keyof typeof sources;
type Row = Record<string, string>;

// These recorded numeric tables have no escaped delimiters or line breaks.
function rows(name: Source, count: number): Row[] {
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
  streaming: rows("streaming", 168),
  selections: rows("selections", 42),
  transfers: rows("transfers", 144),
  "object-transfers": rows("object-transfers", 72),
};
export type TransferSource = keyof typeof transferTables;
export const docSamples = rows("office-saves", 6);
export const peakSamples = rows("realtime", 6);
export const pushSamples = rows("pushes", 27);
export const requests = rows("api", 216);
const prices = rows("capacity", 24);
const pieces = rows("capacity-chunks", 9);
export const metrics = ["ops_per_sec", "median_ms", "p95_ms", "p99_ms"] as const;

export const files = [1, 10, 100, 1000];
export const profiles: Record<string, string> = {
  "split-fiber": "Fiber · split",
  "split-remote": "Distant · split",
  local: "Local",
  fiber: "Fiber",
  home: "Home",
  remote: "Distant",
  mobile: "Mobile",
  nfs: "Local NFS",
};
export const fileSize = (n: number) => (n === 1000 ? "1 GB" : n === 0.1 ? "100 kB" : n + " MB");
export const sum = (xs: number[]) => xs.reduce((a, b) => a + b, 0);
export const median = (xs: number[]) => {
  if (!xs.length || !xs.every(Number.isFinite)) throw new Error("Missing measurement");
  const sorted = [...xs].sort((a, b) => a - b);
  return (sorted[(xs.length - 1) >> 1] + sorted[xs.length >> 1]) / 2;
};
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
export const fmt = (n: number, digits = 1) =>
  n.toLocaleString("en-US", { maximumFractionDigits: digits });
export const sig = (n: number, digits = 3) =>
  n.toLocaleString("en-US", { maximumSignificantDigits: digits });
export function clock(sec: number) {
  if (sec < 1) return fmt(sec * 1000, 0) + " ms";
  if (sec < 60) return fmt(sec, 2) + " s";
  const seconds = Math.round(sec);
  return Math.floor(seconds / 60) + "m " + (seconds % 60) + "s";
}
export const size = (n: number) =>
  n >= 1e15
    ? sig(n / 1e15) + " PB"
    : n >= 1e12
      ? sig(n / 1e12) + " TB"
      : n >= 1e9
        ? sig(n / 1e9) + " GB"
        : n >= 1e6
          ? sig(n / 1e6) + " MB"
          : n >= 1e3
            ? sig(n / 1e3) + " kB"
            : fmt(n, 0) + " B";
export const num = (n: number) =>
  n >= 1e12
    ? sig(n / 1e12) + "T"
    : n >= 1e9
      ? sig(n / 1e9) + "B"
      : n >= 1e6
        ? sig(n / 1e6) + "M"
        : fmt(n, 0);

export function transferSet(source: TransferSource, profile: string, mb: number, field: string) {
  const sizeKey = source === "object-transfers" ? "mb" : "size_mb";
  return ["before", "after"].map((build) =>
    values(transferTables[source], field, {
      profile, build, ...(source === "selections" ? {} : { [sizeKey]: mb }),
    }).map((ms) => ms / 1000),
  );
}

export function network(source: TransferSource, profile: string, compact = false) {
  const data = transferTables[source].find((r) => r.profile === profile);
  if (!data) throw new Error("Unknown network profile");
  const up = data.up_mbit_s ?? data.upload_mbps;
  const down = data.down_mbit_s ?? data.download_mbps;
  if (compact)
    return Number(data.rtt_ms) === 0 ? "Uncapped" : up + "/" + down + " · " + data.rtt_ms + " ms";
  return Number(data.rtt_ms) === 0
    ? "No added delay or bandwidth cap"
    : up + " Mbps up · " + down + " Mbps down · " + data.rtt_ms + " ms RTT";
}

const price = (sample: string) => median(values(prices, "bytes_per_unit", { sample }));
export function estimate(pb: number, mb: number, gb: number, keep: number) {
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
