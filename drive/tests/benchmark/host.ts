import { resolve } from "node:path";
import { driveWeb } from "../drive-web";
import { Instance } from "../fixtures";
import { relay } from "./link";

// Both deployments run on loopback with a fresh account. In split mode,
// only Sync traffic uses the shaped link. The UI loads before timing.
export async function transferHost(settings: NodeJS.ProcessEnv = {}, root?: string, clientId?: string) {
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
    return { link, app, setup: server.setup, deployment: bin ? "split" : "combined", cleanup };
  } catch (error) {
    await cleanup();
    throw error;
  }
}
