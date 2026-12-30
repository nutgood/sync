import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { Instance } from "./fixtures";
import { driveWeb } from "./drive-web";
import { withLoopbackPorts } from "./ports";
import type { Provider } from "./oidc-provider";

const bin = process.env.DRIVE_WEB_BIN;

export async function split(provider?: Provider, privateAdmin=false) {
  return withLoopbackPorts(3, async ([webPort, apiPort, notesPort]) => {
    const server = new Instance(["--api-only"]);
    const app = "http://127.0.0.1:" + webPort.port;
    const api = "http://127.0.0.1:" + apiPort.port;
    const notes = "http://127.0.0.1:" + notesPort.port;
    const key = randomBytes(32).toString("hex");
    const secret = resolve(server.data, "operator");
    server.environment = {
      DRIVE_PUBLIC_URL: app, FSYNC_PUBLIC_URL: api, FSYNC_ADMIN_TOKEN_FILE: secret,
      FSYNC_BROWSER_APPS: JSON.stringify([{ origin: notes, clientId: "notes-web" }]),
    };
    const admin=privateAdmin?api.replace("127.0.0.1","localhost"):api;
    if (privateAdmin) server.environment.FSYNC_ADMIN_PUBLIC_URL=admin;
    server.origin = api;
    const { start, stop } = driveWeb(bin!, app, api);
    const cleanup = async () => { await stop(); await server.cleanup(); await provider?.close(); };
    try {
      writeFileSync(secret, key + "\n", { mode: 0o600 });
      if (provider) {
        await provider.start();
        provider.configure(server);
        provider.allowAdmin = true;
        server.environment.FSYNC_ADMIN_OIDC_USE_DRIVE = "true";
        server.environment.FSYNC_ADMIN_OIDC_GROUPS = '["operators"]';
        provider.override = { groups: ["operators"] };
      }
      await apiPort.release();
      await server.start(true, resolve("dist-admin"));
      await webPort.release();
      await start();
      return { server, api, app, key, notes, stop, start, admin, cleanup };
    } catch (err) { await cleanup(); throw err; }
  });
}
