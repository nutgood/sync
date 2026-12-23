// An opt-in end-to-end benchmark. Run with one Playwright worker.
// Never send a synthetic load to an existing Sync account or host.
import { createHash, randomBytes } from "node:crypto";
import { appendFile, open as file, mkdir, stat } from "node:fs/promises";
import { join, resolve } from "node:path";
import type { Page } from "@playwright/test";
import { expect, Instance, register } from "./fixtures";
import { test } from "./benchmark/devices";
import { action, field, pair } from "./actions";
import { benchmarkSave } from "./benchmark/save";
import { availablePort, profiles, type Profile, relay } from "./benchmark/link";

const env = process.env;
const blockSize = 4_000_000;
const timeout = 40 * 60 * 1000;

async function fingerprints(path:string, size:number, generate=false) {
  const write = generate && !(await stat(path).catch(() => null));
  const handle = await file(path, write ? "wx" : "r", 0o600);
  const hashes:string[] = [];
  try {
    for (let i=0; i<size; i+=blockSize) {
      const length = Math.min(blockSize,size-i);
      const buf = write ? randomBytes(length) : Buffer.allocUnsafe(length);
      if (write) await handle.writeFile(buf);
      else expect((await handle.read(buf,0,length,i)).bytesRead).toBe(length);
      hashes.push(createHash("sha256").update(buf).digest("hex"));
    }
    expect((await handle.stat()).size).toBe(size);
    return hashes;
  } finally { await handle.close(); }
}

