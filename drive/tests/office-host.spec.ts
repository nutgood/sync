import { createHash } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { gzipSync } from "node:zlib";
import { expect, Instance, test } from "./fixtures";
import assets from "../src/office/engine.json" with {type:"json"};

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
  await page.goto(drive.origin);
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
