import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { expect, test } from "@playwright/test";
import { suiteTimeout, transferTimeout, validFileSize } from "./link";
import { outputMode } from "./save";
import { fingerprints, randomInput } from "./verify";

test("supplied inputs are never replaced with generated ones", async ({}, info) => {
  const [file, selection] = ["file.bin", "selection.bin"].map(name => info.outputPath(name));
  const before = process.env.DRIVE_BENCH_GENERATE;
  try {
    process.env.DRIVE_BENCH_GENERATE = "0";
    await expect(fingerprints(file, 1000, true)).rejects.toThrow("ENOENT");
    await expect(randomInput(selection, 1000)).rejects.toThrow("ENOENT");
    expect([file, selection].some(existsSync)).toBe(false);
    delete process.env.DRIVE_BENCH_GENERATE;
    const hashes = await fingerprints(file, 1000, true);
    await randomInput(selection, 1000);
    const bytes = readFileSync(selection);
    process.env.DRIVE_BENCH_GENERATE = "0";
    expect(await fingerprints(file, 1000, true)).toEqual(hashes);
    await randomInput(selection, 1000);
    expect(readFileSync(selection).equals(bytes)).toBe(true);
    await expect(randomInput(selection, 999)).rejects.toThrow();
  } finally {
    if (before === undefined) delete process.env.DRIVE_BENCH_GENERATE;
    else process.env.DRIVE_BENCH_GENERATE = before;
  }
});

test("browser exports stay within the example's in-memory limit", () => {
  expect(outputMode(undefined, [1000])).toBeUndefined();
  expect(outputMode("opfs", [1000])).toBe("opfs");
  expect(outputMode("indexeddb", [1000])).toBe("indexeddb");
  expect(outputMode("download", [1, 10, 100, 134])).toBe("download");
  expect(() => outputMode("download", [1, 135])).toThrow("128 MiB");
  expect(() => outputMode("unknown", [])).toThrow("DRIVE_BENCH_OUTPUT");
});

test("the benchmark allows enough time for both directions on slow links", () => {
  expect([1, 1000, 4295, 5000].every(validFileSize)).toBe(true);
  expect([0, 5001, 0.5, NaN, Infinity].some(validFileSize)).toBe(false);
  expect(transferTimeout("local", 1000)).toBe(40 * 60_000);
  expect(transferTimeout("limited", 1000)).toBeGreaterThan(4_400_000);
  expect(transferTimeout("narrow", 1000)).toBeGreaterThan(2_746_667);
  expect(suiteTimeout("limited", [100, 1000], 3)).toBe(
    3 * (transferTimeout("limited", 100) + transferTimeout("limited", 1000)),
  );
  expect(suiteTimeout("limited", Array(100).fill(1000), 100)).toBe(2_147_483_647);
});

