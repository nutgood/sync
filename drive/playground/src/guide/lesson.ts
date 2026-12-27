import type {NoteRead} from "../visibility";
import type {VersionRecord} from "../versions";
import type {Encoding} from "../key-layout";
import type {CallReport} from "../calls";
import type {Primitive} from "../model";
import type {HashNode,Operation} from "../security";
import {space, type ChunkFrame, type RichDoc, type Run, type Snapshot, type Output, type Command, type Entry} from "../model";

// A lesson operates on the same command interface as the playground. The
// evidence below comes from the worker's results, never from a second model.
export type Target =
  | {pane:"database";table:string;key?:string}
  | {pane:"changes";event:number}
  | {pane:"calls";op:Primitive}
  | {pane:"traffic";event?:number}
  | {pane:"keys";space:string;view:"access"|"signature"|"secrets"|"envelope"|"calls";seq?:number}
  | {pane:"objects";key?:string}
  | {pane:"clients"|"api"};
export type Value=string|number;
export type Fact={label:string;value:Value;before?:Value;target?:Target};
export type Illustration=
  | {kind:"saves";first:VersionRecord;second:VersionRecord;labels:[string,string]}
  | {kind:"visibility";snapshot:Snapshot;space:string;version:string;initial:number;note?:NoteRead}
  | {kind:"derive";counts:Record<string,number>;focus:string}
  | {kind:"frame";items:{name:string;frame:ChunkFrame}[];segment?:number}
  | {kind:"safety";first:string;second:string;labels:[string,string]}
  | {kind:"key-layout";items:Encoding[]}
  | {kind:"timeline";items:{n:number;checkpoint:boolean;available:boolean;target:Target}[]}
  | {kind:"calls";rows:CallReport[];labels:[string,string]}
  | {kind:"albums";id:string;image:string;links:{name:string;caption:string;open:boolean;target:Target}[]}
  | {kind:"documents";copies:{label:string;doc:RichDoc;peer?:RichDoc["peers"][number]}[];vector?:boolean}
  | {kind:"envelope";op:Operation;readable:boolean}
  | {kind:"hashes";tree:HashNode;ops:Operation[]}
  | {kind:"path";items:{title:string;name:string;detail:string;target?:Target}[]}
  | {kind:"wire";peer:string;messages:{caption:string;right?:boolean;lost?:boolean;target?:Target}[]}
  | {kind:"fork";base:number;branches:{label:string;seq:number}[];resolved?:number}
  | {kind:"chunks";files:{name:string;parts:{id:string;read:boolean}[]}[]}
  | {kind:"rows";columns:string[];rows:Value[][]};
export type Evidence={
  picture?:Illustration;
  more?:[question:string,explanation:string];
  title:string;
  text:string;
  facts?:Fact[];
  samples?:{label:string;value:string;hex?:boolean}[];
  links?:[string, Target][];
  // Optional short labels in the device diagram, in screen order.
  status?:[string,string,string];
};
export type RecordStep={
  input:string;
  run:Run;
  values:Output[];
  result:Evidence;
};
export type Context={
  input:string;
  state:Snapshot;
  past:RecordStep[];
};
export type Observation=Context & {
  run:Run;
  values:Output[];
  requests:Entry[];
};
export type Exercise={
  label:string;
  title:string;
  prompt:string;
  button:string;
  field?:{label:string;initial:string;max?:number};
  choices?:string[];
  denial?:{status:number;code:string;device:string};
  commands:(ctx:Context)=>Command|Command[];
  explain:(obs:Observation)=>Evidence;
};
export type Lesson={
  id:string;
  group?:string;
  actors?:[string,string];
  short:string;
  title:string;
  lead:string;
  opening?:string;
  conclusion?:string;
  scene:string;
  intro:(s:Snapshot)=>Evidence;
  steps:Exercise[];
  takeaway:string;
};
export const home=(s:Snapshot,i=0)=>space(s.devices[i],s.home)!;
export const position=(s:Snapshot)=>Number(s.tables.space_head.rows.find(r=>r.key===s.home)?.fields?.seq);
export const client:Target={pane:"clients"};
export const table=(table:string,key?:string):Target=>({pane:"database",table,key});
export const tx=(event:Entry):Target=>({pane:"changes",event:event.id});
export const keys=(space:string,view:"access"|"signature"|"secrets"|"envelope"|"calls"="access",seq=0):Target=>({pane:"keys",space,view,seq});
export const object=(key?:string):Target=>({pane:"objects",key});
export const request=(e?:Entry):Target=>({pane:"traffic",event:e?.request??e?.id});
export const fact=(label:string,value:Value,target?:Target):Fact=>({label,value,target});
export const delta=(label:string,before:Value,value:Value,target?:Target):Fact=>({label,value,before,target});
export const online=(device:number,on:boolean)=>({op:"online",device,on});
export const sync=(...indices:number[])=>indices.map(device=>({op:"sync",device}));
export const prefix=(hex:string,size=16)=>hex.slice(0,size*2).match(/../g)?.join(" ")+(hex.length>size*2?" …":"");
export function expect(v:unknown,msg:string):asserts v{
  if(!v)throw new Error(msg);
}
export function counters(state:Snapshot):[string,string,string]{
  const device=(i:number)=>{
    const d=state.devices[i];
    if(!d.online)return d.pending?d.pending+" waiting":"Offline";
    return "Change "+home(state,i)?.seq;
  };
  return [device(0),"Change "+position(state),device(1)];
}
