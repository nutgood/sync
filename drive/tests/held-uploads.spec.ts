import { randomBytes } from "node:crypto";
import { cpSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { BrowserContext, Page } from "@playwright/test";
import { action, add, button, bytes, dialog, edit, field, heading, newFolder, open, reloadDocument, sync } from "./actions";
import { expect, Instance, register, test } from "./fixtures";

const blocked = "Tide survey.bin";

test.beforeEach(async({page})=>{
  test.skip(!await page.evaluate(()=>typeof SharedWorker==="function"),"Requires shared workers");
});

// Playwright can't reach into a shared worker on every engine. Serve one that
// loads the real worker, then holds the second block of a large file.
async function holdUploads(context:BrowserContext) {
  const web=test.info().outputPath("web");
  cpSync("dist",web,{recursive:true});
  const worker=readdirSync(join(web,"assets")).find(name=>/^worker-.*\.js$/.test(name));
  writeFileSync(join(web,"assets/held.js"),`import "./${worker}";
const bus=new BroadcastChannel("held-uploads");
const gate=new Promise(done=>{bus.onmessage=({data})=>{ if (data==="release") done(); };});
const host=globalThis.syncHost;
globalThis.syncHost=async(op,args)=>{
  if (op==="scanBlock" && args[1]>=4*1024*1024) { bus.postMessage("held"); await gate; }
  return host(op,args);
};`);
  await context.addInitScript(()=>{
    const Base=window.SharedWorker;
    window.SharedWorker=class extends Base {
      constructor(_:string|URL,options?:string|WorkerOptions) { super("/assets/held.js",options); }
    };
    new BroadcastChannel("held-uploads").onmessage=({data})=>{
      if (data==="held") document.documentElement.dataset.held="yes";
    };
  });
  const server=new Instance();
  await server.start(true,web);
  return server;
}
const release=(page:Page)=>page.evaluate(()=>new BroadcastChannel("held-uploads").postMessage("release"));

test("tabs open, reload, edit and save while another tab prepares a large upload",async({page,context})=>{
  const server=await holdUploads(context);
  try {
    await register(page,server.setup);
    await add(page,"Notes.txt","Leave at dawn");
    await newFolder(page,"Charts");
    await sync(page);
    const second=await context.newPage();
    await second.goto(server.origin);
    await expect(open(second,"Notes.txt")).toBeVisible();

    const contents=randomBytes(9*1024*1024);
    await field(page,"Select files to upload").setInputFiles({name:blocked,mimeType:"application/octet-stream",buffer:contents});
    await expect(page.locator("html")).toHaveAttribute("data-held","yes");

    const third=await context.newPage();
    await third.goto(server.origin);
    await expect(heading(third,"My drive")).toBeVisible();
    await reloadDocument(second);
    await expect(open(second,"Notes.txt")).toBeVisible();
    await newFolder(second,"While preparing");
    await expect(open(third,"While preparing")).toBeVisible();
    await edit(third,"Notes.txt","Leave at noon");
    await open(second,"Notes.txt").click();
    await expect(dialog(second)).toContainText("Leave at noon");
    await button(second,"Close").click();

    // The thumbnail can be replaced between pressing and releasing the
    // mouse. The click should still open the file at the latest version.
    const notes=open(second,"Notes.txt");
    const thumbnail=notes.locator(".text-mini");
    await expect(thumbnail).toHaveText("Leave at noon");
    await notes.hover();
    await second.mouse.down();
    try {
      await edit(third,"Notes.txt","Leave at dusk");
      await expect(thumbnail).toHaveText("Leave at dusk");
    } finally {await second.mouse.up();}
    await expect(dialog(second)).toContainText("Leave at dusk");
    await button(second,"Close").click();

    await expect(page.locator(".transfer")).toContainText(blocked);
    await expect(open(page,blocked)).toHaveCount(0);

    // Sharing gives the folder a new home. It still waits for the selection.
    await action(third,"Charts","Share");
    await button(third,"Create view-only link").click();
    await expect(dialog(third)).toContainText("Updating access…");
    await newFolder(second,"Still responsive");
    await expect(field(third,"View-only link")).toHaveCount(0);

    await release(page);
    await expect(field(third,"View-only link")).toBeVisible();
    await expect(open(second,blocked)).toBeVisible();
    await expect(page.locator(".transfer")).toHaveCount(0);
    const saved=await bytes(second,()=>action(second,blocked,"Download"));
    expect(saved.data.equals(contents)).toBe(true);
  } finally { await server.cleanup(); }
});
