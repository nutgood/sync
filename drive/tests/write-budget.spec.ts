// Run with a single Playwright worker. Each case uses its own server and
// temporary PostgreSQL cluster. No existing database URL is accepted.
import { appendFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";
import { field } from "./actions";
import { profiles, type Profile } from "./benchmark/link";
import { test, expect, register } from "./fixtures";
import { transferHost } from "./benchmark/host";
import { openDevices } from "./benchmark/sdk";
import { countDatabaseWork, writeDatabase } from "./benchmark/write-db";

test("transaction counter includes rollback, retries and implicit transactions per connection", () => {
  const stats = countDatabaseWork([
    "fsync-v5 101 LOG:  statement: START TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    "fsync-v5 102 LOG:  statement: BEGIN READ ONLY",
    "fsync-v5 101 LOG:  execute s3: UPDATE fsync_kv SET v=$1",
    "fsync-v5 102 LOG:  execute s2: SELECT k FROM fsync_kv",
    "fsync-v5 101 LOG:  statement: ROLLBACK",
    "fsync-v5 101 LOG:  statement: BEGIN",
    "fsync-v5 101 LOG:  execute s3: UPDATE fsync_kv SET v=$1",
    "fsync-v5 101 LOG:  statement: COMMIT",
    "fsync-v5 102 LOG:  statement: COMMIT",
    "fsync-v5 102 LOG:  statement: SELECT 1",
    "fsync-v5 102 LOG:  statement: DELETE FROM fsync_kv",
    "postgres 103 LOG:  statement: SELECT 1",
  ].join("\n"));
  expect(stats).toEqual({transactions:5,writers:3,statements:5});
});

// The launcher and CI always use "1". The recorder also works with
// older builds that lack compact commits and the usage event.
const enforce = process.env.DRIVE_WRITE_BUDGET === "1";
const enabled = enforce || process.env.DRIVE_WRITE_BUDGET === "record";
const samples = Number(process.env.DRIVE_WRITE_SAMPLES ?? 5);
if (enabled && (!Number.isSafeInteger(samples) || samples < 1 || samples > 50)) throw Error("Use 1 to 50 samples");
const out = process.env.DRIVE_WRITE_REPORT;
const body = "a".repeat(21);
const profile = (process.env.DRIVE_WRITE_PROFILE || "local") as Profile;
if (enabled && !Object.hasOwn(profiles, profile)) throw Error("Unknown DRIVE_WRITE_PROFILE");

// Measure in a real browser. Network and UI timings are for reports only.
// Count every attempt, including retries, in the database and on the wire.
function checkBudget(name: string, api: string[], preflights: number,
                     stats: {transactions:number;writers:number;statements:number}) {
  const metadata = name === "counter";
  const transactions = metadata ? 1 : 2;
  expect(api).toEqual(["POST /v1/spaces/:id/commit"]);
  expect(preflights).toBe(0);
  expect(stats.writers).toBeGreaterThanOrEqual(transactions);
  // Periodic maintenance scans can overlap the observation window.
  // The median also has to meet the exact per-operation limit.
  expect(stats.transactions).toBeLessThanOrEqual(transactions + 3);
  expect(stats.statements).toBeGreaterThan(0);
  expect(stats.statements).toBeLessThanOrEqual(metadata ? 22 : 38);
}

type Link = Awaited<ReturnType<typeof transferHost>>["link"];
async function measure(db: ReturnType<typeof writeDatabase>, link: Link, name: string,
                       run: (trial: number) => Promise<void>) {
  link.profile(profile);
  const calls = link.countRequests();
  const observations: number[] = [];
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
    const result = {name,profile,trial,elapsed,server:db.version,api:api.length,preflights:calls.length-api.length,...stats,requests:api};
    console.log(JSON.stringify(result));
    if (out) appendFileSync(out,JSON.stringify(result)+"\n");
    if (enforce) checkBudget(name, api, result.preflights, stats);
    else {
      expect(api.length).toBeGreaterThan(0);
      expect(stats.writers).toBeGreaterThan(0);
    }
    observations.push(stats.transactions);
  }
  observations.sort((a,b) => a-b);
  if (enforce) expect(observations[Math.floor(samples/2)]).toBeLessThanOrEqual(name === "counter" ? 1 : 2);
}

