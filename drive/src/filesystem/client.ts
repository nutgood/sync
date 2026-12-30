import { message, OfflineError, type Bridge } from "../bridge";
import { saveDownload } from "../content";
import type { Item } from "../types";
import type { Action, Library, NativeEntry, Page, PendingUpload, Response, Target, Version } from "./types";

const partSize = 4 * 1024 * 1024;
// Bound each in-memory preview. Picker-backed downloads stream straight
// from the worker and keep the SDK's sliding network window between writes.
const windowSize = 4 * partSize;
export const target = ({node,revision}:Target):Target=>({node,revision});
export function conflict(e:unknown) {
  return message(e).includes("head_conflict");
}
// The listing may no longer be shown after one of these.
export function gone(e:unknown) {
  return /not_found|not_member|unauthorized/.test(message(e));
}
// Why the server refused an otherwise valid request.
const refusals:Record<string,string>={
  file_owner:"The server isn’t allowed to keep this file’s owner. Ask the library’s operator to check its permissions.",
  file_permissions:"The server can’t keep this file’s permissions. Ask the library’s operator to check them.",
  host_permissions:"The server doesn’t have permission to change this item. Ask the library’s operator to check its folder.",
  ignored_name:"This library’s settings exclude that name. Choose another one.",
  folder_in_itself:"A folder can’t be moved into itself. Choose another destination.",
  incomplete_snapshot:"The library has no complete copy of this folder, so it can’t be restored.",
  too_deep:"Folders are nested too deeply here. Use a location closer to the top of the library.",
  too_many_entries:"This folder has too many items. Ask the library’s operator to split it into smaller folders.",
  unsupported_entries:"This folder contains links, excluded files or other items the library can’t manage. Remove them on the server first.",
};
export const signIn="Sign in again to use this library.";
export function reason(e:unknown) {
  if (e instanceof Unconfirmed) return e.message;
  if (conflict(e)) return "The item changed or that name is taken. Refresh the folder before trying again.";
  const text=message(e);
  if (text.includes("not_found")) return "This item or folder is no longer available. Go back to the library and refresh.";
  if (text.includes("not_admin")) return "Only the library owner can permanently delete files.";
  if (text.includes("not_writer")) return "This library is read-only for your account.";
  if (text.includes("quota_exceeded")) return "The library has reached a storage limit. Check free space, version history and unfinished uploads.";
  const refusal=refusals[/invalid_request\/(\w+)/.exec(text)?.[1]??""];
  if (refusal) return refusal;
  if (text.includes("invalid_request")) return "Check the name and destination. Folders with unsupported items can’t be moved to Trash.";
  if (signedOut(e)) return signIn;
  if (text.includes("rate_limited")) return "The server is busy. Try again in a moment.";
  if (text.includes("returned internal")) return "The server ran into a problem. Try again in a moment.";
  if (text.includes("unavailable") || e instanceof OfflineError) return "Can’t reach this library. Check your connection and try again.";
  return text;
}

export function validate(name:string) {
  if (!name.trim() || name==="." || name===".." || /[\/\\\x00-\x1f\x7f-\x9f]/.test(name) || new TextEncoder().encode(name).length>255) {
    throw Error("Use a file name up to 255 bytes without slashes or control characters.");
  }
  return name;
}

export function copyName(name:string,others:NativeEntry[]) {
  const dot=name.lastIndexOf(".");
  const ext=dot>0?name.slice(dot):"";
  const stem=dot>0?name.slice(0,dot):name;
  // The volume may ignore case or return decomposed Unicode names.
  // Skipping a number is safe even when it can store both spellings.
  const key=(value:string)=>value.normalize("NFC").toLowerCase();
  const used=new Set(others.map(e=>key(e.name)));
  for (let i=1;;i++){
    const candidate=stem+" (copy"+(i>1?" "+i:"")+")"+ext;
    if(!used.has(key(candidate)))return candidate;
  }
}

