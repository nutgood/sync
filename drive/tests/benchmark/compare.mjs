// Compare complete, byte-verified trials from the two browser benchmark suites.
// Match by configuration and trial number. Never silently drop a missing row.
import { readFile } from "node:fs/promises";

function group(raw) {
  const groups = new Map();
  for (const line of raw.split(/\r?\n/).filter(Boolean)) {
    const r = JSON.parse(line);
    const shape = r.mb == null ? [r.count, r.size] : [r.mb];
    const ints = [r.trial, r.localMs, r.uploadMs, r.downloadMs, r.sent, r.received, ...shape];
    if (ints.some(v => !Number.isSafeInteger(v) || v < 1) || r.localMs > r.uploadMs ||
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

const [, , control, sample] = process.argv;
if (!control || !sample) throw Error("Usage: node compare.mjs drive.jsonl sdk.jsonl");
const drive = group(await readFile(control, "utf8"));
const sdk = group(await readFile(sample, "utf8"));
let passed = 0;
for (const key of new Set([...drive.keys(), ...sdk.keys()])) {
  const a = drive.get(key);
  const b = sdk.get(key);
  if (!a || !b || a.size !== b.size || [...a.keys()].some(t => !b.has(t)))
    throw Error("Unmatched trial in " + key);
  console.log(key + " · n=" + a.size);
  for (const field of ["uploadMs", "downloadMs"]) {
    const base = median(a, field);
    const actual = median(b, field);
    const ok = actual * 10 <= base * 11;
    if (ok) passed++;
    const change = ((actual / base - 1) * 100).toFixed(2);
    console.log(`  ${field} ${base} → ${actual} (${change}%)${ok ? "" : " OVER TARGET"}`);
  }
}
console.log(passed + "/" + drive.size * 2 + " medians within the 10% slowdown limit");
if (passed !== drive.size * 2) process.exitCode = 1;
