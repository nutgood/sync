import { message,OfflineError } from "../bridge";
import { conflict,copyName,display,reason,Unconfirmed,type LibraryClient } from "./client";
import type { NativeEntry } from "./types";
import type { Browser } from "./browser.svelte";
import type { Item,Folder } from "../types";

// These references are for rendering and browser edit locks only. Never
// pass them to the encrypted worker's draft, sharing or derivative APIs.
export class ServerDocuments {
  readonly folder:Folder;
  readonly api:LibraryClient;
  private entries=new Map<string,NativeEntry>();
  // Saves whose reply was lost, then the entry each turned out to publish.
  // Without them the next save would conflict with this tab's own change.
  private lost=new Map<string,string|NativeEntry>();
  constructor(private browser:Browser,private versions:(file:NativeEntry)=>void) {
    this.api=browser.api;
    const {id,name}=this.api.library;
    this.folder={space:"filesystem:"+id,node:String(browser.parent),
      name:browser.location.path.at(-1)?.name??name};
  }
  get writable(){return this.browser.writable && this.browser.api.library.id===this.api.library.id;}
  item(entry:NativeEntry):Item{
    const item=display(entry);
    this.entries.set(item.id,entry);
    return {...item,space:this.folder.space};
  }
  private resolve(file:Item){
    const source=this.entries.get(file.id);
    if(!source || file.space!==this.folder.space || String(source.version)!==file.version)
      throw Error("This document is no longer available. Reopen it from the library.");
    return source;
  }
  download(file:Item){return this.browser.download(this.resolve(file));}
  history(file:Item){this.versions(this.resolve(file));}
  changed=()=>{void this.browser.refresh();};
  read(file:Item,signal:AbortSignal,start=0,end=file.size??0){
    return this.api.read(this.resolve(file),start,end,signal);
  }
  private async write(key:string,name:string,data:Blob,prior?:NativeEntry,signal=new AbortController().signal){
    if(!this.writable)throw Error("This library is not writable right now.");
    try{
      let last=this.lost.get(key);
      if(typeof last==="string"){
        last=await this.api.confirm(last);
        if(last)this.lost.set(key,last);
        else this.lost.delete(key);
      }
      const base=last??prior;
      const parent=base?.parent??Number(this.folder.node);
      const file=await this.api.write(parent,base?.name??name,data,base,signal,()=>{},"edit");
      this.lost.delete(key);
      return this.item(file);
    }catch(e){
      if(e instanceof Unconfirmed)this.lost.set(key,e.upload);
      if(conflict(e)){
        if(prior)throw new DocumentConflict();
        throw Error("That name is already used. Choose a different name.");
      }
      const unconfirmed=e instanceof Unconfirmed;
      if(unconfirmed || e instanceof OfflineError || /unavailable|rate_limited/.test(message(e)))
        throw new DocumentUnreachable(reason(e),unconfirmed);
      throw Error(reason(e));
    }
  }
  create(name:string,data:Blob){return this.write("create "+name,name,data);}
  save(file:Item,data:Blob,signal?:AbortSignal){return this.write("save "+file.id,file.name,data,this.resolve(file),signal);}
  async copy(file:Item,data:Blob){
    const parent=this.resolve(file).parent;
    const {entries}=await this.api.list(parent);
    return this.write("copy "+file.id,copyName(file.name,entries),data);
  }
}

// The same save can succeed later without anyone changing anything. When
// it is unconfirmed, the server may already have it.
export class DocumentUnreachable extends Error {
  constructor(text:string,readonly unconfirmed:boolean){super(text);}
}

export class DocumentConflict extends Error {
  constructor(){
    super("The original changed on the server. Save a separate copy to keep both versions.");
  }
}
