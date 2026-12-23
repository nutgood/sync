import { createHash, randomBytes } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { add, button, bytes, dialog, field, heading, open, pair, sync } from "../tests/actions";
import { expect, inspectWorker, register, shortLogin, test } from "../tests/fixtures";
import { both, chapter, close, enter, more, point, prepare, profile, tap, type, wait } from "./film";
import { board, ConsoleView } from "./slate";

const transfer = chapter(2, "Files and folders");
const recovery = chapter(3, "Devices and recovery");

test("02 · Preserve a pending transfer and retry a streamed save", async ({
  page,
  drive,
  context,
  browser,
}, info) => {
  await prepare(page);
  await inspectWorker(page);
  await register(page, drive.setup, "casey");
  await add(page, "Field notes.txt", "Data from the water level recorder.");
  await sync(page);
  const name = "Recorder data.bin";
  const source = randomBytes(65 * 1024 * 1024 + 117);
  const file = info.outputPath(name);
  await writeFile(file, source);

  // Hold the first chunk request after staging, without changing the body.
  let release!: () => void;
  const gate = new Promise<void>((done) => (release = done));
  let waiting = false;
  await context.route("**/chunks?reservation=*", async (route) => {
    waiting = true;
    await gate;
    await route.continue();
  });
  let size = 0;
  try {
    await transfer(
      17,
      "Pause a large upload",
      "We’ve paused chunk uploads for this test. The laptop stages a sixty-five mebibyte file locally. Open Sync details to see the pending write.",
      page,
      async () => {
        await point(button(page, "Upload"));
        await field(page, "Select files to upload").setInputFiles(file);
        await expect(open(page, name)).toBeVisible({ timeout: 60_000 });
        await expect.poll(() => waiting).toBe(true);
        await tap(page, "Sync details");
        await expect(button(page, "Export")).toBeEnabled();
        await wait(740);
      },
    );
    await transfer(
      18,
      "Save a pending file",
      "Export a copy before the upload finishes. The downloaded bytes match the original. Now release the request and watch the queue clear.",
      page,
      async () => {
        const saved = await bytes(page, () => tap(page, "Export"), 60_000);
        expect(saved.name).toBe(name);
        expect(saved.data.equals(source)).toBe(true);
        size = saved.data.length;
        await wait(610);
        release();
        await expect(dialog(page)).toContainText("No pending changes", { timeout: 60_000 });
        await wait(970);
        await close(page);
      },
    );
  } finally {
    release();
  }

  // Supply a private test destination for the operating system picker. The
  // browser owns the file stream, atomic replacement and final result.
  const next = await profile(browser, "wide");
  try {
    await inspectWorker(next);
    await pair(page, next, drive.origin, "casey", "Second browser");
    await expect(open(next, name)).toBeVisible();
    const reads = "**/chunks/read";
    const existing = "Prior download";
    await next.evaluate(
      async ({ name, existing }) => {
        const root = await navigator.storage.getDirectory();
        const handle = await root.getFileHandle(name, { create: true });
        const stream = await handle.createWritable();
        await stream.write(existing);
        await stream.close();
        Object.defineProperty(window, "showSaveFilePicker", {
          value: async ({ suggestedName }: { suggestedName: string }) => root.getFileHandle(suggestedName),
        });
      },
      { name, existing },
    );
    let count = 0;
    await next.context().route(reads, (route) => (++count <= 2 ? route.continue() : route.abort()));
    let originalIntact = false;
    await transfer(
      19,
      "Interrupt a download",
      "The second device streams into a test destination in the browser. Cut the connection after two groups of chunks. The previous file stays intact.",
      next,
      async () => {
        await more(next, name, "Download");
        await expect(next.getByRole("alert")).toContainText(/connection|interrupted|offline/i, {
          timeout: 30_000,
        });
        expect(count).toBeGreaterThan(2);
        originalIntact = await next.evaluate(
          async ({ name, existing }) => {
            const folder = await navigator.storage.getDirectory();
            const old = await (await folder.getFileHandle(name)).getFile();
            return (await old.text()) === existing;
          },
          { name, existing },
        );
        expect(originalIntact).toBe(true);
        await wait(1330);
      },
    );
    await next.context().unroute(reads);
    await transfer(
      20,
      "Retry the streamed save",
      "Restore the connection and retry. The client checks the encrypted chunks and waits for the browser to finish writing the file.",
      next,
      async () => {
        await tap(next, "Dismiss error");
        await more(next, name, "Download");
        await expect(next.locator(".transfer")).toHaveCount(0, { timeout: 60_000 });
        await expect(next.getByRole("alert")).toHaveCount(0);
        await wait(820);
      },
    );

    const saved = await next.evaluate(async (name) => {
      const folder = await navigator.storage.getDirectory();
      const file = await (await folder.getFileHandle(name)).getFile();
      const digest = await crypto.subtle.digest("SHA-256", await file.arrayBuffer());
      return { size: file.size, digest: [...new Uint8Array(digest)] };
    }, name);
    const expected = createHash("sha256").update(source).digest();
    const actual = Buffer.from(saved.digest);
    expect(actual.equals(expected)).toBe(true);
    expect(saved.size).toBe(source.length);
    const stats = await browser.newPage({ viewport: { width: 1800, height: 900 } });
    const terminal = new ConsoleView(stats);
    await terminal.open("Transfer checks", "Playwright   /   Two browsers");
    const fingerprint = (bytes: Buffer) => bytes.toString("hex").slice(0, 24) + "…";
    const length = (n: number) => n.toLocaleString("en-US").padStart(15) + " bytes";
    await transfer(
      21,
      "Verify the saved bytes",
      "The lengths match. We also compare the full digests. That checks the complete file, down to the final hundred and seventeen bytes.",
      board(stats),
      async () => {
        await terminal.display(
          "",
          [
            "Drive   /   " + name,
            "",
            "  Laptop source       " + length(source.length),
            "  Local export        " + length(size),
            "  Second browser      " + length(saved.size),
            "",
            "  SHA-256    original        " + fingerprint(expected),
            "  SHA-256    downloaded      " + fingerprint(actual),
            "",
            "PASS   Local export matches every byte",
            "PASS   Interrupted save kept the existing file",
            "PASS   Retried download matches the complete SHA-256 digest",
          ],
          { animate: true, pace: 175 },
        );
        await terminal.focus(2, 4, 950);
        await terminal.focus(6, 7, 940);
        await terminal.focus(9, 11, 1140);
      },
    );
    await stats.close();
  } finally {
    await next.close();
  }
});

