import { spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { resolve } from "node:path";
import { createInterface } from "node:readline";

export function driveWeb(bin: string, app: string, api: string, root = "dist-drive") {
  let child: ChildProcess | undefined;
  const stop = async () => {
    if (child?.pid && child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill();
      await exited;
    }
  };
  const start = async () => {
    // The static server gets no credentials and no access to the API data.
    const web = spawn(resolve(bin), ["--listen", new URL(app).host, "--web", resolve(root)], {
      env: { PATH: process.env.PATH, DRIVE_PUBLIC_URL: app, FSYNC_PUBLIC_URL: api },
      stdio: ["ignore", "pipe", "pipe"],
    });
    child = web;
    await new Promise<void>((ok, fail) => {
      let diagnostics = "";
      web.stderr.setEncoding("utf8").on("data", chunk => { diagnostics = (diagnostics + chunk).slice(-1000); });
      web.once("error", fail);
      web.once("close", (code, signal) =>
        fail(new Error(`Drive web exited before listening (${signal ?? code}) ${diagnostics.trim()}`)));
      createInterface({ input: web.stdout }).on("line", line => {
        if (line.startsWith("Drive is listening at ")) ok();
      });
    });
  };
  return { start, stop };
}
