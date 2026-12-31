import { cpSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { BrowserContext, Page } from "@playwright/test";
import { add, button, dialog, heading, newFolder, open, pair, reloadDocument, screenshot, signOut, sync } from "./actions";
import { credentials, expect, finishSetup, Instance, openSetup, register, test } from "./fixtures";
import { proxied } from "./proxy";

test.beforeEach(async({page})=>{
  test.skip(!await page.evaluate(()=>typeof SharedWorker==="function"),"Requires shared workers");
});

type Log = {connections:number; resumes:number};
const log=(page:Page)=>page.evaluate(()=>(window as Window & {log?:Log}).log!);

// A connection to a worker that is just closing is lost without an event.
// Lose the first one that each document makes to each session.
async function loseConnections(context:BrowserContext) {
  await context.addInitScript(()=>{
    const Base=window.SharedWorker;
    const known=new Set<string>();
    const log:Log={connections:0,resumes:0};
    Object.assign(window,{log});
    window.SharedWorker=class {
      constructor(url:string|URL,options:WorkerOptions) {
        log.connections++;
        const lost=!known.has(options.name!);
        known.add(options.name!);
        if (lost) return {port:new MessageChannel().port1,onerror:null} as unknown as SharedWorker;
        const worker=new Base(url,options);
        const post=worker.port.postMessage.bind(worker.port);
        worker.port.postMessage=((data:{request?:{op:string}},transfer:Transferable[])=>{
          if (data.request?.op==="resume") log.resumes++;
          post(data,transfer);
        }) as MessagePort["postMessage"];
        return worker;
      }
    } as unknown as typeof SharedWorker;
  });
}

test("sign-in, new tabs, reloads and rejoining survive a lost worker connection",async({drive,page,context})=>{
  await loseConnections(context);
  await register(page,drive.setup);
  await add(page,"Notes.txt","Leave at dawn");
  await sync(page);
  const other=await context.newPage();
  await openSetup(other,drive.origin);
  await expect(open(other,"Notes.txt")).toBeVisible();

  // The only tab of a session gets back in with its one-use pass.
  await other.close();
  await reloadDocument(page);
  await expect(open(page,"Notes.txt")).toBeVisible();
  expect((await log(page)).resumes).toBe(1);

  const next=await context.newPage();
  await openSetup(next,drive.origin);
  await expect(open(next,"Notes.txt")).toBeVisible();
  await signOut(page);
  await expect(button(next,"Sign in")).toBeVisible();
  await credentials(page,"robin",false);
  await expect(open(page,"Notes.txt")).toBeVisible();
  await expect(open(next,"Notes.txt")).toBeVisible();
});

test("the account chooser survives lost worker connections",async({drive,page,context})=>{
  await loseConnections(context);
  await register(page,drive.setup,"river");
  await newFolder(page,"River files");
  const other=await context.newPage();
  await other.goto(drive.origin+"/?signin");
  await register(other,drive.invite(),"willow");
  await newFolder(other,"Willow files");
  const choice=await context.newPage();
  await openSetup(choice,drive.origin);
  await expect(heading(choice,"Choose a drive")).toBeVisible();
  await choice.getByRole("button",{name:/willow/}).click();
  await expect(open(choice,"Willow files")).toBeVisible();
});

test("a worker that is still loading WASM is not started twice",async({page,context})=>{
  const web=test.info().outputPath("web");
  cpSync("dist",web,{recursive:true});
  const worker=readdirSync(join(web,"assets")).find(name=>/^worker-.*\.js$/.test(name));
  writeFileSync(join(web,"assets/gate.js"),`const bus=new BroadcastChannel("wasm-gate");
const gate=new Promise(done=>{bus.onmessage=({data})=>{ if (data==="release") done(); };});
bus.postMessage("started");
for (const name of ["instantiateStreaming","instantiate"]) {
  const load=WebAssembly[name].bind(WebAssembly);
  WebAssembly[name]=async(...args)=>{ await gate; return load(...args); };
}`);
  writeFileSync(join(web,"assets/slow.js"),`import "./gate.js"; import "./${worker}";`);
  await context.addInitScript(()=>{
    const Base=window.SharedWorker;
    const count={connections:0,workers:0};
    Object.assign(window,{count});
    window.SharedWorker=class extends Base {
      constructor(_:string|URL,options?:string|WorkerOptions) { super("/assets/slow.js",options); count.connections++; }
    };
    new BroadcastChannel("wasm-gate").onmessage=({data})=>{ if (data==="started") count.workers++; };
  });
  const server=new Instance();
  try {
    await server.start(true,web);
    await openSetup(page,server.setup);
    await credentials(page,"robin",true,"Home");
    const count=()=>page.evaluate(()=>(window as Window & {count?:object}).count);
    await expect.poll(async()=>(await count() as {workers:number}).workers).toBe(1);
    const before=await count();
    // Well past the first two waits for an answer.
    await page.waitForTimeout(4000);
    expect(await count()).toEqual(before);
    await page.evaluate(()=>new BroadcastChannel("wasm-gate").postMessage("release"));
    await finishSetup(page);
    expect((await count() as {workers:number}).workers).toBe(1);
  } finally { await server.cleanup(); }
});

const unreachable=(page:Page)=>heading(page,"Can’t reach Drive");
const writers=(page:Page)=>page.evaluate(async()=>
  (await navigator.locks.query()).held?.filter(lock=>lock.name?.startsWith("drive-v1-")).length);

for (const path of ["/v1/identity/config","/v1/me"]) {
  test("tabs that reload during a server error at "+path+" reopen without a password",async({page,context})=>{
    const site=await proxied();
    try {
      await register(page,site.server.setup.replace(site.server.origin,site.origin));
      await add(page,"Notes.txt","Leave at dawn");
      await sync(page);
      const other=await context.newPage();
      await openSetup(other,site.origin);
      await expect(open(other,"Notes.txt")).toBeVisible();
      const logins=()=>site.seen.filter(p=>p==="/v1/identity/login").length;
      expect(logins()).toBe(1);

      site.fault=p=>p===path ? 503 : undefined;
      await Promise.all([reloadDocument(page),reloadDocument(other)]);
      for (const tab of [page,other]) await expect(unreachable(tab)).toBeVisible();
      await screenshot(page,"server-unreachable");
      await button(page,"Try again").click();
      await expect(unreachable(page)).toBeVisible();
      // Reloading the page is another way to try again.
      await reloadDocument(page);
      await expect(unreachable(page)).toBeVisible();

      site.fault=undefined;
      await button(page,"Try again").click();
      // The other tab follows as soon as one of them gets through.
      for (const tab of [page,other]) await expect(open(tab,"Notes.txt")).toBeVisible();
      expect(await writers(page)).toBe(1);
      expect(logins()).toBe(1);
      await add(other,"After.txt","Back online");
      await expect(open(page,"After.txt")).toBeVisible();
      await reloadDocument(page);
      await expect(open(page,"After.txt")).toBeVisible();
      expect(logins()).toBe(1);
    } finally { await site.close(); }
  });
}

test("a pass spent on a failed check stays spent, and a retry ends at the original deadline",async({page})=>{
  const site=await proxied();
  try {
    await page.addInitScript(()=>{
      const saved=sessionStorage.getItem("sync.reload.drive");
      if (saved) Object.defineProperty(window,"arrived",{value:saved});
    });
    await register(page,site.server.setup.replace(site.server.origin,site.origin));
    site.fault=p=>p==="/v1/me" ? 503 : undefined;
    await reloadDocument(page);
    await expect(unreachable(page)).toBeVisible();
    const first=await page.evaluate(()=>(window as Window & {arrived?:string}).arrived!);
    await reloadDocument(page);
    await expect(unreachable(page)).toBeVisible();
    const second=await page.evaluate(()=>(window as Window & {arrived?:string}).arrived!);
    expect(JSON.parse(second).handoff.id).not.toBe(JSON.parse(first).handoff.id);
    expect(JSON.parse(second).at).toBe(JSON.parse(first).at);
    // Replay the spent pass against a healthy server.
    await page.evaluate(saved=>addEventListener("pagehide",()=>sessionStorage.setItem("sync.reload.drive",saved)),first);
    site.fault=undefined;
    await reloadDocument(page);
    await expect(button(page,"Sign in")).toBeVisible();
    await expect(heading(page,"My drive")).toHaveCount(0);

    await credentials(page,"robin",false);
    await expect(heading(page,"My drive")).toBeVisible();
    site.fault=p=>p==="/v1/me" ? 503 : undefined;
    await page.evaluate(()=>addEventListener("pagehide",()=>{
      const key="sync.reload.drive";
      sessionStorage.setItem(key,JSON.stringify({...JSON.parse(sessionStorage.getItem(key)!),at:Date.now()-82_000}));
    }));
    await reloadDocument(page);
    await expect(unreachable(page)).toBeVisible({timeout:7000});
    await expect(button(page,"Sign in")).toBeVisible();
    expect(await page.evaluate(()=>sessionStorage.length)).toBe(0);
  } finally { await site.close(); }
});

test("a device removed during a server error is refused by the next try",async({page,browser})=>{
  const site=await proxied();
  const other=await browser.newPage();
  try {
    await register(page,site.server.setup.replace(site.server.origin,site.origin));
    await add(page,"Notes.txt","Leave at dawn");
    await sync(page);
    await pair(page,other,site.origin);
    await expect(open(other,"Notes.txt")).toBeVisible();
    site.fault=p=>p==="/v1/me" ? 503 : undefined;
    await reloadDocument(other);
    await expect(unreachable(other)).toBeVisible();
    site.fault=undefined;
    await button(page,"Devices").click();
    await button(page,"Remove").click();
    await button(page,"Remove device").click();
    await expect(dialog(page)).not.toContainText("Second browser");
    await button(other,"Try again").click();
    await expect(button(other,"Sign in")).toBeVisible();
    await reloadDocument(other);
    await expect(button(other,"Sign in")).toBeVisible();
    await expect(open(other,"Notes.txt")).toHaveCount(0);
  } finally {
    await other.close();
    await site.close();
  }
});
