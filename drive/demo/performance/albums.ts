import { rows } from "./data";
import { clock, fmt, median, size } from "./format";

export const studies = [
  { key: "reader", label: "Reader" },
  { key: "publisher", label: "Publisher" },
  { key: "index", label: "Large index" },
];
export const measures = [
  { key: "time", label: "Time" },
  { key: "requests", label: "Requests" },
  { key: "bytes", label: "Body bytes" },
];
export const phases = {
  reader: [
    { key: "editRead", label: "Read a title change" },
    { key: "editRemoteRead", label: "Read an edit · 150 ms" },
    { key: "snapshot", label: "Open all albums" },
    { key: "reconnect", label: "Resume after a lost reply · 150 ms" },
    { key: "rotateRead", label: "Read the first edit after linking" },
    { key: "trashRead", label: "Apply a deletion" },
  ],
  publisher: [
    { key: "import", label: "Import albums and links" },
    { key: "checkpoint", label: "Sign a checkpoint" },
    { key: "rotate", label: "First edit after linking" },
    { key: "edit", label: "Edit a title" },
    { key: "editRemote", label: "Edit a title · 150 ms" },
    { key: "trash", label: "Delete the photo" },
    { key: "cleanup", label: "Reclaim index entries" },
  ],
};
const trials = 8;
const before = rows("reference-baseline", trials * 80);
const after = rows("references", trials * 80);
type Sample = Record<string, string>;
const numbers = [1, 10, 100, 1000];
const stats = (source: Sample[], n: number, phase: string, mode = "shared") => {
  const runs = source.filter(r => r.phase === phase && +r.albums === n && r.mode === mode);
  runs.sort((a, b) => +a.trial - +b.trial);
  if (runs.length !== trials || runs.some((r, i) => +r.trial !== i + 1))
    throw new Error("Missing or duplicate album measurement");
  const values = (key: string) => runs.map(r => +r[key]);
  const middle = (key: string) => median(values(key));
  const times = values("elapsedMs");
  return {
    times, time: median(times),
    min: Math.min(...times),
    max: Math.max(...times),
    requests: middle("requests"),
    bytes: median(runs.map(r => +r.sent + +r.received)),
    pages: middle("pages"),
    commits: middle("commits"),
    deliveries: middle("deliveries"),
    paths: middle("paths"),
    signed: middle("signedRows"),
    backlog: middle("before"),
    completed: middle("processed"),
    resumed: middle("pagesAfterRestart"),
    local: middle("localMs"),
  };
};
export type Stats = ReturnType<typeof stats>;
export const time = (ms: number) => ms < 1 ? fmt(ms * 1000, 0) + " µs" : ms < 100 ? fmt(ms) + " ms" : clock(ms / 1000);
export function comparison(phase: string, measure: string, focus: number) {
  const metric = measure === "bytes" ? "bytes" : measure === "requests" ? "requests" : "time";
  const display = (x: number) => metric === "bytes" ? size(x) : metric === "requests" ? fmt(x) : time(x);
  const points = numbers.map(n => {
    const current = stats(after, n, phase);
    const baseline = stats(before, n, phase);
    const faster = current.times.filter((t, i) => t < baseline.times[i]).length;
    return {
      n, current, baseline, faster, now: current[metric], then: baseline[metric],
      a: display(baseline[metric]), b: display(current[metric]),
    };
  });
  const control = ["import", "edit", "trash"].includes(phase)
    ? [
        { name: "Private SQLite", data: stats(after, focus, phase, "private") },
        { name: "Indexed links", data: stats(after, focus, phase, "index") },
        { name: "Shared reads", data: stats(after, focus, phase) },
      ]
    : [];
  return {
    points, control,
    maximum: Math.max(1, ...points.flatMap(p => [p.now, p.then])),
    selected: points.find(p => p.n === focus)!,
  };
}

const large = rows("reference-index", 38);
const stage = (name: string) => {
  const r = large.find(r => r.phase === name);
  if (!r) throw new Error("Missing index stage");
  return r;
};
const progress = large.filter(r => r.phase === "progress" && r.table === "links");
const rates = progress.map((p, i) => {
  const previous = progress[i - 1];
  const count = +p.n - +(previous?.n ?? 0);
  const elapsed = +p.elapsedMs - +(previous?.elapsedMs ?? 0);
  return { start: +p.n - count, count: +p.n, speed: count * 1000 / elapsed };
});
export const index = {
  rates, fastest: Math.max(...rates.map(r => r.speed)),
  total: +stage("links").n,
  elapsed: +stage("links").elapsedMs,
  mean: +stage("links").n * 1000 / +stage("links").elapsedMs,
  bytes: +stage("reopen").bytes,
  signed: +stage("links").signedBytes + +stage("endpoints").signedBytes,
  hot: +stage("trash").n,
  denied: +stage("blocked").n,
  blockedUs: +stage("blocked").p95Us,
  trash: +stage("trash").elapsedMs,
  cleanup: +stage("cleanup").elapsedMs,
  pages: +stage("cleanup").pages,
  scans: [
    { name: "Album members", row: stage("album") },
    { name: "Albums per object", row: stage("object") },
    { name: "Large album", row: stage("hotAlbum") },
    { name: "Popular photo", row: stage("hotObject") },
    { name: "Count live links in the large album", row: stage("countAlbum") },
  ],
};
