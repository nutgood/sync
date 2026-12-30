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
    const {collect,cachedParts}=await import("/src/office/assets.ts" as string);
    const cache=await caches.open("drive-office-v1");
    const current="/office/v1/verified/"+encodeURIComponent("47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=");
    await cache.put(current,new Response(""));
    await cache.put("/office/v1/verified/older",new Response("old"));
    const {cached}=await collect("local",()=>false,new AbortController().signal,()=>{});
    const left=(await cache.keys()).map(entry=>new URL(entry.url).pathname);
    return {cached,parts:await cachedParts(),kept:left.length===1 && left[0]===current};
  });
  expect(result).toEqual({cached:true,parts:1,kept:true});
});

test("an interrupted Office installation rejects a complete file with the wrong digest",async({sources})=>{
  await sources.route("**/engine.json*",route=>route.fulfill({contentType:"text/javascript",
    body:`export default [{name:"soffice.js",size:3,sha256:"ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="},
      {name:"soffice.data",size:10,sha256:"unused"}]`}));
  const result=await sources.evaluate(async()=>{
    const {collect,PackageMismatch}=await import("/src/office/assets.ts" as string);
    const original=window.fetch;
    let fail!:()=>void;
    const other=new Promise<Response>(resolve=>{fail=()=>resolve(new Response(null,{status:503}));});
    // The manifest expects "abc". Finish a different three-byte file
    // before interrupting the second one.
    window.fetch=async url=>String(url).endsWith("soffice.js")?new Response("xyz"):other;
    try {
      await collect("local",()=>true,new AbortController().signal,(_:string,n?:number)=>{if(n===3) fail();});
    } catch(error){
      return {mismatch:error instanceof PackageMismatch,entries:(await (await caches.open("drive-office-v1")).keys()).length};
    } finally {window.fetch=original;}
  });
  expect(result).toEqual({mismatch:true,entries:0});
});

test("removing partial Office files cannot queue a deletion behind another installation",async({sources})=>{
  await sources.route("**/engine.json*",route=>route.fulfill({contentType:"text/javascript",
    body:`export default [{name:"soffice.js",size:3,sha256:"ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="}]`}));
  const result=await sources.evaluate(async()=>{
    const {cachedParts,uninstall}=await import("/src/office/assets.ts" as string);
    const remove=()=>uninstall(true).then(()=>"removed",(e:Error)=>e.message);
    const busy=await navigator.locks.request("drive-office-install",async()=>{
      const message=await remove();
      const cache=await caches.open("drive-office-v1");
      await cache.put("/office/v1/verified/"+encodeURIComponent("ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="),new Response("abc"));
      return message;
    });
    // A button shown before the other tab finished must not remove the
    // complete installation, even after its lock has been released.
    const finished=await remove();
    const kept=await cachedParts();
    await uninstall(false);
    return {busy,finished,kept,left:await cachedParts()};
  });
  expect(result).toEqual({busy:expect.stringContaining("Another tab is setting up Office"),
    finished:expect.stringContaining("Another tab finished installing Office"),kept:1,left:0});
});
