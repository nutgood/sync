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
declare const held:Engine["held"], waiting:Engine["waiting"], port:Engine["port"], answer:Engine["answer"];
const frame=(page:Page)=>page.frames().find(f=>f.url().endsWith("/office/v1/editor"))!;
const hold=(page:Page,op:string)=>frame(page).evaluate(op=>{held.add(op);},op);
const release=(page:Page,op:string)=>frame(page).evaluate(op=>{held.delete(op);waiting.splice(0).forEach(answer);},op);

// Open a file in the full editor. The library or the draft store records
// the bytes it is given and can be told to fail.
async function edit(page:Page,native:boolean){
  await page.clock.install();
  await page.route("**/office/v1/mode",route=>route.fulfill({body:"local"}));
  await page.route("**/office/v1/editor",route=>route.fulfill({contentType:"text/html",body:engine,
    headers:{"Cross-Origin-Resource-Policy":"cross-origin","Cross-Origin-Embedder-Policy":"require-corp"}}));
  await page.route("**/engine.json*",route=>route.fulfill({contentType:"text/javascript",body:"export default []"}));
  return page.evaluateHandle(async native=>{
    const load=(path:string)=>import(path);
    const [{Runtime},{Editing},{office}]=await Promise.all([load("/src/office/runtime.svelte.ts"),
      load("/src/office/editing.svelte.ts"),load("/src/office/handlers.ts")]);
    const saves:string[]=[],downloads:Promise<string>[]=[],drafts:string[]=[];
    const state={failSaves:0,failDrafts:0};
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
    const server=native?{async save(file:object,blob:Blob){
      if(state.failSaves-->0) throw Error("Can’t reach this library");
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
  await frame(page).evaluate(type=>port.postMessage({type}),reason);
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
  expect(result).toEqual({saved:false,error:"Can’t reach this library",
    after:"The full editor closed. Download your latest changes before closing.",downloads:["save 1"]});
});

test("a complete draft is still published after the engine stops",async({sources:page})=>{
  const session=await edit(page,true);
  await session.evaluate(async({runtime,editor})=>{editor.changed();await editor.flush();runtime.stop();});
  await page.clock.runFor(10_000);
  await expect.poll(()=>session.evaluate(({saves,editor})=>[saves,editor.error])).toEqual([["save 1"],"The full editor closed. Your changes are saved."]);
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
