import { randomBytes } from "node:crypto";
import { unzipSync } from "fflate";
import { truncate, writeFile } from "node:fs/promises";
import { action, add, button, bytes, dialog, field, newFolder, open, pair, screenshot, sync } from "./actions";
import { once } from "node:events";
import { createServer, request } from "node:http";
import type { Page } from "@playwright/test";
import { readableHome, inspectWorker, expect, Instance, register, test } from "./fixtures";
import type { Duplex } from "node:stream";
import { forwardUpgrade, loopbackPort } from "./ports";

async function disconnectForUpload(page: Page, drive: Instance) {
  const context = page.context();
  // WebKit's offline emulation blocks local Blob reads. Firefox can
  // still send a write from the worker, leaving confirmation pending.
  // Stop the API in both so this exercises an unsent local change.
  if (context.browser()?.browserType().name() !== "chromium") {
    await drive.stop();
    return () => drive.start(false);
  }
  await context.setOffline(true);
  return () => context.setOffline(false);
}

test("sync details measure encrypted reads and distinguish local changes from a running upload", async ({ drive, page, browser }) => {
  await register(page, drive.setup);
  const peer = await browser.newPage({ viewport: {width:390, height:844} });
  try {
    await inspectWorker(peer);
    await pair(page, peer, drive.origin);
    const contents = randomBytes(810_000);
    await add(page, "field.bin", contents, "application/octet-stream");
    await sync(page);
    await expect(open(peer, "field.bin")).toBeVisible();
    const file = await bytes(peer, () => action(peer, "field.bin", "Download"));
    expect(file.data.equals(contents)).toBe(true);
    await button(peer, "Sync details").click();
    const panel = dialog(peer).getByRole("region", {name:"Sync activity"});
    await expect(panel).toContainText(/KB received|MB received/);
    await expect(panel).toContainText(/KB\/s|MB\/s/);
    await expect(panel).toContainText("Connected");
    expect(await panel.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
    await screenshot(peer, "transfer-download");
    await button(peer, "Close").click();
    const reconnect = await disconnectForUpload(peer, drive);
    await add(peer,"offline.txt","pending");
    await button(peer,"Sync details").click();
    await expect(panel.getByRole("status")).toHaveText("Offline");
    await expect(peer.locator("#sync-status")).toHaveText("Offline");
    await expect(dialog(peer)).toContainText("waiting for connection");
    await screenshot(peer, "transfer-offline");
    await reconnect();
    await button(peer,"Retry sync").click();
    await expect(dialog(peer)).toContainText("No pending changes");
    await expect(open(page,"offline.txt")).toBeVisible();
  } finally {
    await peer.close();
  }
});

test("a second selection queues in its own destination while an upload is being prepared",async({drive,page})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"tide");
  await newFolder(page,"Working copies");
  await sync(page);
  const gate=await page.workers()[0].evaluateHandle(()=>{
    let resume!:()=>void;
    const pause=new Promise<void>(done=>resume=done);
    const state={resume,held:false};
    const host=Reflect.get(globalThis,"syncHost");
    Reflect.set(globalThis,"syncHost",async(op:string,args:unknown[])=>{
      if(op==="scanBlock" && Number(args[1])>=4*1024*1024) { state.held=true; await pause; }
      return host(op,args);
    });
    return state;
  });
  const choose = (name:string,size:number) => field(page,"Select files to upload").setInputFiles({
    name, mimeType:"application/octet-stream", buffer:randomBytes(size),
  });
  try {
    await choose("Field study.bin",7*1024*1024);
    await expect.poll(()=>gate.evaluate(s=>s.held)).toBe(true);
    await expect(page.locator("#sync-status")).toHaveText("Preparing file");
    await expect(page.locator(".transfer")).toContainText(readableHome ? "Preparing on device" : "Encrypting on device");
    const pending=page.getByRole("group",{name:"Preparing Field study.bin"});
    await expect(pending).toBeVisible();
    await expect(pending.getByRole("progressbar")).not.toHaveAttribute("value","0");
    await expect(open(page,"Field study.bin")).toHaveCount(0);
    await expect(button(page,"More actions for Field study.bin")).toHaveCount(0);
    await screenshot(page,"transfer-preparing");
    await button(page,"List view").click();
    await expect(pending).toBeVisible();
    await open(page,"Working copies").click();
    await expect(pending).toHaveCount(0);
    await expect(page.getByRole("heading",{name:"Working copies"})).toBeVisible();
    await expect(button(page,"Upload")).toBeEnabled();
    await choose("Second.bin",62_000);
    await expect(page.locator(".transfer")).toContainText("+1 queued");
    await screenshot(page,"transfer-queue");
  } finally { await gate.evaluate(s=>s.resume()); }
  await expect(open(page,"Second.bin")).toBeVisible();
  await expect(open(page,"Field study.bin")).toHaveCount(0);
  await page.goBack();
  await expect(open(page,"Field study.bin")).toBeVisible();
  await expect(open(page,"Second.bin")).toHaveCount(0);
});