// FileContent and the range readers only need these display attributes.
// These IDs must never be handed to encrypted-space calls.
export function display(e:NativeEntry):Item{
  const ext=e.name.split(".").at(-1)?.toLowerCase()??"";
  const type=/^(jpe?g|png|gif|webp|avif|bmp)$/.test(ext)?"image/"+(ext==="jpg"?"jpeg":ext):null;
  return {space:"native",id:String(e.node),parent:String(e.parent),name:e.name,kind:e.kind,version:String(e.version),
    deleted:false,modified:e.modified,media:type,size:e.kind==="folder"?null:e.size,
    mount:null,moved:false,conflict:false,starred:false};
}

// The server may have published this upload without its reply arriving.
// Finishing it again returns the receipt or publishes it exactly once.
export class Unconfirmed extends Error {
  constructor(readonly upload:string,text:string){super(text);}
}

type Progress=(done:number,total:number)=>void;
// The server had no room for the request and hasn't started it.
const busy=(e:unknown)=>/unavailable|rate_limited/.test(message(e));
const lost=(e:unknown)=>e instanceof OfflineError;
export const signedOut=(e:unknown)=>/unauthorized|signin_required|Sign in again/.test(message(e));
// None of these say whether an earlier attempt at the request succeeded.
export const unsettled=(e:unknown)=>lost(e) || busy(e) || signedOut(e) || message(e).includes("internal");
const unconfirmed=(upload:string,what:string,e:unknown)=>new Unconfirmed(upload,
  "Couldn’t confirm "+what+". "+(signedOut(e)?"Sign in again":"Check your connection")+" and save again.");

// Other people's transfers can keep a server busy for a few seconds, so
// wait longer for it than for a connection, and at least as long as it asks.
export async function retry<T>(fn:()=>Promise<T>,signal?:AbortSignal,again=(e:unknown)=>lost(e) || busy(e)){
  for(let i=0;;i++){
    signal?.throwIfAborted();
    try{return await fn();}
    catch(e){
      signal?.throwIfAborted();
      if(!again(e) || i>=(busy(e)?5:2))throw e;
      const hint=Math.min(5000,1000*((e as {retryAfter?:number}).retryAfter??0));
      await new Promise<void>(resolve=>{
        const done=()=>{
          clearTimeout(timer);
          signal?.removeEventListener("abort",done);
          resolve();
        };
        const timer=setTimeout(done,Math.max(350*2**i,hint));
        signal?.addEventListener("abort",done);
      });
    }
  }
}

export class LibraryClient {
  // Keys of requests without a definite answer.
  private keys=new Map<string,string>();
  constructor(readonly bridge:Bridge,readonly library:Library){}
  async request<K extends Response["kind"]>(action:Action,kind:K,key?:string):Promise<Extract<Response,{kind:K}>>{
    const result=await this.bridge.call("filesystem",{library:this.library.id,action,key});
    if(result.kind!==kind)throw Error("Unexpected response from the library.");
    return result as Extract<Response,{kind:K}>;
  }

  async list(parent:number,trash=false,signal?:AbortSignal):Promise<Page>{
    // Don't mix pages from different snapshots of this listing. If it never
    // settles, for example during an import, show what is there. Each entry
    // has its own revision, and the first page's cursor still reveals every
    // later change to the next poll and to Empty trash.
    for(let attempt=1;;attempt++){
      signal?.throwIfAborted();
      const page=await this.request({op:"list",parent,trash},"page");
      let after=0;
      while(page.next!==null){
        signal?.throwIfAborted();
        if(page.next<=after)throw Error("The library returned an invalid page.");
        after=page.next;
        const next=await this.request({op:"list",parent,trash,after},"page");
        if((page.scope??page.revision)!==(next.scope??next.revision) && attempt<3)break;
        page.entries.push(...next.entries);
        page.next=next.next;
      }
      if(page.next===null)return page;
    }
  }

  // Asking again after a lost reply repeats the first key. The server then
  // waits for that request or returns its result instead of starting another.
  async once(action:Extract<Action,{op:"move"|"restore"|"delete"}>){
    const id=JSON.stringify(action);
    const key=this.keys.get(id)??crypto.randomUUID();
    this.keys.set(id,key);
    let open=false;
    try{return (await retry(()=>this.request(action,"entry",key),undefined,busy)).entry;}
    catch(e){
      open=unsettled(e);
      // Verifying a folder or restoring a version can outlast the connection.
      if(open && !busy(e) && !signedOut(e)){
        const work=action.op==="restore"?"restoring this item":
          action.op==="delete"?"moving this item to trash":"moving or renaming this item";
        throw Error("The server may still be "+work+". Wait a moment, then try again to check.");
      }
      throw e;
    }finally{if(!open)this.keys.delete(id);}
  }

