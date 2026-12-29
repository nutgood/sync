import { untrack } from "svelte";
import { message, type Bridge } from "../bridge";
import type { UploadFile } from "../model";
import { conflict, copyName, gone, LibraryClient, reason, retry, target, Unconfirmed, validate } from "./client";
import type { Change, Library, Location, NativeEntry, Page, PendingUpload, Version } from "./types";

export type Progress = {
  name:string; done:number; total:number; action:"Downloading"|"Uploading"|"Checking"; speed:number; index:number; files:number;
};

const interval=4000;

export class Browser {
  // Reconnecting reloads the list of libraries. The same library must keep
  // its listing, open dialogs and unconfirmed requests.
  private id=$derived.by(()=>this.library().id);
  api=$derived.by(()=>{
    void this.id;
    return new LibraryClient(this.bridge,untrack(this.library));
  });
  location=$derived.by(()=>this.current());
  parent=$derived.by(()=>this.location.path.at(-1)?.node??0);
  writable=$derived.by(()=>this.library().access!=="reader" && !this.location.trash && !this.paused());
  snapshot=$state.raw<Page>();
  problem=$state("");
  loading=$state(false);
  checked=$state<number>();
  transfer=$state.raw<Progress>();
  conflict=$state.raw<{name:string;save:(name?:string)=>void}>();
  // The open editor's save whose reply was lost, then the entry it turned
  // out to publish. Without it, saving again conflicts with that save.
  private lost?:{key:string;name:string;save:string|NativeEntry};
  private pending?:AbortController;
  private controller?:AbortController;
  private closed=false;
  private polling=false;
  private failures=0;
  private retryAt=0;

  constructor(private bridge:Bridge,private library:()=>Library,private current:()=>Location,
    private paused:()=>boolean,private success:(message:string)=>void) {
    $effect(()=>{
      void this.location;
      void this.id;
      if(this.paused())return;
      this.snapshot=undefined;
      this.checked=undefined;
      this.succeeded();
      untrack(()=>void this.refresh());
      const resume=()=>{if(document.visibilityState==="visible")void this.refresh();};
      const poll=setInterval(()=>void this.poll(),interval);
      document.addEventListener("visibilitychange",resume);
      window.addEventListener("online",resume);
      return ()=>{
        this.pending?.abort();
        clearInterval(poll);
        document.removeEventListener("visibilitychange",resume);
        window.removeEventListener("online",resume);
      };
    });
    $effect(()=>()=>{
      this.closed=true;
      this.controller?.abort();
      this.conflict?.save();
    });
  }

  async refresh(){
    if(this.closed || this.paused())return;
    this.pending?.abort();
    const request=this.pending=new AbortController();
    this.loading=true;
    try{
      const page=await this.api.list(this.parent,this.location.trash,request.signal);
      if(request.signal.aborted)return;
      this.snapshot=page;
      this.checked=Date.now();
      this.succeeded();
    }catch(e){
      if(!request.signal.aborted)this.failed(e);
    }finally{
      if(!request.signal.aborted)this.loading=false;
    }
  }

  private succeeded(){
    this.problem="";
    this.failures=this.retryAt=0;
  }

  private failed(e:unknown){
    this.problem=reason(e);
    // Do not show stale file names after a grant is removed. A busy or
    // unreachable server says nothing about the files already listed.
    if(gone(e))this.snapshot=undefined;
    // Aim just short of a tick, so that the first retry is the next one.
    const wait=Math.min(60_000,interval*2**this.failures++)-interval/8;
    const hint=1000*((e as {retryAfter?:number}).retryAfter??0);
    // Retry a denial only when asked to.
    this.retryAt=/not_member|unauthorized/.test(message(e))?Infinity:performance.now()+Math.max(wait,hint);
  }

  private affects({node,from,to}:Change,page:Page){
    if(this.location.trash)return to===null || page.entries.some(e=>e.node===node);
    return from===this.parent || to===this.parent || this.location.path.some(e=>e.node===node);
  }

  private async poll(){
    if(this.polling || this.loading || this.closed || this.paused() || this.transfer || document.hidden ||
      performance.now()<this.retryAt)return;
    const previous=this.snapshot;
    if(!previous)return void this.refresh();
    this.polling=true;
    try{
      // An import elsewhere must not reload this folder every few seconds.
      for(let i=0;;i++){
        const reply=await this.api.request({op:"changes",after:previous.revision},"changes");
        if(this.snapshot!==previous || this.closed)return;
        if(reply.reset || (reply.more && i>=7) || reply.changes.some(c=>this.affects(c,previous)))return await this.refresh();
        previous.revision=reply.revision;
        if(!reply.more)break;
      }
      this.checked=Date.now();
      this.succeeded();
    }catch(e){
      if(this.snapshot===previous)this.failed(e);
    }finally{this.polling=false;}
  }

