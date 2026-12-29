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
