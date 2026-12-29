import { conflict, copyName, retry, target, Unconfirmed, type LibraryClient } from "./client";
import type { NativeEntry } from "./types";

type Options={
  parent:number;old?:NativeEntry;signal:AbortSignal;copyOf?:string;
  progress?:(done:number,total:number)=>void;resolve?:(name:string)=>Promise<string|undefined>;
};

// Saves one document again after a reply was lost. What this editor last
// published and an upload the server hasn't settled are separate: when that
// upload turns out to be unpublished, the next save still replaces the
// published file instead of conflicting with this editor's own change.
export class Saves {
  private name="";
  private published?:NativeEntry;
  private upload?:string;
  constructor(private api:LibraryClient){}

  // The name chosen for a save that is still being settled.
  get pending(){return this.upload || this.published ? this.name : undefined;}

  async write(name:string,data:Blob,{parent,old,signal,progress=()=>{},resolve,copyOf}:Options){
    const attempt=async()=>{
      const base=await this.settle(name,signal)??old;
      return this.api.write(base?.parent??parent,base?.name??name,data,base,signal,progress,"edit",resolve);
    };
    try{
      const file=await attempt().catch(async e=>{
        // Only a new document or copy can start afresh. A replacement
        // must still warn that someone changed the original.
        const saved=this.published;
        if(old || !saved || !conflict(e))throw e;
        const {entries}=await this.api.list(saved.parent,false,signal);
        // If only the destination is occupied, keep our original receipt
        // so another rename doesn't leave two copies of the same draft.
        if(entries.some(f=>f.node===saved.node && f.revision===saved.revision))throw e;
        this.published=undefined;
        if(copyOf!==undefined)name=copyName(copyOf,entries);
        return attempt();
      });
      this.published=undefined;
      return file;
    }catch(e){
      if(e instanceof Unconfirmed && e.upload!==this.upload){
        this.upload=e.upload;
        this.name=name;
      }
      throw e;
    }
  }

  private async settle(name:string,signal:AbortSignal){
    if(this.upload){
      this.published=await this.api.confirm(this.upload,signal)??this.published;
      this.upload=undefined;
    }
    if(this.published && this.name!==name){
      // A new file was given another name before it was saved again.
      const {parent}=this.published;
      this.published=await this.api.once({op:"move",target:target(this.published),parent,name});
      this.name=name;
    }
    return this.published;
  }

  // Closing an editor abandons an upload which was never published. The
  // server ignores this for one that was. Returns whether it had to ask.
  async forget(){
    const {api,upload}=this;
    this.upload=this.published=undefined;
    if(!upload)return false;
    await retry(()=>api.request({op:"cancel",upload},"done")).catch(()=>{});
    return true;
  }
}
