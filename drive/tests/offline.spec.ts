import { randomBytes } from "node:crypto";
import type { Page } from "@playwright/test";
import { inspectWorker, credentials, diagnose, expect, register, test } from "./fixtures";
import { action, add, button, bytes, choose, clearCache, field, heading, newFolder, open, pair, screenshot, signOut, sync } from "./actions";

const saved = (page: Page, name: string) => open(page,name).locator('[aria-label="Available offline"]');
const inherited = (page: Page, name: string) => open(page,name).locator('[aria-label="Available offline with folder"]');

test("offline folder survives ordinary cache loss, reload and a disconnected download",async ({drive,page,context}) => {
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup);
  const text = "Local copy check 7c2c0caf";
  const file = Buffer.concat([Buffer.from(text),randomBytes(1_400_000)]);
  await newFolder(page,"Field trip");
  await open(page,"Field trip").click();
  await add(page,"map.bin",file,"application/octet-stream");
  await sync(page);
  await page.goBack();
  await action(page,"Field trip","Make available offline");
  await expect(saved(page,"Field trip")).toHaveCount(1);
  await signOut(page);
  expect(await clearCache(page,text)).toBeGreaterThan(1);

  await page.reload();
  await credentials(page,"robin",false);
  await expect(saved(page,"Field trip")).toHaveCount(1);
  const chunks: string[] = [];
  context.on("request",req => { if (req.url().endsWith("/chunks/read")) chunks.push(req.method()); });
  await context.setOffline(true);
  try {
    await button(page,"Offline files").click();
    await expect(saved(page,"Field trip")).toHaveCount(1);
    await expect(page.getByRole("progressbar",{name:"Offline storage used"})).toBeVisible();
    await open(page,"Field trip").click();
    await expect(inherited(page,"map.bin")).toHaveCount(1);
    const result = await bytes(page,() => action(page,"map.bin","Download"));
    expect(file.equals(result.data)).toBe(true);
    expect(chunks).toHaveLength(0);
    await action(page,"map.bin","Keep offline separately");
    await expect(saved(page,"map.bin")).toHaveCount(1);
    await page.goBack();
    await expect(saved(page,"Field trip")).toHaveCount(1);
    await action(page,"Field trip","Remove offline copy");
    await expect(open(page,"Field trip")).toHaveCount(0);
    await expect(saved(page,"map.bin")).toHaveCount(1);
    await action(page,"map.bin","Remove offline copy");
    await expect(heading(page,"No offline files yet")).toBeVisible();
  } finally { await context.setOffline(false); }
});

test("offline selections belong to one browser and include new files in My drive",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await button(page,"Add sample files").click();
  await expect(open(page,"Travel plans")).toBeVisible();
  await expect(page.locator(".transfer")).toHaveCount(0);
  await sync(page);
  const second = await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await pair(page,second,drive.origin);
    await expect(open(second,"Travel plans")).toBeVisible();
    await action(second,"Travel plans","Make available offline");
    await expect(saved(second,"Travel plans")).toHaveCount(1);
    await action(second,"Trip budget.csv","Make available offline");
    await expect(saved(second,"Trip budget.csv")).toHaveCount(1);
    await action(second,"First light.jpg","Make available offline");
    await button(second,"Offline files").click();
    await expect(saved(second,"First light.jpg")).toHaveCount(1);
    await expect(second.locator(".toast")).toHaveCount(0);
    await screenshot(second,"offline");
    await second.setViewportSize({width:390,height:844});
    await screenshot(second,"offline-mobile");
    for (const width of [390,320,768]) {
      await second.setViewportSize({width,height:844});
      expect(await second.locator(".scroller").evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    }
    await button(page,"Offline files").click();
    await expect(heading(page,"No offline files yet")).toBeVisible();
    await button(page,"Save My drive offline").click();
    await expect(saved(page,"My drive")).toHaveCount(1);
    await open(page,"My drive").click();
    await expect(inherited(page,"Travel plans")).toHaveCount(1);
    await add(page,"receipt.txt","Pack pocket change.");
    await sync(page);
    await expect(inherited(page,"receipt.txt")).toHaveCount(1);
    await page.goBack();
    await action(page,"My drive","Remove offline copy");
    await expect(heading(page,"No offline files yet")).toBeVisible();
    await expect(saved(second,"Travel plans")).toHaveCount(1);
  } finally { await second.close(); }
});

test("a pinned document reopens and accepts edits offline after a reload",async ({drive,page,context}) => {
  diagnose(page);
  await inspectWorker(page);
  await register(page,drive.setup);
  const name = "Trail journal";
  const text = page.getByRole("textbox",{name:"Document text"});
  await button(page,"More upload options").click();
  await choose(page,"Collaborative document");
  await field(page,"Document name").fill(name);
  await button(page,"Create document").click();
  await text.fill("Boardwalk by the lake");
  await button(page,"Done").click();
  await sync(page);
  await action(page,name,"Make available offline");
  await expect(saved(page,name)).toHaveCount(1);
  await signOut(page);
  await page.reload();
  await credentials(page,"robin",false);
  await expect(saved(page,name)).toHaveCount(1);
  await context.setOffline(true);
  try {
    await button(page,"Offline files").click();
    await open(page,name).click();
    await expect(text).toHaveText("Boardwalk by the lake");
    await text.fill("Take the northern trail");
    await button(page,"Done").click();
    await open(page,name).click();
    await expect(text).toHaveText("Take the northern trail");
    await button(page,"Done").click();
  } finally { await context.setOffline(false); }
  await sync(page);
  await expect(saved(page,name)).toHaveCount(1);
  await open(page,name).click();
  await expect(text).toHaveText("Take the northern trail");
});

