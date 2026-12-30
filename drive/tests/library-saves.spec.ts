import { expect, test } from "./modules";
import type { Page } from "@playwright/test";

type Harness=typeof import("./library.svelte");
const start=async(page:Page,...names:string[])=>{
  await page.clock.install();
  return page.evaluateHandle(async names=>{
    const load=(path:string):Promise<Harness>=>import(path);
    return (await load("/tests/library.svelte.ts")).library(names);
  },names);
};

for(const kind of ["Office","text"] as const) test("an interrupted "+kind+" save after a lost reply doesn’t conflict with the earlier one",async({sources:page})=>{
  const name=kind==="Office"?"Log.odt":"Log.txt";
  for(const outside of [false,true]){
    const lib=await start(page,name);
    const result=await lib.evaluate(async(lib,{kind,name,outside})=>{
      const server=lib.documents(),item=server.item(lib.entry(name)),file=lib.entry(name);
      const save=(text:string)=>(kind==="Office"?server.save(item,new Blob([text])):lib.browser.write(name,new Blob([text]),file))
        .then(()=>"saved",(e:Error)=>e instanceof lib.DocumentConflict?"conflict":lib.reason(e));
      const results:string[]=[];
      lib.lose.reply.add("finish");
      results.push(await save("First"));
      // The first save is confirmed, then the connection drops for good.
      lib.lose.reply.clear();
      lib.lose.request.add("part").add("cancel");
      results.push(await save("Second"));
      lib.lose.request.clear();
      if(outside)lib.change(name,"Theirs");
      const last=save("Third");
      if(outside && kind==="text"){
        while(!lib.browser.conflict)await new Promise(done=>setTimeout(done,20));
        results.push("asked about "+lib.browser.conflict.name);
        lib.browser.conflict.save();
        await last;
      }else results.push(await last);
      return {results,contents:await lib.contents(),unfinished:lib.unfinished()};
    },{kind,name,outside});
    const unknown="Couldn’t confirm the save. Check your connection and save again.";
    expect(result).toEqual({
      results:[unknown,unknown,!outside?"saved":kind==="Office"?"conflict":"asked about Log (copy).txt"],
      contents:{[name]:outside?"Theirs":"Third"},unfinished:0,
    });
    await page.reload();
  }
});

test("a new Office file renamed after a lost reply is kept once",async({sources:page})=>{
  const lib=await start(page);
  const result=await lib.evaluate(async lib=>{
    const server=lib.documents();
    lib.lose.reply.add("finish");
    const first=await server.create("Draft.odt",new Blob(["a"])).catch((e:Error)=>e.message);
    lib.lose.reply.clear();
    await server.create("Log.odt",new Blob(["b"]));
    return {first,contents:await lib.contents()};
  });
  expect(result).toEqual({first:"Couldn’t confirm the save. Check your connection and save again.",contents:{"Log.odt":"b"}});
});

test("Save a copy skips a name used with a different spelling",async({sources:page})=>{
  const lib=await start(page,"report.odt","Report (copy).ODT");
  const result=await lib.evaluate(async lib=>{
    const server=lib.documents(),file=server.item(lib.entry("report.odt"));
    await server.copy(file,new Blob(["My edits"]));
    return lib.contents();
  });
  expect(result).toEqual({"report.odt":"original","Report (copy).ODT":"original","report (copy 2).odt":"My edits"});
});

test("saving a copy again after a lost reply doesn’t make another copy",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const result=await lib.evaluate(async lib=>{
    const server=lib.documents(),file=server.item(lib.entry("Log.odt"));
    lib.lose.reply.add("finish");
    await server.copy(file,new Blob(["a"])).catch(()=>{});
    lib.lose.reply.clear();
    await server.copy(file,new Blob(["b"]));
    return lib.contents();
  });
  expect(result).toEqual({"Log.odt":"original","Log (copy).odt":"b"});
});

