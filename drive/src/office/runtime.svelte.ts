import { cachedParts, collect, frame, PackageMismatch, packageParts, source, uninstall, type Source } from "./assets";
import type { Extension } from "./formats";
import { message } from "../bridge";
import { assetError, load } from "../release";

export type Notice="input"|"accepted"|"modified"|"save"|"closed";
type Command="commit"|"open"|"close"|"save"|"pdf"|"render"|"convert";
const failed="The Office engine stopped. Your most recent saved copy is still in Drive.";
const unsupported="The full editor needs WebGL in a worker and support for shared memory. Use the lightweight editor on this browser.";
const canceled=()=>new DOMException("Cancelled","AbortError");
const timeout=60_000;
// A larger file takes longer to load before anything can be edited.
const loadTime=(size:number)=>timeout+Math.ceil(size/1048576)*5000;
const stoppedByUser="You stopped the full editor. Edits made after its last draft weren’t kept.";
const retryAfter=8_000;
class StalledLoad extends Error {}
const preference="drive-office-manual";
function manual(){
  try {return localStorage.getItem(preference)==="1";}
  catch {return false;}
}
function saveData(){
  const network=(navigator as Navigator & {connection?:{saveData?:boolean}}).connection;
  return network?.saveData===true;
}

interface Reply {
  id?:number;
  type?:Notice|"ready"|"unavailable"|"supported"|"failed";
  failed?:boolean;
  blob?:Blob;
}

// A single iframe stays mounted in the document. Reparenting even a
// hidden iframe would discard its heap and recompile the engine.
export class Runtime {
  mode=$state<Source>();
  stored=$state(0);
  cached=$derived(this.stored===packageParts);
  available=$state<boolean>();
  requirement=$state("");
  phase=$state("");
  downloaded=$state<number>();
  issue=$state("");
  manual=$state(manual());
  readonly metered=saveData();
  automatic=$derived((this.mode==="auto" || this.mode==="local") && !this.manual && !this.metered);
  private transfer?:AbortController;
  private background=false;
  private updates?:BroadcastChannel;
  private iframe?:HTMLIFrameElement;
  private port?:MessagePort;
  private life=new AbortController();
  private boot?:Promise<void>;
  private probe?:Promise<void>;
  private sequence=0;
  private queue=Promise.resolve();
  private busy=false;
  ready=$state(false);
  // An open document has outlived the usual response time. Its frame is
  // the only copy of the latest edits, so only the user may stop it.
  slow=$state(false);
  get disposed(){return this.life.signal.aborted;}
  private pending?:{id:number;done:(reply:Reply)=>void;fail:(e:Error)=>void};
  onNotice?:(type:Notice)=>void;
  constructor(private box:HTMLElement){
    const preferenceChanged=(stop=false)=>{
      this.manual=stop || manual();
      if(this.manual && this.background) this.transfer?.abort();
    };
    window.addEventListener("storage",e=>{
      if(e.key===preference || e.key===null) preferenceChanged();
    },{signal:this.life.signal});
    try {
      this.updates=new BroadcastChannel("drive-office-cache-v1");
      this.updates.onmessage=async({data})=>{
        // A stop message can reach a tab before its copy of localStorage
        // changes. Honor it immediately. Always check storage to opt in.
        if(data?.manual===true || manual()) preferenceChanged(true);
        // A change in another tab can arrive while we're still handling
        // a failed install. Recount after this attempt settles.
        await this.boot?.catch(()=>{});
        if(!this.disposed) this.stored=await cachedParts();
      };
    } catch { /* Storage may be partitioned or unavailable. */ }
  }

  private recordStorage(count:number){
    if(!this.disposed && count!==this.stored){
      this.stored=count;
      this.updates?.postMessage(null);
    }
  }

  setManual(value:boolean){
    this.manual=value;
    try {
      if(value) localStorage.setItem(preference,"1");
      else localStorage.removeItem(preference);
    } catch { /* Retain the preference in the current tab. */ }
    this.updates?.postMessage({manual:value});
  }

  cancel(){
    this.setManual(true);
    this.transfer?.abort();
  }

  async removeDownload(){
    const partial=!this.cached;
    // Stop automatic downloads before waiting for the installation lock.
    // The second notification tells other tabs to check what remains.
    this.setManual(true);
    try {await uninstall(partial);}
    finally {
      this.stored=await cachedParts();
      this.updates?.postMessage(null);
    }
  }

