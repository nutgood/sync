import { conflict, copyName, retry, target, Unconfirmed, type LibraryClient } from "./client";
import type { NativeEntry } from "./types";

type Options={
  parent:number;old?:NativeEntry;signal:AbortSignal;copyOf?:string;
  progress?:(done:number,total:number)=>void;resolve?:(name:string)=>Promise<string|undefined>;
};

// Editors can hand us a fresh Blob for the exact same draft. Compare
// only on recovery, with bounded memory even for a large Office file.
async function sameDraft(a:Blob,b:Blob,signal:AbortSignal){
  if(a===b)return true;
  if(a.size!==b.size)return false;
  const step=1024*1024;
  for(let offset=0;offset<a.size;offset+=step){
    signal.throwIfAborted();
    const read=async(blob:Blob)=>new Uint8Array(await blob.slice(offset,offset+step).arrayBuffer());
    const [left,right]=await Promise.all([read(a),read(b)]);
    for(let i=0;i<left.length;i++)if(left[i]!==right[i])return false;
  }
  return true;
}

// Saves one document again after a reply was lost. What this editor last
// published and an upload the server hasn't settled are separate: when that
// upload turns out to be unpublished, the next save still replaces the
// published file instead of conflicting with this editor's own change.
export class Saves {
  private name="";
  private published?:{file:NativeEntry;draft:Blob};
  private upload?:{id:string;draft:Blob};
  constructor(private api:LibraryClient){}

  // The name chosen for a save that is still being settled.
  get pending(){return this.upload || this.published ? this.name : undefined;}

  async write(name:string,data:Blob,{parent,old,signal,progress=()=>{},resolve,copyOf}:Options){
    const attempt=async()=>{
      const saved=await this.settle(name,signal);
      if(saved && await sameDraft(saved.draft,data,signal)){
        // The receipt and version list can both predate a change on
        // the mount. An empty range checks the live file and revision
        // without downloading the document again.
        signal.throwIfAborted();
        try{
          await this.api.read(saved.file,0,0,signal);
          signal.throwIfAborted();
          progress(data.size,data.size);
          return saved.file;
        }catch(e){
          // Use the normal conflict handling, including Save a copy.
          if(!conflict(e))throw e;
        }
      }
      const base=saved?.file??old;
      return this.api.write(base?.parent??parent,base?.name??name,data,base,signal,progress,"edit",resolve);
    };
    try{
      const file=await attempt().catch(async e=>{
        // Only a new document or copy can start afresh. A replacement
        // must still warn that someone changed the original.
        const saved=this.published?.file;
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
      if(e instanceof Unconfirmed && e.upload!==this.upload?.id){
        this.upload={id:e.upload,draft:data};
        this.name=name;
      }
      throw e;
    }
  }

  private async settle(name:string,signal:AbortSignal){
    if(this.upload){
      const {id,draft}=this.upload;
      const file=await this.api.confirm(id,signal);
      if(file)this.published={file,draft};
      this.upload=undefined;
    }
    if(this.published && this.name!==name){
      // A new file was given another name before it was saved again.
      const {file}=this.published;
      this.published.file=await this.api.once({op:"move",target:target(file),parent:file.parent,name});
      this.name=name;
    }
    return this.published;
  }

  // Closing an editor abandons an upload which was never published. The
  // server ignores this for one that was. Returns whether it had to ask.
  async forget(){
    const {api,upload}=this;
    this.upload=undefined;
    this.published=undefined;
    if(!upload)return false;
    await retry(()=>api.request({op:"cancel",upload:upload.id},"done")).catch(()=>{});
    return true;
  }
}
