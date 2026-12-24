// An opt-in end-to-end benchmark. Run with one Playwright worker.
// Never send a synthetic load to an existing Sync account or host.
import { fingerprints, verifySaved } from "./benchmark/verify";
import { appendFile, mkdir } from "node:fs/promises";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { expect, register } from "./fixtures";
import { test } from "./benchmark/devices";
import { action, field, pair } from "./actions";
import { benchmarkSave, outputMode } from "./benchmark/save";
import { benchmarkStorage, transferHost } from "./benchmark/host";
import { profiles, slowDownload, suiteTimeout, transferTimeout, validFileSize, type Profile } from "./benchmark/link";

const env = process.env;

// Exercise the download manager on both sides when requested. Otherwise
// replace only the OS save dialog and stream to a real OPFS file.
async function receive(page:Page, name:string, size:number, expected:string[], timeout:number) {
  if (downloadManager) await page.evaluate(() => {
    Object.defineProperty(window, "showSaveFilePicker", {configurable: true, value: undefined});
  });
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
  await verifySaved(page, name, expected);
  return ms;
}

const enabled = env.DRIVE_TRANSFER_BENCH === "1";
const slowdown = env.DRIVE_BENCH_SLOWDOWN === "1";
const networks = (env.DRIVE_BENCH_NETWORKS || "local,fiber,home,remote,mobile").split(",") as Profile[];
const sizes = (env.DRIVE_BENCH_MB || "1,10,100,1000").split(",").map(Number);
const downloadManager = enabled && outputMode(env.DRIVE_BENCH_OUTPUT, sizes) === "download";
const repeat = Number(env.DRIVE_BENCH_REPEAT || 1);
const first = Number(env.DRIVE_BENCH_FIRST || 1);
for (const network of enabled ? networks : []) {
  test("verified cold transfer over " + network, async ({devices},info) => {
    const {page,peer,profile}=devices;
    if (!Object.hasOwn(profiles,network) || !Number.isSafeInteger(repeat) || repeat < 1 ||
      !Number.isSafeInteger(first) || first < 1 || !Number.isSafeInteger(first + repeat) ||
      !sizes.every(validFileSize)) throw new Error("Invalid benchmark selection");
    if (slowdown && (network!=="fiber" || sizes.some(size=>size<200))) {
      throw new Error("Run the slowdown test on fiber with files of at least 200 MB");
    }
    test.setTimeout(suiteTimeout(network, sizes, repeat));
    const directory = env.DRIVE_BENCH_FILES || info.outputPath("input");
    await mkdir(directory,{recursive:true});
    const { link, app, setup, backend, deployment, cleanup } = await transferHost(benchmarkStorage(networks.length));
    try {
      await register(page,setup,"river");
      await pair(page,peer,app,"river");
      link.profile(network);
      for (let trial=first; trial<first+repeat; trial++) for (const mb of sizes) {
        const timeout = transferTimeout(network, mb);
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
        const downloadMs = Math.round(await receive(peer,name,size,hashes,timeout).catch(error=>{
          // The runner normally defers failure details until all profiles
          // finish, which may be over an hour later. Never log credentials.
          console.error("Save check failed",network,mb,trial,"bytes received",link.down.bytes-down,
            error instanceof Error ? error.message.split("\n")[0].slice(0,300) : "unknown");
          throw error;
        }).finally(()=>change?.stop()));
        const received = link.down.bytes - down;
        expect(received).toBeGreaterThanOrEqual(size);
        const result = JSON.stringify({
          backend,deployment,profile,network,...profiles[network],output: downloadManager ? "download" : undefined,
          mb,trial,feedbackMs,localMs,uploadMs,downloadMs,sentAtLocal,sent,received,
          ...change?.report(),
        });
        console.log("TRANSFER",result);
        if (env.DRIVE_BENCH_REPORT) await appendFile(env.DRIVE_BENCH_REPORT,result+"\n");
      }
    } finally {
      await cleanup();
    }
  });
}