test("a stalled offline save can be cancelled while the drive stays usable",async ({drive,page,browser}) => {
  await register(page,drive.setup);
  await add(page,"survey.bin",randomBytes(5_000_000),"application/octet-stream");
  await sync(page);
  // The second browser has no copy in its cache.
  const second = await browser.newPage({viewport:{width:1440,height:920}});
  try {
    await inspectWorker(second);
    await pair(page,second,drive.origin);
    await expect(open(second,"survey.bin")).toBeVisible();
    // Give the worker the star action immediately. Deliver its reply only
    // after the offline copy has stopped, which can happen in a busy tab.
    await second.evaluate(()=>{
      const state=document.documentElement.dataset;
      Worker.prototype.postMessage=new Proxy(Worker.prototype.postMessage,{
        apply(send,worker,args){
          const {id,request}=args[0]??{};
          const star=request?.op==="star";
          if(star || (request?.op==="pin" && request.on)){
            const reply=(e:MessageEvent)=>{
              if(e.data?.id!==id || "transferred" in e.data)return;
              worker.removeEventListener("message",reply,true);
              if(star){
                e.stopImmediatePropagation();
                state.starHeld="yes";
                window.addEventListener("finish-star",()=>{
                  worker.dispatchEvent(new MessageEvent("message",{data:e.data}));
                },{once:true});
              }else state.copyDone="yes";
            };
            worker.addEventListener("message",reply,true);
          }
          return Reflect.apply(send,worker,args);
        },
      });
    });
    let stalled = 0;
    let release = () => {};
    const gate = new Promise<void>(resolve => { release = resolve; });
    await second.context().route("**/chunks/read*",async route => {
      stalled++;
      await gate;
      await route.continue().catch(() => {});
    });
    await action(second,"survey.bin","Make available offline");
    const cancel = button(second,"Cancel offline copy of survey.bin");
    await expect(cancel).toBeVisible();
    await expect.poll(() => stalled).toBeGreaterThan(0);
    await newFolder(second,"Meanwhile");
    await add(second,"note.txt","written during the save");
    await action(second,"note.txt","Add star");
    await expect(second.locator("html")).toHaveAttribute("data-star-held","yes");
    await expect(cancel).toBeEnabled();
    await screenshot(second,"offline-saving");
    await cancel.click();
    await expect(cancel).toHaveCount(0);
    await expect(second.locator("html")).toHaveAttribute("data-copy-done","yes");
    await second.evaluate(()=>window.dispatchEvent(new Event("finish-star")));
    await expect(second.getByRole("alert")).toHaveCount(0);
    await expect(second.getByText("Sign in again")).toHaveCount(0);
    await expect(second.locator(".toast")).toHaveText("Offline copy cancelled");
    await expect(open(second,"note.txt").locator(".starred")).toBeVisible();
    await expect(saved(second,"survey.bin")).toHaveCount(0);
    release();
    await second.context().unroute("**/chunks/read*");
    await action(second,"survey.bin","Make available offline");
    await expect(saved(second,"survey.bin")).toHaveCount(1);
  } finally { await second.close(); }
});

test("an unreadable browser copy is fetched again",async ({drive,page}) => {
  await inspectWorker(page);
  await register(page,drive.setup);
  const file = randomBytes(1_400_000);
  await add(page,"map.bin",file,"application/octet-stream");
  await sync(page);
  await action(page,"map.bin","Make available offline");
  await expect(saved(page,"map.bin")).toHaveCount(1);
  await signOut(page);
  // Break the stored records, not only their contents.
  expect(await page.evaluate(async () => {
    const name = (await indexedDB.databases()).find(item => item.name?.startsWith("drive-v1-"))!.name!;
    const db = await new Promise<IDBDatabase>((resolve,reject) => {
      const r = indexedDB.open(name);
      r.onsuccess = () => resolve(r.result);
      r.onerror = () => reject(r.error);
    });
    try {
      return await new Promise<number>((resolve,reject) => {
        const tx = db.transaction("blobs","readwrite");
        const cursor = tx.objectStore("blobs").openCursor();
        let broken = 0;
        cursor.onsuccess = () => {
          const row = cursor.result;
          if (!row) return;
          if (/^[14]:/.test(String(row.key))) { row.update({version:9}); broken++; }
          row.continue();
        };
        tx.oncomplete = () => resolve(broken);
        tx.onabort = () => reject(tx.error);
      });
    } finally { db.close(); }
  })).toBeGreaterThan(1);
  await page.reload();
  await credentials(page,"robin",false);
  await expect(open(page,"map.bin")).toBeVisible();
  const result = await bytes(page,() => action(page,"map.bin","Download"));
  expect(file.equals(result.data)).toBe(true);
  await sync(page);
  await expect(saved(page,"map.bin")).toHaveCount(1,{timeout:60_000});
});
