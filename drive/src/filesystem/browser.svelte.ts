import { untrack } from "svelte";
import type { Bridge } from "../bridge";
import type { UploadFile } from "../model";
import { conflict, copyName, LibraryClient, reason, validate } from "./client";
import type { Library, Location, NativeEntry, Page, PendingUpload, Version } from "./types";

export type Progress = {
  name:string; done:number; total:number; action:"Downloading"|"Uploading"|"Checking"; speed:number; index:number; files:number;
};

export class Browser {
  api=$derived.by(()=>new LibraryClient(this.bridge,this.library()));
  location=$derived.by(()=>this.current());
  parent=$derived.by(()=>this.location.path.at(-1)?.node??0);
  writable=$derived.by(()=>this.library().access!=="reader" && !this.location.trash && !this.paused());
  snapshot=$state.raw<Page>();
  problem=$state("");
  loading=$state(false);
  checked=$state<number>();
  transfer=$state.raw<Progress>();
  conflict=$state.raw<{name:string;save:(name?:string)=>void}>();
  private pending?:AbortController;
  private controller?:AbortController;
  private closed=false;
  private polling=false;

  constructor(private bridge:Bridge,private library:()=>Library,private current:()=>Location,
    private paused:()=>boolean,private success:(message:string)=>void) {
    $effect(()=>{
      void this.location;
      void this.library().id;
      if(this.paused())return;
      this.snapshot=undefined;
      this.checked=undefined;
      untrack(()=>void this.refresh());
      const resume=()=>{if(document.visibilityState==="visible")void this.refresh();};
      const poll=setInterval(()=>void this.poll(),4000);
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
      this.problem="";
    }catch(e){
      if(!request.signal.aborted){
        this.problem=reason(e);
        // Do not show stale file names after a grant is removed.
        this.snapshot=undefined;
      }
    }finally{
      if(!request.signal.aborted)this.loading=false;
    }
  }

  private async poll(){
    if(this.polling || this.loading || this.closed || this.paused() || this.transfer || document.hidden)return;
    const previous=this.snapshot;
    if(!previous)return;
    this.polling=true;
    try{
      const reply=await this.api.request({op:"changes",after:previous.revision},"changes");
      if(this.snapshot!==previous || this.closed)return;
      if(reply.reset || reply.revision!==previous.revision)await this.refresh();
      else{this.checked=Date.now();this.problem="";}
    }catch(e){
      if(this.snapshot===previous){
        this.problem=reason(e);
        if(/not_found|not_member|unauthorized/.test(String(e)))this.snapshot=undefined;
      }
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

  async write(name:string,data:Blob,old?:NativeEntry){
    if(!this.writable)throw Error("Choose a writable server folder first.");
    const progress=this.meter("Uploading",name);
    progress(0,data.size);
    const file=await this.run(signal=>this.api.write(old?.parent??this.parent,name,data,old,signal,progress,"edit",this.resolve));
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
              try{id=(await api.request({op:"mkdir",name,parent},"entry")).entry.node;}
              catch(e){
                if(!conflict(e))throw e;
                const existing=(await api.list(parent,false,signal)).entries.find(e=>e.name===name);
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
