// Populate an operator-managed static mirror. No third-party binaries are
// part of the Drive source tree or its standard container images.
import { createHash } from "node:crypto";
import { chmod, mkdir, mkdtemp, readFile, readdir, rename, rm, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import { gunzipSync, gzipSync } from "node:zlib";

const [output,input,extra]=process.argv.slice(2);
if (!output || extra || output==="--help") {
  console.error("Usage: node drive/install-office.mjs DESTINATION [LOCAL_SOURCE_OR_MIRROR]");
  process.exit(output==="--help" ? 0 : 2);
}

const directory=resolve(output);
const manifest=JSON.parse(await readFile(new URL("./src/office/engine.json",import.meta.url),"utf8"));
const source="https://cdn.zetaoffice.net/zetaoffice_latest/";
const mismatch=name=>Error("Integrity check failed for "+name+". The vendor build may have changed. "+
  "Use the matching files from a saved mirror as the second argument or upgrade Drive.");
// Find out before the download, not after it. An existing mirror may be in use.
const existing=await readdir(directory).catch(error=>{
  if(error.code==="ENOENT") return [];
  throw error.code==="ENOTDIR" ? Error(directory+" is not a directory.") : error;
});
if(existing.length) {
  console.error(directory+" already exists. Choose a new directory, then change DRIVE_OFFICE to it.");
  process.exit(1);
}
// Bound a stalled connection, not the total time on a slow one.
const stall=Number(process.env.DRIVE_OFFICE_STALL_MS)||60_000;
async function download(asset) {
  const abort=new AbortController();
  let timer;
  const progress=()=>{
    clearTimeout(timer);
    timer=setTimeout(()=>abort.abort(Error("The download of "+asset.name+" stalled. Check the connection and try again.")),stall);
  };
  progress();
  try {
    const response=await fetch(source+asset.name,{redirect:"error",signal:abort.signal});
    if (!response.ok || !response.body) throw Error("Failed to fetch "+asset.name);
    const parts=[];
    let size=0;
    for await (const part of response.body) {
      progress();
      size+=part.byteLength;
      if (size>asset.size) throw mismatch(asset.name);
      parts.push(part);
    }
    return Buffer.concat(parts);
  } finally { clearTimeout(timer); }
}
await mkdir(dirname(directory),{recursive:true});
const tmp=await mkdtemp(join(dirname(directory),"."+basename(directory)+"-"));
try {
  for(const asset of manifest) {
    console.log("Checking "+asset.name);
    let data;
    if (input) {
      try { data=await readFile(join(input,asset.name)); }
      catch(error) {
        if(error.code!=="ENOENT") throw error;
        data=gunzipSync(await readFile(join(input,asset.name+".gz")),{maxOutputLength:asset.size+1});
      }
    } else data=await download(asset);
    if(data.byteLength!==asset.size || createHash("sha256").update(data).digest("base64")!==asset.sha256) {
      throw mismatch(asset.name);
    }
    await writeFile(join(tmp,asset.name+".gz"),gzipSync(data,{level:6}),{mode:0o644});
    await chmod(join(tmp,asset.name+".gz"),0o644);
  }
  await chmod(tmp,0o755);
  // A failed upgrade must leave the active mirror intact. Use a new
  // directory, then change DRIVE_OFFICE when deploying a new engine.
  await rename(tmp,directory);
  console.log("Set DRIVE_OFFICE to "+directory+" on the Drive web host.");
} finally {
  await rm(tmp,{recursive:true,force:true});
}