test("the SDK comparison pairs whole trials and checks each unrounded median separately", ({}, info) => {
  const row = {
    trial: 1, profile: "disk", deployment: "split", backend: "sqlite-files",
    network: "fiber", up: 1000, down: 1000, rtt: 10, mb: 1,
    localMs: 20, uploadMs: 100, downloadMs: 100, sent: 1_000_020, received: 1_000_030,
  };
  function compare(a: object[], b: object[]) {
    const paths = [a, b].map((rows, i) => {
      const path = info.outputPath(i + ".jsonl");
      writeFileSync(path, rows.map(r => JSON.stringify(r)).join("\n"));
      return path;
    });
    return spawnSync(process.execPath, ["tests/benchmark/compare.mjs", ...paths], {encoding: "utf8"});
  }

  // The median upload is exactly 10% slower even though one trial exceeds it.
  const control = [row, {...row, trial: 2}].map(r => ({...r, save: "opfs"}));
  const candidate = [{...row, trial: 2, uploadMs: 111}, {...row, uploadMs: 109}].map(r => ({...r, output: "opfs"}));
  const pass = compare(control, candidate);
  expect(pass.status, pass.stderr).toBe(0);
  expect(pass.stdout).toContain("2/2 comparable medians");
  const miss = compare(control, [{...candidate[0], downloadMs: 121}, candidate[1]]);
  expect(miss.status).toBe(1);
  expect(miss.stdout).toContain("downloadMs 100 → 110.5");
  expect(miss.stdout).toContain("1/2 comparable medians");
  // A download through another kind of destination is reported without a
  // limit, in either direction. Logs without a destination count as unknown.
  for (const [saved, reason] of [
    [{save: "download"}, "the apps save differently"],
    [{}, "a log does not say where its app saved"],
  ] as const) {
    const drive = [row, {...row, trial: 2}].map(r => ({...r, ...saved}));
    const other = compare(drive, candidate.map(r => ({...r, downloadMs: 300})));
    expect(other.status, other.stderr).toBe(0);
    expect(other.stdout).toContain("downloadMs 100 → 300 (200.00%) not checked, " + reason);
    expect(other.stdout).toContain("1/1 comparable medians");
    expect(compare(drive, candidate.map(r => ({...r, uploadMs: 111}))).status).toBe(1);
  }
  const exports = control.map(r => ({...r, output: "download", save: "download"}));
  expect(compare(exports, exports).stdout).toContain("2/2 comparable medians");
  expect(compare(exports, exports.map(r => ({...r, save: undefined, downloadMs: 111}))).status).toBe(1);
  expect(compare(control, exports).stderr).toContain("browser download manager");

  for (const invalid of [
    [], [row], [row, row], [row, {...row, trial: 3}],
    [row, {...row, trial: 2, backend: "postgres-s3"}],
    [row, {...row, trial: 2, rtt: 20}],
    [row, {...row, trial: 2, received: 999_999}],
    [row, {...row, trial: 2, sent: "1000020"}],
    [row, {...row, trial: 2, count: 1, size: 1_000_000}],
    [row, {...row, trial: 2, output: "other"}],
    [row, {...row, trial: 2, save: "other"}],
    [{...row, save: "opfs"}, {...row, trial: 2, save: "download"}],
    [{...row, output: "opfs"}, {...row, trial: 2, output: "indexeddb"}],
  ]) expect(compare(control, invalid).status).toBe(1);

  const switching = {
    ...row, network: "fiber-narrow-fiber", mb: 200, sent: 202_000_000, received: 203_000_000,
    downloadMs: 103_000, slowedAt: 70_001_000, restoredAt: 110_000_000, slowMs: 100_000,
    slowProfile: {up: 100, down: 3, rtt: 100},
  };
  expect(compare([switching], [{...switching, slowedAt: 70_600_000}]).status).toBe(0);
  for (const change of [
    {slowMs: 95_000}, {slowProfile: {...switching.slowProfile, down: 5}},
    {slowedAt: 60_000_000}, {restoredAt: 203_000_000}, {downloadMs: 90_000}, {network: "fiber"},
  ]) expect(compare([switching], [{...switching, ...change}]).status).toBe(1);
});

test("a local report includes the paired trials and highlights a missed target offline", async ({page}, info) => {
  const base = {
    profile: "disk", deployment: "split", backend: "sqlite-files", network: "home",
    up: 50, down: 250, rtt: 40, localMs: 50, uploadMs: 200, downloadMs: 100,
    sent: 2_000_000, received: 2_000_000, extra: "unrelated-private-data",
  };
  const file = {...base, mb: 1, trial: 1, save: "opfs"};
  const selection = {...base, count: 24, size: 64_000, trial: 2, save: "download"};
  const drive = info.outputPath("drive.jsonl"), sdk = info.outputPath("sdk.jsonl");
  const html = info.outputPath("comparison.html");
  const write = (path: string, rows: object[]) => writeFileSync(path, rows.map(r => JSON.stringify(r)).join("\n"));
  const compare = () => spawnSync(process.execPath,
    ["tests/benchmark/compare.mjs", drive, sdk, "--html", html], {encoding: "utf8"});
  write(drive, [file, selection, {...selection, trial: 5}]);
  write(sdk, [file, selection]);
  expect(compare().stderr).toContain("Unmatched trial");
  expect(existsSync(html)).toBe(false);
  write(sdk, [
    {...selection, trial: 5, uploadMs: 221, downloadMs: 121, output: "opfs"},
    {...selection, uploadMs: 219, output: "opfs"},
    {...file, uploadMs: 150, downloadMs: 80, output: "opfs"},
  ].map(r => ({...r, save: undefined})));
  expect(compare().status).toBe(0);
  // A report from other logs needs its own file.
  const kept = readFileSync(html, "utf8");
  write(drive, [file]);
  write(sdk, [{...file, output: "opfs", save: undefined}]);
  expect(compare().stderr).toContain("exists, choose a new file");
  expect(readFileSync(html, "utf8")).toBe(kept);
  rmSync(html);
  write(drive, [file, selection, {...selection, trial: 5}]);
  write(sdk, [
    {...selection, trial: 5, uploadMs: 241, downloadMs: 121, output: "opfs"},
    {...selection, uploadMs: 219, output: "opfs"},
    {...file, uploadMs: 150, downloadMs: 80, output: "opfs"},
  ].map(r => ({...r, save: undefined})));
  const result = compare();
  expect(result.stdout, result.stderr).toContain("2/3 comparable medians");
  expect(result.status).toBe(1);
  expect(readFileSync(html, "utf8")).not.toContain(base.extra);
  const external: string[] = [];
  await page.route(/^https?:/, route => {
    external.push(route.request().url());
    return route.abort();
  });
  await page.goto(pathToFileURL(html).href);
  await expect(page.locator(".intro")).toContainText("2 of 3 comparable medians");
  await expect(page.locator(".intro")).toContainText("1 download median was not checked");
  await expect(page.locator(".network strong")).toHaveText("Home · 24 × 64 kB");
  await expect(page.locator(".miss")).toContainText("+15%");
  await expect(page.locator(".comparison tr.selected td").last()).toContainText("+10.5% Not checked");
  await expect(page.locator(".headline strong")).toHaveText(["230 ms", "111 ms"]);
  await page.locator("summary").click();
  await expect(page.locator(".method tbody th")).toHaveText(["Drive 2", "SDK 2", "Drive 5", "SDK 5"]);
  await expect(page.locator(".method tbody tr").last().locator("td")).toHaveText(["50", "241", "121"]);
  await expect(page.locator(".method p")).toContainText("the 10% check skips it");
  await page.getByRole("button", {name: "Home · 1 MB"}).click();
  await expect(page.locator(".headline strong")).toHaveText(["150 ms", "80 ms"]);
  await expect(page.locator(".method p")).not.toContainText("skips it");
  await expect(page.locator(".method tbody tr")).toHaveCount(2);
  await page.getByRole("button", {name: "Dark theme"}).click();
  for (const width of [320, 740, 1280]) {
    await page.setViewportSize({width, height: 750});
    expect(await page.evaluate(() => document.body.scrollWidth)).toBeLessThanOrEqual(width);
  }
  expect(external).toEqual([]);
});

