import { conflict,copyName,display,reason,signedOut,signIn,Unconfirmed,unsettled,type LibraryClient } from "./client";
import { Saves } from "./saves";
import type { NativeEntry } from "./types";
import type { Browser } from "./browser.svelte";
import type { Item,Folder } from "../types";

// These references are for rendering and browser edit locks only. Never
// pass them to the encrypted worker's draft, sharing or derivative APIs.
export class ServerDocuments {
  readonly folder:Folder;
  readonly api:LibraryClient;
  private entries=new Map<string,NativeEntry>();
  private saves=new Map<string,Saves>();
  constructor(private browser:Browser,private versions:(file:NativeEntry)=>void) {
    this.api=browser.api;
    const {id,name}=this.api.library;
    this.folder={space:"filesystem:"+id,node:String(browser.parent),
      name:browser.location.path.at(-1)?.name??name};
  }
  private get open(){return this.browser.api.library.id===this.api.library.id;}
  get writable(){return this.open && this.browser.writable;}
  get editable(){return this.open && this.browser.editable;}
  get paused(){return this.browser.signedOut;}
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
  private async write(key:string,name:(saves:Saves)=>string|Promise<string>,data:Blob,old?:NativeEntry,
    signal=new AbortController().signal,copyOf?:string){
    if(this.paused)throw new DocumentUnreachable(signIn,false,true);
    if(!this.writable)throw Error("This library is not writable right now.");
    const saves=this.saves.get(key)??new Saves(this.api);
    this.saves.set(key,saves);
    try{
      const file=await saves.write(await name(saves),data,{parent:Number(this.folder.node),old,signal,copyOf});
      if(old)this.browser.saved(this.api,old,file);
      return this.item(file);
    }catch(e){
      if(conflict(e)){
        if(old)throw new DocumentConflict();
        throw Error("That name is already used. Choose a different name.");
      }
      if(e instanceof Unconfirmed || unsettled(e))
        throw new DocumentUnreachable(reason(e),e instanceof Unconfirmed,signedOut(e));
      throw Error(reason(e));
    }
  }
  create(name:string,data:Blob){return this.write("create",()=>name,data);}
  save(file:Item,data:Blob,signal?:AbortSignal){return this.write("save "+file.id,()=>file.name,data,this.resolve(file),signal);}
  async copy(file:Item,data:Blob,signal?:AbortSignal){
    const {parent}=this.resolve(file);
    const copy=await this.write("copy "+file.id,async saves=>
      saves.pending??copyName(file.name,(await this.api.list(parent,false,signal)).entries),data,undefined,signal,file.name);
    // The original keeps what was published. Editing goes on in the copy.
    void this.forget();
    return copy;
  }
  // The document or dialog was closed, or its edits discarded.
  async forget(){
    const saves=[...this.saves.values()];
    this.saves.clear();
    const asked=await Promise.all(saves.map(s=>s.forget()));
    if(asked.includes(true))this.changed();
  }
}

// The same save can succeed later without anyone changing anything. When
// it is unconfirmed, the server may already have it. When signed out, it
// can only succeed after signing in again.
export class DocumentUnreachable extends Error {
  constructor(text:string,readonly unconfirmed:boolean,readonly signedOut=false){super(text);}
}

export class DocumentConflict extends Error {
  constructor(){
    super("The original changed on the server. Save a separate copy to keep both versions.");
  }
}
