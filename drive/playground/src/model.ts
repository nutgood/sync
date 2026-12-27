export interface ChunkFrame {
  file:number; length:number; padding:number; header:number;
  segments:number; limit:number; tag:number; total:number;
}
export interface NodeRecord {
  frame?:ChunkFrame|null;
  id:string; parent:string|null; name:string; kind:string; size:number|null;
  deleted:boolean; version:string|null; conflict:boolean; mount:string|null;
  pinned:boolean; metadata:Record<string,string>;
}
export interface Space {
  id:string; name:string; mode:string; seq:number; keyring:number; owner:string;
  role:string; nodes:NodeRecord[];
}
export interface Pending {
  space:string;intent:number;state:string;bytes:number;files:number;label:string;
  blocked:string|null;recovery:boolean;
}
export interface Version {
  id:string;head:boolean;seq:number;device:string;author:string;parents:string[];size:number|null;
}
export type Vector=Record<string,number>;
export type RichText={runs:{text:string;styles:string[]}[];fields:Record<string,string>;items:string[];frontier:Vector};
export interface RichDoc{
  space:string;node:string;text:string;content:RichText;tags:string[];
  peers:{device:string;anchor:number|null;focus:number|null}[];
}
export interface ViewRow { id:string;name:string;stars:number;place:string;version?:string }
export interface ViewResult {rows:ViewRow[];source:string;seq:number;total:number;matching:number;next?:string;pages:number;published?:number}
export interface RecordingApp {
  space:string;count:number;verified:number;index:ViewResult;
  entries:{id:string;value:number;device:string;seq:number;through:number;pending:boolean}[];
}
export interface Device {
  application?:RecordingApp;applicationError?:string;
  document?:RichDoc;documentError?:string;
  label:string; account?:string; id?:string; online:boolean; latency:number;
  pending:number; bytes:number; listening:boolean; realtime:boolean; blocked:number; faults:number;
  outbox?:Pending[];spaces:Space[];store:Record<string,number>;
}
export interface Row {
  key:string; bytes:number; digest?:string; count?:number; fields?:Record<string,unknown>;
}
export type KeyKind = "id16"|"id32"|"ms"|"u16"|"u32"|"u64"|"str";
export interface Table {id:number; counter:boolean; components:[string,KeyKind][]; rows:Row[]}
export type Tables=Record<string,Table>;
export interface BlobRow {key:string; bytes:number; hex:string; digest:string}
export interface Snapshot {
  devices:Device[]; objects:BlobRow[]; tables:Tables; now:number; up:boolean; home:string; workers:string[];
}
export interface Change {
  op:"get"|"put"|"scan"|"delete"|"counter"|"range"|"add";table:string;
  key?:string;keys?:string[];value?:Row;delta?:number;count?:number;rows?:number;
  bytes?:number;from?:Bound;to?:Bound;limit?:number;direction?:string;
}
export type Bound = {key:string;inclusive:boolean}|null;
export type Primitive = "hash" | "mac" | "derive" | "sign" | "verify" | "encapsulate" | "decapsulate" | "seal" | "open";
export type CallCount = [Primitive, string, number];
export interface Entry {
  crypto?: {through: number; counts: CallCount[]};
  id:number; at:number; kind:"action"|"request"|"response"|"tx"|"object"|"local"|"frame"|"error"|"sql"|"sdk";data?:Output;
  device?:string; request?:number; method?:string; path?:string; bytes?:number;
  auth?:string; signed?:boolean; idempotent?:boolean;
  status?:number; lost?:boolean; error?:string; code?:string;
  op?:string; ok?:boolean; write?:boolean; ops?:Change[];
  key?:string; offset?:number; existing?:boolean;
  frame?:string; seq?:number; direction?:string;
}
export type Checkpoint = Pick<Snapshot, "devices" | "objects" | "up" | "home" | "now"> & {through:number};
export type Command={op:string; device?:number; [field:string]:unknown};
export type Output=Record<string,unknown>;
export interface Update {
  id:number; events:Entry[]; state:Snapshot; values:Output[]; checkpoints:Checkpoint[];
  dropped:number; error?:string;fatal?:string;
}
export interface Grid {columns:string[]; rows:unknown[][]; more?:boolean}
export interface Run extends Update {
  title:string; start:Snapshot;
}
export interface Step { entries:Entry[]; end:number; title:string; device?:string; kind:string }

export const writes = new Set(["put","delete","range","add"]);
export const brief = (name:string,n=8) => name && name.length>n+2 ? name.slice(0,n)+"…" : name;
export function quantity(n:number,unit:string){
  return n+" "+unit+(n===1?"":"s");
}
export function bytes(n?:number|null):string {
  if(n==null) return "—";
  if(n<1024)return n+" B";
  if(n>=1073741824)return (n/1073741824).toFixed(1)+" GiB";
  if(n<1048576)return (n/1024).toFixed(1)+" KiB";
  return (n/1048576).toFixed(n%524288===262144?2:1)+" MiB";
}
export function total(t:Tables){return Object.values(t).reduce((n,v)=>n+v.rows.length,0)}
export function empty(s:Snapshot):Snapshot{
  return {...s,objects:[],devices:[],tables:Object.fromEntries(Object.entries(s.tables).map(([k,t])=>[k,{...t,rows:[]}]))};
}

