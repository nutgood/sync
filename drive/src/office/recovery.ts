import type { Bridge } from "../bridge";
import { Archive } from "./archive";
import { extension } from "./formats";

// Assemble a normal, standalone document without fetching the source from
// Sync. This must work offline and after the browser's access is revoked.
export async function readDraft(bridge:Bridge,ref:{space:string;node:string}){
  const saved=await bridge.call("latestDraft",{space:ref.space,node:ref.node});
  if(!saved?.changes) return saved;
  const ext=extension(saved.meta);
  if(!ext) throw Error("This draft has an unknown format.");
  const archive=new Archive();
  try {
    await archive.open(saved.blob,ext);
    const blob=await archive.save(JSON.parse(await saved.changes.text()));
    return {meta:saved.meta,blob};
  } finally {archive.dispose();}
}