for(const kind of ["Office","text","copy"] as const) test("a changed file after a lost reply leaves a way to save a new "+kind,async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const result=await lib.evaluate(async(lib,kind)=>{
    const server=lib.documents(),file=server.item(lib.entry("Log.odt"));
    const name=kind==="copy"?"Log (copy).odt":kind==="text"?"Draft.txt":"Draft.odt";
    const save=(name:string,data:Blob)=>kind==="copy"?server.copy(file,data):
      kind==="text"?lib.browser.write(name,data):server.create(name,data);
    lib.lose.reply.add("finish");
    const first=await save(name,new Blob(["Mine"])).then(()=>"saved",(e:Error)=>e.message);
    lib.lose.reply.clear();
    lib.change(name,"Theirs");
    // A same-name creation must never overwrite their version. The user
    // can rename the draft, or let Save a copy choose the next free name.
    let same="";
    if(kind==="Office")same=await save(name,new Blob(["Second"])).then(()=>"saved",(e:Error)=>e.message);
    await save("Next"+name.slice(-4),new Blob(["Latest"]));
    return {first,same,name,contents:await lib.contents(),unfinished:lib.unfinished()};
  },kind);
  const {name}=result;
  expect(result).toEqual({
    name,first:"Couldn’t confirm the save. Check your connection and save again.",
    same:kind==="Office"?"That name is already used. Choose a different name.":"",
    contents:{"Log.odt":"original",[name]:"Theirs",[kind==="copy"?"Log (copy 2).odt":"Next"+name.slice(-4)]:"Latest"},
    unfinished:0,
  });
});

test("a taken rename destination does not detach the editor from its own save",async({sources:page})=>{
  const lib=await start(page,"Taken.odt");
  const result=await lib.evaluate(async lib=>{
    const server=lib.documents();
    lib.lose.reply.add("finish");
    await server.create("First.odt",new Blob(["draft"])).catch(()=>{});
    lib.lose.reply.clear();
    const taken=await server.create("Taken.odt",new Blob(["wrong"])).then(()=>"saved",(e:Error)=>e.message);
    await server.create("Final.odt",new Blob(["latest"]));
    return {taken,contents:await lib.contents()};
  });
  expect(result).toEqual({taken:"That name is already used. Choose a different name.",
    contents:{"Taken.odt":"original","Final.odt":"latest"}});
});

for(const reported of ["before","by"]) test("an Office edit is saved once after signing in again, with the session lost "+reported+" the save",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const doc=await lib.evaluateHandle(lib=>lib.edit("Log.odt"));
  await lib.evaluate((lib,{doc,reported})=>{
    lib.lose.session=true;
    if(reported==="before")lib.pause(true);
    doc.type("Edited");
  },{doc,reported});
  await page.clock.runFor(6_000);
  const error=()=>doc.evaluate(({editor})=>editor.error);
  await expect.poll(error).toBe("Sign in again to use this library. Drive saves your changes once you’re connected again.");
  await lib.evaluate(lib=>lib.pause(true));
  await page.clock.runFor(300_000);
  const begun=()=>lib.evaluate(lib=>lib.calls.filter(op=>op==="begin").length);
  const before=await begun();
  await lib.evaluate(lib=>{lib.lose.session=false;lib.pause(false);});
  // No other edit, manual save or network change is needed.
  await expect.poll(()=>lib.evaluate(lib=>lib.contents())).toEqual({"Log.odt":"Edited"});
  await expect.poll(()=>doc.evaluate(({editor})=>[editor.error,editor.dirty,editor.draft])).toEqual(["",false,null]);
  await page.clock.runFor(300_000);
  await lib.evaluate(lib=>{lib.pause(true);});
  await lib.evaluate(lib=>{lib.pause(false);});
  await page.clock.runFor(300_000);
  expect(await begun()).toBe(before+1);
});

test("signing in again doesn’t save while asking about discarding, or without write access",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const doc=await lib.evaluateHandle(lib=>lib.edit("Log.odt"));
  await lib.evaluate(async(lib,{editor,type})=>{
    lib.pause(true);
    type("Edited");
    await editor.save();
    editor.hold();
    lib.pause(false);
  },doc);
  await page.clock.runFor(300_000);
  expect(await lib.evaluate(lib=>lib.calls.filter(op=>op==="begin"))).toEqual([]);
  // This time the account comes back as a reader.
  await lib.evaluate((lib,{editor})=>{
    lib.pause(true);
    lib.grant("reader");
    editor.resume();
  },doc);
  await page.clock.runFor(6_000);
  await expect.poll(()=>doc.evaluate(({editor})=>editor.error)).toContain("Sign in again");
  expect(await doc.evaluate(({server})=>[server.writable,server.editable])).toEqual([false,false]);
  await lib.evaluate(lib=>lib.pause(false));
  await expect.poll(()=>doc.evaluate(({editor})=>editor.error)).toBe("This library is not writable right now.");
  await page.clock.runFor(300_000);
  expect(await lib.evaluate(async lib=>[lib.calls.filter(op=>op==="begin"),await lib.contents()])).toEqual([[],{"Log.odt":"original"}]);
});

