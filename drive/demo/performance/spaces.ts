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

export const spaceStudies = [
  { key: "matrix", label: "Overview" },
  { key: "paired", label: "Local pairs" },
  { key: "zip", label: "ZIP saves" },
];

const pairCount = 6;
const local = { base: rows("space-paired-before", 120), test: rows("space-paired", 120) };
const zipRuns = { base: rows("space-zip-before", 120), test: rows("space-zip", 120) };

function matchTrials(link: string, key: string, mode: Mode, zip: boolean) {
  const { base, test } = zip ? zipRuns : local;
  const old = samples(base, link, key, mode, pairCount);
  const recent = samples(test, link, key, mode, pairCount);
  const protocol = current.find(r => r.network === link)!;
  return old.map(first => {
    const next = recent.find(r => r.trial === first.trial);
    if (!next || !Number.isInteger(+first.trial) || +first.trial < 1 || +first.trial > pairCount ||
      [first, next].some(r => ["up", "down", "rtt"].some(k => r[k] !== protocol[k])))
      throw new Error("Unmatched Drive transfer trials");
    return { first, next };
  });
}

const time = (r: Row, metric: string) => metric === "reads" ? +r.singleReads + +r.groupedReads : +r[metric];

export function pairReport(zip: boolean, metric: string, modeKey: string) {
  const active = modes.filter(m => (modeKey === "all" || modeKey === m.layout + "-" + m.privacy) &&
    (metric !== "publishedMs" || m.layout === "native"));
  const options = zip ? networks.map(key => ({ key, label: profiles[key] })) : payloads;
  const groups = options.map(({ key, label }) => {
    const trials = active.flatMap(mode => matchTrials(zip ? key : "local", zip ? "batch" : key, mode, zip));
    const values = trials.map(({ first, next }) => {
      const a = time(first, metric), b = time(next, metric);
      if (!(a > 0 && b > 0)) throw new Error("Incomplete Drive comparison");
      return (b / a - 1) * 100;
    });
    const first = median(trials.map(p => time(p.first, metric)));
    const next = median(trials.map(p => time(p.next, metric)));
    const change = median(values);
    return {
      label, key, first, next, change, values, wins: values.filter(v => v < 0).length,
      link: zip ? bandwidth(key).split(" · ").slice(1).join(" · ") : "",
    };
  });
  const all = groups.flatMap(g => g.values);
  return {
    groups, count: all.length, wins: all.filter(v => v < 0).length,
    median: median(all), max: Math.max(...groups.flatMap(g => [g.first, g.next])),
    span: Math.max(10, Math.ceil(Math.max(...all.map(Math.abs)) / 10) * 10),
  };
}
