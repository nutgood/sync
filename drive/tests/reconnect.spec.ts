import { cpSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { BrowserContext, Page } from "@playwright/test";
import { add, button, heading, newFolder, open, reloadDocument, signOut, sync } from "./actions";
import { credentials, expect, finishSetup, Instance, register, test } from "./fixtures";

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
  await other.goto(drive.origin);
  await expect(open(other,"Notes.txt")).toBeVisible();

  // The only tab of a session gets back in with its one-use pass.
  await other.close();
  await reloadDocument(page);
  await expect(open(page,"Notes.txt")).toBeVisible();
  expect((await log(page)).resumes).toBe(1);

  const next=await context.newPage();
  await next.goto(drive.origin);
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
  await choice.goto(drive.origin);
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
    await page.goto(server.setup);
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
