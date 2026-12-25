import { createHash, randomBytes } from "node:crypto";
import { writeFile } from "node:fs/promises";
import { readableHome, inspectWorker, expect, register, test } from "./fixtures";
import { action, add, button, bytes, dialog, field, newFolder, open, pair, sync } from "./actions";

test("a new device saves a file above the streaming threshold intact",async ({drive,page,browser,browserName},info) => {
  test.setTimeout(180_000);
  const name = "Field recording.bin";
  const file = info.outputPath(name);
  // Cross the ordinary 128 MiB cache budget for the worker and fallback
  // checks. The other engines still cross the streaming save threshold.
  const original = randomBytes((browserName==="chromium"?129:65)*1024*1024+117);
  await writeFile(file,original);
  if(browserName==="chromium") await inspectWorker(page);
  await register(page,drive.setup,"river");
  // Exercise worker completion out of order, a missing reply, a short
  // container and a return to serial scanning. The final digest on the
  // other device covers all four paths.
  const upload=browserName!=="chromium" ? null : await page.workers()[0].evaluateHandle(()=>{
    Object.defineProperty(navigator,"hardwareConcurrency",{value:16});
    Object.defineProperty(navigator,"deviceMemory",{value:8});
    const host=Reflect.get(globalThis,"syncHost");
    const stats={seals:0,good:0,blocks:0,serial:false};
    let release!:()=>void;
    const second=new Promise<void>(resolve=>{release=resolve;});
    Reflect.set(globalThis,"syncHost",async(op:string,args:unknown[])=>{
      if(op==="sealChunk"){
        const n=++stats.seals;
        const value=await host(op,args);
        if(n===1) await second;
        if(n===2) {release();return null;}
        if(n===3) return new Uint8Array(27);
        if(value instanceof Uint8Array) stats.good++;
        return value;
      }
      const result=await host(op,args);
      if(op==="scanBlock" && ++stats.blocks===110) {
        stats.serial=true;
        return [result[0],undefined];
      }
      return result;
    });
    return stats;
  });
  await field(page,"Select files to upload").setInputFiles(file);
  await expect(open(page,name)).toBeVisible({timeout:60_000});
  if(upload) {
    const {seals,good,serial}=await upload.jsonValue();
    if (readableHome) {
      expect(seals).toBe(0);
    } else {
      expect(seals).toBeGreaterThan(5);
      expect(good).toBeGreaterThan(0);
    }
    expect(serial).toBe(true);
  }
  await button(page,"Sync now").click();
  await expect(button(page,"Sync now")).toBeEnabled({timeout:60_000});
  await expect(page.getByRole("alert")).toHaveCount(0);

  const next = await browser.newPage();
  try {
    await inspectWorker(next);
    await pair(page,next,drive.origin,"river");
    await expect(open(next,name)).toBeVisible();
    const picker = await next.evaluate(() => typeof Reflect.get(window,"showSaveFilePicker") === "function");
    if (picker) {
      // Replace only the native dialog. The real FileSystemWritableFileStream
      // commits to this browser context's private file system.
      await next.evaluate(async name => {
        const root = await navigator.storage.getDirectory();
        const handle = await root.getFileHandle(name,{create:true});
        const seed = await handle.createWritable();
        await seed.write("Existing file");
        await seed.close();
        Object.defineProperty(window,"showSaveFilePicker",{value:async ({suggestedName}:{suggestedName:string}) =>
          root.getFileHandle(suggestedName)});
      },name);

      // Interrupt a later group of chunks after the writer has received data.
      // The existing file must survive and a retry must be able to replace it.
      let reads = 0;
      await next.context().route("**/chunks/read",route => ++reads <= 2 ? route.continue() : route.abort());
      await action(next,name,"Download");
      await expect(next.getByRole("alert")).toContainText(/connection|interrupted|offline/i,{timeout:30_000});
      expect(reads).toBeGreaterThan(2);
      const previous = await next.evaluate(async name => {
        const dir = await navigator.storage.getDirectory();
        const handle = await dir.getFileHandle(name);
        return (await handle.getFile()).text();
      },name);
      expect(previous).toBe("Existing file");
      await next.context().unroute("**/chunks/read");
      await button(next,"Dismiss error").click();
      const verifySave = async()=>{
        await action(next,name,"Download");
        await expect(next.locator(".transfer")).toHaveCount(0,{timeout:60_000});
        expect(await next.getByRole("alert").allTextContents()).toEqual([]);
        const saved = await next.evaluate(async name => {
          const dir = await navigator.storage.getDirectory();
          const handle = await dir.getFileHandle(name);
          const file = await handle.getFile();
          const hash = await crypto.subtle.digest("SHA-256",await file.arrayBuffer());
          return {size:file.size,hash:[...new Uint8Array(hash)]};
        },name);
        expect(saved.size).toBe(original.length);
        expect(saved.hash).toEqual([...createHash("sha256").update(original).digest()]);
      };
      if(browserName==="chromium"){
        // Make the capability decision deterministic on smaller CI machines.
        await next.workers()[0].evaluate(()=>{
          Object.defineProperty(navigator,"hardwareConcurrency",{value:8});
          Object.defineProperty(navigator,"deviceMemory",{value:8, configurable:true});
        });
        const probe=await next.evaluateHandle(()=>{
          const stats={created:0,closed:0,blocked:false,failed:0};
          const Original=Worker;
          window.Worker=class extends Original {
            private reader:boolean;
            constructor(url:string|URL,options?:WorkerOptions){
              const reader=options?.name==="Drive download verifier";
              if(reader && stats.blocked){stats.failed++;throw Error("Worker unavailable");}
              super(url,options);
              this.reader=reader;
              if(reader) stats.created++;
            }
            terminate(){
              if(this.reader) stats.closed++;
              super.terminate();
            }
          };
          return stats;
        });
        // Exhaust both fetch attempts for a later data group. The stream
        // must re-plan the unread suffix without restarting the destination.
        const interruption=await next.workers()[0].evaluateHandle(()=>{
          const original=globalThis.fetch.bind(globalThis);
          const stats={reads:0,broken:0};
          let dropped:BodyInit|null|undefined;
          globalThis.fetch=async(input,init)=>{
            if(String(input).endsWith("/chunks/read")){
              if(++stats.reads===4) dropped=init?.body;
              if(dropped && init?.body===dropped){
                stats.broken++;
                throw new TypeError("Connection interrupted");
              }
            }
            return original(input,init);
          };
          return stats;
        });
        await verifySave();
        expect((await interruption.jsonValue()).broken).toBe(2);
        const {created,closed}=await probe.jsonValue();
        if (readableHome) expect(created).toBe(0);
        else expect(created).toBeGreaterThan(0);
        expect(created).toBeLessThanOrEqual(4);
        expect(closed).toBe(created);
        await probe.evaluate(stats=>{stats.blocked=true;});
        await verifySave();
        const blocked=await probe.jsonValue();
        if (readableHome) expect(blocked.failed).toBe(0);
        else expect(blocked.failed).toBeGreaterThan(0);

        // On a small device Drive should never try to start the helper pool.
        await next.workers()[0].evaluate(()=>{
          Object.defineProperty(navigator,"deviceMemory",{value:2});
        });
        await verifySave();
        expect(await probe.jsonValue()).toEqual(blocked);
      } else await verifySave();
    } else {
      const saved = await bytes(next,() => action(next,name,"Download"),60_000);
      expect(saved.data.equals(original)).toBe(true);
    }
  } finally { await next.close(); }
});

