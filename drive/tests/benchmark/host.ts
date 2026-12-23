import { resolve } from "node:path";
import { driveWeb } from "../drive-web";
import { Instance } from "../fixtures";
import { relay } from "./link";

export type StorageTarget = { settings: NodeJS.ProcessEnv; root?: string };

// Each test creates a new installation. Ordinary browser tests always get
// local storage, even if the parent shell has benchmark variables set.
export function benchmarkStorage(installations: number): StorageTarget {
  const env = process.env;
  const settings: NodeJS.ProcessEnv = {};
  if (env.DRIVE_BENCH_DATABASE_FILE) {
    if (installations !== 1 || (env.DRIVE_TRANSFER_BENCH === "1" && env.DRIVE_SELECTION_BENCH === "1")) {
      throw Error("Use a fresh disposable database for each benchmark installation");
    }
    settings.FSYNC_DATABASE_URL_FILE = env.DRIVE_BENCH_DATABASE_FILE;
  }
  if (env.DRIVE_BENCH_S3 === "1") {
    for (const [key, value] of Object.entries(env)) {
      if (key.startsWith("FSYNC_TEST_S3_")) settings[key.replace("FSYNC_TEST_", "FSYNC_")] = value;
    }
    if (!settings.FSYNC_DATABASE_URL_FILE || !settings.FSYNC_S3_BUCKET ||
        !settings.FSYNC_S3_PREFIX?.replaceAll("/", "").trim()) {
      throw Error("Supply a disposable benchmark database, test bucket and unique prefix");
    }
  }
  const root = env.DRIVE_BENCH_DATA_ROOT;
  if (root && !settings.FSYNC_DATABASE_URL_FILE) {
    throw Error("Use a disposable PostgreSQL database with an external storage root");
  }
  return {settings, root};
}

// Both deployments run on loopback with a fresh account. In split mode,
// only Sync traffic uses the shaped link. The UI loads before timing.
export async function transferHost({settings, root}: StorageTarget = {settings: {}}, clientId?: string) {
  const backend = settings.FSYNC_S3_BUCKET ? "postgres-s3" : settings.FSYNC_DATABASE_URL_FILE ? "postgres-files" : "sqlite-files";
  const { DRIVE_BENCH_WEB: assets, DRIVE_BENCH_WEB_BIN, DRIVE_WEB_BIN } = process.env;
  const bin = DRIVE_BENCH_WEB_BIN || (clientId ? DRIVE_WEB_BIN : undefined);
  if (clientId && !bin) throw Error("A standalone browser app requires a separate web server");
  const server = new Instance(bin ? ["--api-only"] : [], { ...settings }, root);
  const link = await relay().catch(async (error) => {
    await server.cleanup();
    throw error;
  });
  const app = bin ? link.web : link.origin;
  const web = bin ? driveWeb(bin, app, link.origin,
    clientId ? "../crates/fsync-web/example/dist" : assets) : undefined;
  const cleanup = async () => {
    link.close();
    await Promise.all([web?.stop(), server.cleanup()]);
  };
  try {
    server.origin = link.backend;
    server.environment.DRIVE_PUBLIC_URL = clientId ? link.origin : app;
    if (clientId) server.environment.FSYNC_BROWSER_APPS = JSON.stringify([{origin: app, clientId}]);
    if (bin) server.environment.FSYNC_PUBLIC_URL = link.origin;
    await server.start(true, resolve(bin ? "dist-admin" : assets || "dist"));
    await web?.start();
    return { link, app, setup: server.setup, backend, deployment: bin ? "split" : "combined", cleanup };
  } catch (error) {
    await cleanup();
    throw error;
  }
}
