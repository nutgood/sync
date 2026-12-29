// Opt-in round trip for a selection of many small files. Use an isolated
// pair per trial so a repeated name or a warm cache cannot satisfy it.
import { randomBytes } from "node:crypto";
import { appendFile, mkdir, writeFile } from "node:fs/promises";
import { basename, join } from "node:path";
import type { Page } from "@playwright/test";
import { verifyArchive } from "./benchmark/verify";
import { button, field, pair } from "./actions";
import { benchmarkSave } from "./benchmark/save";
import { benchmarkStorage, transferHost } from "./benchmark/host";
import { profiles, type Profile } from "./benchmark/link";
import { expect, register } from "./fixtures";
import { test } from "./benchmark/devices";

const env = process.env;
const enabled = env.DRIVE_SELECTION_BENCH === "1";
const networks = (env.DRIVE_BENCH_NETWORKS || "local,fiber,home,remote,mobile").split(",") as Profile[];
const repeat = Number(env.DRIVE_BENCH_REPEAT || 1);
const first = Number(env.DRIVE_BENCH_FIRST || 1);
const count = 24;
const size = 64_000;
const timeout = 5 * 60_000;

async function listed(page:Page, names:string[]) {
  await page.waitForFunction(files => {
    const labels = new Set([...document.querySelectorAll("button")].map(el=>el.getAttribute("aria-label")));
    return files.every(n=>labels.has("Open " + n)) || !!document.querySelector('[role="alert"]');
  },names,{timeout,polling:20});
  await expect(page.getByRole("alert")).toHaveCount(0);
}

if (enabled && (!Number.isSafeInteger(repeat) || repeat<1 || repeat>100 ||
    !Number.isSafeInteger(first) || first<1 || !Number.isSafeInteger(first + repeat))) throw Error("Invalid trial count");
for (const network of enabled ? networks : []) {
  for (let trial=first;trial<first+repeat;trial++) test("small files over "+network+" · "+trial,async ({devices},info) => {
    const {page,peer,profile}=devices;
    test.setTimeout(2*timeout);
    if (!Object.hasOwn(profiles,network)) throw Error("Unknown benchmark network");
    const directory = env.DRIVE_BENCH_FILES || info.outputPath("input");
    await mkdir(directory,{recursive:true});
    const paths=Array.from({length:count},(_,i)=>join(directory,"selection-"+trial+"-"+i+".bin"));
    for (const path of paths) {
      try { await writeFile(path,randomBytes(size),{flag:"wx",mode:0o600}); }
      catch(e) { if ((e as NodeJS.ErrnoException).code !== "EEXIST") throw e; }
    }
    const names=paths.map(path=>basename(path));
    const { link, app, setup, backend, deployment, cleanup, storage } = await transferHost(benchmarkStorage(networks.length * repeat));
    try {
      await register(page,setup,"river");
      await pair(page,peer,app,"river");
      await storage?.prepare(page);
      link.profile(network);
      const up=link.up.bytes;
      const start=performance.now();
      storage?.start(count,start);
      await field(page,"Select files to upload").setInputFiles(paths);
      await listed(page,names);
      const localMs=Math.round(performance.now()-start);
      await listed(peer,names);
      const uploadMs=Math.round(performance.now()-start);
      const sent=link.up.bytes-up;
      await peer.keyboard.press("Control+a");
      await expect(button(peer,"Download selected")).toBeVisible();
      const reads=link.countReads();
      const down=link.down.bytes;
      const save=performance.now();
      const download=await benchmarkSave(peer,()=>button(peer,"Download selected").click(),timeout);
      const path=await download.path();
      const downloadMs=Math.round(performance.now()-save);
      const received=link.down.bytes-down;
      const {singleReads,groupedReads}=reads;
      expect(singleReads+groupedReads).toBeGreaterThan(0);
      await verifyArchive(path, paths, size);
      await download.delete();
      expect(sent).toBeGreaterThanOrEqual(size*count);
      expect(received).toBeGreaterThanOrEqual(size*count);
      const output = env.DRIVE_BENCH_OUTPUT === "download" ? "download" : undefined;
      const result=JSON.stringify({...await storage?.sample(paths,size),backend,deployment,profile,network,...profiles[network],output,save:"download",trial,count,size,localMs,uploadMs,downloadMs,sent,received,singleReads,groupedReads});
      console.log("SELECTION",result);
      if (env.DRIVE_BENCH_REPORT) await appendFile(env.DRIVE_BENCH_REPORT,result+"\n");
    } finally {
      await cleanup();
    }
  });
}
