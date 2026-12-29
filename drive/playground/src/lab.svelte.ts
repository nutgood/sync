import loader from "../wasm/engine.js?raw";
import engineUrl from "../wasm/engine_bg.wasm?url";
import runtime from "./worker.js?raw";
import type {Primitive} from "./model";
import { empty, steps, replay, objectsAt, space, type Command, type Snapshot, type Update, type Run, type Entry, type Grid, type Output } from "./model";

// A compiled module contains code only. Every lesson, tour and workspace
// instantiates it in its own worker with fresh memory and a fresh database.
// Share the promise even when the reader changes tabs during the first load.
let engine:Promise<WebAssembly.Module>|undefined;
async function compileEngine() {
  const packed=document.getElementById("engine");
  if(packed?.textContent){
    const binary=atob(packed.textContent);
    const bytes=new Uint8Array(binary.length);
    for(let i=0;i<binary.length;i++)bytes[i]=binary.charCodeAt(i);
    const stream=new Blob([bytes]).stream().pipeThrough(new DecompressionStream("gzip"));
    const module=await WebAssembly.compile(await new Response(stream).arrayBuffer());
    packed.remove();
    return module;
  }
  const response=await fetch(engineUrl);
  if(!response.ok)throw Error("The WebAssembly file is missing. Check that the assets folder is next to index.html.");
  if(response.headers.get("Content-Type")==="application/wasm"&&WebAssembly.compileStreaming){
    return WebAssembly.compileStreaming(response);
  }
  return WebAssembly.compile(await response.arrayBuffer());
}
function loadEngine() {
  return engine??=compileEngine().catch(error=>{
    engine=undefined;
    throw error;
  });
}

declare const __APP_CALLS__:[string,string][];
declare const __REFERENCE_CALLS__:[string,string][];
declare const __EXTENSION_CALLS__:[string,string,string][];
function endpoint([call,sdk,purpose]:[string,string,string?]){
  const [method,path]=call.split(" ");
  const pattern=new RegExp("^"+path.replaceAll(".","\\.").replace(/\{[^}]+\}/g,"[^/]+")+"$");
  return {call,sdk,method,path,pattern,purpose};
}
export const calls=__REFERENCE_CALLS__.map(endpoint);
export const extensions=__EXTENSION_CALLS__.map(endpoint);
export const appCalls=__APP_CALLS__.map(endpoint);
const endpoints=[...calls,...extensions,...appCalls];
export function match(e:Entry){
  if(e.kind==="frame"&&e.frame==="WELCOME")return "GET /v1/realtime";
  if(e.kind!=="request")return;
  return endpoints.find(c=>c.method===e.method&&c.pattern.test(e.path??""))?.call;
}

export type ApiSet="core"|"extensions"|"apps";
export const callSets={core:calls,extensions,apps:appCalls};
export type Pane="keys"|"database"|"traffic"|"objects"|"clients"|"api";
export type Modal="guide"|"reset"|"network"|"device"|"files"|"history"|"preferences"|null;
type Resolver=(u:Update|undefined)=>void;
const direction= (e:Entry)=>e.kind==="request"||e.direction==="up"?"up":"down";

