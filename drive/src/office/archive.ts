import type { Extension } from "./formats";
import { assetError } from "../release";

export type PackageParts={parts:Record<string,string>;styles?:string;readonly:boolean;limited:boolean};
const failed="The browser couldn’t process this file. Download the original to open it on your device.";
const slow="Preparing this file is taking too long. Your changes are still here. Try saving again.";

// A save sends every change since the source was opened, so a worker that
// stalls or runs out of memory can be replaced without losing any of them.
export class Archive {
  private worker?:Worker;
  private pending?: (error:Error)=>void;
  private stopped=false;
  private source?:{blob:Blob;ext:Extension;template:boolean};
  private limit=30_000;
  private request<T>(message:unknown,timeout=failed){
    if(this.stopped || this.pending) return Promise.reject<T>(Error(failed));
    const fresh=!this.worker;
    const worker=this.worker??=new Worker(new URL("./archive.worker.ts",import.meta.url),{type:"module",name:"Drive Office file"});
    return new Promise<T>((resolve,reject)=>{
      const timer=setTimeout(()=>{
        this.limit=Math.min(this.limit*2,240_000);
        this.pending?.(Error(timeout));
      },this.limit);
      const finish=()=>{clearTimeout(timer);this.pending=undefined;};
      this.pending=reason=>{
        finish();
        worker.terminate();
        this.worker=undefined;
        reject(reason);
      };
      // An update can remove the script before the first document opens.
      // A failed save keeps its own message, since the edits are still here.
      worker.onerror=()=>{
        const fail=this.pending;
        if(!fresh || timeout!==failed) fail?.(Error(timeout));
        else void assetError(Error(timeout)).then(error=>{if(this.pending===fail) fail?.(error as Error);});
      };
      worker.onmessage=({data})=>{
        finish();
        if(data.error) reject(Error(data.error));
        else resolve(data.value);
      };
      worker.postMessage(message);
    });
  }
  async open(blob:Blob,ext:Extension,template=false){
    const value=await this.request<PackageParts>({blob,ext,template});
    this.source={blob,ext,template};
    return value;
  }
  async save(changes:Record<string,string>){
    if(!this.worker && this.source) await this.request<PackageParts>(this.source,slow);
    return this.request<Blob>({changes},slow);
  }
  dispose(){
    this.stopped=true;
    this.pending?.(Error(failed));
    this.worker?.terminate();
  }
}