  // Called only for a signed-in user's open or create gesture. Background
  // thumbnails and public links must never initiate an engine download.
  async preload(){
    try {
      await this.inspect();
      if(!this.available || this.ready || this.issue) return;
      if(this.automatic || this.cached) await this.prepare(this.automatic?"auto":"cache");
    } catch(err){
      if(!this.disposed && !(err instanceof DOMException && err.name==="AbortError")) this.issue=message(err);
    }
  }

  private listen = ({data}:MessageEvent<Reply>)=>{
    const t=data?.type;
    if(t==="failed"){
      this.dispose(Error(failed));
      return;
    }
    if(t==="input"||t==="accepted"||t==="save"||t==="modified"||t==="closed"){
      if(this.busy) {
        if(t==="closed") this.busy=false;
        this.onNotice?.(t);
      }
      return;
    }
    const expected=this.pending;
    if(!expected || (expected.id!==0 && data.id!==expected.id)) return;
    if(data.failed) expected.fail(Error("Office couldn’t process this document. Try another format or download the original."));
    else expected.done(data);
  };

  private receive(id:number,start:()=>void,limit=timeout,late:"stop"|"retry"|"wait"="stop"){
    return new Promise<Reply>((resolve,reject)=>{
      const timer=setTimeout(()=>{
        if(late==="wait") this.slow=true;
        else if(late==="retry") this.pending?.fail(new StalledLoad());
        else this.dispose(Error("Office didn’t respond. Close the editor and try again."));
      },limit);
      const finish=()=>{clearTimeout(timer); this.slow=false; this.pending=undefined;};
      this.pending={
        id,done:v=>{finish();resolve(v);},fail:e=>{finish();reject(e);},
      };
      try {start();} catch {this.pending.fail(Error(failed));}
    });
  }

  async inspect(){
    if(this.life.signal.aborted) throw canceled();
    this.probe??=this.connect().catch(e=>{this.probe=undefined;throw e;});
    return this.probe;
  }

  private async connect(){
    const [mode,stored]=await Promise.all([source(),cachedParts()]);
    this.life.signal.throwIfAborted();
    this.mode=mode;
    this.stored=stored;
    if(mode==="off"){this.available=false;return;}
    if(!globalThis.isSecureContext || !globalThis.crossOriginIsolated || typeof SharedArrayBuffer!=="function"){
      this.requirement="Full Office needs an isolated browser tab. Open Drive over HTTPS and check the host’s isolation headers.";
    } else if(!navigator.locks) {
      this.requirement="Full Office needs a browser that supports Web Locks.";
    }
    if(this.requirement){this.available=false;return;}
    const shell=this.iframe=frame("editor");
    const {port1,port2}=new MessageChannel();
    this.port=port1;
    port1.onmessage=this.listen;
    port1.onmessageerror=()=>this.dispose(Error(failed));
    const status=await this.receive(0,()=>{
      shell.onload=()=>{
        shell.onload=()=>this.dispose(Error(failed));
        shell.contentWindow?.postMessage(null,"*",[port2]);
      };
      shell.onerror=()=>this.dispose(Error(failed));
      this.box.append(shell);
    });
    this.available=status.type==="supported";
    if(!this.available){
      this.requirement="Full Office needs WebGL in a worker. Try enabling hardware acceleration or opening Drive in a current desktop browser.";
      shell.remove();
      port1.close();
    }
  }

  async prepare(policy:"cache"|"auto"|"install"="cache"){
    await this.inspect();
    if(!this.available) throw Error(this.requirement || unsupported);
    if(!this.boot) this.boot=this.launch(policy).catch(e=>{this.boot=undefined;throw e;});
    return this.boot;
  }

  private async launch(policy:"cache"|"auto"|"install"){
    if(!this.mode || this.mode==="off") throw Error(unsupported);
    this.issue="";
    const transfer=this.transfer=new AbortController();
    this.background=policy==="auto";
    // Another tab can cancel while this tab waits for the installer lock.
    // Re-read the preference under that lock before making any requests.
    const allowDownload=()=>{
      if(policy==="auto" && (manual() || !this.automatic)) throw canceled();
      return policy!=="cache";
    };
    try {
      const {files,cached}=await collect(this.mode,allowDownload,transfer.signal,(phase,bytes)=>{
        this.phase=phase;
        this.downloaded=bytes;
      });
      transfer.signal.throwIfAborted();
      this.transfer=undefined;
      this.recordStorage(cached?packageParts:await cachedParts());
      this.life.signal.throwIfAborted();
      this.phase="Starting Office…";
      const {scripts}=await load(()=>import("./scripts"));
      this.life.signal.throwIfAborted();
      const state=await this.receive(0,()=>this.port!.postMessage({...files,...scripts()}));
      if(state.type!=="ready") throw Error(failed);
      this.ready=true;
    } catch(err){
      if(!this.disposed) this.recordStorage(await cachedParts());
      if(this.disposed || err instanceof DOMException && err.name==="AbortError") throw err;
      // A different package can mean this tab still has an old manifest.
      // For a vendor outage, keep the download error and the retry action.
      if(this.mode==="local" || err instanceof PackageMismatch) throw await assetError(err);
      throw err;
    } finally {
      this.phase="";
      this.downloaded=undefined;
      this.background=false;
      this.transfer=undefined;
    }
  }