test("remaining bytes decrease on acknowledgement and the progress panel stays usable",async({drive,page,context,browserName},info)=>{
  test.skip(browserName !== "chromium","Requires interception of worker requests.");
  await inspectWorker(page);
  await register(page,drive.setup,"inlet");
  await sync(page);

  let release!:()=>void,first!:()=>void,count=0;
  const rest=new Promise<void>(done=>release=done);
  const initial=new Promise<void>(done=>first=done);
  await context.route("**/chunks?reservation=*",async route=>{
    // Never fill a desktop-sized window before the first acknowledgement.
    await (++count===1 ? initial : rest);
    await route.continue();
  });
  try {
    // Let the local file finish while the bandwidth sample is held.
    const file=info.outputPath("Field survey.bin");
    await writeFile(file,randomBytes(64*1024*1024));
    await field(page,"Select files to upload").setInputFiles(file);
    await expect(open(page,"Field survey.bin")).toBeVisible();
    const buttonProgress=button(page,"Show upload progress");
    await expect(buttonProgress).toContainText("remaining");
    const remaining=buttonProgress.locator(".info > span").first();
    const before=await remaining.innerText();
    expect(count).toBe(1);
    first();
    await expect.poll(()=>count).toBeGreaterThan(1);
    await expect(remaining).not.toHaveText(before);
    await expect(buttonProgress).toContainText("/s");
    await screenshot(page,"transfer-progress");
    await page.setViewportSize({width:390,height:844});
    await expect(buttonProgress).toBeVisible();
    expect(await buttonProgress.evaluate(el => {
      const r=el.getBoundingClientRect(), toast=document.querySelector(".toast");
      return el.scrollWidth<=el.clientWidth && r.left>=0 && r.right<=innerWidth &&
        (!toast || toast.getBoundingClientRect().bottom<r.top);
    })).toBe(true);
    await buttonProgress.click();
    await expect(dialog(page)).toContainText(readableHome ? "Uploading data" : "Uploading encrypted data");
    await button(page,"Close").click();
  } finally { first(); release(); }
  await sync(page);
  await expect(button(page,"Show upload progress")).toHaveCount(0);
});

test("a proxy blocking WebSockets still allows automatic uploads and downloads across browsers", async ({ page, browser }) => {
  // Use a real HTTP proxy. Page routes do not see a shared worker's WebSocket.
  const port=await loopbackPort();
  let blocked=0;
  const proxy=createServer((req,res)=>{
    const upstream=request({hostname:"127.0.0.1",port,path:req.url,headers:req.headers,method:req.method},reply=>{
      res.writeHead(reply.statusCode!,reply.headers);
      reply.pipe(res);
    });
    upstream.on("error",()=>res.destroy());
    res.on("close",()=>upstream.destroy());
    req.pipe(upstream);
  });
  let allowUpgrades=false;
  const sockets=new Set<Duplex>();
  proxy.on("upgrade",(req,socket,head)=>{
    if (allowUpgrades) forwardUpgrade(Number(port),sockets,req,socket,head);
    else { blocked++; socket.destroy(); }
  });
  proxy.listen(0,"127.0.0.1");
  await once(proxy,"listening");
  const address=proxy.address();
  if (!address || typeof address==="string") throw new Error("Missing proxy address");
  const origin="http://127.0.0.1:"+address.port;
  const server=new Instance([],{DRIVE_PUBLIC_URL:origin});
  server.origin="http://127.0.0.1:"+port;
  const peer=await browser.newPage();
  try {
    await server.start(true);
    await register(page,server.setup);
    await pair(page,peer,origin);
    await expect.poll(()=>blocked).toBeGreaterThanOrEqual(2);
    const data=randomBytes(100_000);
    await add(page,"Tunnel.bin",data,"application/octet-stream");
    await expect(open(peer,"Tunnel.bin")).toBeVisible();
    const file=await bytes(peer,()=>action(peer,"Tunnel.bin","Download"));
    expect(file.data.equals(data)).toBe(true);
    await newFolder(peer,"Receipt");
    await expect(open(page,"Receipt")).toBeVisible();
    await expect(page.locator("#sync-status")).toHaveText("Synced");
    await button(page,"Sync details").click();
    await expect(dialog(page).getByText("Reconnecting",{exact:true})).toBeVisible();
    await screenshot(page,"http-fallback");
    // Restore live updates without a reload, a new edit or a manual sync.
    allowUpgrades=true;
    await button(peer,"Sync details").click();
    await Promise.all([page,peer].map(tab =>
      expect(dialog(tab).getByText("Connected",{exact:true})).toBeVisible({timeout:20_000})));
  } finally {
    proxy.close();
    proxy.closeAllConnections();
    for (const socket of sockets) socket.destroy();
    await peer.close();
    await server.cleanup();
  }
});

