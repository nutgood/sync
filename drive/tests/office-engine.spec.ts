import { expect, test } from "./modules";
import type { Page } from "@playwright/test";

// Speaks the private port protocol of frame.js without an Office package.
// Tests hold replies to simulate slow or crashed engines.
const engine=`<!doctype html><script>
  let port;
  const held=new Set(), waiting=[], ops=[];
  const answer=({op,id})=>port.postMessage({id,blob:["save","pdf"].includes(op)?new Blob([op+" "+ops.filter(o=>o===op).length]):undefined});
  addEventListener("message",e=>{
    port=e.ports[0];
    port.onmessage=()=>{
      port.onmessage=({data})=>{
        ops.push(data.op);
        if(held.has(data.op)) waiting.push(data); else answer(data);
      };
      port.postMessage({type:"ready"});
    };
    port.postMessage({type:"supported"});
  },{once:true});
</script>`;

type Engine={held:Set<string>;waiting:{op:string;id:number}[];port:MessagePort;answer:(m:{op:string;id:number})=>void};
declare const ops:string[], held:Engine["held"], waiting:Engine["waiting"], port:Engine["port"], answer:Engine["answer"];
const frame=(page:Page)=>page.frames().find(f=>f.url().endsWith("/office/v1/editor"))!;
const hold=(page:Page,op:string)=>frame(page).evaluate(op=>{held.add(op);},op);
const release=(page:Page,op:string)=>frame(page).evaluate(op=>{held.delete(op);waiting.splice(0).forEach(answer);},op);

// Open a file in the full editor. The library or the draft store records
// the bytes it is given and can be told to fail.
async function engineRoutes(page:Page){
  await page.clock.install();
  await page.route("**/office/v1/mode",route=>route.fulfill({body:"local"}));
  await page.route("**/office/v1/editor",route=>route.fulfill({contentType:"text/html",body:engine,
    headers:{"Cross-Origin-Resource-Policy":"cross-origin","Cross-Origin-Embedder-Policy":"require-corp"}}));
  await page.route("**/engine.json*",route=>route.fulfill({contentType:"text/javascript",body:"export default []"}));
}
async function edit(page:Page,native:boolean){
  await engineRoutes(page);
  return page.evaluateHandle(async native=>{
    const load=(path:string)=>import(path);
    const [{Runtime},{Editing},{office},{DocumentUnreachable,DocumentConflict}]=await Promise.all([load("/src/office/runtime.svelte.ts"),
      load("/src/office/editing.svelte.ts"),load("/src/office/handlers.ts"),load("/src/filesystem/office.ts")]);
    const saves:string[]=[],downloads:Promise<string>[]=[],drafts:string[]=[];
    const state={failSaves:0,failDrafts:0,attempts:0,reason:"refused",uploading:undefined as Promise<void>|undefined,publish:()=>{}};
    const create=URL.createObjectURL;
    URL.createObjectURL=object=>{if(object instanceof Blob && object.size<100) downloads.push(object.text());return create(object);};
    HTMLAnchorElement.prototype.click=()=>{};
    const file={space:"s",id:"n",name:"Report.odt",version:"1",size:4,kind:"file",media:null,mount:null};
    const bridge={async call(op:string,args:{version:string},blob?:Blob){
      if(op==="stageDraft"){
        if(state.failDrafts-->0) throw Error("Browser storage is busy");
        drafts.push(await blob!.text());
        return {...args,revision:String(drafts.length)};
      }
      if(op==="saveOffice"){saves.push(await blob!.text());return String(saves.length+1);}
    }};
    const server=native?{async forget(){},async save(file:object,blob:Blob,signal:AbortSignal){
      state.attempts++;
      // As in the library, an upload can only be stopped before it is published.
      if(state.uploading) await Promise.race([state.uploading,new Promise((_,fail)=>signal.addEventListener("abort",()=>fail(signal.reason)))]);
      if(state.failSaves-->0) throw state.reason==="conflict" ? new DocumentConflict() : state.reason==="refused" ? Error("The library is full.")
        : new DocumentUnreachable("Can’t reach this library.",state.reason==="unconfirmed");
      saves.push(await blob.text());
      return {...file,version:String(saves.length+1)};
    }}:undefined;
    const runtime=new Runtime(document.body);
    const api=await office.open(file,new Blob(["open"]),{readonly:false,editable:true},{runtime,page:1,full:true});
    const editor=new Editing({bridge,account:"a"},file,api,()=>{},{server,version(){},copy(){}},null);
    runtime.onNotice=(notice:string)=>{
      if(notice==="modified") editor.changed();
      if(notice==="closed") editor.engineClosed();
    };
    return {runtime,editor,saves,drafts,downloads,state};
  },native);
}

