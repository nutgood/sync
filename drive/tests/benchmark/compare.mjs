// Compare complete, byte-verified trials from the two browser benchmark suites.
// Match by configuration and trial number. Never silently drop a missing row.
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";

function group(raw) {
  const groups = new Map();
  for (const line of raw.split(/\r?\n/).filter(Boolean)) {
    const r = JSON.parse(line);
    const shape = r.mb == null ? [r.count, r.size] : [r.mb];
    const ints = [r.trial, r.localMs, r.uploadMs, r.downloadMs, r.sent, r.received, ...shape];
    if (ints.some(v => !Number.isSafeInteger(v) || v < 1) || r.localMs > r.uploadMs ||
        (r.output !== undefined && !["indexeddb", "opfs", "download"].includes(r.output)) ||
        (r.save !== undefined && !["opfs", "download"].includes(r.save)) ||
        (r.mb != null && (r.count != null || r.size != null)) ||
        ![r.up, r.down, r.rtt].every(v => Number.isSafeInteger(v) && v >= 0) ||
        ![r.network, r.profile, r.deployment, r.backend].every(v => typeof v === "string" && /^[-\w]+$/.test(v)))
      throw Error("Expected unmodified transfer or selection results");
    const length = r.mb ? r.mb * 1e6 : r.count * r.size;
    if (!(r.sent >= length && r.received >= length)) throw Error("Incomplete transfer");
    const size = r.mb ? r.mb + " MB" : r.count + " × " + r.size + " B";
    const link = [r.network, r.up, r.down, r.rtt];
    if (r.network === "fiber-narrow-fiber") {
      const {up, down, rtt} = r.slowProfile ?? {};
      if (![up, down, rtt, r.slowMs, r.slowedAt, r.restoredAt].every(v => Number.isSafeInteger(v) && v > 0) ||
          r.slowedAt < 70_000_000 || r.slowedAt >= r.restoredAt || r.restoredAt >= r.received ||
          r.downloadMs < r.slowMs) throw Error("Incomplete bandwidth change");
      // The observed switch offsets can differ by a TCP read. Match the
      // scheduled duration and link settings across applications.
      link.push("via", up, down, rtt, r.slowMs + "ms");
    } else if (["slowProfile", "slowMs", "slowedAt", "restoredAt"].some(key => key in r)) {
      throw Error("Unexpected bandwidth change");
    }
    const label = [r.backend, r.deployment, r.profile, ...link, size].join(" ");
    const runs = groups.get(label) ?? new Map();
    if (runs.has(r.trial)) throw Error("Duplicate trial " + r.trial + " in " + label);
    const [other] = runs.values();
    if (other && (other.output !== r.output || other.save !== r.save))
      throw Error("Mixed save destinations in " + label);
    runs.set(r.trial, r);
    groups.set(label, runs);
  }
  if (!groups.size) throw Error("No measurements");
  return groups;
}

function median(runs, field) {
  const arr = [...runs.values()].map(r => r[field]).sort((a, b) => a - b);
  return (arr[(arr.length - 1) >> 1] + arr[arr.length >> 1]) / 2;
}

const [, , control, sample, ...options] = process.argv;
const [flag, output, mode, manifest] = options;
if (!control || !sample || (options.length &&
    (flag !== "--html" || !output?.endsWith(".html") ||
      !(options.length === 2 || (options.length === 4 && mode === "--releases" && manifest)))))
  throw Error("Usage: node compare.mjs baseline.jsonl candidate.jsonl [--html comparison.html [--releases images.json]]");
