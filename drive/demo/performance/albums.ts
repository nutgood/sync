import { rows } from "./data";
import { clock, fmt, median, size } from "./format";

export const studies = [
  { key: "sharing", label: "Sharing" },
  { key: "reader", label: "Reader" },
  { key: "publisher", label: "Publisher" },
  { key: "sqlite", label: "SQLite" },
  { key: "index", label: "Large index" },
];
const cleanup = { key: "cleanup", label: "Reclaim index entries" };
const readOperations = [
  { key: "editRead", label: "Read a title change" },
  { key: "editRemoteRead", label: "Read an edit · 150 ms" },
  { key: "snapshot", label: "Open all albums" },
  { key: "reconnect", label: "Resume after a lost reply · 150 ms" },
  { key: "rotateRead", label: "Read the first edit after linking" },
  { key: "trashRead", label: "Apply a deletion" },
];
export const phases = {
  reader: readOperations,
  sqlite: [...readOperations, cleanup],
  publisher: [
    { key: "import", label: "Import albums and links" },
    { key: "checkpoint", label: "Sign a checkpoint" },
    { key: "rotate", label: "First edit after linking" },
    { key: "edit", label: "Edit a title" },
    { key: "editRemote", label: "Edit a title · 150 ms" },
    { key: "trash", label: "Delete the photo" },
    cleanup,
  ],
};
const trials = 8;
const batches = {
  before: rows("reference-baseline", trials * 80),
  after: rows("references", trials * 80),
};
const sqlite = {
  before: rows("reference-reader-before", trials * 80),
  after: rows("reference-reader", trials * 80),
};
const smallTrials = 12;
const small = {
  before: rows("reference-small-before", smallTrials * 60),
  after: rows("reference-small", smallTrials * 60),
};
type Sample = Record<string, string>;
const numbers = [1, 10, 100, 1000];
const stats = (source: Sample[], n: number, phase: string, mode = "shared", expected = trials) => {
  const runs = source.filter(r => r.phase === phase && +r.albums === n && r.mode === mode);
  runs.sort((a, b) => +a.trial - +b.trial);
  if (runs.length !== expected || runs.some((r, i) => +r.trial !== i + 1))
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
const elapsed = { key: "time", label: "Time", format: time } as const;
const network = [
  elapsed,
  { key: "requests", label: "Requests", format: fmt },
  { key: "bytes", label: "Body bytes", format: size },
] as const;
const reclaim = [
  elapsed,
  { key: "pages", label: "Transactions", format: fmt },
  { key: "completed", label: "Records", format: fmt },
] as const;

function paired(before: Sample[], after: Sample[], n: number, phase: string, count: number) {
  const baseline = stats(before, n, phase, "shared", count);
  const current = stats(after, n, phase, "shared", count);
  const changes = current.times.map((t, i) => 100 * (t / baseline.times[i] - 1));
  return { n, current, baseline, faster: changes.filter(c => c < 0).length, change: median(changes) };
}

export function comparison(study: string, phase: string, measure: string, focus: number) {
  const { before, after } = study === "sqlite" ? sqlite : batches;
  const measures = phase === "cleanup" ? reclaim : network;
  const { key: metric, format: display } = measures.find(m => m.key === measure) ?? elapsed;
  const points = numbers.map(n => {
    const pair = paired(before, after, n, phase, trials);
    const { current, baseline } = pair;
    return {
      ...pair, now: current[metric], then: baseline[metric],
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
    points, control, measures, metric,
    small: study === "sqlite"
      ? [1, 10, 100].map(n => paired(small.before, small.after, n, phase, smallTrials))
      : [],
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