for(const reason of ["failed","closed"]) test("a native document stays downloadable after its engine is "+reason,async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(async({editor})=>{editor.changed();await editor.flush();editor.changed();});
  // A crash removes the frame, possibly before it can answer.
  await frame(page).evaluate(type=>port.postMessage({type}),reason).catch(()=>{});
  await expect.poll(()=>session.evaluate(({editor})=>editor.stopped)).toBe(true);
  // Neither the pending capture nor the autosave may hide what to do next,
  // or publish a draft that is known to be incomplete.
  await page.clock.runFor(120_000);
  const result=await session.evaluate(async({editor,saves,downloads})=>{
    const ok=await editor.download();
    return {ok,error:editor.error,dirty:editor.dirty,saves,downloads:await Promise.all(downloads)};
  });
  expect(result).toEqual({ok:true,dirty:true,saves:[],downloads:["save 1"],
    error:"The full editor closed. Download your latest changes before closing. Edits made after it was captured may be missing."});
});

test("a failed native save keeps its bytes after the engine stops",async({sources:page})=>{
  const session=await edit(page,true);
  const result=await session.evaluate(async({runtime,editor,state,downloads})=>{
    state.failSaves=1;
    editor.changed();
    const saved=await editor.save();
    const error=editor.error;
    runtime.stop();
    await editor.download();
    return {saved,error,after:editor.error,downloads:await Promise.all(downloads)};
  });
  expect(result).toEqual({saved:false,error:"The library is full.",
    after:"The full editor closed. Download your latest changes before closing.",downloads:["save 1"]});
});

test("a complete draft is still published after the engine stops",async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(async({runtime,editor})=>{editor.changed();await editor.flush();runtime.stop();});
  await page.clock.runFor(10_000);
  await expect.poll(()=>session.evaluate(({saves,editor})=>[saves,editor.error])).toEqual([["save 1"],"The full editor closed. Your changes are saved."]);
});

test("a save that can't reach the library is repeated without another edit",async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(({editor,state})=>{Object.assign(state,{failSaves:3,reason:"offline"});editor.changed();});
  const attempts=()=>session.evaluate(({state})=>state.attempts);
  await page.clock.runFor(6_000);
  await expect.poll(attempts).toBe(1);
  expect(await session.evaluate(({editor})=>[editor.error,!!editor.draft])).toEqual(["Can’t reach this library. Drive keeps trying while this file is open.",true]);
  // Each failure waits longer than the one before.
  await page.clock.runFor(5_500);
  await expect.poll(attempts).toBe(2);
  await page.clock.runFor(5_500);
  expect(await attempts()).toBe(2);
  await page.clock.runFor(5_000);
  await expect.poll(attempts).toBe(3);
  // Being back online is reason enough to try at once.
  await page.evaluate(()=>window.dispatchEvent(new Event("online")));
  await expect.poll(()=>session.evaluate(({saves,editor,state})=>[saves,editor.error,editor.draft,state.attempts])).toEqual([["save 1"],"",null,4]);
  await page.evaluate(()=>window.dispatchEvent(new Event("online")));
  await page.clock.runFor(120_000);
  expect(await attempts()).toBe(4);
});

for(const reason of ["conflict","refused"]) test("a save that is "+(reason==="conflict"?"in conflict":reason)+" is not repeated",async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(async({editor,state},reason)=>{Object.assign(state,{failSaves:1,reason});editor.changed();await editor.save();},reason);
  await page.evaluate(()=>window.dispatchEvent(new Event("online")));
  await page.clock.runFor(200_000);
  const result=await session.evaluate(({editor,saves,state})=>({attempts:state.attempts,saves,conflict:editor.conflict,draft:!!editor.draft}));
  expect(result).toEqual({attempts:1,saves:[],conflict:reason==="conflict",draft:true});
});

