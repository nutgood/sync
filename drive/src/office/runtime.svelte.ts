import { collect, frame, installed, source, type Source } from "./assets";
import type { Extension } from "./formats";

export type Notice="input"|"accepted"|"modified"|"save"|"closed";
type Command="commit"|"open"|"close"|"save"|"pdf"|"render";
const failed="The Office engine stopped. Your most recent saved copy is still in Drive.";
const unsupported="The full editor needs WebGL in a worker and support for shared memory. Use the lightweight editor on this browser.";
const canceled=()=>new DOMException("Cancelled","AbortError");
const timeout=60_000;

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
  cached=$state(false);
  available=$state<boolean>();
  phase=$state("");
  private iframe?:HTMLIFrameElement;
  private port?:MessagePort;
  private life=new AbortController();
  private boot?:Promise<void>;
  private probe?:Promise<void>;
  private sequence=0;
  private queue=Promise.resolve();
  private busy=false;
  ready=$state(false);
  get disposed(){return this.life.signal.aborted;}
  private pending?:{id:number;done:(reply:Reply)=>void;fail:(e:Error)=>void};
  onNotice?:(type:Notice)=>void;
  constructor(private box:HTMLElement){}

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

  private receive(id:number,start:()=>void){
    return new Promise<Reply>((resolve,reject)=>{
      const timer=setTimeout(()=>this.dispose(Error("Office didn’t respond. Close the editor and try again.")),timeout);
      const finish=()=>{clearTimeout(timer); this.pending=undefined;};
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
    const [mode,cached]=await Promise.all([source(),installed()]);
    this.life.signal.throwIfAborted();
    this.mode=mode;
    this.cached=cached;
    if(mode==="off" || !navigator.locks || !globalThis.crossOriginIsolated || typeof SharedArrayBuffer!=="function"){
      this.available=false;
      return;
    }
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
    if(!this.available){shell.remove();port1.close();}
  }

  async prepare(allowDownload=false){
    await this.inspect();
    if(!this.available) throw Error(unsupported);
    if(!this.boot) this.boot=this.launch(allowDownload).catch(e=>{this.boot=undefined;throw e;});
    return this.boot;
  }

  private async launch(allowDownload:boolean){
    if(this.mode!=="ask"&&this.mode!=="local") throw Error(unsupported);
    try {
      const {files,cached}=await collect(this.mode,allowDownload,this.life.signal,v=>this.phase=v);
      this.cached=cached;
      this.phase="Starting Office…";
      const {scripts}=await import("./scripts");
      this.life.signal.throwIfAborted();
      const state=await this.receive(0,()=>this.port!.postMessage({...files,...scripts()}));
      if(state.type!=="ready") throw Error(failed);
      this.ready=true;
    } finally {this.phase="";}
  }

  private run(op:Command, blob?:Blob, ext?:Extension, page=1){
    const job=this.queue.then(async()=>{
      this.life.signal.throwIfAborted();
      if(!this.ready || !this.port) throw Error(failed);
      if(this.busy===(op==="open"||op==="render")) throw Error("Close the other Office document first.");
      const id=++this.sequence;
      const msg=await this.receive(id,()=>this.port!.postMessage({op,id,blob,ext,page}));
      if(op==="open") this.busy=true;
      if(op==="close") this.busy=false;
      if((op==="save"||op==="render"||op==="pdf") && (!(msg.blob instanceof Blob) || !msg.blob.size || msg.blob.size>64*1024*1024)) {
        throw Error("Office didn’t return a usable file.");
      }
      return msg.blob;
    });
    this.queue=job.then(()=>{},()=>{});
    return job;
  }

  async open(blob:Blob, ext:Extension, page=1){
    await this.prepare();
    // Focus the frame before its canvas. Focusing it afterwards can
    // redirect the first keystrokes to the frame's document body.
    this.iframe?.focus();
    await this.run("open",blob,ext,page);
  }

  async close(){
    if(this.busy) await this.run("close");
    this.onNotice=undefined;
  }
  async render(blob:Blob,ext:Extension){
    await this.prepare();
    return (await this.run("render",blob,ext))!;
  }
  async commit(){await this.run("commit");}
  async exportPdf(){return (await this.run("pdf"))!;}
  async snapshot(){return (await this.run("save"))!;}
  dispose(error?:Error){
    this.life.abort();
    this.pending?.fail(error??canceled());
    this.iframe?.remove();
    this.port?.close();
    this.available=false;
    this.ready=false;
    if(error && this.busy) this.onNotice?.("closed");
    this.busy=false;
    this.onNotice=undefined;
  }
}
