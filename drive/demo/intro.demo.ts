import { spawn } from "node:child_process";
import { once } from "node:events";
import { symlink } from "node:fs/promises";
import { resolve } from "node:path";
import { createInterface } from "node:readline";
import { expect, test } from "../tests/fixtures";
import { chapter, wait } from "./film";
import { board, ConsoleView, cover, run, sweep } from "./slate";

const begin = chapter(1, "A private drive");

test("01 · Run the standalone server", async ({ page, request }, info) => {
  await cover(page);
  // Use the executable from a clean directory separate from the checkout.
  // No URL with a setup fragment is sent to the screen or to the reporter.
  await symlink(resolve(process.env.DRIVE_BIN!), info.outputPath("drive"));
  const version = "./drive --version";
  const first = await run(version, info.outputDir);
  const command = "./drive --listen 127.0.0.1:0";
  await begin(
    1,
    "What we’ll build",
    "This is Sync. We’ll run our own drive, disconnect two devices, then see how an app can merge encrypted SQLite data.",
    board(page),
    () => sweep(page),
  );
  const screen = new ConsoleView(page);
  await screen.open("Terminal", "Local server   /   Linux");
  await screen.display(version, first);
  await begin(
    2,
    "One executable",
    "One executable contains the Rust server and the Svelte app. Here, port zero picks a free local port. Keep the setup link private.",
    board(page),
    async () => {
      const display = [...first, "", "$  " + command];
      await screen.display(version, display, { start: 1, animate: true, pace: 400 });
      const [bin, ...args] = command.split(" ");
      const server = spawn(bin, args, {
        cwd: info.outputDir,
        stdio: ["ignore", "pipe", "pipe"],
        env: { ...process.env, DRIVE_TRUST_PROXY: undefined, DRIVE_PUBLIC_URL: undefined },
      });
      const stopped = once(server, "exit");
      const timer = setTimeout(() => server.kill("SIGTERM"), 20000);
      try {
        let listening = "";
        let redacted = false;
        for await (const line of createInterface({ input: server.stdout })) {
          if (/^Drive is listening at http:\/\/127\.0\.0\.1:\d+\/$/.test(line)) {
            listening = line.split(" ").at(-1)!;
            display.push(line);
          }
          if (line.startsWith("Create your first account (private,")) display.push(line);
          if (listening && line.startsWith(listening + "#setup=")) {
            display.push("[ private setup link hidden ]");
            redacted = true;
            break;
          }
        }
        if (!listening || !redacted)
          throw new Error("No listening address or private invitation from the demo host.");
        const response = await request.get(listening);
        expect(response.ok()).toBeTruthy();
        expect(await response.text()).toContain("Drive");
        await screen.display(version, display, { start: 3, animate: true, pace: 380 });
        await screen.focus(3, 3, 1180);
        await screen.focus(4, 5, 1540);
        await wait(600);
      } finally {
        clearTimeout(timer);
        if (server.exitCode === null && server.signalCode === null) server.kill("SIGTERM");
        await stopped;
      }
    },
  );
});
