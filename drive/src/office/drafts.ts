import type { Replica } from "../store";
import type { Draft, RequestData } from "../types";
import { maxFile } from "./formats";

type Edit = Extract<RequestData,{op:"latestDraft"|"stageDraft"|"discardDraft"|"drafts"}>;
type Stored=Draft & {partial?:boolean};
const decode=(bytes:Uint8Array):Stored=>JSON.parse(new TextDecoder().decode(bytes));
const conflict="Another tab changed the local draft. Download your changes before reopening this document.";

// One atomic encrypted commit for the index and bytes. Revisions also
// protect a slower save that finishes after another tab takes over.
export async function drafts(db:Replica, edit:Edit, blob?:Blob) {
  if(edit.op==="drafts") return db.ordered(async()=>{
    const list:Draft[]=[];
    let start="om";
    for(;;){
      const rows=await db.scan(start,"om~",256);
      for(const [,data] of rows) list.push(decode(data as Uint8Array));
      if(rows.length<256) break;
      start=String(rows[rows.length-1][0])+"\0";
    }
    return list.sort((a,b)=>b.time-a.time);
  });
  const {space,node}=edit;
  const index="om"+space+":"+node;
  const body="od"+space+":"+node;
  const parts="ox"+space+":"+node;
  async function bytes(file?:Blob){
    if(!file?.size || file.size>maxFile) throw Error("The local draft must fit within 64 MiB.");
    return new Uint8Array(await file.arrayBuffer());
  }
  const buffer=edit.op==="stageDraft" ? await bytes(blob) : undefined;
  const base=edit.op==="stageDraft" && edit.partial && edit.base ? await bytes(edit.base) : undefined;
  return db.ordered(async()=>{
    const data=await db.get(index);
    const meta=data ? decode(data) : null;
    if(edit.op==="latestDraft") {
      if(!meta) return null;
      const file=await db.get(body);
      const overlay=meta.partial ? await db.get(parts) : null;
      if(!file || (meta.partial && !overlay)) throw Error("The local draft is incomplete.");
      return {meta,blob:new Blob([file],{type:meta.media}),changes:overlay?new Blob([overlay]):undefined};
    }
    if(edit.op==="discardDraft"){
      if(!meta) return;
      if(meta.revision!==edit.revision) throw Error(conflict);
      return db.commit([["delete",index],["delete",body],["delete",parts]]);
    }
    if(meta?.revision!==edit.previous) throw Error(conflict);
    // A quick edit always describes every change relative to its own
    // immutable base. Start a fresh base after a recovery or a publish.
    if(edit.partial && !base && !meta?.partial) throw Error(conflict);
    const next:Stored={space,node,name:edit.name,version:edit.version,media:edit.media,
      time:Date.now(),revision:crypto.randomUUID(),partial:edit.partial};
    const ops:Parameters<Replica["commit"]>[0]=[["put",index,new TextEncoder().encode(JSON.stringify(next))]];
    if(edit.partial){
      if(base) ops.push(["put",body,base]);
      ops.push(["put",parts,buffer!]);
    } else {
      ops.push(["put",body,buffer!],["delete",parts]);
    }
    await db.commit(ops);
    return next;
  });
}