test("a successful Sync request wins over a stale offline hint on a local network",async({drive,page})=>{
  await page.addInitScript(()=>{
    Object.defineProperty(navigator,"onLine",{configurable:true,get:()=>false});
  });
  await register(page,drive.setup,"orchard");
  await sync(page);
  const status=page.locator("#sync-status");
  await expect(status).toHaveText("Synced");
  await page.evaluate(()=>window.dispatchEvent(new Event("offline")));
  await expect(status).toHaveText("Offline");
  await newFolder(page,"Local network");
  await sync(page);
  await expect(status).toHaveText("Synced");
  expect(await page.evaluate(()=>navigator.onLine)).toBe(false);
});

test("small siblings share a pending upload with separate exports, and naming errors skip only one file",async({page,drive,browser})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"coast");
  const peer=await browser.newPage();
  const file=(name:string,body:string)=>({name,mimeType:"text/plain",buffer:Buffer.from(body)});
  const select=field(page,"Select files to upload");
  try {
    await pair(page,peer,drive.origin,"coast");
    await sync(page);
    const reconnect = await disconnectForUpload(page, drive);
    const writes = await page.workers()[0].evaluateHandle(()=>{
      const groups:number[] = [];
      const host = Reflect.get(globalThis,"syncHost");
      Reflect.set(globalThis,"syncHost",(op:string,args:unknown[])=>{
        if (op==="commitBlobs" && args[0]===2) groups.push((args[1] as unknown[]).length);
        if (op==="blobPut" && args[0]===2) groups.push(1);
        return host(op,args);
      });
      return groups;
    });
    await select.setInputFiles([file("East.txt","one"),file("West.txt","two"),file("Empty.txt","")]);
    await expect(open(page,"Empty.txt")).toBeVisible();
    // All three manifests should share one durable transaction.
    const groups = await writes.jsonValue();
    expect(groups).toHaveLength(1);
    expect(groups[0]).toBeGreaterThanOrEqual(3);
    await button(page,"Sync details").click();
    const row=dialog(page).locator(".activity-row").filter({hasText:"upload 3 files"});
    await expect(row).toHaveCount(1);
    await row.getByRole("button",{name:"Export"}).click();
    const saved=await bytes(page,()=>button(page,"Save West.txt").click());
    expect(saved.data.toString()).toBe("two");
    await row.getByRole("button",{name:"Discard"}).click();
    await expect(dialog(page)).toContainText("Discard all 3 files");
    await button(page,"Keep").click();
    await button(page,"Close").click();
    await reconnect();
    await sync(page);
    await expect(open(peer,"Empty.txt")).toBeVisible();
    await select.setInputFiles([file("North.txt","fresh"),file("West.txt","duplicate"),file("South.txt","last")]);
    await expect(open(page,"South.txt")).toBeVisible();
    await page.getByText("1 file was skipped").click();
    await expect(page.locator(".skipped")).toContainText("West.txt");
    await button(page,"Dismiss skipped files").click();
    await expect(open(peer,"North.txt")).toBeVisible();
    await expect(open(peer,"South.txt")).toBeVisible();
    const west=await bytes(peer,()=>action(peer,"West.txt","Download"));
    expect(west.data.toString()).toBe("two");
    await expect(page.getByRole("alert")).toHaveCount(0);
  } finally {
    await peer.close();
  }
});

