import { clientSamples, exportSamples, median, profiles, serverSamples, size } from "./data";

export const suites = [
  {key: "browser", label: "Installed", note: "A Vite app using the local npm package compared with Drive"},
  {key: "static", label: "Static", note: "A direct ES module import compared with Drive"},
  {key: "host", label: "Current API", note: "The installed SDK and Drive with the same API build from 535a83d"},
  {key: "servers", label: "API builds", note: "Two Sync API builds with the same apps, web host, PostgreSQL 19 and S3"},
  {key: "links", label: "Slow links", note: "The installed app and Drive on slow connections and during a bandwidth drop"},
  {key: "exports", label: "Exports", note: "The SDK and Drive saving files and ZIP archives through the browser download manager"},
  {key: "native", label: "Rust", note: "Native file transfers before and after the SDK changes"},
  {key: "attachments", label: "SQLite", note: "The same attachment stored in SQL rows or as a blob referenced by ID"},
  {key: "reads", label: "Cache", note: "Browser downloads with overlapping verification and cache writes"},
  {key: "batches", label: "Batches", note: "Browser transfers with grouped progress updates"},
  {key: "destinations", label: "Destinations", note: "Download and save time with private files or IndexedDB blocks"},
];

const transfers = [
  {key: "visible_ms", label: "Upload", title: "Upload to the other device"},
  {key: "download_ms", label: "Download", title: "Cold download and save"},
];
const attachments = [
  {key: "local_ms", label: "Local", title: "Save on the sender"},
  {key: "saved_ms", label: "End to end", title: "Time to a saved copy on the receiver"},
];

type Sample = (typeof clientSamples)[number];
const networks: Record<string, string> = {
  ...profiles, s3: "Fiber · S3", limited: "Slow up", narrow: "Slow down", "fiber-narrow-fiber": "Switch",
  chromium: "Chromium", firefox: "Firefox", webkit: "WebKit",
  sdk: "SDK", drive: "Drive",
};
const link = (r: Sample) => r.suite === "servers" ? r.client :
  r.browser ?? (r.storage === "postgres-s3" ? "s3" : r.profile);
// Drive streams files over 64 MiB to private storage like the SDK. It saves
// smaller ones through the browser download manager and a selection as a ZIP,
// so those downloads are different work. Exports used the manager in both apps.
const comparable = (r: Sample, field: string) => field !== "download_ms" || r.suite === "exports" ||
  (+r.files === 1 && +r.file_bytes > 64 * 1024 * 1024);
const payload = (r: Sample) => +r.files === 1 ? size(+r.file_bytes) : r.files + " files";

function pair(samples: Sample[], names: string[], steps: typeof transfers) {
  const runs = names.map((name) => samples.filter((r) => (r.api ?? r.client) === name));
  const [first, second] = runs;
  if (!first.length || first.length !== second.length || first.length * 2 !== samples.length ||
      first.some((r, i) => r.trial !== second[i].trial || Number(r.trial) !== i + 1))
    throw Error("Mismatched client trials");
  const row = first[0];
  const label = payload(row);
  const network = networks[link(row)];
  const title = network + " · " + label;
  const timings = steps.map(({key}) => {
    // Compare in the recorded units. A median of 110 ms meets a 100 ms
    // control exactly, even when the two values round differently in seconds.
    const values = runs.map(set => set.map(r => Number(r[key])));
    if (values.some(set => set.some(t => !(t > 0)))) throw Error("Missing timing for " + title);
    const [a, b] = values.map(median);
    return {values, change: 100 * (b / a - 1), within: 10 * b <= 11 * a, compared: comparable(row, key), elapsed: b / 1000};
  });
  const local = row.local_ms ? median(second.map(r => Number(r.local_ms))) : null;
  const commit = row.commit_ms ? median(second.map(r => Number(r.commit_ms))) : null;
  const mb = +row.files * +row.file_bytes / 1e6;
  return {label, title, network, timings, row, runs, local, commit, mb};
}

export function cases(key: string) {
  const sql = key === "attachments";
  const browser = ["browser", "static", "links", "host", "exports"].includes(key);
  const servers = key === "servers";
  const names = servers ? ["3a3f641", "535a83d"] : sql ? ["rows", "blob"] : browser ? ["drive", "sdk"] : ["before", "after"];
  const labels = servers ? ["Earlier", "Current"] : sql ? ["Rows", "Blob"] : browser ? ["Drive", "SDK"] : ["Before", "After"];
  const steps = sql ? attachments : transfers;
  const source = servers ? serverSamples : key === "exports" ? exportSamples : clientSamples;
  const samples = source.filter(row => row.suite === key)
    .sort((a, b) => +a.files - +b.files || +a.file_bytes - +b.file_bytes);
  const loads = [...new Set(samples.map(payload))];
  const links = new Set(samples.map(link));
  const grid = Object.keys(networks).filter(p => links.has(p)).map((profile) => ({
    network: networks[profile],
    cells: loads.map(work => {
      const group = samples.filter(r => link(r) === profile && payload(r) === work);
      // Only the changing link uses a 200 MB file. Every other comparison
      // must have both clients for every workload shown on its row.
      if (key === "links" && !group.length && (profile === "fiber-narrow-fiber") !== (work === "200 MB"))
        return null;
      return pair(group, names, steps);
    }),
  }));
  const pairs = grid.flatMap(row => row.cells).filter(cell => cell !== null);
  const times = pairs.flatMap(cell => cell.timings);
  const compared = times.filter(t => t.compared);
  const choice = pairs.find(cell => key === "host" && cell.network === "Fiber · S3" && cell.label === "1 GB")
    ?? pairs.find(cell => servers && cell.network === "SDK" && cell.label === "1 GB")
    ?? pairs.find(cell => key === "native" && cell.label === "1 GB")
    ?? pairs.find(cell => cell.network === "Firefox" && cell.label === "24 files")
    ?? pairs.find(cell => cell.network === "Switch")
    ?? pairs.find(cell => cell.network === "Fiber" && cell.label === "1 GB")
    ?? pairs.findLast(cell => cell.network === "Fiber")
    ?? pairs.findLast(cell => cell.network === grid[0].network)!;
  return {
    browser, grid, pairs, loads, choice, steps, labels,
    total: compared.length, within: compared.filter(t => t.within).length, skipped: times.length - compared.length,
  };
}