  private detachFrame(){
    const {iframe,port}=this;
    if(iframe){
      iframe.onload=iframe.onerror=null;
      iframe.remove();
    }
    if(port){
      port.onmessage=port.onmessageerror=null;
      port.close();
    }
    this.iframe=undefined;
    this.port=undefined;
    this.probe=undefined;
    this.boot=undefined;
    this.ready=false;
  }

  private run(op:Command, blob?:Blob, ext?:string, page=1){
    const job=this.queue.then(async()=>{
      this.life.signal.throwIfAborted();
      if(!this.ready || !this.port) throw Error(failed);
      const loading=op==="open" || op==="render" || op==="convert";
      if(this.busy===loading) throw Error("Close the other Office document first.");
      // A stalled document load can leave the UNO thread unresponsive.
      // Only replay a small immutable input before an editor is active.
      // Keep the queue locked until the replacement frame has replied.
      const send=(retryable:boolean)=>{
        // Focus the frame before Writer loads its window. Moving focus
        // afterwards can redirect the first keystrokes to the frame body.
        if(op==="open") this.iframe?.focus();
        const id=++this.sequence;
        // Closing discards the frame anyway, so it keeps a deadline.
        return this.receive(id,()=>this.port!.postMessage({op,id,blob,ext,page}),
          retryable?retryAfter:loading?loadTime(blob?.size??0):timeout,
          retryable?"retry":loading || op==="close"?"stop":"wait");
      };
      let msg:Reply;
      try {
        msg=await send(loading && this.cached && !!blob && blob.size<=1024*1024 && navigator.onLine);
      } catch(err){
        if(!(err instanceof StalledLoad) || this.disposed) throw err;
        this.detachFrame();
        await this.prepare("cache");
        this.life.signal.throwIfAborted();
        msg=await send(false);
      }
      if(op==="open"){
        // Activation is separate from loading. A frame whose reply was
        // lost cannot accept an edit, and we never replay activation.
        const id=this.sequence;
        await this.receive(id,()=>this.port!.postMessage({op:"activate",id}));
        this.busy=true;
      }
      if(op==="close") this.busy=false;
      if((op==="save"||op==="render"||op==="pdf"||op==="convert") && (!(msg.blob instanceof Blob) || !msg.blob.size || msg.blob.size>64*1024*1024)) {
        throw Error("Office didn’t return a usable file.");
      }
      return msg.blob;
    });
    this.queue=job.then(()=>{},()=>{});
    return job;
  }

  async open(blob:Blob, ext:Extension, page=1){
    await this.prepare();
    await this.run("open",blob,ext,page);
  }

  async close(){
    // The caller has already saved or discarded this document. A frame
    // that can't close it was removed at the deadline and is closed too.
    if(this.busy) await this.run("close").catch(e=>{if(!this.disposed) throw e;});
    this.onNotice=undefined;
  }
  stop(){this.dispose(Error(stoppedByUser));}
  async render(blob:Blob,ext:Extension){
    await this.prepare();
    return (await this.run("render",blob,ext))!;
  }
  async convert(blob:Blob,ext:string){
    await this.prepare();
    return (await this.run("convert",blob,ext))!;
  }
  async commit(){await this.run("commit");}
  async exportPdf(){return (await this.run("pdf"))!;}
  async snapshot(){return (await this.run("save"))!;}
  dispose(error?:Error){
    this.life.abort();
    this.transfer?.abort();
    this.updates?.close();
    this.updates=undefined;
    this.pending?.fail(error??canceled());
    this.detachFrame();
    this.available=false;
    if(error && this.busy) this.onNotice?.("closed");
    this.busy=false;
    this.onNotice=undefined;
  }
}