for (const support of ["enabled","legacy","withdrawn","interrupted"]) {
  test("ZIP download with grouped reads "+support,async({page,browser,browserName,drive})=>{
    test.skip(browserName!=="chromium","This test intercepts the dedicated worker’s HTTP requests.");
    await register(page,drive.setup,"grove");
    const peer=await browser.newPage();
    const files=Array.from({length:24},(_,i)=>({
      name:"photo-"+String(i).padStart(2,"0")+".bin",
      mimeType:"application/octet-stream",buffer:randomBytes(64_000),
    }));
    try {
      await inspectWorker(peer);
      if (support==="legacy") {
        await peer.context().route("**/.well-known/fsync.json",async route=>{
          const response=await route.fetch();
          const json=await response.json();
          delete json.limits.read_batch;
          await route.fulfill({response,json});
        });
      }
      await pair(page,peer,drive.origin,"grove");
      await field(page,"Select files to upload").setInputFiles(files);
      await expect(open(peer,files.at(-1)!.name)).toBeVisible();
      await peer.keyboard.press("Control+a");
      const interruption = support==="interrupted" ? await peer.workers()[0].evaluateHandle(()=>{
        const fetch=globalThis.fetch.bind(globalThis);
        const probe={cut:false, retried:0};
        let broken:BodyInit|null|undefined;
        globalThis.fetch=async(input,init)=>{
          if (!String(input).endsWith("/chunks/read-batch")) return fetch(input,init);
          if (broken) {
            if (init?.body===broken) probe.retried++;
            return fetch(input,init);
          }
          broken=init?.body;
          const response=await fetch(input,init);
          const first=new Uint8Array(await response.arrayBuffer()).slice(0,64);
          return new Response(new ReadableStream({
            start(controller){controller.enqueue(first);},
            pull(controller){
              probe.cut=true;
              controller.error(new TypeError("Grouped response interrupted"));
            },
          }),{status:response.status,headers:response.headers});
        };
        return probe;
      }) : undefined;
      let singles=0, grouped=0, members=0;
      await peer.context().route("**/chunks/read",async route=>{
        // Keep the first request open while its neighbours finish local probes.
        if (++singles===1) await new Promise(resolve=>setTimeout(resolve,50));
        await route.continue();
      });
      await peer.context().route("**/chunks/read-batch",async route=>{
        grouped++;
        members+=route.request().postDataJSON().reads.length;
        if (support==="withdrawn") await route.fulfill({status:404});
        else await route.continue();
      });
      const result=await bytes(peer,()=>button(peer,"Download selected").click());
      const archive=unzipSync(result.data);
      expect(Object.keys(archive)).toEqual(files.map(file=>file.name));
      for (const file of files) expect(file.buffer.equals(archive[file.name])).toBe(true);
      if (support==="legacy") expect(grouped).toBe(0);
      else expect(grouped).toBeGreaterThan(0);
      if (interruption) {
        expect(await interruption.jsonValue()).toEqual({cut:true,retried:1});
        expect(singles).toBeLessThan(files.length*2);
      } else if (support==="enabled") {
        expect(singles+members).toBe(files.length*2);
        expect(singles+grouped).toBeLessThan(files.length*2);
      } else expect(singles).toBe(files.length*2);
    } finally { await peer.close(); }
  });
}

test("a failed ZIP member leaves no partial archive and the next download succeeds in order",async({page,browser,drive})=>{
  await register(page,drive.setup,"porch");
  const peer=await browser.newPage();
  // Exercise both the byte ceiling on parallel reads and a larger file
  // between two groups, while keeping a zero-byte member at the start.
  const files=Array.from({length:13},(_,i)=>({
    name:"item-"+String(i+1).padStart(2,"0")+".bin",mimeType:"application/octet-stream",
    buffer:randomBytes(i===8 ? 300_123 : i>0 && i<8 ? 256*1024 : i*1234),
  }));
  try {
    await inspectWorker(peer);
    await pair(page,peer,drive.origin,"porch");
    await field(page,"Select files to upload").setInputFiles(files);
    await expect(open(peer,files.at(-1)!.name)).toBeVisible();
    await peer.keyboard.press("Control+a");
    const selected=button(peer,"Download selected");
    await expect(selected).toBeVisible();
    let downloads=0;
    peer.on("download",()=>downloads++);
    await peer.workers()[0].evaluate(()=>{
      const host=Reflect.get(globalThis,"syncHost");
      let members=0;
      Reflect.set(globalThis,"syncHost",async(op:string,args:unknown[])=>{
        if(op==="receive" && (args[0] as {remaining?:number}).remaining!==undefined && ++members===3)
          throw new Error("Interrupted ZIP member");
        return host(op,args);
      });
    });
    await selected.click();
    await expect(peer.getByRole("alert")).toContainText("Interrupted ZIP member");
    expect(downloads).toBe(0);
    await button(peer,"Dismiss error").click();
    const zip=await bytes(peer,()=>selected.click());
    const contents=unzipSync(zip.data);
    expect(downloads).toBe(1);
    expect(Object.keys(contents)).toEqual(files.map(file=>file.name));
    for (const file of files) expect(file.buffer.equals(contents[file.name])).toBe(true);
  } finally { await peer.close(); }
});