test("a broken response retries just the unfinished group once and discards partial bytes",async ({drive,page,browser}) => {
  await register(page,drive.setup,"forest");
  const data=randomBytes(140_000);
  const name="Fragment.bin";
  await add(page,name,data,"application/octet-stream");
  await sync(page);
  const next=await browser.newPage();
  try {
    await inspectWorker(next);
    await pair(page,next,drive.origin,"forest");
    await expect(open(next,name)).toBeVisible();
    const probe=await next.workers()[0].evaluateHandle(()=>{
      const original=globalThis.fetch.bind(globalThis);
      const state={attempts:0,interrupted:false,sameGroup:false};
      let interruptedBody:BodyInit|null|undefined;
      globalThis.fetch=async(input,init)=>{
        if(!String(input).endsWith("/chunks/read")) return original(input,init);
        state.attempts++;
        if(state.attempts<=2) throw new TypeError("No connection");
        // The fresh device reads the manifest first. Cut the data group
        // after a partial body, then require a retry of that same request.
        if(state.attempts===5) state.sameGroup=!!interruptedBody && interruptedBody===init?.body;
        const res=await original(input,init);
        if(state.attempts!==4) return res;
        interruptedBody=init?.body;
        const partial=new Uint8Array(await res.arrayBuffer()).slice(0,7000);
        return new Response(new ReadableStream({
          start(controller){controller.enqueue(partial);},
          pull(controller){
            state.interrupted=true;
            controller.error(new TypeError("Connection lost during response"));
          },
        }),{status:res.status,headers:res.headers});
      };
      return state;
    });
    await action(next,name,"Download");
    await expect(next.getByRole("alert")).toContainText(/connection|offline/i);
    expect(await probe.evaluate(s=>s.attempts)).toBe(2);
    await button(next,"Dismiss error").click();
    const saved=await bytes(next,()=>action(next,name,"Download"));
    expect(saved.data.equals(data)).toBe(true);
    expect(await probe.jsonValue()).toEqual({attempts:5,interrupted:true,sameGroup:true});
  } finally {await next.close();}
});

