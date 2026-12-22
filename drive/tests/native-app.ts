// Exercise the actual CLI in an isolated replica. Never include an
// authorization URL, comparison values or a bearer token in failure text.
import { spawn } from "node:child_process";
import { resolve } from "node:path";
import { expect } from "@playwright/test";

export interface NativeApp {
  dir: string;
  origin: string;
  issuer: string;
  client: string;
  namespace: string;
  label: string;
  port?: string;
}

export function nativeApp(app: NativeApp, ...command: string[]) {
  const exe = process.env.DRIVE_NATIVE_BIN;
  if (!exe) throw new Error("Set DRIVE_NATIVE_BIN to fsync built with --features oidc");
  const args = [
    "--instance",
    app.origin,
    "--allow-http",
    "--oidc-issuer",
    app.issuer,
    "--client-id",
    app.client,
    "--namespace",
    app.namespace,
    "--label",
    app.label,
    "--data-dir",
    "./" + app.client,
    "--no-realtime",
    ...(app.port ? ["--oidc-port", app.port] : []),
    ...command,
  ];
  const child = spawn(resolve(exe), args, {
    cwd: app.dir,
    stdio: ["ignore", "pipe", "pipe"],
    timeout: 60000,
    env: Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(DRIVE_|FSYNC_|SYNC_)/.test(k))),
  });
  let stdout = "",
    stderr = "";
  child.stdout.on("data", (b) => (stdout += b.toString()));
  child.stderr.on("data", (b) => (stderr += b.toString()));
  let closed = false;
  const result = new Promise<number | null>((done) => {
    child.on("error", () => {
      closed = true;
      done(null);
    });
    child.once("close", (code) => {
      closed = true;
      done(code);
    });
  });
  async function line(pattern: RegExp) {
    await expect.poll(() => pattern.test(stdout) || closed, { timeout: 20000 }).toBe(true);
    const value = stdout.match(pattern)?.[1];
    if (!value) throw new Error("The native client exited before the expected step.");
    return value;
  }
  return {
    login: () => line(/^(https?:\/\/[^\s]+)$/m),
    pairing: async () => [await line(/^code:\s+([^\n]+)/m), await line(/^fingerprint:\s+([^\n]+)/m)],
    async finish(success = true) {
      const code = await result;
      if (code === null || (code === 0) !== success)
        throw new Error("Unexpected native client result " + code);
      return success ? stdout : stderr;
    },
    async stop() {
      if (!closed) child.kill();
      await result;
    },
  };
}