export class Lab {
  guided=$state(false);
  tourSet=$state<ApiSet>("core");
  apiSet=$state<ApiSet>("core");
  referenceSet=$derived(callSets[this.tourSet]);
  covered=$derived(this.referenceSet.filter(c=>this.counts[c.call]).length);
  finished=$state(false);
  ready=$state(false);
  busy=$state("");
  failure=$state("");
  error=$state("");
  scene=$state("files");
  navigate(scene:string){
    this.scene=scene;
    this.menu=false;this.modal=null;
    this.error="";this.last="";
    this.device=0;this.chosen="";
    window.scrollTo({top:0});
  }
  pane=$state<Pane>("database");
  modal=$state<Modal>(null);
  device=$state(0);
  chosen=$state("");
  menu=$state(false);
  session=$state(0);
  current=$state.raw<Snapshot>();
  history=$state.raw<Run[]>([]);
  index=$state(0);
  cursor=$state(0);
  playing=$state(false);
  speed=$state(1);
  auto=$state(true);
  counts=$state.raw<Record<string,number>>({});
  last=$state("");
  selectedRequest=$state<number>();
  objectKey=$state("");
  primitive=$state<Primitive>();
  countEvent=$state<number>();
  calls(primitive?:Primitive,event?:Entry){
    if(event?.crypto){
      const n=this.frames.findIndex(f=>f.end>=event.crypto!.through);
      if(n>this.cursor-1)this.seek(n+1);
    }
    this.countEvent=event?.id;
    this.primitive=primitive;
    this.keys("","calls");
  }
  keySpace=$state("");
  keyView=$state<"visibility"|"access"|"signature"|"secrets"|"envelope"|"calls">("access");
  keySeq=$state(0);
  keys(space="",view:Lab["keyView"]="access",seq=0){
    this.keySpace=space;this.keyView=view;this.keySeq=seq;this.pane="keys";
  }
  fine=$state(false);
  selectedTable=$state("space_head");
  focusKey=$state("");
  progress=$state.raw<Entry[]>([]);
  activeRun=$derived(this.history[this.index]);
  frames=$derived(steps(this.activeRun?.events??[],this.fine));
  frame=$derived(this.frames[this.cursor-1]);
  end=$derived(this.cursor>=this.frames.length);
  shown=$derived.by(()=>{
    const r=this.activeRun;
    if(!r||this.end||r.dropped)return r?.state??this.current;
    const through=this.frame?.end??0;
    const mark=r.checkpoints.findLast(c=>c.through<=through);
    const state=mark??r.start;
    const tables=replay(r.start.tables,r.events,through);
    return {...r.start,...state,objects:objectsAt(r,through),tables};
  });
  traffic=$derived.by(()=>{
    if(!this.playing&&!this.busy)return undefined;
    const e=this.busy?this.progress.findLast(item=>["request","frame","response"].includes(item.kind)):
      this.frame?.entries.find(item=>["request","frame","response"].includes(item.kind));
    if(!e)return undefined;
    return {id:e.id,device:e.device,direction:direction(e),frame:e.frame};
  });
  sid=$derived.by(()=>{
    const device=this.current?.devices[this.device];
    return space(device,this.chosen)?.id??space(device,this.current?.home??"")?.id??device?.spaces[0]?.id??"";
  });
  selected=$derived(space(this.current?.devices[this.device],this.sid));
  private worker?:Worker;
  queryText=$state("");
  dbView=$state<"map"|"changes"|"rows"|"sql">("map");
  private queries=new Map<number,(d:{result?:Grid;error?:string})=>void>();
  private id=0;
  private pending=new Map<number,Resolver>();
  private timer=0;
  private abort?:AbortController;

  async start(readableLogin=false){
    this.dispose();
    this.session++;
    this.failure="";this.error="";this.ready=false;this.history=[];this.current=undefined;
    this.counts={};this.apiSet="core";this.tourSet="core";this.index=0;this.cursor=0;this.busy="Starting the server";this.device=0;this.chosen="";
    this.countEvent=undefined;this.primitive=undefined;this.selectedRequest=undefined;
    this.speed=1;this.menu=false;this.finished=false;
    this.dbView="map";this.queryText="";this.last="";this.fine=false;this.auto=true;this.focusKey="";this.objectKey="";this.keySpace="";this.keySeq=0;this.keyView="access";this.progress=[];
    this.modal=null;this.scene="files";this.pane="database";this.selectedTable="space_head";
    const flag=new AbortController();
    this.abort=flag;
    try{
      const url=URL.createObjectURL(new Blob([loader,"\n",runtime],{type:"text/javascript"}));
      const worker=new Worker(url,{name:"Sync · browser instance"});
      URL.revokeObjectURL(url);
      this.worker=worker;
      worker.onerror=e=>{if(!flag.signal.aborted)this.fail(e.message||"The engine stopped. Reset to try again.")};
      worker.onmessage=({data}:MessageEvent<Update>)=>{
        if(flag.signal.aborted)return;
        if("query" in data){
          this.queries.get(data.id)?.(data.query as {result?:Grid;error?:string});
          this.queries.delete(data.id);
          return;
        }
        if("progress" in data){this.progress=data.progress as Entry[];return;}
        if(data.fatal){this.fail(data.fatal);return;}
        if(!data.id){this.push(data);return;}
        const resolve=this.pending.get(data.id);
        if(!resolve)return;
        this.pending.delete(data.id);
        resolve(data);
      };
      const module=await loadEngine();
      if(flag.signal.aborted)return;
      this.busy="Pairing your two client devices";
      const result=await this.send([{op:"seed",readableLogin}],module);
      if(!result||flag.signal.aborted)return;
      if(result.error)throw Error(result.error);
      this.record(result,"Start and pair devices",false);
      this.ready=true;
      this.busy="";
    }catch(e){if(!flag.signal.aborted)this.fail(String(e))}
  }