test("a failed background network check stays quiet until the user asks to sync",async({page,drive})=>{
  await register(page,drive.setup,"harbor");
  await sync(page);
  const status=page.locator("#sync-status");
  const check=button(page,"Sync now");
  await expect(status).toHaveText("Synced");
  await drive.stop();
  try {
    // Wait for the scheduled check to finish, even if it fails too quickly
    // for Playwright to see the button disabled.
    const probe=await check.evaluateHandle(button=>{
      const state={started:false};
      const observer=new MutationObserver(()=>{
        if (button.hasAttribute("disabled")) {
          state.started=true;
          observer.disconnect();
        }
      });
      observer.observe(button,{attributes:true,attributeFilter:["disabled"]});
      window.dispatchEvent(new Event("offline"));
      return state;
    });
    await expect.poll(()=>probe.evaluate(s=>s.started),{timeout:10_000}).toBe(true);
    await expect(check).toBeEnabled();
    await expect(status).toHaveText("Offline");
    await expect(page.getByRole("alert")).toHaveCount(0);
    await check.click();
    await expect(page.getByRole("alert")).toContainText("Could not reach the drive");
  } finally { await drive.start(false); }
  await sync(page);
  await expect(status).toHaveText("Synced");
});

test("a reachable local server recovers without a browser online event",async({page,drive})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"lake");
  await sync(page);
  await expect(page.locator(".storage")).not.toContainText("Checking space");
  const status=page.locator("#sync-status");
  await expect(status).toHaveText("Synced");
  // A LAN can be reachable while the browser still reports no Internet.
  // Do not send a matching online event or click Sync now.
  await page.evaluate(()=>window.dispatchEvent(new Event("offline")));
  await expect(status).toHaveText("Offline");
  await expect(status).toHaveText("Synced",{timeout:10_000});
  await expect(page.getByRole("alert")).toHaveCount(0);
});

test("a response from before a disconnect cannot clear the offline indicator",async({page,drive})=>{
  await inspectWorker(page);
  await page.addInitScript(()=>{
    window.Worker=class extends Worker {
      constructor(url:string|URL,options?:WorkerOptions) {
        super(url,options);
        this.addEventListener("message",({data})=>{
          if(data?.transfers) Reflect.set(window,"lastContact",data.transfers.lastContact);
        });
      }
    };
  });
  await register(page,drive.setup,"harbor");
  await sync(page);
  const status=page.locator("#sync-status");
  await expect(status).toHaveText("Synced");
  const probe=await page.workers()[0].evaluateHandle(()=>{
    // Keep a real server reply in flight, then prevent later replies
    // from hiding which request updated the connection indicator.
    const fetch=globalThis.fetch.bind(globalThis);
    let first!:()=>void,rest!:()=>void;
    const pending=new Promise<void>(done=>first=done);
    const others=new Promise<void>(done=>rest=done);
    const state={held:false,first,rest};
    globalThis.fetch=async(input,init)=>{
      const reply=await fetch(input,init);
      if (!state.held && reply.ok) {state.held=true;await pending;}
      else await others;
      return reply;
    };
    return state;
  });
  try {
    await button(page,"Sync now").click();
    await expect.poll(()=>probe.evaluate(s=>s.held)).toBe(true);
    const at=await page.evaluate(()=>{
      window.dispatchEvent(new Event("offline"));
      return Date.now();
    });
    await expect(status).toHaveText("Offline");
    await probe.evaluate(s=>s.first());
    await page.waitForFunction(t=>Reflect.get(window,"lastContact")>=t,at);
    await expect(status).toHaveText("Offline");
  } finally { await probe.evaluate(s=>{s.first();s.rest();}); }
  await sync(page);
  await expect(status).toHaveText("Synced");
});