test("closing a preview during a cache write still records the stored chunk",async ({drive,page,browser}) => {
  await register(page,drive.setup,"lake");
  await newFolder(page,"Letters");
  await open(page,"Letters").click();
  const contents = randomBytes(260_000).toString("base64");
  await add(page,"letter.txt",contents);
  await sync(page);
  const next = await browser.newPage();
  try {
    await inspectWorker(next);
    await pair(page,next,drive.origin,"lake");
    // Avoid thumbnails so the first cache write is for the preview.
    await button(next,"List view").click();
    await open(next,"Letters").click();
    await expect(open(next,"letter.txt")).toBeVisible();
    const worker = next.workers()[0];
    const probe = await worker.evaluateHandle(() => {
      // Pause after the IndexedDB commit, before Rust sees it finish.
      // The worker remains free to receive the close message.
      let release!: () => void;
      const gate = new Promise<void>(done => release = done);
      const state = {held:false,cancelled:false,accounted:false,release};
      self.addEventListener("message",e => {
        if (state.held && "cancelPreview" in e.data) state.cancelled = true;
      });
      const host = Reflect.get(globalThis,"syncHost");
      Reflect.set(globalThis,"syncHost",async (op:string,args:unknown[]) => {
        const result = await host(op,args);
        if (!state.held && op === "commitBlobs" && args[0] === 1) {
          const group = args[1] as [string,Uint8Array][];
          const key = "01636163686500" + group[0][0]; // META, cache\0, container ID
          state.held = true;
          await gate;
          state.accounted = (await host("get",[key])) instanceof Uint8Array;
        }
        return result;
      });
      return state;
    });
    await open(next,"letter.txt").click();
    await expect.poll(() => probe.evaluate(s => s.held)).toBe(true);
    await button(next,"Close").click();
    await expect(dialog(next)).toHaveCount(0);
    await expect.poll(() => probe.evaluate(s => s.cancelled)).toBe(true);
    await probe.evaluate(s => s.release());
    await expect.poll(() => probe.evaluate(s => s.accounted),{timeout:4_000}).toBe(true);
    const retry = await bytes(next,() => action(next,"letter.txt","Download"));
    expect(retry.data.toString() === contents).toBe(true);
  } finally { await next.close(); }
});

test("an unavailable scanner worker falls back to the serial uploader",async({drive,page,browser})=>{
  await register(page,drive.setup,"ferry");
  const attempts = await page.evaluateHandle(()=>{
    // The page lends the sync engine a direct channel to each scanner.
    const probe = {count:0};
    Reflect.set(globalThis,"Worker",class {
      constructor(){ probe.count++; throw new Error("Scanner unavailable"); }
    });
    return probe;
  });
  const data=randomBytes(3*1024*1024+23);
  await add(page,"Offline scanner.bin",data,"application/octet-stream");
  expect(await attempts.evaluate(p=>p.count)).toBeGreaterThan(0);
  await sync(page);
  const peer=await browser.newPage();
  try {
    await pair(page,peer,drive.origin,"ferry");
    const saved=await bytes(peer,()=>action(peer,"Offline scanner.bin","Download"));
    expect(saved.data.equals(data)).toBe(true);
  } finally { await peer.close(); }
});

