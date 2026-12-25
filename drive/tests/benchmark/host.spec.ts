import { resolve } from "node:path";
import { expect, test } from "@playwright/test";
import { benchmarkStorage } from "./host";

const settings = {
  DRIVE_BENCH_FDB: "1",
  DRIVE_BENCH_S3: "1",
  FSYNC_TEST_FDB_CLUSTER_FILE: resolve("disposable.cluster"),
  FSYNC_TEST_FDB_PREFIX: "d31ab59c100a5fd9",
  FSYNC_TEST_S3_BUCKET: "test-only",
  FSYNC_TEST_S3_PREFIX: "run1/",
};

test("encrypted browser benchmarks opt into disposable FoundationDB and S3 together", () => {
  expect(benchmarkStorage(1, settings).settings).toEqual({
    FSYNC_FDB_CLUSTER_FILE: settings.FSYNC_TEST_FDB_CLUSTER_FILE,
    FSYNC_FDB_PREFIX: settings.FSYNC_TEST_FDB_PREFIX,
    FSYNC_S3_BUCKET: settings.FSYNC_TEST_S3_BUCKET,
    FSYNC_S3_PREFIX: settings.FSYNC_TEST_S3_PREFIX,
  });
  // Merely running other storage tests must not switch the local benchmark away from SQLite.
  expect(benchmarkStorage(2, { ...settings, DRIVE_BENCH_FDB: "", DRIVE_BENCH_S3: "" }).settings).toEqual({});
  const postgres = benchmarkStorage(1, {
    ...settings, DRIVE_BENCH_FDB: "", DRIVE_BENCH_DATABASE_FILE: resolve("pg-file"),
  }).settings;
  expect(postgres.FSYNC_DATABASE_URL_FILE).toBe(resolve("pg-file"));
  expect(postgres.FSYNC_FDB_PREFIX).toBeUndefined();
  const nfs = benchmarkStorage(1, {
    DRIVE_BENCH_DATABASE_FILE: resolve("pg-file"), DRIVE_BENCH_DATA_ROOT: resolve("volume"), DRIVE_BENCH_NFS: "1",
  });
  expect(nfs.root).toBe(resolve("volume"));
  expect(nfs.settings.FSYNC_REQUIRE_NFS).toBe("true");
  expect(() => benchmarkStorage(1, { DRIVE_BENCH_NFS: "1" })).toThrow(/NFS/);
});

test("a browser run refuses to reuse a store across installations or mix storage targets", () => {
  expect(() => benchmarkStorage(2, settings)).toThrow(/fresh disposable/);
  for (const changes of [
    { DRIVE_BENCH_DATABASE_FILE: resolve("pg-file") },
    { DRIVE_BENCH_DATA_ROOT: resolve("data") },
    { DRIVE_BENCH_NFS: "1" },
    { DRIVE_TRANSFER_BENCH: "1", DRIVE_SELECTION_BENCH: "1" },
    { DRIVE_BENCH_S3: "0" },
    { FSYNC_TEST_S3_PREFIX: "//" },
    { FSYNC_TEST_S3_BUCKET: "" },
    { FSYNC_TEST_FDB_CLUSTER_FILE: "relative.cluster" },
    { FSYNC_TEST_FDB_PREFIX: "invalid" },
    { FSYNC_TEST_FDB_PREFIX: "" },
  ]) {
    expect(() => benchmarkStorage(1, { ...settings, ...changes })).toThrow();
  }
});