// Replace only the OS save dialog. The browser writes to a real OPFS file.
// Hash after stopping the timer, in bounded blocks even at 1 GB.
async function receive(page:Page, name:string, size:number, expected:string[]) {
  const streaming = size > 64 * 1024 * 1024 && await page.evaluate(() =>
    typeof Reflect.get(window,"showSaveFilePicker") === "function");
  if (streaming) await page.evaluate(() => {
    Object.defineProperty(window,"showSaveFilePicker",{configurable:true,value:async ({suggestedName}:{suggestedName:string}) =>
      (await navigator.storage.getDirectory()).getFileHandle(suggestedName,{create:true})});
  });
  // Position the file before starting the menu-to-disk timer. A long run
  // eventually needs to scroll the list to reveal the next file.
  await page.getByRole("button",{name:"More actions for " + name,exact:true}).scrollIntoViewIfNeeded();
  await page.evaluate(() => new Promise<void>(done => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
  const start = performance.now();
  if (!streaming) {
    const d = await benchmarkSave(page,()=>action(page,name,"Download"),timeout);
    const path = await d.path();
    const ms = performance.now() - start;
    expect(await fingerprints(path,size)).toEqual(expected);
    await d.delete();
    return ms;
  }
  await action(page,name,"Download");
  await page.evaluate(async ({name,size}) => {
    const dir = await navigator.storage.getDirectory();
    for (;;) {
      const handle = await dir.getFileHandle(name).catch(() => null);
      if (handle && (await handle.getFile()).size === size) break;
      const error=document.querySelector(".notice.error");
      if (error) throw new Error("Save failed. "+error.textContent?.trim().slice(0,240));
      await new Promise(resolve=>setTimeout(resolve,30));
    }
  },{name,size});
  const ms = performance.now() - start;
  await expect(page.getByRole("alert")).toHaveCount(0);
  const hashes = await page.evaluate(async ({name,blockSize}) => {
    const root = await navigator.storage.getDirectory();
    const stored = await (await root.getFileHandle(name)).getFile();
    const result = [];
    for (let i=0;i<stored.size;i+=blockSize) {
      const hash = await crypto.subtle.digest("SHA-256",await stored.slice(i,i+blockSize).arrayBuffer());
      result.push(Array.from(new Uint8Array(hash),n=>n.toString(16).padStart(2,"0")).join(""));
    }
    // Closing the fresh context discards the complete private file system.
    return result;
  },{name,blockSize});
  expect(hashes).toEqual(expected);
  return ms;
}

// Let the reader reach full speed before taking the bandwidth away.
// Keep the same sockets and queued traffic during both switches.
function slowDownload(link:Awaited<ReturnType<typeof relay>>) {
  const start=link.down.bytes;
  const stats={slowedAt:0,restoredAt:0};
  let restore:NodeJS.Timeout|undefined;
  const watch=setInterval(()=>{
    if(link.down.bytes-start<70_000_000) return;
    clearInterval(watch);
    stats.slowedAt=link.down.bytes-start;
    link.profile("narrow");
    restore=setTimeout(()=>{
      stats.restoredAt=link.down.bytes-start;
      link.profile("fiber");
    },100_000);
  },8);
  return {stats,stop(){
    clearInterval(watch);
    clearTimeout(restore);
    link.profile("fiber");
  }};
}

const enabled = env.DRIVE_TRANSFER_BENCH === "1";
const slowdown = env.DRIVE_BENCH_SLOWDOWN === "1";
const networks = (env.DRIVE_BENCH_NETWORKS || "local,fiber,home,remote,mobile").split(",") as Profile[];
const sizes = (env.DRIVE_BENCH_MB || "1,10,100,1000").split(",").map(Number);
const repeat = Number(env.DRIVE_BENCH_REPEAT || 1);
const first = Number(env.DRIVE_BENCH_FIRST || 1);
for (const network of enabled ? networks : []) {
  test("verified cold transfer over " + network, async ({devices},info) => {
    const {page,peer,profile}=devices;
    if (!Object.hasOwn(profiles,network) || !Number.isSafeInteger(repeat) || repeat < 1 ||
      !Number.isSafeInteger(first) || first < 1 || !Number.isSafeInteger(first + repeat) ||
      sizes.some(s=>!Number.isSafeInteger(s)||s<1||s>1000)) throw new Error("Invalid benchmark selection");
    if (slowdown && (network!=="fiber" || sizes.some(size=>size<200))) {
      throw new Error("Run the slowdown test on fiber with files of at least 200 MB");
    }
    test.setTimeout(timeout * sizes.length * repeat);
    const directory = env.DRIVE_BENCH_FILES || info.outputPath("input");
    await mkdir(directory,{recursive:true});
    const port = await availablePort();
    const link = await relay(port);
    const settings:NodeJS.ProcessEnv = { DRIVE_PUBLIC_URL:link.origin };
    if (env.DRIVE_BENCH_DATABASE_FILE) settings.FSYNC_DATABASE_URL_FILE=env.DRIVE_BENCH_DATABASE_FILE;
    if (env.DRIVE_BENCH_S3 === "1") {
      for (const [key, value] of Object.entries(env)) {
        if (key.startsWith("FSYNC_TEST_S3_")) settings[key.replace("FSYNC_TEST_", "FSYNC_")] = value;
      }
      if (!settings.FSYNC_DATABASE_URL_FILE || !settings.FSYNC_S3_BUCKET ||
          !settings.FSYNC_S3_PREFIX?.replaceAll("/", "").trim()) {
        throw new Error("Supply a disposable benchmark database, test bucket and unique prefix");
      }
    }
    const root = env.DRIVE_BENCH_DATA_ROOT;
    if (root && !settings.FSYNC_DATABASE_URL_FILE) throw new Error("Use a disposable PostgreSQL database with an external storage root");
    const host = new Instance([],settings,root);
    host.origin = "http://127.0.0.1:" + port;
    try {
      await host.start(true,resolve(env.DRIVE_BENCH_WEB || "dist"));
      await register(page,host.setup,"river");
      await pair(page,peer,link.origin,"river");
      link.profile(network);
      for (let trial=first; trial<first+repeat; trial++) for (const mb of sizes) {
        const size = mb*1_000_000;
        const name = "bench-" + mb + "-" + trial + ".bin";
        const path = join(directory,name);
        const hashes = await fingerprints(path,size,true);
        console.log("Starting",network,mb,"MB",trial);
        // Measure user feedback separately from durability. The pending card
        // is deliberately not a file action and cannot satisfy observe().
        const feedback=await page.evaluateHandle(name=>{
          const clock={ms:null as number|null};
          document.addEventListener("change",()=>{
            const start=performance.now();
            const observer=new MutationObserver(()=>{
              if(!document.querySelector('[aria-label="Preparing '+name+'"], [aria-label="Open '+name+'"]')) return;
              observer.disconnect();
              clock.ms=Math.round(performance.now()-start);
            });
            observer.observe(document.body,{childList:true,subtree:true});
          },{once:true,capture:true});
          return clock;
        },name);
        const up = link.up.bytes;
        const start = performance.now();
        await field(page,"Select files to upload").setInputFiles(path);
        const observe = (p:Page) => p.waitForFunction(label =>
          [...document.querySelectorAll("button")].some(el=>el.getAttribute("aria-label")===label)
          || document.querySelector('[role="alert"]') !== null, "Open " + name,{timeout,polling:20});
        await observe(page);
        const localMs = Math.round(performance.now() - start);
        const sentAtLocal = link.up.bytes - up;
        const feedbackMs=await feedback.evaluate(value=>value.ms);
        await feedback.dispose();
        expect(feedbackMs).not.toBeNull();
        await expect(page.getByRole("alert")).toHaveCount(0);
        await observe(peer);
        const uploadMs = Math.round(performance.now() - start);
        await expect(peer.getByRole("alert")).toHaveCount(0);
        const sent = link.up.bytes - up;
        expect(sent).toBeGreaterThanOrEqual(size);
        console.log("Visible",network,mb,"MB",localMs,uploadMs);
        const down = link.down.bytes;
        const change = slowdown ? slowDownload(link) : undefined;
        const downloadMs = Math.round(await receive(peer,name,size,hashes).catch(error=>{
          // The runner normally defers failure details until all profiles
          // finish, which may be over an hour later. Never log credentials.
          console.error("Save check failed",network,mb,trial,"bytes received",link.down.bytes-down,
            error instanceof Error ? error.message.split("\n")[0].slice(0,300) : "unknown");
          throw error;
        }).finally(()=>change?.stop()));
        if (change) {
          expect(change.stats.slowedAt).toBeGreaterThanOrEqual(70_000_000);
          expect(change.stats.restoredAt).toBeGreaterThan(change.stats.slowedAt);
        }
        const received = link.down.bytes - down;
        expect(received).toBeGreaterThanOrEqual(size);
        const backend = settings.FSYNC_S3_BUCKET ? "postgres-s3" : settings.FSYNC_DATABASE_URL_FILE ? "postgres-files" : "sqlite-files";
        const result = JSON.stringify({
          backend,profile,network:change?"fiber-narrow-fiber":network,...profiles[network],
          mb,trial,feedbackMs,localMs,uploadMs,downloadMs,sentAtLocal,sent,received,
          ...(change && {...change.stats,slowProfile:profiles.narrow,slowMs:100_000}),
        });
        console.log("TRANSFER",result);
        if (env.DRIVE_BENCH_REPORT) await appendFile(env.DRIVE_BENCH_REPORT,result+"\n");
      }
    } finally {
      link.close();
      await host.cleanup();
    }
  });
}