test("a stalled disk save leaves other tabs downloading, and closing the save dialog is not an error",async({page,context,drive},info)=>{
  test.skip(!await page.evaluate(()=>"SharedWorker" in window),"Requires shared workers");
  await context.addInitScript(()=>{
    Object.defineProperty(window,"showSaveFilePicker",{configurable:true,value:async()=>{
      if (document.documentElement.dataset.cancel) throw new DOMException("Closed","AbortError");
      return {createWritable:async()=>new WritableStream({
        async write() {
          document.documentElement.dataset.writing="yes";
          await new Promise<void>(done=>window.addEventListener("resumeOutput",()=>done(),{once:true}));
          throw new Error("The disk was removed.");
        },
      })};
    }});
  });
  await register(page,drive.setup);
  const name="Long voyage.bin";
  const file=info.outputPath(name);
  await writeFile(file,"");
  await truncate(file,65*1024*1024);
  await add(page,"Notes.txt","Launch before the wind");
  await field(page,"Select files to upload").setInputFiles(file);
  await expect(open(page,name)).toBeVisible({timeout:60_000});
  await sync(page);
  const second=await context.newPage();
  await second.goto(drive.origin);
  await expect(open(second,"Notes.txt")).toBeVisible();

  await page.evaluate(()=>{document.documentElement.dataset.cancel="yes";});
  await action(page,name,"Version history");
  await button(page,"Download").click();
  await expect(button(page,"Download")).toBeEnabled();
  await expect(dialog(page).getByRole("alert")).toHaveCount(0);
  await button(page,"Close").click();

  await page.evaluate(()=>{delete document.documentElement.dataset.cancel;});
  await action(page,name,"Download");
  await expect(page.locator("html")).toHaveAttribute("data-writing","yes");
  const small=await bytes(second,()=>action(second,"Notes.txt","Download"));
  expect(small.data.toString()).toBe("Launch before the wind");
  await page.evaluate(()=>window.dispatchEvent(new Event("resumeOutput")));
  await expect(page.getByRole("alert")).toContainText("The disk was removed.");
});

test("a failed check after returning to Drive updates the badge even with a live socket",async({page,drive})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"cliff");
  await sync(page);
  await expect(page.locator(".storage")).not.toContainText("Checking space");
  const status=page.locator("#sync-status");
  const check=button(page,"Sync now");
  await expect(status).toHaveText("Synced");
  await button(page,"Sync details").click();
  await expect(dialog(page).getByText("Connected",{exact:true})).toBeVisible();
  await button(page,"Close").click();
  // Only HTTP has failed. The browser hasn't noticed a network change
  // and the worker has not seen the live socket close.
  const outage=await page.workers()[0].evaluateHandle(()=>{
    const fetch=globalThis.fetch;
    const probe={failed:0,restore:()=>{globalThis.fetch=fetch;}};
    globalThis.fetch=async(input)=>{
      const url=new URL(input instanceof Request?input.url:input);
      if (url.pathname.endsWith("/spaces")) probe.failed++;
      throw new TypeError("Network unavailable");
    };
    return probe;
  });
  try {
    await page.evaluate(()=>document.dispatchEvent(new Event("visibilitychange")));
    await expect.poll(()=>outage.evaluate(s=>s.failed)).toBeGreaterThan(0);
    await expect(check).toBeEnabled();
    await expect(status).toHaveText("Offline");
    await expect(page.getByRole("alert")).toHaveCount(0);
    await check.click();
    const alert=page.getByRole("alert");
    await expect(alert).toContainText("Could not reach the drive");
    const checks=await outage.evaluate(s=>s.failed);
    await expect.poll(()=>outage.evaluate(s=>s.failed),{timeout:10_000}).toBeGreaterThan(checks);
    await expect(status).toHaveText("Offline");
    await expect(alert).toContainText("Could not reach the drive");
  } finally {await outage.evaluate(s=>s.restore());}
  await page.evaluate(()=>document.dispatchEvent(new Event("visibilitychange")));
  await expect(status).toHaveText("Synced");
  await expect(page.getByRole("alert")).toHaveCount(0);
});
