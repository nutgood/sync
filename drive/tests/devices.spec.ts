import { recoveryFile } from "../src/recovery";
import { randomBytes, randomUUID } from "node:crypto";
import { cp, readFile, readdir } from "node:fs/promises";
import { join } from "node:path";
import { readableHome, inspectWorker, credentials, diagnose, expect, Instance, openSetup, password, register, shortLogin, test } from "./fixtures";
import { action, add, button, bytes, dialog, edit, field, heading, open, pair, screenshot, signOut, sync } from "./actions";

test("paired profiles sync live, detect a stale edit and revoke a device",async ({drive,page,browser}) => {
  diagnose(page);
  await register(page,drive.setup);
  const other = await browser.newPage();
  diagnose(other);
  const name = "live.txt";
  await add(page,name,"first");
  await pair(page,other,drive.origin);
  await expect(open(other,name)).toBeVisible();
  await open(other,name).click();
  await button(other,"Edit").click();
  await other.getByRole("textbox",{name:"Contents"}).fill("unsaved text");
  await edit(page,name,"new version on the first browser");
  // Do not press Sync here. WebSocket updates must arrive while editing.
  await expect(other.locator(".text-mini")).toContainText("new version on the first browser");
  await button(other,"Save version").click();
  await expect(dialog(other).getByRole("alert")).toContainText(/reopen|changed/i);
  await button(other,"Save a copy").click();
  await button(other,"Create file").click();
  await expect(open(page,"Copy of " + name)).toBeVisible();
  expect((await bytes(page,() => action(page,"Copy of " + name,"Download"))).data.toString()).toBe("unsaved text");
  await button(page,"Devices").click();
  await expect(dialog(page)).toContainText("Second browser");
  await button(page,"Remove").click();
  await button(page,"Remove device").click();
  await expect(dialog(page)).not.toContainText("Second browser");
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  await button(page,"Close").click();
  await add(page,"after.txt","new secret");
  await other.reload();
  await credentials(other,"robin",false);
  await expect(heading(other,"This browser was removed")).toBeVisible();
  await expect(open(other,"after.txt")).toHaveCount(0);
  await button(other,"Clear removed device data").click();
  await expect(button(other,"Sign in")).toBeVisible();
  await pair(page,other,drive.origin);
  await expect(open(other,"after.txt")).toBeVisible();
  await add(other,"fresh.txt","fresh device sequence");
  await expect(open(page,"fresh.txt")).toBeVisible();
  await other.close();
});

test("server restart, checkpoint and recovery in a fresh browser",async ({drive,page,browser}) => {
  diagnose(page);
  const key = await register(page,drive.setup);
  const name = "restore me.txt";
  const body = "browser recovery " + randomUUID();
  await add(page,name,body);
  await button(page,"Sync details").click();
  await button(page,"Create checkpoint").click();
  // The upload can still have its own activity row while the checkpoint
  // is being signed. Wait for the signed revision and the empty outbox.
  await expect(dialog(page).locator(".activity-row strong").filter({hasText:/^Revision [1-9]\d*$/})).toBeVisible();
  await expect(dialog(page)).toContainText("No pending changes");
  await screenshot(page,"checkpoint");
  await button(page,"Close").click();
  await signOut(page);
  await drive.stop();
  await drive.start();

  const fresh = await browser.newPage();
  diagnose(fresh);
  await openSetup(fresh,drive.origin);
  await credentials(fresh,"robin",false,"Recovered browser");
  await button(fresh,"Use recovery key").click();
  await screenshot(fresh,"recover");
  await field(fresh,"Recovery key").fill("FSMK1-TEST");
  await button(fresh,"Recover access").click();
  await expect(fresh.getByRole("alert")).toBeVisible();
  await fresh.getByRole("textbox",{name:"Recovery key"}).fill(recoveryFile(key).replaceAll("\n","\r\n"));
  await button(fresh,"Recover access").click();
  await expect(open(fresh,name)).toBeVisible();
  expect((await bytes(fresh,() => action(fresh,name,"Download"))).data.toString()).toBe(body);
  await button(fresh,"Devices").click();
  await expect(dialog(fresh)).toContainText("Home");
  await expect(dialog(fresh)).toContainText("Recovered browser");
  await fresh.close();
});

test("a stopped server backup keeps its identity and data at a new browser origin",async ({drive,page,browser}) => {
  const key = await register(page,drive.setup,"riley");
  const payload = randomBytes(1_250_000);
  await add(page,"negative.bin",payload,"application/octet-stream");
  await sync(page);
  await signOut(page);
  await drive.stop();

  // Start the restored server on the original socket with a different public
  // hostname. No data or relative file path can depend on the original tree.
  const alias = "http://LOCALHOST:"+new URL(drive.origin).port;
  const restored = new Instance(["--url",alias]);
  restored.origin = drive.origin;
  const fresh = await browser.newPage();
  try {
    await cp(drive.data,restored.data,{recursive:true});
    await drive.cleanup(); // The fixture owns only a temporary test directory.
    await restored.start();
    await expect.poll(() => restored.diagnostics).toContain("public URL changed");
    expect(restored.origin).toBe(alias.toLowerCase());
    expect(new URL(restored.invite()).origin).toBe(restored.origin);
    await fresh.goto(restored.origin);
    await credentials(fresh,"riley",false,"Restored browser");
    await button(fresh,"Use recovery key").click();
    await field(fresh,"Recovery key").fill(key);
    await button(fresh,"Recover access").click();
    await expect(open(fresh,"negative.bin")).toBeVisible();
    const saved = await bytes(fresh,() => action(fresh,"negative.bin","Download"));
    expect(saved.data.equals(payload)).toBe(true);
  } finally {
    await fresh.close();
    await restored.cleanup();
  }
});

