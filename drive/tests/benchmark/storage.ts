// Optional disposable named pool for comparable file-byte accounting.
// No inherited mount, bucket, account or database is opened by this helper.
import { open, mkdir, mkdtemp, readdir, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import type { Page } from "@playwright/test";
import { expect, readableHome } from "../fixtures";
import { button } from "../actions";
import { fingerprints } from "./verify";

async function bytes(path:string):Promise<number> {
  let size=0;
  for (const entry of await readdir(path,{withFileTypes:true})) {
    const child=join(path,entry.name);
    if (entry.isDirectory()) size+=await bytes(child);
    else if (entry.isFile()) size+=(await stat(child)).size;
    else throw Error("Unexpected item in disposable measurement pool");
  }
  return size;
}

export async function measurementPool(layout:string|undefined) {
  if (!layout) return;
  if (layout!=="native" && layout!=="managed") throw Error("Use a native or managed measurement pool");
  const dir=await mkdtemp(join(tmpdir(),"drive-measure-"));
  const root=join(dir,"private");
  const config=join(dir,"pools.toml");
  let poll: ReturnType<typeof setInterval>|undefined;
  const cleanup=async()=>{
    clearInterval(poll);
    await rm(dir,{recursive:true,force:true});
  };
  try {
    await mkdir(root);
    const assignment='{pool="measure", layout="'+layout+'"}';
    await writeFile(config,'[defaults]\nplaintext = '+assignment+'\ne2ee = '+assignment+
      '\n[pools.measure]\ndriver="filesystem"\nmount="local"\nroot='+JSON.stringify(root)+'\n',{mode:0o600});
  } catch (e) { await cleanup(); throw e; }
  const confidentiality=readableHome ? "plaintext" : "e2ee";
  let previous={stored:0,published:0,count:0};
  let publishedMs: number|undefined;
  let publicationError: unknown;
  return {
    config,cleanup,
    async prepare(page:Page) {
      if (layout==="managed") return;
      const control=page.locator(".publication button");
      if (readableHome) {
        await expect(control).toContainText("Review access");
        await control.click();
        await button(page,"Allow external access").click();
      }
      await expect(control).toContainText("Published",{timeout:45_000});
    },
    // Time the actual visible tree on disk separately from the UI poll.
    // Native file names are installed by atomic rename. Verify the actual
    // content only after the download to keep the receiver's caches cold.
    start(count:number,start:number) {
      if (layout!=="native") return;
      let busy=false;
      publishedMs=undefined;
      poll=setInterval(async()=>{
        if (busy) return;
        busy=true;
        try {
          const spaces=join(root,"spaces");
          const ids=await readdir(spaces);
          if (ids.length!==1) return;
          const entries=await readdir(join(spaces,ids[0],"files"));
          if (entries.length===previous.count+count) {
            publishedMs=Math.round(performance.now()-start);
            clearInterval(poll);
          }
        } catch (e) {
          if ((e as NodeJS.ErrnoException).code!=="ENOENT") {
            publicationError=e;
            clearInterval(poll);
          }
        } finally { busy=false; }
      },50);
    },
    async sample(inputs:string[],size:number) {
      const spaces=join(root,"spaces");
      const ids=await readdir(spaces);
      expect(ids).toHaveLength(1);
      const files=join(spaces,ids[0],"files");
      let published=0;
      if (layout==="native") {
        await expect.poll(()=>publishedMs ?? publicationError,{timeout:180_000}).toBeDefined();
        if (publicationError) throw publicationError;
        expect(await readdir(files)).toHaveLength(previous.count+inputs.length);
        if (readableHome) {
          for (const input of inputs) {
            expect(await fingerprints(join(files,basename(input)),size)).toEqual(await fingerprints(input,size));
          }
        } else {
          for (const name of await readdir(files)) {
            expect(name.endsWith(".fsync")).toBe(true);
            expect(inputs.some(p=>name.includes(basename(p)))).toBe(false);
            const f=await open(join(files,name),"r");
            try {
              const header=Buffer.alloc(8);
              await f.read(header,0,8,0);
              expect(header.toString()).toBe("FSYNCN1\0");
            } finally { await f.close(); }
          }
        }
        published=await bytes(files);
      }
      const stored=await bytes(join(spaces,ids[0],"objects"));
      const result={confidentiality,layout,publishedMs,objectBytes:stored-previous.stored,publicBytes:published-previous.published};
      expect(result.objectBytes).toBeGreaterThanOrEqual(size*inputs.length);
      previous={stored,published,count:previous.count+inputs.length};
      return result;
    }
  };
}