  private fail(message:string){
    this.failure=message;
    this.busy="";
    this.dispose();
  }
  dispose(){
    this.ready=false;this.pause();this.abort?.abort();this.worker?.terminate();this.worker=undefined;
    for(const resolve of this.pending.values())resolve(undefined);
    for(const resolve of this.queries.values())resolve({error:'This instance was closed.'});
    this.pending.clear();
    this.queries.clear();
  }
  query(sql:string):Promise<{result?:Grid;error?:string}>{
    this.pause();
    const id=++this.id;
    const through=this.frame?.end??0;
    const events=this.activeRun.events.filter(e=>e.id<=through);
    return new Promise(resolve=>{
      this.queries.set(id,resolve);
      this.worker?.postMessage({id,query:JSON.stringify({sql,tables:this.shown!.tables,events})});
    });
  }
  private send(commands:Command[],wasm?:WebAssembly.Module):Promise<Update|undefined>{
    const id=++this.id;
    return new Promise(resolve=>{
      this.pending.set(id,resolve);
      this.worker?.postMessage({id,commands:JSON.parse(JSON.stringify(commands)),wasm});
    });
  }
  private count(events:Entry[]){
    const reqs=new Map<number,string>();
    const counts={...this.counts};
    for(const e of events){
      const hit=match(e);
      if(e.kind==="request"&&hit)reqs.set(e.id,hit);
      if(e.kind==="frame" && hit)counts[hit]=(counts[hit]??0)+1;
      if(e.kind==="response"&&e.status&&e.status>=200&&e.status<300&&!e.lost){
        const name=reqs.get(e.request!);
        if(name)counts[name]=(counts[name]??0)+1;
      }
    }
    this.counts=counts;
  }
  private push(u:Update){
    // Keep the frame you're inspecting stable as new messages arrive.
    if(!this.ready)return;
    const viewing=this.index>0||!this.end;
    this.record(u,"Live updates",false,viewing);
  }
  private record(u:Update,title:string,animate:boolean,keepPosition=false){
    const start=this.current??empty(u.state);
    // Keep only public receipts for the signature inspector. Reads and
    // exports can contain entire files and belong to the caller.
    // Save the command boundary before filtering. Two checks can finish at
    // different points in the same action.
    const receipts=u.values.flatMap((v,i)=>{
      if(v?.verified!==true||typeof v.signature!=="number"||typeof v.head!=="string")return [];
      return [{...v,through:u.checkpoints[i]?.through??u.events.at(-1)?.id??0}];
    });
    const run={...u,title,start,values:receipts};
    this.current=u.state;
    if(!keepPosition)this.countEvent=undefined;
    this.count(u.events);
    this.history=[run,...this.history].slice(0,32);
    if(keepPosition&&this.index<this.history.length-1){this.index++;return}
    this.index=0;
    this.selectedRequest=undefined;
    this.pause();
    this.cursor=this.frames.length;
    if(animate&&this.frames.length>1&&!u.dropped&&!matchMedia("(prefers-reduced-motion: reduce)").matches){
      this.cursor=0;this.play();
    }
  }
  private sendingCursor=false;
  private nextCursor?:Command;
  // Cursor updates do not disable the editor or steal keyboard focus. Keep
  // only the most recent selection while a previous update is in flight.
  async cursorUpdate(cmd:Command){
    if(!this.ready||this.busy)return;
    this.nextCursor=cmd;
    if(this.sendingCursor)return;
    this.sendingCursor=true;
    try{
      while(this.nextCursor&&this.ready&&!this.busy){
        const next:Command=this.nextCursor;
        this.nextCursor=undefined;
        const u=await this.send([next]);
        if(!u)return;
        if(u.error)this.error=u.error;
        this.record(u,"Share "+u.state.devices[next.device??0].label+" cursor",false,this.index>0||!this.end);
      }
    }finally{this.sendingCursor=false;this.nextCursor=undefined}
  }
  async run(title:string,operations:Command|Command[],animate=true):Promise<Output[]|undefined>{
    if(this.busy||!this.ready)return;
    this.error="";
    const session=this.session;
    this.busy=title;this.last="";this.progress=[];
    this.pause();
    try{
      const commands=Array.isArray(operations)?operations:[operations];
      const result=await this.send(commands);
      if(!result||this.session!==session)return;
      this.record(result,title,animate);
      if(result.error){this.error=result.error;return;}
      this.last=title;
      return result.values;
    }finally{if(this.session===session)this.busy=""}
  }
  // Read local files before a command starts. The controls stay busy, so the
  // caller can run the command next without losing it to another action.
  async prepare<T>(title:string,work:()=>Promise<T>):Promise<T|undefined>{
    if(this.busy||!this.ready)return;
    const session=this.session;
    this.error="";this.last="";this.progress=[];
    this.busy=title;
    try{
      const value=await work();
      return this.session===session?value:undefined;
    }catch(e){
      if(this.session===session)this.error="Could not read the file. "+(e instanceof Error?e.message:String(e));
    }finally{if(this.session===session)this.busy=""}
  }
  async one(title:string,c:Command,animate=true){
    return (await this.run(title,c,animate))?.[0];
  }
  async mutate(title:string,commands:Command|Command[],force=false){
    const list=Array.isArray(commands)?[...commands]:[commands];
    const owner=list[0].device??this.device;
    if(this.current?.up&&(force||this.auto)&&this.current.devices[owner]?.online){
      list.push(...this.syncOrder(owner));
    }
    return await this.run(title,list);
  }
  syncOrder(first=this.device){
    const ds=this.current?.devices??[];
    const order=[first,...ds.map((_,i)=>i).filter(i=>i!==first)].filter(i=>ds[i]?.online&&ds[i]?.id);
    // Pull once more on each replica that ran before the last writer.
    // A second pass is unnecessary when only the initiating client wrote.
    const lastWriter=order.findLastIndex(i=>ds[i].pending>0);
    if(lastWriter>0)order.push(...order.slice(0,lastWriter));
    return order.map(device=>({op:"sync",device}));
  }
  // For two independent writers, let the first pull the second writer's
  // newly committed changes before presenting a converged view.
  reconcile(){
    return [0,1,0].map(device=>({op:"sync",device}));
  }
  connections(on:boolean){
    return [0,1].map(device=>({op:"online",device,on}));
  }
  async sync(){
    const cmds=this.syncOrder();
    if(!cmds.length){this.error="Reconnect at least one device first.";return}
    await this.run("Sync connected devices",cmds);
  }
  toggle(i:number){
    const d=this.current?.devices[i];if(!d)return;
    return this.one(d.label+(d.online?" offline":" connected"),{op:"online",device:i,on:!d.online},false);
  }
  toggleServer(){
    return this.one(this.current?.up?"Pause server":"Resume server",{op:"server",on:!this.current?.up},false);
  }
  show(index:number){
    this.pause();this.countEvent=undefined;this.index=index;this.cursor=this.frames.length;this.selectedRequest=undefined;
  }
  seek(n:number){
    this.pause();this.cursor=Math.min(this.frames.length,Math.max(0,n));this.selectedRequest=undefined;
  }
  detail(fine:boolean){
    const through=this.frame?.end??0;
    this.fine=fine;
    this.seek(through?this.frames.findIndex(f=>f.end>=through)+1:0);
  }
  // Two transactions in one HTTP request can affect the same keys. A
  // database jump always needs the precise event boundary.
  seekTransaction(id:number){
    if(this.activeRun.dropped)return;
    this.fine=true;
    this.seek(this.frames.findIndex(f=>f.end===id)+1);
  }
  changes(id:number){
    this.seekTransaction(id);
    this.pane="database";
    this.dbView="changes";
  }
  locate(id:number){
    const frame=this.frames.findIndex(f=>f.end>=id);
    if(frame!==-1)this.seek(frame+1);
    this.selectedRequest=id;
    this.pane="traffic";
  }
  pause(){clearTimeout(this.timer);this.playing=false}
  play(){
    this.pause();
    if(this.end)this.cursor=0;
    this.playing=true;
    const advance=()=>{
      if(this.end){this.pause();return}
      this.cursor++;
      this.timer=window.setTimeout(advance,Math.max(140,Math.min(600,4200/this.frames.length))/this.speed);
    };
    advance();
  }
  reveal(table:string,prefix="",scroll=false){
    if(scroll)this.show(0);
    const rows=this.current?.tables[table]?.rows??[];
    const key=rows.findLast(r=>r.key.startsWith(prefix))?.key??"";
    this.selectedTable=table;
    this.focusKey=key;
    this.pane="database";
    this.dbView="map";
    if(scroll)this.go("database");
  }
  inspect(table:string,key=""){
    this.pause();this.dbView="map";this.selectedTable=table;this.focusKey=key;this.pane="database";
  }
  go(p:Pane){this.pane=p;this.menu=false;document.querySelector("#inspector")?.scrollIntoView({block:"start"})}
}