test("an interrupted upload repairs a gap without losing later acknowledged chunks",async({drive,page,browser,context,browserName},info)=>{
  test.skip(browserName !== "chromium","Interception of nested worker requests varies by engine.");
  test.setTimeout(120_000);
  await inspectWorker(page);
  await register(page,drive.setup,"marsh");
  const peer=await browser.newPage();
  const name="Sound archive.bin";
  const file=info.outputPath(name);
  // Stay below early streaming (16 MiB) but exceed a probe plus one
  // full group. The gap must be in the parallel part of the durable job.
  const contents=randomBytes(15*1024*1024+11);
  await writeFile(file,contents);
  try {
    await pair(page,peer,drive.origin,"marsh");
    let requested=0, laterAccepted=false;
    let release!:()=>void;
    const repair=new Promise<void>(resolve=>{release=resolve;});
    await context.route("**/chunks?reservation=*",async route=>{
      const position=++requested;
      if(position===1) return route.continue(); // bandwidth probe
      if(position===2){
        // Later acknowledgements cannot advance the durable prefix
        // while this one is missing.
        await repair;
        return route.abort("connectionreset");
      }
      if(position===3){
        const response=await route.fetch();
        laterAccepted=response.ok();
        await route.fulfill({response});
        return;
      }
      return route.continue();
    });
    try {
      await field(page,"Select files to upload").setInputFiles(file);
      await expect(open(page,name)).toBeVisible({timeout:30_000});
      await expect.poll(()=>laterAccepted,{timeout:15_000}).toBe(true);
      await expect(open(peer,name)).toHaveCount(0);
    } finally { release(); }
    await expect(open(peer,name)).toBeVisible({timeout:50_000});
    await context.unroute("**/chunks?reservation=*");
    const saved=await bytes(peer,()=>action(peer,name,"Download"),60_000);
    expect(saved.data.equals(contents)).toBe(true);
    await expect(page.getByRole("alert")).toHaveCount(0);
  } finally { await peer.close(); }
});

test("a failed grouped disk write publishes no partial file and can be retried",async({drive,page,browser},info)=>{
  await inspectWorker(page);
  await register(page,drive.setup,"forest");
  const peer=await browser.newPage();
  const name="Archive.bin";
  const payload=randomBytes(12*1024*1024);
  const path=info.outputPath(name);
  await writeFile(path,payload);
  try {
    await pair(page,peer,drive.origin,"forest");
    const probe=await page.workers()[0].evaluateHandle(()=>{
      const stats={failed:false,aborted:false,strict:false,committed:0};
      const counts=new WeakMap<IDBTransaction,number>();
      const put=IDBObjectStore.prototype.put;
      IDBObjectStore.prototype.put=function(...args:Parameters<typeof put>){
        if(this.name==="blobs" && String(args[1]).startsWith("2:")){
          const tx=this.transaction;
          const count=(counts.get(tx)??0)+1;
          counts.set(tx,count);
          if(count===2 && !stats.failed){
            stats.failed=true;
            stats.strict=tx.durability==="strict";
            tx.addEventListener("abort",()=>{stats.aborted=true;});
            throw new DOMException("Storage is full","QuotaExceededError");
          }
          if(count===2)tx.addEventListener("complete",()=>stats.committed++);
        }
        return put.apply(this,args);
      };
      return stats;
    });
    const select=()=>field(page,"Select files to upload").setInputFiles(path);
    await select();
    await expect(page.getByRole("alert")).toBeVisible({timeout:30_000});
    await expect.poll(()=>probe.evaluate(s=>s.aborted)).toBe(true);
    expect(await probe.evaluate(s=>s.strict)).toBe(true);
    await expect(open(page,name)).toHaveCount(0);
    await expect(open(peer,name)).toHaveCount(0);
    await button(page,"Dismiss error").click();
    await select();
    await expect(open(peer,name)).toBeVisible({timeout:45_000});
    expect(await probe.evaluate(s=>s.committed)).toBeGreaterThan(0);
    const saved=await bytes(peer,()=>action(peer,name,"Download"),40_000);
    expect(saved.data.equals(payload)).toBe(true);
  } finally {await peer.close();}
});

