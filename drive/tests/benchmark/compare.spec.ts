import { spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { expect, test } from "@playwright/test";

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
  const control = [row, {...row, trial: 2}];
  const candidate = [{...row, trial: 2, uploadMs: 111}, {...row, uploadMs: 109}];
  const pass = compare(control, candidate);
  expect(pass.status, pass.stderr).toBe(0);
  expect(pass.stdout).toContain("2/2 medians");
  const miss = compare(control, [{...candidate[0], downloadMs: 121}, candidate[1]]);
  expect(miss.status).toBe(1);
  expect(miss.stdout).toContain("downloadMs 100 → 110.5");
  expect(miss.stdout).toContain("1/2 medians");

  for (const invalid of [
    [], [row], [row, row], [row, {...row, trial: 3}],
    [row, {...row, trial: 2, backend: "postgres-s3"}],
    [row, {...row, trial: 2, rtt: 20}],
    [row, {...row, trial: 2, received: 999_999}],
    [row, {...row, trial: 2, sent: "1000020"}],
    [row, {...row, trial: 2, count: 1, size: 1_000_000}],
  ]) expect(compare(control, invalid).status).toBe(1);
});