// A report shows one set of logs. Rendering fewer trials must not replace it.
if (output && existsSync(output)) throw Error(output + " exists, choose a new file");
let releases;
if (manifest) {
  const data = JSON.parse(await readFile(manifest, "utf8"));
  releases = ["before", "after"].map((key) => {
    const pins = data[key];
    if (!Array.isArray(pins) || pins.length !== 2 || !["sync", "drive"].every((service, i) =>
      typeof pins[i] === "string" && pins[i].startsWith("ghcr.io/nutgood/" + service + "@") &&
      /^sha256:[0-9a-f]{64}$/.test(pins[i].slice(pins[i].indexOf("@") + 1))))
      throw Error("Expected pinned Sync and Drive images for " + key);
    return pins;
  });
}
const baseline = group(await readFile(control, "utf8"));
const candidate = group(await readFile(sample, "utf8"));
const cases = [];
let passed = 0, checked = 0;
// The SDK records its destination as output. Drive picks one by file size
// and records it as save. Logs from before that field do not say which.
const skipped = {
  different: "the apps save differently",
  unknown: "a log does not say where its app saved",
};
const saved = runs => {
  const [r] = runs.values();
  return r.save ?? r.output;
};
for (const key of new Set([...baseline.keys(), ...candidate.keys()])) {
  const a = baseline.get(key);
  const b = candidate.get(key);
  if (!a || !b || a.size !== b.size || [...a.keys()].some(t => !b.has(t)))
    throw Error("Unmatched trial in " + key);
  if ((a.values().next().value.output === "download") !== (b.values().next().value.output === "download"))
    throw Error("Run both apps with the browser download manager in " + key);
  if (releases && [...a.values(), ...b.values()].some((r) =>
    r.backend !== "postgres-nfs" || r.deployment !== "split" || r.profile !== "disk" || r.output))
    throw Error("Release comparison requires split PostgreSQL and NFS samples using disk profiles");
  console.log(key + " · n=" + a.size);
  const timings = [];
  for (const field of ["uploadMs", "downloadMs"]) {
    const base = median(a, field);
    const actual = median(b, field);
    // The SDK has a parity target. Image comparisons just report the measurements.
    // Saving to another kind of destination, or a ZIP against separate files,
    // is different work. Report it, but it says nothing about parity.
    const reason = releases || field === "uploadMs" ? undefined :
      !saved(a) || !saved(b) ? "unknown" : saved(a) !== saved(b) ? "different" : undefined;
    const compared = !releases && !reason;
    const ok = !compared || actual * 10 <= base * 11;
    if (compared) {
      checked++;
      if (ok) passed++;
    }
    timings.push({ok, compared, reason, change: (actual / base - 1) * 100});
    const change = ((actual / base - 1) * 100).toFixed(2);
    const note = reason ? " not checked, " + skipped[reason] : "";
    console.log(`  ${field} ${base} → ${actual} (${change}%)${ok ? note : " OVER TARGET"}`);
  }
  if (output) {
    // Pass only the checked fields needed for the offline report. Pair in
    // trial order even if the clients finished in a different order.
    const ids = [...a.keys()].sort((x, y) => x - y);
    const samples = field => [a, b].map(runs => ids.map(id => runs.get(id)[field]));
    const r = b.get(ids[0]);
    const link = r.slowProfile
      ? `${r.down} → ${r.slowProfile.down} → ${r.down} Mbps down · ${r.slowMs / 1000} s slowdown`
      : r.up || r.down || r.rtt ? `${r.up} Mbps up · ${r.down} Mbps down · ${r.rtt} ms RTT` : "Uncapped loopback";
    cases.push({
      ids, link, network: r.network, storage: r.backend, deployment: r.deployment, profile: r.profile,
      files: r.count ?? 1, bytes: r.size ?? r.mb * 1e6, output: r.output, local: samples("localMs"),
      timings: timings.map((t, i) => ({...t, values: samples(i ? "downloadMs" : "uploadMs")})),
    });
  }
}
if (!releases) {
  console.log(passed + "/" + checked + " comparable medians within the 10% slowdown limit");
  if (passed !== checked) process.exitCode = 1;
}
if (output) {
  // Keep the plain comparison usable with just Node and the two logs.
  const { bundle } = await import("../../demo/performance/bundle.mjs");
  await bundle(output, "comparison", {cases, passed, checked, releases});
}