test("Drive upload on an established session", async ({page}) => {
  test.skip(!enabled, "Requires local PostgreSQL binaries");
  test.setTimeout(180_000);
  const db = writeDatabase();
  try {
    const host = await transferHost(db);
    try {
      await register(page,host.setup,"river");
      expect(host.deployment).toBe("split");
      const storage = page.getByRole("progressbar", {name:"Storage used"});
      const used = () => storage.evaluate(element => (element as HTMLProgressElement).value);
      const upload = async (name:string, count=1) => {
        // Use a real file input. Wait on the DOM each animation frame so
        // Playwright's assertion polling does not dominate a small write.
        const files = Array.from({length:count}, (_,i) => ({
          name: i ? name.replace(".txt", "-"+i+".txt") : name,
          mimeType:"text/plain",
          buffer:Buffer.from(count === 1 ? body : String(i).padEnd(body.length, ".")),
        }));
        await field(page, "Select files to upload").setInputFiles(files);
        await page.waitForFunction(names =>
          !document.querySelector(".transfer") &&
          document.querySelector("#sync-status")?.textContent?.trim() === "Synced" &&
          names.every(name => document.querySelector('[aria-label="Open ' + name + '"]')),
          files.map(file => file.name));
      };
      await upload("warm.txt");
      await expect(storage).toBeVisible();
      let previous = await used();
      for (const count of [1, 8]) {
        await measure(db, host.link, count === 1 ? "drive" : "drive-8", async i => {
          // Keep the new row within the first screen even for long runs.
          const name = count === 1 ? "test-"+i+".txt" : "batch-"+(100-i)+".txt";
          await upload(name, count);
          await expect.poll(used,{intervals:[5,10,20]}).toBeGreaterThan(previous);
          previous = await used();
        });
      }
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
            await Promise.all(Array.from({length:count}, (_,i) => {
              const name = "/f-"+count+"-"+trial+"-"+i+".txt";
              return space.put(name, new Blob([name.padEnd(body.length,".")]));
            }));
            await space.flush();
          },{count,trial,body});
        });
      }
      if (enforce) {
        // One account snapshot per verified group. Correlate the event to
        // its individual file receipts without issuing a quota request.
        const latest = await page.evaluate(() => {
          const { events, space } = window.example;
          const update = events.findLast(e => e.type === "usage" && e.space === space.id);
          if (update?.type !== "usage") return null;
          const files = events.filter(e =>
            e.type === "committed" && e.space === space.id && e.seq === update.seq).length;
          return { files, account:update.account };
        });
        expect(latest?.files).toBe(8);
        expect(latest?.account.used).toMatch(/^[1-9][0-9]*$/);
        expect(latest?.account.reserved).toBe("0");
      }
      await host.reopen(other);
      expect(await other.evaluate(async () => {
        const app = window.example;
        await app.sync.flush();
        await app.loadLibrary();
        await app.db.refresh();
        return (await app.db.query("SELECT plays FROM tracks WHERE id=1")).rows;
      })).toEqual([[samples]]);
      await other.evaluate(async ({samples,length}) => {
        for (const count of [1,8]) for (let t=0; t<samples; t++) for (let i=0; i<count; i++) {
          const name = "/f-"+count+"-"+t+"-"+i+".txt";
          const file = await window.example.space.read(name);
          if (await file.text() !== name.padEnd(length,".")) throw Error("Wrong content for "+name);
        }
      },{samples,length:body.length});
    } finally { await host.cleanup(); }
  } finally { await other.close(); db.close(); }
});
