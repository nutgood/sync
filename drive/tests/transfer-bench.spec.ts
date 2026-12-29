// An opt-in end-to-end benchmark. Run with one Playwright worker.
// Never send a synthetic load to an existing Sync account or host.
import { receive } from "./benchmark/download";
import { fingerprints } from "./benchmark/verify";
import { appendFile, mkdir } from "node:fs/promises";
import { join } from "node:path";
import type { Page } from "@playwright/test";
import { expect, register } from "./fixtures";
import { test } from "./benchmark/devices";
import { field, pair } from "./actions";
import { outputMode } from "./benchmark/save";
import { benchmarkStorage, transferHost } from "./benchmark/host";
import { profiles, slowDownload, suiteTimeout, transferTimeout, validFileSize, type Profile } from "./benchmark/link";

const env = process.env;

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
    const { link, app, setup, backend, deployment, cleanup, storage } = await transferHost(benchmarkStorage(networks.length));
    try {
      await register(page,setup,"river");
      await pair(page,peer,app,"river");
      await storage?.prepare(page);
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
        storage?.start(1,start);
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
        const {ms: saveMs, save} = await receive(peer,name,size,hashes,timeout,downloadManager).catch(error=>{
          // The runner normally defers failure details until all profiles
          // finish, which may be over an hour later. Never log credentials.
          console.error("Save check failed",network,mb,trial,"bytes received",link.down.bytes-down,
            error instanceof Error ? error.message.split("\n")[0].slice(0,300) : "unknown");
          throw error;
        }).finally(()=>change?.stop());
        const downloadMs = Math.round(saveMs);
        const received = link.down.bytes - down;
        expect(received).toBeGreaterThanOrEqual(size);
        const result = JSON.stringify({
          ...await storage?.sample([path],size),backend,deployment,profile,network,...profiles[network],output: downloadManager ? "download" : undefined,save,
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
