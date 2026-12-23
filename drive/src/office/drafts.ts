import type { Replica } from "../store";
import type { Draft, RequestData } from "../types";
import { maxFile } from "./formats";

type Edit = Extract<RequestData,{op:"latestDraft"|"stageDraft"|"discardDraft"|"drafts"}>;
const decode=(bytes:Uint8Array):Draft=>JSON.parse(new TextDecoder().decode(bytes));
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
  if(edit.op==="stageDraft" && (!blob?.size || blob.size>maxFile)) throw Error("The local draft must fit within 64 MiB.");
  const buffer=edit.op==="stageDraft" ? new Uint8Array(await blob!.arrayBuffer()) : undefined;
  return db.ordered(async()=>{
    const data=await db.get(index);
    const meta=data ? decode(data) : null;
    if(edit.op==="latestDraft") {
      if(!meta) return null;
      const file=await db.get(body);
      if(!file) throw Error("The local draft is incomplete.");
      return {meta,blob:new Blob([file],{type:meta.media})};
    }
    if(edit.op==="discardDraft"){
      if(!meta) return;
      if(meta.revision!==edit.revision) throw Error(conflict);
      return db.commit([["delete",index],["delete",body]]);
    }
    if(meta?.revision!==edit.previous) throw Error(conflict);
    const next:Draft={space,node,name:edit.name,version:edit.version,media:edit.media,time:Date.now(),revision:crypto.randomUUID()};
    await db.commit([["put",index,new TextEncoder().encode(JSON.stringify(next))],["put",body,buffer!]]);
    return next;
  });
}
