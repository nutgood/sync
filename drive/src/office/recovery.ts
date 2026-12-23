import type { Bridge } from "../bridge";
import { Archive } from "./archive";
import { extension } from "./formats";

// Assemble a normal, standalone document without fetching the source from
// Sync. This must work offline and after the browser's access is revoked.
export async function readDraft(bridge:Bridge,ref:{space:string;node:string}){
  const saved=await bridge.call("latestDraft",{space:ref.space,node:ref.node});
  if(!saved?.changes) return saved;
  return {meta:saved.meta,blob:await assemble(saved.meta,saved.blob,saved.changes)};
}

export async function assemble(file:{name:string;media:string},base:Blob,changes:Blob){
  const ext=extension(file);
  if(!ext) throw Error("This draft has an unknown format.");
  const archive=new Archive();
  try {
    await archive.open(base,ext);
    return await archive.save(JSON.parse(await changes.text()));
  } finally {archive.dispose();}
}
