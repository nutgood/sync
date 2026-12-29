import { unzipSync } from "fflate";
import { expect, test } from "./modules";
import { odf } from "./office-fixtures";

test("a stalled worker is replaced and the next save keeps every change",async({sources})=>{
  await sources.clock.install();
  const document=(await odf("odt",xml=>xml.replace("Fieldwork","First").replace("Monitor the tide at the pier.","Second"))).toString("base64");
  const handle=await sources.evaluateHandle(async data=>{
    const {Basic}=await import("/src/office/basic.ts" as string);
    const basic=await new Basic("odt").load(new Blob([Uint8Array.from(atob(data),c=>c.charCodeAt(0))]));
    basic.pages[0].lines[0].write("First, edited");
    await basic.snapshot();
    // The worker never answers this request.
    const post=Worker.prototype.postMessage, stop=Worker.prototype.terminate, state={workers:0,failure:""};
    Worker.prototype.terminate=function(){state.workers++;stop.call(this);};
    Worker.prototype.postMessage=()=>{Worker.prototype.postMessage=post;};
    basic.pages[0].lines[1].write("Second, edited");
    void basic.snapshot().catch((error:Error)=>{state.failure=error.message;});
    return {basic,state};
  },document);
  await sources.clock.runFor(31_000);
  await expect.poll(()=>handle.evaluate(({state})=>state)).toEqual({workers:1,failure:expect.stringContaining("Your changes are still here")});
  const saved=await handle.evaluate(async({basic})=>Array.from(new Uint8Array(await (await basic.snapshot() as Blob).arrayBuffer())));
  const xml=new TextDecoder().decode(unzipSync(Uint8Array.from(saved))["content.xml"]);
  expect(xml).toContain("First, edited");
  expect(xml).toContain("Second, edited");
});

test("starting Office removes the files of an earlier engine",async({sources})=>{
  await sources.route("**/engine.json*",route=>route.fulfill({contentType:"text/javascript",
    body:`export default [{name:"soffice.js",size:0,sha256:"47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="}]`}));
  const result=await sources.evaluate(async()=>{
    const {collect,installed}=await import("/src/office/assets.ts" as string);
    const cache=await caches.open("drive-office-v1");
    const current="/office/v1/verified/"+encodeURIComponent("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=");
    await cache.put(current,new Response(""));
    await cache.put("/office/v1/verified/older",new Response("old"));
    const {cached}=await collect("local",()=>false,new AbortController().signal,()=>{});
    const left=(await cache.keys()).map(entry=>new URL(entry.url).pathname);
    return {cached,installed:await installed(),kept:left.length===1 && left[0]===current};
  });
  expect(result).toEqual({cached:true,installed:true,kept:true});
});