test("a release report labels both image pairs and includes slower transfers", async ({page}, info) => {
  const pins = (hex: string) => ["sync", "drive"].map((service) =>
    "ghcr.io/nutgood/" + service + "@sha256:" + hex.repeat(64));
  const images = info.outputPath("images.json");
  const before = info.outputPath("before.jsonl"), after = info.outputPath("after.jsonl");
  const html = info.outputPath("release.html");
  const build = () => spawnSync(process.execPath, [
    "tests/benchmark/compare.mjs", before, after, "--html", html, "--releases", images,
  ], {encoding: "utf8"});
  const row = {
    profile: "disk", deployment: "split", backend: "postgres-nfs", network: "home",
    up: 50, down: 250, rtt: 40, localMs: 50, uploadMs: 200, downloadMs: 100,
    sent: 2_000_000, received: 2_000_000, trial: 3, count: 24, size: 64_000,
  };
  writeFileSync(before, JSON.stringify(row));
  writeFileSync(after, JSON.stringify({...row, uploadMs: 250, downloadMs: 70}));
  writeFileSync(images, JSON.stringify({before: pins("a"), after: pins("b").reverse()}));
  expect(build().stderr).toContain("Expected pinned Sync and Drive images");
  expect(existsSync(html)).toBe(false);
  writeFileSync(images, JSON.stringify({before: pins("a"), after: pins("b"), extra: "private-setting"}));
  const result = build();
  expect(result.status, result.stderr).toBe(0);
  expect(result.stdout).not.toContain("TARGET");
  expect(readFileSync(html, "utf8")).not.toContain("private-setting");
  await page.route(/^https?:/, route => route.abort());
  await page.goto(pathToFileURL(html).href);
  await expect(page.locator("h1")).toHaveText("Drive release comparison");
  await expect(page.locator(".intro p").first()).toContainText("Before · Sync aaaaaaaaaaaa");
  await expect(page.locator(".pair .bar-row b")).toHaveText(["200 ms", "250 ms", "100 ms", "70 ms"]);
  await expect(page.locator(".comparison td")).toHaveText(["+25%", "−30%"]);
  await page.getByText("Image digests", {exact: true}).click();
  await expect(page.locator("code")).toHaveText([...pins("a"), ...pins("b")]);
  await page.locator("summary").filter({hasText: "Individual trials"}).click();
  await expect(page.locator(".method tbody th")).toHaveText(["Before 3", "After 3"]);
  await expect(page.locator("main")).not.toContainText("SDK");
  for (const width of [320, 390, 768, 1280]) {
    await page.setViewportSize({width, height: 800});
    expect(await page.evaluate(() => document.body.scrollWidth)).toBeLessThanOrEqual(width);
  }
});