  async read(file:NativeEntry,start:number,end:number,signal:AbortSignal,version?:Version,
    progress?:Progress){
    const size=version?.size??file.size;
    if (!Number.isSafeInteger(start) || !Number.isSafeInteger(end) || start<0 || end<start || end>size)
      throw Error("Invalid file range.");
    const parts:Blob[]=[];
    const send=async(offset:number,length:number)=>{
      const read={target:target(file),version:version?.version,offset,length};
      let received=0;
      const track=progress && ((n:number)=>{
        if(!signal.aborted && n>received && n<length){
          received=n;
          progress(offset+n-start,end-start);
        }
      });
      const data=await this.bridge.filesystemRead({library:this.library.id,read},signal,track);
      signal.throwIfAborted();
      if(data.size!==length)throw Error("This download was interrupted.");
      parts.push(data);
      progress?.(offset+length-start,end-start);
    };
    if(start===end)await send(start,0);
    for(let offset=start;offset<end;offset+=windowSize)await send(offset,Math.min(windowSize,end-offset));
    return new Blob(parts);
  }

  preview(file:NativeEntry):Pick<Bridge,"preview">{
    return {preview:({range},_thumb,signal)=>this.read(file,range?.[0]??0,range?.[1]??file.size,signal)};
  }

  async download(file:NativeEntry,signal:AbortSignal,progress:Progress,version?:Version){
    const size=version?.size??file.size;
    await saveDownload(file.name,size,stream=>{
      if(!stream)return this.read(file,0,size,signal,version,progress);
      const read={target:target(file),version:version?.version,offset:0,length:size};
      return this.bridge.filesystemRead({library:this.library.id,read},signal,n=>{
        if(!signal.aborted)progress(n,size);
      },stream);
    });
  }

  async write(parent:number,name:string,data:Blob,replace:NativeEntry|undefined,signal:AbortSignal,progress:Progress,
    purpose:"upload"|"edit",resolve?:(name:string)=>Promise<string|undefined>){
    validate(name);
    // Only repeat this if it was refused. After a lost reply, another
    // reservation would leave the first one behind.
    const begin=(name:string,old?:NativeEntry)=>retry(()=>this.request({
      op:"begin",parent,name,size:data.size,modified:data instanceof File?data.lastModified:undefined,replace:old?target(old):undefined,
    },"upload"),signal,busy);
    const staged=await begin(name,replace).catch(async err=>{
      if(!resolve || !conflict(err))throw err;
      const copy=await resolve(name);
      if(!copy)throw new DOMException("Upload cancelled.","AbortError");
      name=validate(copy);
      return begin(name);
    });
    return this.continueWrite(staged.upload,name,data,0,signal,progress,resolve,purpose);
  }

  async resume(item:PendingUpload,data:File,signal:AbortSignal,check:Progress,progress:Progress,
    resolve:(name:string)=>Promise<string|undefined>){
    const {upload,name,size}=item;
    if(data.size!==size)throw Error("That file has a different size. Choose the original file to resume.");
    // A part can land after the last listing, including after a tab closes.
    const status=await retry(()=>this.request({op:"uploadStatus",upload},"upload"),signal);
    const through=status.offset;
    if(status.upload!==upload || !Number.isSafeInteger(through)||through<item.offset||through>size)
      throw Error("Invalid upload position.");
    // A file name, modification time and size do not prove that this is
    // the same file. Compare the entire accepted prefix without uploading
    // it again. The server checks the device and offset for each batch.
    check(0,through);
    for(let offset=0;offset<through;){
      const from=offset;
      const {checksums}=await retry(()=>this.request({op:"uploadChecksums",upload,offset:from,through},"checksums"),signal);
      if(!checksums.length || checksums.length>16)throw Error("Invalid resume checksums.");
      for(const expected of checksums){
        signal.throwIfAborted();
        if(offset>=through)throw Error("Invalid upload position.");
        const end=Math.min(offset+partSize,through);
        const hash=await crypto.subtle.digest("SHA-256",await data.slice(offset,end).arrayBuffer());
        const encoded=Array.from(new Uint8Array(hash),b=>b.toString(16).padStart(2,"0")).join("");
        if(encoded!==expected)throw Error("This file differs from the saved upload. Choose the original file to resume.");
        check(offset=end,through);
      }
    }
    return this.continueWrite(upload,name,data,through,signal,progress,resolve,"resume");
  }