test("a full browser reclaims cached copies and retries a pending write",async({drive,page})=>{
  await inspectWorker(page);
  await register(page,drive.setup,"forest");
  const first=randomBytes(1024*1024);
  const next=randomBytes(640*1024);
  await add(page,"First.bin",first,"application/octet-stream");
  await sync(page);
  const probe=await page.workers()[0].evaluateHandle(()=>{
    const state={attempts:0,evictions:0};
    // Storage estimates include recoverable data. Both the preflight and
    // the real grouped write must allow space to be reclaimed.
    if(navigator.storage) Object.defineProperty(navigator.storage,"estimate",{
      value:async()=>({quota:16*1024*1024,usage:16*1024*1024}),
    });
    const put=IDBObjectStore.prototype.put;
    const remove=IDBObjectStore.prototype.delete;
    IDBObjectStore.prototype.put=function(...args:Parameters<typeof put>){
      if(this.name==="blobs" && String(args[1]).startsWith("2:") && ++state.attempts===1)
        throw new DOMException("Storage is full","QuotaExceededError");
      return put.apply(this,args);
    };
    IDBObjectStore.prototype.delete=function(...args:Parameters<typeof remove>){
      if(this.name==="blobs" && String(args[0]).startsWith("1:")) state.evictions++;
      return remove.apply(this,args);
    };
    return state;
  });
  await add(page,"Next.bin",next,"application/octet-stream");
  await sync(page);
  const stats=await probe.jsonValue();
  expect(stats.attempts).toBeGreaterThan(1);
  expect(stats.evictions).toBeGreaterThan(0);
  for(const [name,contents] of [["First.bin",first],["Next.bin",next]] as const){
    const saved=await bytes(page,()=>action(page,name,"Download"),30_000);
    expect(saved.data.equals(contents)).toBe(true);
  }
});

test("cache quota failure rolls back data and sizes together without blocking a save",async({drive,page,browser})=>{
  await register(page,drive.setup,"cedar");
  const contents=randomBytes(3*1024*1024);
  const name="Forest.bin";
  await add(page,name,contents,"application/octet-stream");
  await sync(page);
  const peer=await browser.newPage();
  try {
    await inspectWorker(peer);
    await pair(page,peer,drive.origin,"cedar");
    const probe=await peer.workers()[0].evaluateHandle(()=>{
      const state={full:true,attempts:0,aborted:0,committed:0,stale:false};
      const put=IDBObjectStore.prototype.put;
      const prefix="01636163686500";
      const seen=new WeakSet<IDBTransaction>();
      IDBObjectStore.prototype.put=function(...args:Parameters<typeof put>){
        const tx=this.transaction;
        const key=String(args[1]);
        if (this.name==="rows" && key.startsWith(prefix) && tx.objectStoreNames.contains("blobs") && !seen.has(tx)) {
          seen.add(tx);
          state.attempts++;
          tx.addEventListener("complete",()=>state.committed++);
          if (state.full) {
            const db=tx.db;
            tx.addEventListener("abort",()=>{
              const read=db.transaction(["rows","blobs"]);
              const row=read.objectStore("rows").get(key);
              const blob=read.objectStore("blobs").get("1:"+key.slice(prefix.length));
              read.oncomplete=()=>{
                if (row.result!==undefined || blob.result!==undefined) state.stale=true;
                state.aborted++;
              };
            });
            // Blob puts have already been queued in this same transaction.
            throw new DOMException("No room for cache metadata","QuotaExceededError");
          }
        }
        return put.apply(this,args);
      };
      return state;
    });
    const save=()=>bytes(peer,()=>action(peer,name,"Download"));
    expect((await save()).data.equals(contents)).toBe(true);
    await expect.poll(()=>probe.evaluate(s=>s.aborted)).toBeGreaterThanOrEqual(2);
    const stats=await probe.jsonValue();
    expect(stats.aborted).toBe(stats.attempts);
    expect(stats.committed).toBe(0);
    expect(stats.stale).toBe(false);
    await probe.evaluate(s=>{s.full=false;});
    expect((await save()).data.equals(contents)).toBe(true);
    expect(await probe.evaluate(s=>s.committed)).toBeGreaterThan(0);
    await expect(peer.getByRole("alert")).toHaveCount(0);
  } finally {await peer.close();}
});
