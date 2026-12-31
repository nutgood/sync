import { existsSync } from "node:fs";
import { join } from "node:path";
import { credentials, expect, Instance, openSetup, register, test } from "./fixtures";
import { add, button, dialog, field, open, signOut, sync } from "./actions";

test("offline migration, recovery, writes and restart on PostgreSQL", async ({ page, browser }) => {
  const file = process.env.DRIVE_TEST_MIGRATION_URL_FILE;
  test.skip(!file, "Set DRIVE_TEST_MIGRATION_URL_FILE to an empty disposable PostgreSQL database");
  const drive = new Instance();
  try {
    await drive.start();
    const key = await register(page, drive.setup);
    await add(page, "snapshot.txt", "Before migration");
    await sync(page);
    const invite = drive.invite();
    await signOut(page);
    await drive.stop();

    drive.environment = { FSYNC_DATABASE_URL_FILE: file };
    await expect(drive.start(false)).rejects.toThrow(/migrate-postgres/);
    drive.migratePostgres();
    expect(existsSync(join(drive.data, "postgres-volume"))).toBe(true);
    await drive.start(false);

    // Another browser has no cached keys or files. It needs all the original
    // server-side state, the recovery key and the unchanged local issuer.
    const fresh = await browser.newPage();
    await openSetup(fresh, drive.origin);
    await credentials(fresh, "robin", false, "After migration");
    await button(fresh, "Pair with another device").click();
    await button(fresh, "Use recovery key instead").click();
    await field(fresh, "Recovery key").fill(key);
    await button(fresh, "Recover access").click();
    await open(fresh, "snapshot.txt").click();
    await expect(dialog(fresh).locator("pre")).toHaveText("Before migration");
    await button(fresh, "Close").click();
    await add(fresh, "second.txt", "Written on Postgres");
    await sync(fresh);
    await fresh.close();

    const guest = await browser.newPage();
    await register(guest, invite, "azure");
    await guest.close();
    await drive.stop();
    drive.environment = {};
    await expect(drive.start(false)).rejects.toThrow(/uses PostgreSQL/);
    drive.environment = { FSYNC_DATABASE_URL_FILE: file };
    await drive.start(false);
    await openSetup(page, drive.origin);
    await credentials(page, "robin", false);
    await open(page, "second.txt").click();
    await expect(dialog(page).locator("pre")).toHaveText("Written on Postgres");
    expect(drive.invite().startsWith(drive.origin + "/#setup=")).toBe(true);
    const wrong = new Instance([], drive.environment);
    try { await expect(wrong.start()).rejects.toThrow(/do not match/); }
    finally { await wrong.cleanup(); }
  } finally { await drive.cleanup(); }
});