  // Settle an earlier edit. Returns its entry if it was published and
  // nothing if it never can be, such as after someone else's change.
  async confirm(upload:string,signal:AbortSignal):Promise<NativeEntry|undefined>{
    // Asking could publish it, so don't once the edit was discarded.
    signal.throwIfAborted();
    try{
      return await this.publish(upload,e=>unconfirmed(upload,"the last save",e),signal);
    }catch(e){
      if(e instanceof Unconfirmed)throw e;
      await this.request({op:"cancel",upload},"done").catch(()=>{});
    }
  }

  // An aborted request may still have been published by an attempt whose
  // reply was lost. Don't repeat it, but say that the outcome is unknown.
  private async publish(upload:string,unknown:(e:unknown)=>Unconfirmed,signal?:AbortSignal,copyAs?:string){
    let open=false;
    try{
      return await retry(async()=>{
        try{return (await this.request({op:"finish",upload,copyAs},"entry")).entry;}
        catch(e){open=unsettled(e);throw e;}
      },signal);
    }catch(e){throw open?unknown(e):e;}
  }

  private async continueWrite(upload:string,name:string,data:Blob,from:number,signal:AbortSignal,progress:Progress,
    resolve:((name:string)=>Promise<string|undefined>)|undefined,purpose:"resume"|"upload"|"edit"){
    try{
      progress(from,data.size);
      for(let offset=from;offset<data.size;){
        const chunk=data.slice(offset,offset+4*windowSize);
        const attempt={start:offset,id:crypto.randomUUID().replaceAll("-","")};
        const track=(n:number)=>{
          if(!signal.aborted && n<chunk.size)progress(offset+n,data.size);
        };
        // Retries belong to each signed range in the SDK. A restart of
        // this whole window would retransmit up to 64 MiB of good data.
        const next=await this.bridge.filesystemPart({
          library:this.library.id,upload,attempt,offset,length:chunk.size,
        },chunk,signal,track,purpose==="edit");
        signal.throwIfAborted();
        if(next!==offset+chunk.size)throw Error("The server confirmed an unexpected upload offset.");
        progress(offset=next,data.size);
      }
      let copyAs:string|undefined;
      for(;;){
        signal.throwIfAborted();
        try{
          // Once publication starts the upload may already be visible.
          // Recover its receipt even if Cancel was clicked during the reply.
          // The owner of an edit does that itself, or gives the edit up.
          return await this.publish(upload,e=>purpose==="edit"?unconfirmed(upload,"the save",e)
            :new Unconfirmed(upload,"Couldn’t confirm the save. Refresh the folder before trying again."),
          purpose==="edit"?signal:undefined,copyAs);
        }catch(e){
          if(e instanceof Unconfirmed || !resolve || !conflict(e))throw e;
          signal.throwIfAborted();
          copyAs=await resolve(copyAs??name);
          if(!copyAs)throw new DOMException("Upload cancelled.","AbortError");
          validate(copyAs);
        }
      }
    }catch(e){
      if(e instanceof Unconfirmed)throw e;
      // A failed connection must leave durable progress available on
      // this device. A rejected resume must not erase another tab's work.
      if(purpose==="edit" || (purpose==="upload" && (e as Error)?.name==="AbortError")){
        const dropped=await this.request({op:"cancel",upload},"done").then(()=>true,e=>!unsettled(e));
        // Let the next save or closing the editor clean up instead.
        if(!dropped && purpose==="edit" && unsettled(e))throw unconfirmed(upload,"the save",e);
      }
      throw e;
    }
  }
}
