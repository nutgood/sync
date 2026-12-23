// Populate an operator-managed static mirror. No third-party binaries are
// part of the Drive source tree or its standard container images.
import { createHash } from "node:crypto";
import { chmod, mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import { basename, dirname, join, resolve } from "node:path";
import { gzipSync } from "node:zlib";

const [output,input,extra]=process.argv.slice(2);
if (!output || extra || output==="--help") {
  console.error("Usage: node drive/install-office.mjs DESTINATION [LOCAL_UNCOMPRESSED_SOURCE]");
  process.exit(output==="--help" ? 0 : 2);
}

const directory=resolve(output);
const manifest=JSON.parse(await readFile(new URL("./src/office/engine.json",import.meta.url),"utf8"));
const source="https://cdn.zetaoffice.net/zetaoffice_latest/";
await mkdir(dirname(directory),{recursive:true});
const tmp=await mkdtemp(join(dirname(directory),"."+basename(directory)+"-"));
try {
  for(const asset of manifest) {
    console.log("Checking "+asset.name);
    let data;
    if (input) {
      data=await readFile(join(input,asset.name));
    } else {
      const response=await fetch(source+asset.name,{redirect:"error",signal:AbortSignal.timeout(300000)});
      if (!response.ok || !response.body) throw Error("Failed to fetch "+asset.name);
      const parts=[];
      let size=0;
      for await (const part of response.body) {
        size+=part.byteLength;
        if (size>asset.size) throw Error("Unexpected size for "+asset.name);
        parts.push(part);
      }
      data=Buffer.concat(parts);
    }
    if(data.byteLength!==asset.size || createHash("sha256").update(data).digest("base64")!==asset.sha256) {
      throw Error("Integrity check failed for "+asset.name+". Use the Office build specified by this release.");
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
