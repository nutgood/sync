import { rows } from "./data";
import { clock, difference, fmt, median, profiles, sig } from "./format";

export const payloads = [
  { key: "1", label: "1 MB" },
  { key: "10", label: "10 MB" },
  { key: "100", label: "100 MB" },
  { key: "1000", label: "1 GB" },
  { key: "batch", label: "24 files" },
];
export const networks = ["local", "fiber", "home", "remote", "mobile"];
export const modes = [
  { layout: "managed", privacy: "e2ee", label: "Managed · E2EE", color: "blue" },
  { layout: "managed", privacy: "plaintext", label: "Managed · Plaintext", color: "teal" },
  { layout: "native", privacy: "e2ee", label: "Native · E2EE", color: "violet" },
  { layout: "native", privacy: "plaintext", label: "Native · Plaintext", color: "orange" },
];

type Row = Record<string, string>;
type Metric = "uploadMs" | "downloadMs";
type Mode = typeof modes[number];
const trials = 3;
const current = rows("space-transfers", 100 * trials);
const previous = rows("space-baseline", 100);

function samples(table: Row[], link: string, key: string, mode: Mode, count: number) {
  const subset = table.filter(r => r.network === link && r.layout === mode.layout &&
    r.confidentiality === mode.privacy && (key === "batch" ?
      +r.count === 24 && +r.bytes === 24 * 64000 : +r.count === 1 && +r.bytes === +key * 1e6));
  if (subset.length !== count || new Set(subset.map(r => r.trial)).size !== count)
    throw new Error("Missing or duplicate space measurement");
  return subset;
}

export function bandwidth(link: string) {
  const r = current.find(r => r.network === link)!;
  return link === "local" ? "Local · Unshaped" :
    profiles[link] + " · " + r.up + " ↑ " + r.down + " ↓ Mbps · " + r.rtt + " ms";
}

const middle = (sample: Row[], column: string) => median(sample.map(r => +r[column]));
const delta = (value: number, base: number) => difference((value / base - 1) * 100);

function series(sample: Row[], metric: Metric, rate: boolean) {
  const values = sample.map(r => rate ? +r.bytes / (+r[metric] * 1000) : +r[metric]);
  const format = (n: number) => rate ? sig(n) + " MB/s" : clock(n / 1000);
  const lo = Math.min(...values), hi = Math.max(...values);
  const mid = median(values);
  const speed = median(sample.map(r => +r.bytes / (+r[metric] * 1000)));
  return { lo, hi, mid, label: format(mid), speed: sig(speed) + " MB/s", range: format(lo) + " – " + format(hi) };
}

export function spaceReport(link: string, key: string, rate: boolean) {
  const groups = modes.map(mode => {
    const data = samples(current, link, key, mode, trials);
    const [before] = samples(previous, link, key, mode, 1);
    const time = (column: string) => clock(middle(data, column) / 1000);
    const bytes = middle(data, "bytes");
    return {
      ...mode,
      uploadMs: series(data, "uploadMs", rate),
      downloadMs: series(data, "downloadMs", rate),
      local: time("localMs"),
      published: mode.layout === "native" ? time("publishedMs") : "—",
      feedback: key === "batch" ? "—" : time("feedbackMs"),
      privateBytes: middle(data, "objectBytes"),
      externalBytes: middle(data, "publicBytes"),
      ratio: fmt(middle(data, "storageRatio"), 3) + "×",
      bytes,
      upload: middle(data, "uploadMs"),
      download: middle(data, "downloadMs"),
      beforeUpload: +before.uploadMs,
      beforeDownload: +before.downloadMs,
    };
  });
  const charts = (["uploadMs", "downloadMs"] as const).map(metric => {
    const up = metric === "uploadMs";
    const base = up ? groups[0].upload : groups[0].download;
    return {
      metric,
      title: up ? "Upload" : "Download",
      subtitle: up ? "Visible on another device" : "First save on a second device",
      maximum: Math.max(...groups.map(g => g[metric].hi)),
      bars: groups.map(g => ({
        name: g.label, color: g.color, ...g[metric],
        change: delta(up ? g.upload : g.download, base),
      })),
    };
  });
  return { groups, charts, trials };
}
