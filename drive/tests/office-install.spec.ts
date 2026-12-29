import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { expect, test } from "@playwright/test";

// Replace the network inside the installer's own process.
async function install(base:string,destination:string,fetch:string){
  const stub=join(base,"stub.mjs");
  await writeFile(stub,`globalThis.fetch=async(url,{signal})=>{console.log("REQUEST "+url);${fetch}};`);
  return new Promise<{code:number;out:string}>(done=>execFile(process.execPath,["--import",stub,resolve("install-office.mjs"),destination],
    {timeout:20_000,env:{...process.env,DRIVE_OFFICE_STALL_MS:"400"}},
    (error,stdout,stderr)=>done({code:error?Number(error.code??-1):0,out:stdout+stderr})));
}

test("the Office installer rejects a used directory before downloading",async()=>{
  const base=await mkdtemp(join(tmpdir(),"drive-office-"));
  try {
    const active=join(base,"active"), file=join(base,"file");
    await mkdir(active);
    await writeFile(join(active,"soffice.js.gz"),"in use");
    await writeFile(file,"");
    for(const destination of [active,file]){
      const {code,out}=await install(base,destination,"throw Error()");
      expect(code).toBe(1);
      expect(out).not.toContain("REQUEST");
    }
    expect(await readdir(active)).toEqual(["soffice.js.gz"]);
  } finally {await rm(base,{recursive:true,force:true});}
});

test("the Office installer stops on a stall, not on a slow connection",async()=>{
  const base=await mkdtemp(join(tmpdir(),"drive-office-"));
  try {
    // Ten slow parts take longer than the stall limit before the last hangs.
    const {code,out}=await install(base,join(base,"new"),`
      let n=0;
      return new Response(new ReadableStream({async pull(sink){
        if(n++===10){console.log("HANG");return new Promise((_,fail)=>signal.addEventListener("abort",()=>fail(signal.reason)));}
        await new Promise(done=>setTimeout(done,100));
        sink.enqueue(new Uint8Array(1));
      }}))`);
    expect(code).toBe(1);
    expect(out).toContain("HANG");
    expect(out).toContain("stalled");
    expect((await readdir(base)).filter(name=>name.includes("new"))).toEqual([]);
  } finally {await rm(base,{recursive:true,force:true});}
});