for(const stopped of [true,false]) test("nothing is published while asking about discarding, with the engine "+(stopped?"stopped":"running"),async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(async({runtime,editor},stopped)=>{
    editor.changed();
    await editor.flush();
    if(stopped) runtime.stop();
    editor.hold();
  },stopped);
  await page.clock.runFor(20_000);
  await page.evaluate(()=>window.dispatchEvent(new Event("online")));
  expect(await session.evaluate(({saves})=>saves)).toEqual([]);
  // Keep editing starts the autosave again.
  await session.evaluate(({editor})=>editor.resume());
  await page.clock.runFor(6_000);
  await expect.poll(()=>session.evaluate(({saves})=>saves)).toEqual(["save 1"]);
  if(stopped) return;
  await session.evaluate(async({editor})=>{editor.changed();await editor.flush();editor.hold();});
  expect(await session.evaluate(({editor})=>editor.finish(true))).toBe(true);
  await page.clock.runFor(60_000);
  expect(await session.evaluate(({editor,saves})=>[editor.landed,saves])).toEqual([false,["save 1"]]);
});

test("discarding stops an upload under way, or says that it already landed",async({sources:page})=>{
  for(const landed of [false,true]){
    const session=await edit(page,true);
    await session.evaluate(({editor,state})=>{
      state.uploading=new Promise(resolve=>{state.publish=resolve;});
      editor.changed();
      void editor.save();
    });
    await expect.poll(()=>session.evaluate(({state})=>state.attempts)).toBe(1);
    await session.evaluate(({runtime,editor})=>{runtime.stop();editor.hold();});
    if(landed) await session.evaluate(({state})=>state.publish());
    await expect.poll(()=>session.evaluate(({editor})=>[editor.landed,editor.saving])).toEqual([landed,!landed]);
    const closed=await session.evaluate(({editor})=>editor.finish(true));
    await session.evaluate(({state})=>state.publish());
    await page.clock.runFor(60_000);
    expect(await session.evaluate(({editor,saves})=>[editor.landed,saves])).toEqual([landed,landed?["save 1"]:[]]);
    expect(closed).toBe(true);
    await page.reload();
  }
});

test("a preview that takes the engine down leaves the full editor available",async({sources:page})=>{
  for(const early of [false,true]){
    await engineRoutes(page);
    // Only an online browser replays a stalled load in a second frame.
    const session=await page.evaluateHandle(async()=>{
      Object.defineProperty(navigator,"onLine",{value:false,configurable:true});
      const load=(path:string)=>import(path);
      const [{Runtime},{View},{blank}]=await Promise.all([load("/src/office/runtime.svelte.ts"),load("/src/office/view.svelte.ts"),load("/src/office/new.ts")]);
      const bytes=blank("odt");
      const engines:{disposed:boolean}[]=[];
      const engine=()=>{
        if(!engines.length || engines.at(-1)!.disposed) engines.push(new Runtime(document.body));
        return engines.at(-1);
      };
      const server={read:async()=>bytes,save:async(file:object)=>file};
      const file={space:"filesystem:a",id:"early"+Math.random(),name:"Report.odt",version:"1",size:bytes.size,kind:"file",media:null,mount:null};
      const view=new View({account:"a",bridge:{}},file,{engine,server,edit:true,change(){},copied(){}});
      return {view,engines,opening:undefined as Promise<void>|undefined};
    });
    await session.evaluate(({view})=>view.runtime.inspect());
    await hold(page,"render");
    await session.evaluate(({view})=>view.start());
    await expect.poll(()=>frame(page).evaluate(()=>waiting.length)).toBe(1);
    // Edit can also be waiting behind the preview when its time runs out.
    if(early) await session.evaluate(state=>{state.opening=state.view.editPreferred();});
    await page.clock.runFor(70_000);
    await expect.poll(()=>session.evaluate(({engines})=>engines.map(e=>e.disposed))).toEqual([true,false]);
    await expect.poll(()=>session.evaluate(({view})=>view.runtime.available)).toBe(true);
    if(early) await session.evaluate(state=>state.opening);
    else {
      // The new engine doesn't start until it is wanted.
      expect(await session.evaluate(({view})=>view.runtime.ready)).toBe(false);
      await session.evaluate(({view})=>view.editPreferred());
    }
    expect(await session.evaluate(({view})=>[view.full,!!view.editor,view.warning])).toEqual([true,true,""]);
    expect(await frame(page).evaluate(()=>ops)).toEqual(["open","activate"]);
    // The editor listens to the engine that has its document.
    await frame(page).evaluate(()=>port.postMessage({type:"modified"}));
    await expect.poll(()=>session.evaluate(({view})=>view.editor.dirty || !!view.editor.draft)).toBe(true);
    await page.reload();
  }
});