test("file visibility follows the profile and credentials stay out of requests, disk and raw browser storage", async ({drive,page,context}) => {
  await inspectWorker(page);
  const name = "not-public-" + randomUUID() + ".txt";
  const body = "confidential-" + randomUUID();
  const requests: Buffer[] = [];
  context.on("request",req => {
    requests.push(Buffer.from(req.url().split("#")[0]), Buffer.from(JSON.stringify(req.headers())));
    const data = req.postDataBuffer();
    if (data) requests.push(data);
  });
  const key = await register(page,drive.setup);
  await add(page,name,body);
  await sync(page);
  const markers = [name,body,password,key];
  expect(requests.some(b => b.includes("/v1/"))).toBe(true);
  for (const marker of markers) {
    expect(requests.some(b => b.includes(marker))).toBe(readableHome && (marker === name || marker === body));
  }
  const stored = await page.evaluate(async markers => {
    const databases = await indexedDB.databases();
    const enc = new TextEncoder();
    const all = markers.flatMap(s => [s, Array.from(enc.encode(s),x => x.toString(16).padStart(2,"0")).join("")]);
    let count = 0;
    const clean = (s: string) => all.every(m => !s.includes(m));
    for (const {name} of databases) {
      if (!name || !clean(name)) return false;
      const db = await new Promise<IDBDatabase>((resolve,reject) => {
        const r = indexedDB.open(name);
        r.onsuccess = () => resolve(r.result);
        r.onerror = () => reject(r.error);
      });
      for (const table of db.objectStoreNames) {
        const rows = await new Promise<boolean>((resolve,reject) => {
          const r = db.transaction(table).objectStore(table).openCursor();
          r.onsuccess = () => {
            const row = r.result;
            if (!row) { resolve(true); return; }
            count++;
            const data = table==="blobs" && row.value?.version===2 ? row.value.ciphertext : row.value;
            const value = data instanceof Uint8Array ? new TextDecoder().decode(data) : JSON.stringify(data);
            if (!clean(String(row.key)) || !clean(value)) { resolve(false); return; }
            row.continue();
          };
          r.onerror = () => reject(r.error);
        });
        if (!rows) return false;
      }
      db.close();
    }
    return count > 6;
  },markers);
  expect(stored).toBe(true);
  await signOut(page);
  await drive.stop();
  const disk = await readdir(drive.data,{recursive:true,withFileTypes:true});
  let total = 0;
  const seen = new Set<string>();
  for (const file of disk) {
    if (!file.isFile()) continue;
    const data = await readFile(join(file.parentPath,file.name));
    total += data.length;
    for (const marker of markers) {
      if (data.includes(marker)) seen.add(marker);
      expect(file.name.includes(marker)).toBe(false);
    }
  }
  expect(seen).toEqual(new Set(readableHome ? [name,body] : []));
  expect(total).toBeGreaterThan(1024);
});

test("removal after login expiry locks an open editor and preserves local uploads for export",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await add(page,"plans.txt","synced");
  await sync(page);
  const other = await browser.newPage({viewport:{width:1440,height:920}});
  const pending = randomBytes(700_000);
  let resume!: () => void;
  const gate = new Promise<void>(done => resume = done);
  try {
    await inspectWorker(other);
    await pair(page,other,drive.origin);
    await signOut(other);
    const login = await shortLogin(other.context());
    await other.reload();
    await credentials(other,"robin",false);
    await expect(open(other,"plans.txt")).toBeVisible();
    await login.waitForExpiry();
    let stalled = false;
    await other.context().route("**/chunks?reservation=*",async route => {
      stalled = true;
      await gate;
      await route.continue();
    });
    await add(other,"unpublished.bin",pending,"application/octet-stream");
    await expect.poll(() => stalled).toBe(true);
    await open(other,"plans.txt").click();
    await button(other,"Edit").click();
    await field(other,"Contents").fill("last edits before removal");
    await button(page,"Devices").click();
    await button(page,"Remove").click();
    await button(page,"Remove device").click();
    await expect(dialog(page)).not.toContainText("Second browser");
    resume();
    await button(page,"Close").click();

    await expect(heading(other,"Save your draft")).toBeVisible({timeout:30000});
    await expect(other.getByRole("alert")).toContainText("server rejected this device");
    await expect(heading(other,"My drive")).toHaveCount(0);
    const draft = await bytes(other,() => button(other,"Download draft").click());
    expect(draft.data.toString()).toBe("last edits before removal");
    await button(other,"Return to sign in").click();
    await button(other,"Clear draft").click();
    await credentials(other,"robin",false);
    await expect(heading(other,"This browser was removed")).toBeVisible();
    await expect(button(other,"Export")).toBeEnabled();

    // The confirmed removal has now erased the old identity. Reopen to
    // verify that export only needs local, password-encrypted upload records.
    await other.reload();
    await credentials(other,"robin",false);
    await expect(heading(other,"This browser was removed")).toBeVisible();
    await expect(open(other,"plans.txt")).toHaveCount(0);
    await expect(button(other,"Export")).toBeEnabled();
    await screenshot(other,"removed");
    await button(other,"Clear removed device data").click();
    await button(other,"Keep local data").click();
    const result = await bytes(other,() => button(other,"Export").click());
    expect(result.name).toBe("unpublished.bin");
    expect(result.data.equals(pending)).toBe(true);
    await button(other,"Clear removed device data").click();
    await button(other,"Discard and clear").click();
    await expect(button(other,"Sign in")).toBeVisible();
    await expect(open(page,"unpublished.bin")).toHaveCount(0);
  } finally { resume(); await other.close(); }
});
