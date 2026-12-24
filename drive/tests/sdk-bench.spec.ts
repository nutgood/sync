// Compare a separate app with Drive using the same API, inputs, link,
// disk-backed browser profiles and byte verification. No Drive UI runs here.
import { appendFile, mkdir } from "node:fs/promises";
import { basename, join } from "node:path";
import type { Download, Page } from "@playwright/test";
import { expect } from "./fixtures";
import { test } from "./benchmark/devices";
import { benchmarkStorage } from "./benchmark/host";
import { openDevices, visible } from "./benchmark/sdk";
import { fingerprints, prepareOutput, verifyArchive, verifySaved } from "./benchmark/verify";
import { benchmarkSave, outputMode } from "./benchmark/save";
import { profiles, slowDownload, suiteTimeout, transferTimeout, validFileSize, type Profile, type relay } from "./benchmark/link";

declare global {
  interface Window {
    exportDownload?(names: string[]): Promise<number>;
  }
}

const env = process.env;
const enabled = env.DRIVE_SDK_BENCH === "1";
const slowdown = env.DRIVE_BENCH_SLOWDOWN === "1";
const networks = (env.DRIVE_BENCH_NETWORKS || "fiber").split(",") as Profile[];
const sizes = (env.DRIVE_BENCH_MB || "1,10,100,1000").split(",").map(Number);
const first = Number(env.DRIVE_BENCH_FIRST || 1);
const repeat = Number(env.DRIVE_BENCH_REPEAT || 1);
const destination = enabled ? outputMode(env.DRIVE_BENCH_OUTPUT, env.DRIVE_TRANSFER_BENCH === "1" ? sizes : []) : undefined;
if (enabled && (!Number.isSafeInteger(first) || first < 1 || !Number.isSafeInteger(first + repeat) ||
    !Number.isSafeInteger(repeat) || repeat < 1 || repeat > 100 ||
    !sizes.every(validFileSize))) throw Error("Invalid benchmark settings");
const trials = Array.from({length: enabled ? repeat : 0}, (_, i) => first + i);

async function transfer(
  page: Page, peer: Page, backend: string, profile: string, link: Awaited<ReturnType<typeof relay>>,
  network: Profile, trial: number, directory: string, mb?: number,
) {
  const count = mb ? 1 : 24;
  const size = mb ? mb * 1_000_000 : 64_000;
  const total = size * count;
  const paths = Array.from({length: count}, (_, i) => join(directory,
    mb ? "bench-" + mb + "-" + trial + ".bin" : "selection-" + trial + "-" + i + ".bin"));
  const names = paths.map(path => basename(path));
  const hashes = [];
  for (const path of paths) hashes.push(await fingerprints(path, size, true));

  console.log("Starting example", network, total, "bytes", trial);
  const up = link.up.bytes;
  const start = performance.now();
  await page.locator("input").setInputFiles(paths);
  const prepared = await page.evaluate(async () => {
    const app = window.example;
    await app.sent;
    if (app.error) throw app.error;
    return app.prepared;
  });
  const localMs = Math.round(performance.now() - start);
  const sentAtLocal = link.up.bytes - up;
  expect(prepared).toBe(total);
  await visible(peer, names, mb ? transferTimeout(network, mb) : 10 * 60_000);
  const uploadMs = Math.round(performance.now() - start);
  const sent = link.up.bytes - up;
  expect(sent).toBeGreaterThanOrEqual(total);
  // Also measure from before setup to include the first IndexedDB open.
  const beginOutput = performance.now();
  const output = destination === "download" ? destination : await prepareOutput(peer, destination);
  const down = link.down.bytes;
  const change = slowdown && mb ? slowDownload(link) : undefined;
  const save = performance.now();
  let bytes = 0;
  let download: Download | undefined;
  try {
    if (output === "download") {
      download = await benchmarkSave(peer, async () => {
        bytes = await peer.evaluate(names => {
          if (!window.exportDownload) throw Error("Build the example with DRIVE_BENCH_OUTPUT=download.");
          return window.exportDownload(names);
        }, names);
      }, mb ? transferTimeout(network, mb) : 10 * 60_000);
      await download.path();
    } else {
      bytes = await peer.evaluate(names => {
        const app = window.example;
        const db = window.benchmarkStore;
        if (!db) return names.length === 1 ? app.save(names[0]) : app.saveSelection(names);
        if (names.length === 1) return app.space.readTo("/" + names[0], db.open(names[0]));
        return app.space.readManyTo(names.map(name => ({path: "/" + name, open: info => db.open(name, info.size)})));
      }, names);
    }
  } finally {
    change?.stop();
  }
  const finished = performance.now();
  const downloadMs = Math.round(finished - save);
  const withSetupMs = Math.round(finished - beginOutput);
  const received = link.down.bytes - down;
  expect(bytes).toBe(total);
  expect(received).toBeGreaterThanOrEqual(total);
  if (download) {
    try {
      const path = await download.path();
      if (mb) expect(await fingerprints(path, size)).toEqual(hashes[0]);
      else await verifyArchive(path, paths, size);
    } finally {
      await download.delete();
    }
  } else {
    for (const [i, name] of names.entries()) await verifySaved(peer, name, hashes[i]);
  }

  const result = JSON.stringify({
    backend, deployment: "split", profile, network, output, ...profiles[network],
    ...(mb ? {mb} : {count, size}), trial, localMs, uploadMs, downloadMs, withSetupMs, sentAtLocal, sent, received,
    ...change?.report(),
  });
  console.log("SDK", result);
  if (env.DRIVE_BENCH_REPORT) await appendFile(env.DRIVE_BENCH_REPORT, result + "\n");
}

for (const network of enabled ? networks : []) {
  if (!Object.hasOwn(profiles, network)) throw Error("Unknown benchmark network");
  if (slowdown && (network !== "fiber" || sizes.some(size => size < 200)))
    throw Error("Run the slowdown test on fiber with files of at least 200 MB");
  // Mirror the selection benchmark's fresh device pair for every repetition.
  const batches = env.DRIVE_SELECTION_BENCH === "1" ? trials : [];
  const scenarios = env.DRIVE_TRANSFER_BENCH === "1" ? [...batches, 0] : batches;
  for (const batch of scenarios) {
    const title = batch ? "selection " + batch : "files";
    test("standalone client " + title + " over " + network, async ({devices}, info) => {
      test.setTimeout(batch ? 10 * 60_000 : suiteTimeout(network, sizes, repeat));
      const directory = env.DRIVE_BENCH_FILES || info.outputPath("input");
      await mkdir(directory, {recursive: true});
      const {page, peer, profile} = devices;
      const storage = benchmarkStorage(networks.length * scenarios.length);
      const {link, backend, cleanup} = await openDevices(page, peer, storage);
      try {
        link.profile(network);
        if (batch) await transfer(page, peer, backend, profile, link, network, batch, directory);
        else for (const trial of trials) for (const mb of sizes) {
          await transfer(page, peer, backend, profile, link, network, trial, directory, mb);
        }
      } finally {
        await cleanup();
      }
    });
  }
}
