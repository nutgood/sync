import type { Browser, BrowserContext, Page } from "@playwright/test";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test as base } from "../fixtures";

type Devices = {page:Page; peer:Page; profile:"disk"|"temporary"};

// Private Chromium contexts can keep all of IndexedDB in memory. Real
// profiles exercise the filesystem and the local durability boundary.
// Use two new, isolated browser directories for every scenario.
export const test = base.extend<{devices:Devices}>({
  devices:async({playwright,browserName},use,info)=>{
    const profile=process.env.DRIVE_BENCH_PROFILE || "disk";
    if (profile!=="disk" && profile!=="temporary") throw Error("Invalid browser profile mode");
    const root=await mkdtemp(join(tmpdir(),"drive-bench-"));
    const engine=playwright[browserName];
    const {launchOptions,viewport,actionTimeout}=info.project.use;
    const contexts:BrowserContext[]=[];
    let browser:Browser|undefined;
    const open=async(name:string)=>{
      const context=browser ? await browser.newContext({viewport})
        : await engine.launchPersistentContext(join(root,name),{...launchOptions,viewport});
      contexts.push(context);
      if(actionTimeout) context.setDefaultTimeout(actionTimeout);
      return context.pages()[0] ?? await context.newPage();
    };
    try {
      if (profile==="temporary") browser=await engine.launch(launchOptions);
      await use({page:await open("sender"),peer:await open("receiver"),profile});
    } finally {
      try {
        await Promise.allSettled(contexts.map(c=>c.close()));
        await browser?.close();
      } finally {
        await rm(root,{recursive:true,force:true,maxRetries:3});
      }
    }
  },
});
