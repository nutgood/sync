// A new local account and export for every profile. All requests go through
// the same shared-bandwidth loopback relay as the encrypted transfer tests.
import { appendFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Instance, expect, register } from "./fixtures";
import { button, dialog, field, heading, open } from "./actions";
import { test } from "./benchmark/devices";
import { receive } from "./benchmark/download";
import { profiles, relay, suiteTimeout, transferTimeout, validFileSize, type Profile } from "./benchmark/link";
import { fingerprints } from "./benchmark/verify";

const env=process.env;
const enabled=env.DRIVE_FILESYSTEM_BENCH==="1";
const profilesToRun=(env.DRIVE_BENCH_NETWORKS || "local,fiber,remote").split(",") as Profile[];
const sizes=(env.DRIVE_BENCH_MB || "1,10,100,1000").split(",").map(Number);
const repeat=Number(env.DRIVE_BENCH_REPEAT || 1);
const output=env.DRIVE_FILESYSTEM_RESULTS;

if(enabled) {
  if(process.platform!=="linux" || !output || !profilesToRun.every(p=>Object.hasOwn(profiles,p)) ||
     !Number.isSafeInteger(repeat) || repeat<1 || !sizes.every(validFileSize))
    throw Error("Select a Linux host, valid networks, sizes, repetitions and DRIVE_FILESYSTEM_RESULTS");
  for(const network of profilesToRun) test("ordinary files on "+network,async({devices})=>{
    test.setTimeout(suiteTimeout(network,sizes,repeat));
    const {page,profile}=devices;
    const base=await mkdtemp(join(tmpdir(),"sync-file-bench-"));
    const link=await relay();
    const server=new Instance([],{DRIVE_PUBLIC_URL:link.origin});
    const root=join(base,"files");
    try{
      server.origin=link.backend;
      await server.start(true);
      await register(page,server.setup,"marin");
      await expect(heading(page,"My drive")).toBeVisible();
      await button(page,"Devices").click();
      const owner=(await dialog(page).locator("code.verify-code").innerText()).trim();
      await button(page,"Close").click();
      await server.stop();
      await mkdir(root);
      const config=join(base,"spaces.toml");
      await writeFile(config,[
        "index_directory="+JSON.stringify(join(base,"catalog")),
        "[[space]]",'id="field"','name="Local files"',
        "owner="+JSON.stringify(owner),"root="+JSON.stringify(root),"state="+JSON.stringify(join(base,"state")),
        'history="managed"',"",
      ].join("\n"),{mode:0o600});
      server.environment.FSYNC_FILESYSTEM_SPACES_FILE=config;
      server.origin=link.backend;
      await server.start(false);
      await page.reload();
      await button(page,"Local files").click();
      await expect(heading(page,"Local files")).toBeVisible();
      await expect(button(page,"Unencrypted on server")).toBeVisible();
      link.profile(network);
      for(let trial=1;trial<=repeat;trial++)for(const mb of sizes){
        const size=mb*1e6, timeout=transferTimeout(network,mb);
        const name="sample-"+mb+"-"+trial+".bin", path=join(base,name);
        const hashes=await fingerprints(path,size,true);
        await expect(button(page,"Upload")).toBeEnabled();
        const up=link.up.bytes, start=performance.now();
        await field(page,"Upload library files").setInputFiles(path);
        const ready=open(page,name);
        await expect(ready.or(page.locator(".notice.error").first())).toBeVisible({timeout});
        await expect(ready).toBeVisible();
        const uploadMs=Math.round(performance.now()-start);
        const uploadWire=link.up.bytes-up;
        expect(await fingerprints(join(root,name),size)).toEqual(hashes);
        const down=link.down.bytes;
        const downloadMs=Math.round(await receive(page,name,size,hashes,timeout));
        const downloadWire=link.down.bytes-down;
        const line=JSON.stringify({backend:"filesystem",history:"managed",profile,network,...profiles[network],
          trial,mb,uploadMs,downloadMs,uploadWire,downloadWire});
        console.log(line);
        await appendFile(output,line+"\n",{mode:0o600});
        await rm(path);
      }
    }finally{
      link.close();
      await server.cleanup();
      await rm(base,{recursive:true,force:true});
    }
  });
}
