import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { expect, Instance, openSetup, test } from "./fixtures";
import assets from "../src/office/engine.json" with {type:"json"};
import { interruptOfficeBody } from "./office-download";

test("only an opaque networkless Office frame can run the local engine",async({drive,page,request})=>{
  const policy="content-security-policy";
  const top=await request.get(drive.origin);
  const csp=top.headers()[policy];
  expect(csp).toContain("frame-src 'self'");
  expect(top.headers()["cross-origin-resource-policy"]).toBe("same-origin");
  expect(top.headers()["cross-origin-embedder-policy"]).toBe("credentialless");
  expect(csp).not.toContain("'unsafe-eval'");
  expect(csp).not.toContain("zetaoffice");
  expect((await (await request.get(drive.origin+"/office/v1/mode")).text())).toBe("auto");
  for (const name of ["editor","download"]) {
    const res=await request.get(drive.origin+"/office/v1/"+name);
    expect(res.ok()).toBeTruthy();
    const sandbox=res.headers()[policy];
    expect(res.headers()["cross-origin-resource-policy"]).toBe("cross-origin");
    expect(sandbox).toContain("sandbox allow-scripts;");
    expect(sandbox).toContain("frame-ancestors 'self'");
    const script=(await res.text()).match(/<script>([\s\S]+)<\/script>/)?.[1];
    expect(sandbox).toContain("'sha256-"+createHash("sha256").update(script!).digest("base64")+"'");
    if(name==="editor"){
      expect(sandbox).toContain("connect-src blob:;");
      expect(sandbox).not.toContain("https:");
    }else{
      expect(sandbox).not.toContain("'unsafe-eval'");
      expect(sandbox).toContain("connect-src https://cdn.zetaoffice.net/zetaoffice_latest/");
    }
  }
  await openSetup(page,drive.origin);
  const loaded=page.waitForEvent("framenavigated",f=>f.url().endsWith("/office/v1/editor"));
  await page.evaluate(()=>{
    const frame=document.createElement("iframe");
    frame.src="/office/v1/editor";
    frame.sandbox.add("allow-scripts");
    frame.allow="cross-origin-isolated *";
    document.body.append(frame);
  });
  const frame=await loaded;
  const result=await frame.evaluate(async()=>{
    let access=false,local=false,network=false;
    try { access=!!parent.document; } catch { /* sandbox */ }
    try { local=!!localStorage; } catch { /* sandbox */ }
    try { network=!!await fetch("/office/v1/mode"); } catch { /* CSP */ }
    return {access,local,network};
  });
  expect(result).toEqual({access:false,local:false,network:false});
});

test("hosts can still require an explicit installation",async({request})=>{
  const host=new Instance([],{DRIVE_OFFICE:"ask"});
  try {
    await host.start();
    expect(await (await request.get(host.origin+"/office/v1/mode")).text()).toBe("ask");
    expect((await request.get(host.origin+"/office/v1/download")).ok()).toBeTruthy();
    expect((await request.get(host.origin+"/office/v1/assets/soffice.wasm")).status()).toBe(404);
  } finally {await host.cleanup();}
});

test("disabled Office serves neither the editor nor installer, even with a cache",async({request})=>{
  const server=new Instance([],{DRIVE_OFFICE:"off"});
  try {
    await server.start();
    const base=server.origin+"/office/v1/";
    expect(await (await request.get(base+"mode")).text()).toBe("off");
    for (const path of ["editor","download","assets/soffice.wasm"]) {
      expect((await request.get(base+path)).status()).toBe(404);
    }
  } finally {await server.cleanup();}
});

test("an operator mirror streams only the fixed Office assets and disables external installation",async({request})=>{
  const server=new Instance();
  server.environment.DRIVE_OFFICE=server.data;
  try {
    for (const item of assets) writeFileSync(join(server.data,item.name+".gz"),gzipSync(item.name));
    writeFileSync(join(server.data,"private.gz"),gzipSync("private"));
    await server.start();
    const base=server.origin+"/office/v1/";
    expect(await (await request.get(base+"mode")).text()).toBe("local");
    for (const path of ["download","assets/private","assets/soffice.js.gz"]) {
      expect((await request.get(base+path)).status()).toBe(404);
    }
    for (const item of assets){
      const url=base+"assets/"+item.name;
      const response=await request.get(url,{headers:{"Accept-Encoding":"gzip"}});
      expect(response.headers()["content-type"]).toBe("application/octet-stream");
      expect(await response.text()).toBe(item.name);
      expect((await request.get(url,{headers:{"Accept-Encoding":"gzip;q=0"}})).status()).toBe(406);
    }
  } finally {await server.cleanup();}
});

