import {brief, type Snapshot,type ChunkFrame,type Entry,type Row,type Run} from "./model";
import {decodeKey} from "./records";

type Part={id:string;edge:string;index:number};
export type FileLink={
  name:string;size?:number|null;frame?:ChunkFrame|null;space:string;node?:string;version:Row;manifest:string;parts:Part[];
};

// Join client-side names only by public version ID. Never infer links from
// filenames, object creation order, object sizes or truncated hashes.
export function fileLinks(snapshot:Snapshot):FileLink[]{
  const t=snapshot.tables;
  const files=new Map(snapshot.devices.flatMap(d=>d.spaces.flatMap(s=>
    s.nodes.filter(n=>n.version).map(n=>[n.version,n] as const))));
  const owners=new Map(t.space.rows.map(r=>[r.key,r.fields?.owner]));
  const chunks=new Map<string,Part[]>();
  for(const r of t.medge.rows){
    const parts=decodeKey(t.medge,r.key);
    if(typeof r.fields?.chunk_id!=="string")continue;
    const root=parts.owner+parts.manifest_id;
    const chain=chunks.get(root)??[];
    chain.push({id:r.fields.chunk_id,index:Number(parts.index),edge:r.key});
    chunks.set(root,chain);
  }
  return t.version.rows.flatMap(v=>{
    const manifest=v.fields?.manifest_id;
    if(typeof manifest!=="string")return [];
    const space=decodeKey(t.version,v.key).space_id;
    const file=files.get(String(v.fields?.version_id));
    return [{
      name:file?.name??"Revision "+brief(String(v.fields?.version_id),7),
      size:file?.size,frame:file?.frame,node:file?.id,space,version:v,manifest,
      parts:chunks.get(String(owners.get(space))+manifest)??[]
    }];
  });
}

export function transferMetrics(run:Run){
  const events=run.events;
  function sum(list:Entry[]){
    return list.reduce((n,e)=>n+(e.bytes??0),0);
  }
  const added=events.filter(e=>e.kind==="object"&&e.op==="put"&&!e.existing);
  const reads=events.filter(e=>e.kind==="object"&&e.op==="read");
  return {
    upload:sum(events.filter(e=>e.kind==="request"||e.direction==="up")),
    download:sum(events.filter(e=>e.kind==="response"||e.direction==="down")),
    stored:sum(added),objects:added.length,read:sum(reads),
    commits:events.filter(e=>e.kind==="tx"&&e.ok&&e.ops?.some(c=>c.table==="log"&&c.op==="put"))
  };
}
