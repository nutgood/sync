// Run with a single Playwright worker. Each case uses its own server and
// temporary PostgreSQL cluster. No existing database URL is accepted.
import { appendFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { add } from "./actions";
import { test, expect, register } from "./fixtures";
import { transferHost } from "./benchmark/host";
import { openDevices } from "./benchmark/sdk";
import { writeDatabase } from "./benchmark/write-db";

const enabled = process.env.DRIVE_WRITE_BUDGET === "1";
const samples = Number(process.env.DRIVE_WRITE_SAMPLES ?? 3);
if (enabled && (!Number.isSafeInteger(samples) || samples < 1 || samples > 50)) throw Error("Use 1 to 50 samples");
const out = process.env.DRIVE_WRITE_REPORT;
const body = "a".repeat(21);

type Link = Awaited<ReturnType<typeof transferHost>>["link"];
async function measure(db: ReturnType<typeof writeDatabase>, link: Link, name: string,
                       run: (trial: number) => Promise<void>) {
  const calls = link.countRequests();
  await delay(1100);
  for (let trial = 0; trial < samples; trial++) {
    calls.length = 0;
    const finish = db.observe();
    const start = performance.now();
    await run(trial);
    const elapsed = Math.round(performance.now() - start);
    // Include own-write echoes, quota refreshes and delayed storage checks.
    await delay(750);
    const stats = finish();
    const api = calls.filter(c=>!c.startsWith("OPTIONS "));
    const result = {name,trial,elapsed,server:db.version,api:api.length,preflights:calls.length-api.length,...stats,requests:api};
    console.log(JSON.stringify(result));
    if (out) appendFileSync(out,JSON.stringify(result)+"\n");
    expect(stats.transactions).toBeGreaterThan(0);
    expect(stats.writers).toBeGreaterThan(0);
    expect(stats.statements).toBeGreaterThan(0);
    expect(api.length).toBeGreaterThan(0);
  }
}

test("Drive upload on an established session", async ({page}) => {
  test.skip(!enabled, "Requires local PostgreSQL binaries");
  test.setTimeout(180_000);
  const db = writeDatabase();
  try {
    const host = await transferHost(db);
    try {
      await register(page,host.setup,"river");
      const upload = async (name:string) => {
        await add(page,name,body);
        await expect(page.locator("#sync-status")).toHaveText("Synced");
      };
      await upload("warm.txt");
      await measure(db, host.link, "drive", i => upload("test-"+i+".txt"));
    } finally { await host.cleanup(); }
  } finally { db.close(); }
});

test("browser SDK counter and independent writes on an established session", async ({page,browser}) => {
  test.skip(!enabled, "Requires local PostgreSQL binaries");
  const db = writeDatabase();
  test.setTimeout(300_000);
  const other = await browser.newPage();
  try {
    const host = await openDevices(page, other, db);
    try {
      // Keep live sync running on the writer. Check a second device outside
      // the budget so its fetches and decryption are counted separately.
      await other.evaluate(() => window.example.sync.close());
      await page.evaluate(async () => {
        const app = window.example;
        await app.loadLibrary(true);
        await app.db.execute("INSERT INTO tracks(id,title,plays) VALUES (1,'song',0)");
        await app.space.flush();
      });
      const idle = async () => expect.poll(() => page.evaluate(async () =>
        (await window.example.space.pending()).length), {intervals:[5,10,20,50]}).toBe(0);
      await measure(db, host.link, "counter", async () => {
        await page.evaluate(async () => { await window.example.db.execute("UPDATE tracks SET plays=plays+1 WHERE id=1"); });
        await idle();
      });
      for (const count of [1, 8]) {
        await measure(db, host.link, "put-"+count, async trial => {
          await page.evaluate(async ({count,trial,body}) => {
            const {space} = window.example;
            await Promise.all(Array.from({length:count}, (_,i) =>
              space.put("/f-"+count+"-"+trial+"-"+i+".txt",new Blob([body]))));
            await space.flush();
          },{count,trial,body});
        });
      }
      await host.reopen(other);
      expect(await other.evaluate(async () => {
        const app = window.example;
        await app.sync.flush();
        await app.loadLibrary();
        await app.db.refresh();
        return (await app.db.query("SELECT plays FROM tracks WHERE id=1")).rows;
      })).toEqual([[samples]]);
    } finally { await host.cleanup(); }
  } finally { await other.close(); db.close(); }
});