export function inRange(key:string,a?:Bound,b?:Bound){
  return (!a||key>a.key||(key===a.key&&a.inclusive))&&(!b||key<b.key||(key===b.key&&b.inclusive));
}

// Apply only successful server transactions. SQL orders BLOB keys bytewise,
// which is also the sort order of their lower-case hexadecimal strings.
export function replay(initial:Tables,events:Entry[],through:number):Tables {
  const tables:Tables={...initial};
  const copied=new Set<string>();
  for (const e of events){
    if(e.id>through)break;
    if(e.kind!=="tx"||!e.write||!e.ok)continue;
    for (const change of e.ops??[]) {
      const {table,op,key}=change;
      if(!writes.has(op))continue;
      if(!copied.has(table)){
        tables[table]={...tables[table],rows:[...tables[table].rows]};
        copied.add(table);
      }
      const t=tables[table];
      if(op==="range"){
        t.rows=t.rows.filter(r=>!inRange(r.key,change.from,change.to));
        continue;
      }
      if(key===undefined)continue;
      const i=t.rows.findIndex(r=>r.key===key);
      const count=(t.rows[i]?.count??0)+(change.delta??0);
      const next=op==="put"?change.value:op==="add"&&count?{key,count,bytes:8}:null;
      if(next) {
        if(i<0)t.rows.push(next);
        else t.rows[i]=next;
      }else if(i>=0)t.rows.splice(i,1);
    }
  }
  for(const k of copied)tables[k].rows.sort((a,b)=>a.key<b.key?-1:a.key>b.key?1:0);
  return tables;
}

export function route(path="") {
  return path.replace(/\/[0-9a-f]{24,}(?=\/|$)/g,s=>"/"+s.slice(1,7)+"…")
    .replace(/\/(s_|i_|e_)[a-zA-Z0-9_-]{10,}/g,s=>"/"+s.slice(1,8)+"…");
}
export function label(e:Entry){
  switch(e.kind){
    case "request":return e.method+" "+route(e.path);
    case "response":return e.lost?"Reply lost":e.error??String(e.status);
    case "sdk":return e.op??"SDK event";
    case "tx":return !e.ok?"Rollback":e.write?"Write transaction":"Read snapshot";
    case "sql":return "SQLite · "+e.op?.replace("sql-","");
    case "frame":return (e.direction==="up"?"↑ ":"↓ ")+e.frame;
    case "object":return "Object "+e.op;
    case "local":return "Local commit";
    case "error":return e.error??"Error";
    default:return e.op?.replaceAll("-"," ")??"Command";
  }
}

export function steps(events:Entry[],fine=false):Step[]{
  // One stop per request, background transaction, local commit group or
  // realtime frame. The detailed log still includes every individual event.
  const out:Step[]=[];
  for(const e of events){
    const last=out.at(-1);
    if(!fine && last && ((e.request && last.entries[0].id===e.request)
      || (["sdk","local"].includes(e.kind)&&last.kind===e.kind&&e.device===last.device))) {
      last.entries.push(e);
      last.end=e.id;
    } else out.push({title:label(e),kind:e.kind,entries:[e],device:e.device,end:e.id});
  }
  return out;
}

export function objectsAt(run:Run,through:number):BlobRow[]{
  const rows=new Map(run.start.objects.map(o=>[o.key,o]));
  const blobs=run.checkpoints.flatMap(c=>c.objects).concat(run.state.objects);
  for(const e of run.events){
    if(e.id>through)break;
    if(e.kind!=="object"||!e.key)continue;
    if(e.op==="delete")rows.delete(e.key);
    if(e.op==="put"){
      const found=blobs.find(o=>o.key===e.key);
      rows.set(e.key,found??{key:e.key,bytes:e.bytes??0,digest:"",hex:""});
    }
  }
  return [...rows.values()];
}

export function compare(row:Row|undefined,other:Row|undefined){
  if(!row)return other?"deleted":"";
  if(!other)return "inserted";
  return row.digest!==other.digest||row.count!==other.count?"updated":"";
}

export function space(d:Device|undefined,id:string){
  return d?.spaces.find(s=>s.id===id);
}
export function fullPath(node:NodeRecord,nodes:NodeRecord[]){
  const path:string[]=[];
  const visited=new Set<string>();
  let next:NodeRecord|undefined=node;
  while(next?.parent && !visited.has(next.id)){
    visited.add(next.id);
    path.push(next.name);
    const parent:string|null=next.parent;
    next=nodes.find(n=>n.id===parent);
  }
  return "/"+path.reverse().join("/");
}