test("03 · Two tabs share one local writer", async ({ drive, context, page }) => {
  await prepare(page);
  await register(page, drive.setup, "taylor");
  const name = "Crossing.txt";
  await add(page, name, "Launch at seven.");
  await sync(page);
  const second = await context.newPage();
  try {
    await prepare(second);
    await second.goto(drive.origin);
    await expect(open(second, name)).toBeVisible();
    await recovery(
      10,
      "Two tabs in one profile",
      "Open the file in a second tab. Both tabs use one local writer. Refresh the first tab and the other keeps its place.",
      both(page, second, "First tab", "Second tab"),
      async () => {
        await enter(second, name);
        await expect(dialog(second)).toContainText("Launch at seven.");
        await wait(960);
        await page.reload();
        await expect(open(page, name)).toBeVisible();
        await expect(dialog(second)).toContainText("Launch at seven.");
        await wait(1200);
      },
    );
  } finally {
    await second.close();
  }
});

test("03 · Session renewal and draft rescue", async ({ drive, context, page }) => {
  await prepare(page);
  await inspectWorker(page);
  await page.addInitScript(() => {
    const Base = window.Worker;
    window.Worker = class extends Base {
      constructor(...args: ConstructorParameters<typeof Worker>) {
        super(...args);
        window.addEventListener("test-worker-failure", () => this.dispatchEvent(new Event("error")), {
          once: true,
        });
      }
    };
  });
  const login = await shortLogin(context);
  await register(page, drive.setup, "taylor");
  const name = "Crossing.txt";
  await add(page, name, "Launch at seven.");
  await sync(page);
  const draft = "Launch at eight. Wait for the tide.";
  await recovery(
    11,
    "Keep editing through expiry",
    "Open a note. We’ve shortened the login lifetime and will simulate one expired session. The draft stays in the editor.",
    page,
    async () => {
      await enter(page, name);
      await tap(page, "Edit");
      await type(page, "Contents", draft, 64);
    },
  );
  await login.waitForExpiry();
  const logins = login.count();
  let expired = false,
    challenged = false;
  await context.route("**/v1/**", async (route) => {
    const req = route.request();
    if (!expired && req.headers()["fsync-mac"]) {
      expired = true;
      return route.fulfill({ status: 401, body: "" });
    }
    if (req.method() === "POST" && new URL(req.url()).pathname.endsWith("/v1/sessions"))
      challenged = req.postDataJSON().id_token == null;
    await route.continue();
  });
  await recovery(
    12,
    "Renew on this device",
    "The unlocked device answers a fresh challenge without another password prompt. Save the new version and reopen the file to verify the change.",
    page,
    async () => {
      await page.evaluate(() => window.dispatchEvent(new Event("online")));
      await expect.poll(() => expired && challenged).toBe(true);
      await expect(field(page, "Contents")).toHaveValue(draft);
      await tap(page, "Save version");
      await expect(dialog(page)).toHaveCount(0);
      await sync(page);
      expect(login.count()).toBe(logins);
      await enter(page, name);
      await expect(dialog(page)).toContainText(draft);
      await wait(1020);
    },
  );

  const last = "Launch at eight. Bring the spare oars.";
  await recovery(
    13,
    "An unsaved draft",
    "Now simulate a worker failure while typing. Drive locks the local copy and offers to rescue the unsaved text.",
    page,
    async () => {
      await tap(page, "Edit");
      await type(page, "Contents", last, 58);
      await page.evaluate(() => window.dispatchEvent(new Event("test-worker-failure")));
      await expect(heading(page, "Save your draft")).toBeVisible();
      await expect(heading(page, "My drive")).toHaveCount(0);
      await wait(930);
    },
  );
  await recovery(
    14,
    "Download before clearing",
    "Download the draft as a local text file. We check its contents before clearing the copy on screen and returning to sign-in.",
    page,
    async () => {
      const file = await bytes(page, () => tap(page, "Download draft"));
      expect(file.name).toBe(name);
      expect(file.data.toString()).toBe(last);
      await tap(page, "Return to sign in", 850);
      await tap(page, "Clear draft");
      await expect(button(page, "Sign in")).toBeEnabled();
      await wait(1020);
    },
  );
});