test("the Office installer retries only a failed public component once",async({drive,page,context})=>{
  const calls=new Map<string,number>();
  const headers={"Access-Control-Allow-Origin":"*","Cross-Origin-Resource-Policy":"cross-origin"};
  await interruptOfficeBody(context);
  await context.route("https://cdn.zetaoffice.net/**", async route=>{
    const request=route.request();
    const name=new URL(request.url()).pathname.split("/").at(-1)!;
    const n=(calls.get(name)??0)+1;
    calls.set(name,n);
    expect(request.headers()).not.toHaveProperty("authorization");
    expect(request.headers()).not.toHaveProperty("cookie");
    expect(request.headers()).not.toHaveProperty("referer");
    if(name==="soffice.data" && n===1) return route.abort("connectionreset");
    if(name==="soffice.data" && n===3) return route.fulfill({status:202,headers});
    if(name==="soffice.js" && n>=3) return route.fulfill({headers,body:Buffer.alloc(1_000_001)});
    if(name==="soffice.wasm" && n===1) return route.fulfill({status:503,headers});
    if(name==="soffice.data.js.metadata") return route.fulfill({status:404,headers});
    if(name==="soffice.wasm" && n>2) return route.fulfill({status:502,headers});
    return route.fulfill({headers,body:"test"});
  });
  await openSetup(page,drive.origin);
  const fetchParts=downloadFromFrame(page);
  const parts=["soffice.data","soffice.js","soffice.wasm"];
  expect((await fetchParts(parts)).files).toEqual(parts);
  expect(Object.fromEntries(calls)).toEqual({"soffice.data":2,"soffice.js":1,"soffice.wasm":2});
  const interrupted=await fetchParts(["soffice.data","soffice.js"]);
  expect(interrupted.files).toEqual(["soffice.data","soffice.js"]);
  expect(interrupted.progress).toEqual([["soffice.data",1024*1024],["soffice.data",0]]);
  expect(calls.get("soffice.data")).toBe(4);
  expect(calls.get("soffice.js")).toBe(2);
  expect((await fetchParts(["soffice.js"])).files).toEqual(["failed"]);
  expect(calls.get("soffice.js")).toBe(3);
  expect((await fetchParts(["soffice.data.js.metadata"])).files).toEqual(["failed"]);
  expect(calls.get("soffice.data.js.metadata")).toBe(1);
  expect((await fetchParts(["soffice.wasm"])).files).toEqual(["failed"]);
  expect(calls.get("soffice.wasm")).toBe(4);
});

function downloadFromFrame(page:import("@playwright/test").Page){
  // Exercise just the download port with tiny responses. Only Drive can
  // verify real components and hand them to the editor.
  return (components:string[])=>page.evaluate(names=>new Promise<{files:string[],progress:[string,number][]}>((resolve,reject)=>{
    const frame=document.createElement("iframe");
    frame.sandbox.add("allow-scripts");
    frame.src="/office/v1/download";
    const {port1,port2}=new MessageChannel();
    const deadline=setTimeout(()=>reject(Error("Installer timed out")),10_000);
    const got:string[]=[];
    const progress:[string,number][]=[];
    port1.onmessage=({data})=>{
      if(typeof data.loaded==="number") progress.push([data.name,data.loaded]);
      if(data.blob instanceof Blob) got.push(data.name);
      if(data.failed || got.length===names.length){
        clearTimeout(deadline);
        port1.close();
        frame.remove();
        resolve({files:data.failed?["failed"]:got.sort(),progress});
      }
    };
    frame.onload=()=>frame.contentWindow!.postMessage({components:names},"*",[port2]);
    document.body.append(frame);
  }),components);
}

test("two network drops allow one extra attempt only if one delivered no bytes",async({drive,page,context})=>{
  const headers={"Access-Control-Allow-Origin":"*","Cross-Origin-Resource-Policy":"cross-origin"};
  const responses:("reset"|"wait"|number)[]=[];
  await interruptOfficeBody(context);
  await context.route("https://cdn.zetaoffice.net/**",route=>{
    const next=responses.shift();
    if(next==="reset") return route.abort("connectionreset");
    if(next==="wait") return route.fulfill({status:503,headers:{
      ...headers,"Access-Control-Expose-Headers":"Retry-After","Retry-After":"60",
    }});
    // 202 simulates a connection lost after the first MiB.
    return route.fulfill({status:next??200,headers,body:"test"});
  });
  await openSetup(page,drive.origin);
  const fetchParts=downloadFromFrame(page);
  const file="soffice.wasm";
  for(const plan of [[202,"reset",200],["reset",202,200],["reset","reset",200]] as const){
    responses.push(...plan);
    const result=await fetchParts([file]);
    expect(result.files).toEqual([file]);
    expect(responses).toHaveLength(0);
    expect(result.progress).toEqual(plan[0]===202||plan[1]===202?[[file,1024*1024],[file,0]]:[]);
  }
  for(const plan of [
    ["wait"],[202,202],["reset",503],[503,"reset"],["reset","reset","reset"],[202,"reset",202],
  ] as const){
    responses.push(...plan,200);
    expect((await fetchParts([file])).files).toEqual(["failed"]);
    expect(responses.splice(0)).toEqual([200]);
  }
});