test("an open document survives slow saves and exports",async({sources:page})=>{
  const session=await edit(page,true);
  for(const op of ["save","pdf"]){
    await hold(page,op);
    const reply=session.evaluate(async({editor,runtime},op)=>{
      if(op==="pdf") return (await editor.pdf()).text();
      editor.changed();
      return editor.save();
    },op);
    await expect.poll(()=>frame(page).evaluate(()=>waiting.length)).toBe(1);
    await page.clock.runFor(200_000);
    expect(await session.evaluate(({runtime,editor})=>[runtime.slow,runtime.disposed,editor.stopped])).toEqual([true,false,false]);
    await release(page,op);
    expect(await reply).toBe(op==="pdf"?"pdf 1":true);
    expect(await session.evaluate(({runtime,saves})=>[runtime.slow,saves])).toEqual([false,["save 1"]]);
  }
});

test("a slow engine can be stopped, and one that can't close doesn't trap the user",async({sources:page})=>{
  const session=await edit(page,true);
  await hold(page,"close");
  const closing=session.evaluate(async({editor})=>{editor.changed();return editor.finish();});
  await expect.poll(()=>frame(page).evaluate(()=>waiting.length)).toBe(1);
  await page.clock.runFor(61_000);
  expect(await closing).toBe(true);
  expect(await session.evaluate(({runtime,saves})=>[runtime.disposed,saves])).toEqual([true,["save 1"]]);
});

test("a failed draft is retried without another edit and then saved",async({sources:page})=>{
  const session=await edit(page,false);
  await session.evaluate(({editor,state})=>{state.failDrafts=2;editor.changed();});
  await expect.poll(async()=>{
    await page.clock.runFor(2_000);
    return session.evaluate(({drafts,editor})=>[drafts,editor.error]);
  }).toEqual([["save 3"],""]);
  expect(await session.evaluate(({editor})=>editor.dirty)).toBe(false);
  await page.clock.runFor(10_000);
  await expect.poll(()=>session.evaluate(({saves})=>saves)).toEqual(["save 3"]);
});

test("a file the engine can't read doesn't block the next one or erase an open document",async({sources:page})=>{
  const result=await page.evaluate(async()=>{
    const {port1,port2}=new MessageChannel();
    const files=new Map<string,Uint8Array>();
    const started:string[]=[];
    const engine={onmessage:undefined as unknown,postMessage:(m:{op:string;id:number;ext:string})=>{
      started.push(m.op+" "+m.ext);
      queueMicrotask(()=>(engine.onmessage as (e:object)=>void)({data:{id:m.id,op:m.op}}));
    }};
    Object.assign(window,{canvas:document.body.appendChild(document.createElement("canvas")),
      Module:{uno_main:Promise.resolve(engine),drivePort:port2},
      FS:{unlink:(name:string)=>files.delete(name),writeFile:(name:string,data:Uint8Array)=>files.set(name,data)}});
    await import("/src/office/editor.js" as string);
    let id=0;
    const send=(message:object)=>new Promise<boolean>(resolve=>{
      port1.onmessage=({data})=>resolve(!data.failed);
      port1.postMessage({...message,id:++id});
    });
    const broken={arrayBuffer:null};
    const blob=new Blob(["data"]);
    return {
      broken:await send({op:"convert",ext:"doc",blob:broken}),
      next:await send({op:"open",ext:"odt",blob}),
      second:await send({op:"render",ext:"docx",blob}),
      started,files:[...files.keys()],
    };
  });
  expect(result).toEqual({broken:false,next:true,second:false,started:["open odt"],files:["/tmp/drive.odt"]});
});
