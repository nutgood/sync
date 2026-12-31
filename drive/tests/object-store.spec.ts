// This integration test needs a fresh, disposable database and S3 prefix.
// It discards both local scratch directories to prove that a fresh process
// and browser can recover encrypted files from remote storage alone.
import { randomBytes } from "node:crypto";
import { existsSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { add, button, bytes, createLink, field, heading, screenshot, sync } from "./actions";
import { expect, Instance, openAdmin, openLink, register, test } from "./fixtures";

test("PostgreSQL and S3 survive complete replacement of the API pod", async ({ page, browser, request }) => {
  const database = process.env.DRIVE_TEST_OBJECT_DATABASE_FILE;
  test.skip(!database, "Set DRIVE_TEST_OBJECT_DATABASE_FILE and FSYNC_TEST_S3_* for a new installation");
  const env: NodeJS.ProcessEnv = { FSYNC_DATABASE_URL_FILE: database };
  for (const [key, value] of Object.entries(process.env)) {
    if (key.startsWith("FSYNC_TEST_S3_")) env[key.replace("FSYNC_TEST_", "FSYNC_")] = value;
  }
  if (!env.FSYNC_S3_BUCKET || !env.FSYNC_S3_PREFIX) throw new Error("Supply a dedicated bucket and prefix");
  const first = new Instance([], env);
  const next = new Instance([], env);
  try {
    const operator = randomBytes(32).toString("hex");
    const file = join(first.data, "operator");
    writeFileSync(file, operator, { mode: 0o600 });
    first.environment = { ...env, FSYNC_ADMIN_TOKEN_FILE: file };
    await first.start();
    await register(page, first.setup);
    const original = randomBytes(5 * 1024 * 1024 + 137);
    const name = "From object storage.bin";
    await add(page, name, original, "application/octet-stream");
    await sync(page);
    const link = await createLink(page, name);
    expect(existsSync(join(first.data, "blobs"))).toBe(false);
    expect(existsSync(join(first.data, "meta.sqlite3"))).toBe(false);
    await page.close();

    const admin = await browser.newPage();
    await openAdmin(admin, first.origin);
    await field(admin, "Administrator key").fill(operator);
    await button(admin, "Sign in to admin").click();
    await expect(heading(admin, "Overview")).toBeVisible();
    const storage = admin.waitForResponse(r => r.url().endsWith("/admin/api/storage"));
    await admin.getByRole("navigation").getByRole("link", { name: "Instance" }).click();
    const sample = await (await storage).json();
    expect(sample.volume).toBeNull();
    expect(sample.cleanup).toHaveProperty("next");
    await expect(heading(admin, "Object storage")).toBeVisible();
    await expect(admin.getByText(env.FSYNC_S3_BUCKET + "/" + env.FSYNC_S3_PREFIX)).toBeVisible();
    await expect(heading(admin, "File volume")).toHaveCount(0);
    await expect(admin.getByText("Writable")).toBeVisible();
    await screenshot(admin, "object-storage");
    await admin.close();
    await first.cleanup();

    next.origin = first.origin;
    next.environment = { ...env, FSYNC_S3_PREFIX: env.FSYNC_S3_PREFIX + "-wrong" };
    await expect(next.start(false)).rejects.toThrow(/do not match/);
    next.environment = env;
    await next.start(false);
    expect((await request.get(next.origin + "/readyz")).status()).toBe(200);
    const guest = await browser.newPage();
    await openLink(guest,link);
    const result = await bytes(guest, () => button(guest, "Download").click());
    expect(result.name).toBe(name);
    expect(result.data.equals(original)).toBe(true);
    await guest.close();
  } finally {
    await first.cleanup();
    await next.cleanup();
  }
});