test("discarding an Office edit drops its unconfirmed upload without holding up closing",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const doc=await lib.evaluateHandle(lib=>lib.edit("Log.odt"));
  const closed=await lib.evaluate(async(lib,{editor,type})=>{
    lib.lose.request.add("finish");
    type("Never mind");
    await editor.save();
    const held=lib.unfinished();
    editor.hold();
    // The first attempts to clean up are lost as well.
    lib.lose.request.add("cancel");
    const ok=await editor.finish(true);
    return {ok,held,after:lib.unfinished(),unconfirmed:editor.unconfirmed};
  },doc);
  expect(closed).toEqual({ok:true,held:1,after:1,unconfirmed:true});
  await lib.evaluate(lib=>lib.lose.request.clear());
  await expect.poll(()=>lib.evaluate(lib=>lib.unfinished())).toBe(0);
  await page.clock.runFor(300_000);
  expect(await lib.evaluate(lib=>lib.contents())).toEqual({"Log.odt":"original"});
});

for(const stage of ["first","repeated"]) test("a discarded Office edit isn’t published by its "+stage+" save",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const doc=await lib.evaluateHandle(lib=>lib.edit("Log.odt"));
  const result=await lib.evaluate(async(lib,{doc:{editor,type},stage})=>{
    const wait=async(count:number)=>{while(lib.calls.filter(op=>op==="finish").length<count)await new Promise(done=>setTimeout(done,5));};
    lib.lose.request.add("finish");
    type("Never mind");
    if(stage==="repeated")await editor.save();
    const sent=lib.calls.filter(op=>op==="finish").length;
    void editor.save();
    // Discard before the lost request is repeated.
    await wait(sent+1);
    editor.hold();
    const closing=editor.finish(true);
    lib.lose.request.clear();
    return {closed:await closing,landed:editor.landed,unconfirmed:editor.unconfirmed};
  },{doc,stage});
  expect(result).toEqual({closed:true,landed:false,unconfirmed:true});
  await expect.poll(()=>lib.evaluate(lib=>lib.unfinished())).toBe(0);
  await page.clock.runFor(300_000);
  expect(await lib.evaluate(lib=>lib.contents())).toEqual({"Log.odt":"original"});
});

test("temporary server refusals are explained",async({sources:page})=>{
  const lib=await start(page);
  const text=await lib.evaluate(lib=>["rate_limited","unauthorized","signin_required","internal","unavailable","not_writer"]
    .map(code=>lib.reason(Error("Sync server returned "+code))));
  expect(text).toEqual([
    "The server is busy. Try again in a moment.","Sign in again to use this library.","Sign in again to use this library.",
    "The server ran into a problem. Try again in a moment.","Can’t reach this library. Check your connection and try again.",
    "This library is read-only for your account.",
  ]);
});

for(const kind of ["Office","text"] as const) test("retrying the same "+kind+" draft after a lost reply keeps one version",async({sources:page})=>{
  const name=kind==="Office"?"Log.odt":"Log.txt";
  const lib=await start(page,name);
  const result=await lib.evaluate(async(lib,{kind,name})=>{
    const server=lib.documents(),file=lib.entry(name),item=server.item(file);
    const save=()=>{
      const bytes=new Blob([new Uint8Array(1024*1024),"end"]);
      return kind==="Office"?server.save(item,bytes):lib.browser.write(name,bytes,file);
    };
    lib.lose.reply.add("finish");
    const first=await save().then(()=>"saved",()=> "lost");
    const receipt=lib.entry(name);
    lib.lose.reply.clear();
    await save();
    return {first,unchanged:lib.entry(name).revision===receipt.revision,
      writes:lib.calls.filter(c=>c==="part").length,checks:lib.calls.filter(c=>c==="read").length,
      unfinished:lib.unfinished()};
  },{kind,name});
  expect(result).toEqual({first:"lost",unchanged:true,writes:1,checks:1,unfinished:0});
});

test("confirming the same Office draft still checks for a newer version",async({sources:page})=>{
  const lib=await start(page,"Log.odt");
  const result=await lib.evaluate(async lib=>{
    const server=lib.documents(),item=server.item(lib.entry("Log.odt"));
    const save=()=>server.save(item,new Blob(["Mine"]));
    lib.lose.reply.add("finish");
    await save().catch(()=>{});
    lib.lose.reply.clear();
    lib.change("Log.odt","Theirs");
    const outcome=await save().then(()=>"saved",e=>e instanceof lib.DocumentConflict?"conflict":"other");
    return {outcome,contents:await lib.contents()};
  });
  expect(result).toEqual({outcome:"conflict",contents:{"Log.odt":"Theirs"}});
});
