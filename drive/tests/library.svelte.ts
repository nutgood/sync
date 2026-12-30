// The real library browser and Office adapter over an in-memory server. It
// settles uploads as crates/fsync-server/src/filesystem/uploads.rs does:
// finishing an incomplete one conflicts and finishing twice returns the
// receipt.
import { OfflineError, type Bridge } from "../src/bridge";
import { Browser } from "../src/filesystem/browser.svelte";
import { reason } from "../src/filesystem/client";
import { DocumentConflict, DocumentUnreachable, ServerDocuments } from "../src/filesystem/office";
import type { Action, Library, NativeEntry, Range as NativeRange, Response } from "../src/filesystem/types";
import { Editing } from "../src/office/editing.svelte";
import type { Session } from "../src/session";

type Upload={parent:number;name:string;size:number;replace?:{node:number;revision:number};data:Blob;receipt?:NativeEntry};
const refuse=(code:string)=>Error("Sync server returned "+code);

export function library(names:string[]){
  const files=new Map<number,{entry:NativeEntry;data:Blob}>(),uploads=new Map<string,Upload>();
  let clock=1,ids=0;
  let access=$state<Library["access"]>("editor"),paused=$state(false);
  const calls:string[]=[],notices:string[]=[];
  // Lose requests before the server gets them, or its replies.
  const lose={request:new Set<string>(),reply:new Set<string>(),session:false};
  const put=(node:number,parent:number,name:string,data:Blob)=>{
    const revision=++clock;
    const entry:NativeEntry={node,revision,version:revision,parent,name,kind:"file",size:data.size,modified:0,deleted:null,recoverable:true};
    files.set(node,{entry,data});
    return entry;
  };
  const check=(old:{node:number;revision:number}|undefined,parent:number,name:string)=>{
    if(old && files.get(old.node)?.entry.revision!==old.revision)throw refuse("head_conflict");
    for(const {entry} of files.values())
      if(entry.parent===parent && entry.name.toLowerCase()===name.toLowerCase() && entry.node!==old?.node)throw refuse("head_conflict");
  };
  function act(action:Action):Response{
    switch(action.op){
      case "list":return {kind:"page",revision:clock,entries:[...files.values()].map(f=>f.entry),next:null,skipped:0};
      // A catalog query can still succeed before the mount is scanned.
      case "versions":return {kind:"versions",versions:[]};
      case "changes":return {kind:"changes",reset:false,revision:clock,more:false,changes:[]};
      case "begin":{
        if(access==="reader")throw refuse("not_writer");
        const {parent,name,size,replace}=action;
        check(replace,parent,name);
        const upload="u"+ ++ids;
        uploads.set(upload,{parent,name,size,replace,data:new Blob()});
        return {kind:"upload",upload,offset:0};
      }
      case "finish":{
        const upload=uploads.get(action.upload);
        if(!upload)throw refuse("not_found");
        if(!upload.receipt){
          const {parent,replace,data}=upload,name=action.copyAs??upload.name,old=action.copyAs?undefined:replace;
          if(data.size!==upload.size)throw refuse("head_conflict");
          check(old,parent,name);
          upload.receipt=put(old?.node??100+ ++ids,parent,name,data);
        }
        return {kind:"entry",entry:upload.receipt};
      }
      case "cancel":
        if(!uploads.get(action.upload)?.receipt)uploads.delete(action.upload);
        return {kind:"done"};
      case "move":{
        check(action.target,action.parent,action.name);
        return {kind:"entry",entry:put(action.target.node,action.parent,action.name,files.get(action.target.node)!.data)};
      }
      default:throw Error("Unexpected "+action.op);
    }
  }
  async function send<T>(op:string,run:()=>T){
    calls.push(op);
    await Promise.resolve();
    if(lose.session)throw Error("Sign in again to continue.");
    if(lose.request.has(op))throw new OfflineError("Could not reach the drive.");
    const result=run();
    if(lose.reply.has(op))throw new OfflineError("Could not reach the drive.");
    return result;
  }
  const bridge={
    call:(_op:string,{action}:{action:Action})=>send(action.op,()=>act(action)),
    filesystemRead:({read}:{read:NativeRange})=>send("read",()=>{
      const file=files.get(read.target.node);
      if(!file || file.entry.revision!==read.target.revision)throw refuse("head_conflict");
      return file.data.slice(read.offset,read.offset+read.length);
    }),
    filesystemPart:({upload,offset,length}:{upload:string;offset:number;length:number},blob:Blob)=>send("part",()=>{
      const u=uploads.get(upload);
      if(!u)throw refuse("not_found");
      u.data=new Blob([u.data,blob]);
      return offset+length;
    }),
  } as unknown as Bridge;
  names.forEach((name,i)=>put(i+1,0,name,new Blob(["original"])));

  let browser!:Browser;
  const location={id:"l",path:[],trash:false};
  const stop=$effect.root(()=>{
    browser=new Browser(bridge,()=>({id:"l",name:"Library",access,history:"full",keep:1}),()=>location,()=>paused,text=>notices.push(text));
  });
  const documents=()=>new ServerDocuments(browser,()=>{});
  const entry=(name:string)=>[...files.values()].find(f=>f.entry.name===name)!.entry;
  return {
    browser,calls,lose,notices,documents,entry,stop,reason,DocumentConflict,DocumentUnreachable,
    // Someone else's change.
    change:(name:string,text:string)=>{const {node,parent}=entry(name);put(node,parent,name,new Blob([text]));},
    pause(value:boolean){paused=value;},
    grant(value:Library["access"]){access=value;},
    async contents(){
      const result:Record<string,string>={};
      for(const {entry,data} of files.values())result[entry.name]=await data.text();
      return result;
    },
    // Uploads that the server still holds for someone to finish.
    unfinished:()=>[...uploads.values()].filter(u=>!u.receipt).length,
    // An open Office file whose text can be typed over.
    edit(name:string){
      const server=documents();
      const doc={text:"original"};
      const editor=new Editing({bridge,account:"a"} as unknown as Session,server.item(entry(name)),{
        snapshot:async()=>new Blob([doc.text]),close:async()=>{},
      },()=>{},{server,version(){},copy(){}},null);
      return {server,editor,type(text:string){doc.text=text;editor.changed();}};
    },
  };
}