  private resolve=(name:string)=>new Promise<string|undefined>(save=>{
    if(this.closed || this.controller?.signal.aborted)return save(undefined);
    this.conflict={name:copyName(name,this.snapshot?.entries??[]),save:value=>{
      this.conflict=undefined;
      save(value);
    }};
  });

  cancel(){
    this.controller?.abort();
    this.conflict?.save();
  }

  private async run<T>(fn:(signal:AbortSignal)=>Promise<T>){
    if(this.controller)throw Error("A library transfer is already running.");
    const controller=this.controller=new AbortController();
    try{return await fn(controller.signal);}
    finally{this.controller=undefined;this.transfer=undefined;}
  }

  private meter(action:Progress["action"],name:string,index=1,files=1,base=0){
    let start=0;
    return (done:number,total:number)=>{
      start ||= performance.now();
      const elapsed=(performance.now()-start)/1000;
      this.transfer={name,action,done,total,index,files,speed:elapsed>0.08?(done-base)/elapsed:0};
    };
  }

  async download(file:NativeEntry,version?:Version){
    const progress=this.meter("Downloading",file.name);
    progress(0,version?.size??file.size);
    return this.run(signal=>this.api.download(file,signal,progress,version));
  }

  // Find what the open editor's last save published, if its reply was lost.
  private async confirm(key:string,name:string){
    const {api,lost}=this;
    if(!lost)return;
    if(lost.key!==key)return void await this.forget();
    if(typeof lost.save==="string"){
      const entry=await api.confirm(lost.save);
      if(!entry)return this.lost=undefined;
      lost.save=entry;
    }
    if(lost.name!==name){
      // A new file was given another name before it was saved again.
      lost.save=await api.once({op:"move",target:target(lost.save),parent:lost.save.parent,name});
      lost.name=name;
    }
    return lost.save;
  }

  // Closing an editor abandons a save which was never published.
  async forget(){
    const upload=this.lost?.save;
    this.lost=undefined;
    if(typeof upload!=="string")return;
    const {api}=this;
    await retry(()=>api.request({op:"cancel",upload},"done")).catch(()=>{});
    void this.refresh();
  }

  async write(name:string,data:Blob,old?:NativeEntry){
    if(!this.writable)throw Error("Choose a writable server folder first.");
    const progress=this.meter("Uploading",name);
    const key=old?old.node+"@"+old.revision:"new in "+this.parent;
    progress(0,data.size);
    const file=await this.run(async signal=>{
      try{
        const base=await this.confirm(key,name)??old;
        return await this.api.write(base?.parent??this.parent,base?.name??name,data,base,signal,progress,"edit",this.resolve);
      }catch(e){
        if(e instanceof Unconfirmed && e.upload!==this.lost?.save)this.lost={key,name,save:e.upload};
        throw e;
      }
    });
    this.lost=undefined;
    this.success(file.name===name?"Saved to "+this.library().name:"Saved as "+file.name);
    void this.refresh();
    return file;
  }

  async resume(item:PendingUpload,data:File){
    if(!this.writable)throw Error("Choose a writable server folder first.");
    const api=this.api;
    try{
      const file=await this.run(signal=>api.resume(item,data,signal,
        this.meter("Checking",item.name),this.meter("Uploading",item.name,1,1,item.offset),this.resolve));
      this.success("Saved "+file.name);
    }finally{void this.refresh();}
  }

  async upload(files:UploadFile[],replace?:NativeEntry){
    if(!this.writable || !files.length)return;
    if(replace && files.length!==1)throw Error("Select one replacement.");
    const startAt=replace?.parent??this.parent;
    const folders=new Map<string,number>();
    let complete=0;
    const api=this.api,library=this.library().name;
    try{
      await this.run(async signal=>{
        for(const {file,path} of files){
          const progress=this.meter("Uploading",file.name,complete+1,files.length);
          progress(0,file.size);
          let parent=startAt;
          for(const part of path){
            signal.throwIfAborted();
            const name=validate(part),key=parent+"/"+name;
            let id=folders.get(key);
            if(id===undefined){
              try{id=(await retry(()=>api.request({op:"mkdir",name,parent},"entry"),signal)).entry.node;}
              catch(e){
                if(!conflict(e))throw e;
                const existing=(await retry(()=>api.list(parent,false,signal),signal)).entries.find(e=>e.name===name);
                if(!existing || existing.kind!=="folder")throw Error(name+" is already used by a file.");
                id=existing.node;
              }
              folders.set(key,id);
            }
            parent=id;
          }
          signal.throwIfAborted();
          await api.write(parent,replace?.name??file.name,file,replace,signal,progress,"upload",this.resolve);
          complete++;
        }
      });
      this.success((complete===1?"1 file":complete+" files")+" saved to "+library);
    }catch(e){
      if(complete && !this.closed)this.success(complete+" of "+files.length+" files saved to "+library);
      throw e;
    }finally{void this.refresh();}
  }
}
