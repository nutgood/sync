import type { Extension } from "./formats";

export type PackageParts={parts:Record<string,string>;styles?:string;readonly:boolean;limited:boolean};
const failed="The browser couldn’t process this file. Download the original to open it on your device.";
export class Archive {
  private worker=new Worker(new URL("./archive.worker.ts",import.meta.url),{type:"module",name:"Drive Office file"});
  private pending?: (error:Error)=>void;
  private stopped=false;
  private request<T>(message:unknown){
    if(this.stopped || this.pending) return Promise.reject<T>(Error(failed));
    return new Promise<T>((resolve,reject)=>{
      const timer=setTimeout(()=>this.dispose(),30_000);
      const finish=()=>{clearTimeout(timer);this.pending=undefined;};
      this.pending=reason=>{finish();reject(reason);};
      this.worker.onerror=()=>this.dispose();
      this.worker.onmessage=({data})=>{
        finish();
        if(data.error) reject(Error(data.error));
        else resolve(data.value);
      };
      this.worker.postMessage(message);
    });
  }
  open(blob:Blob,ext:Extension,template=false){return this.request<PackageParts>({blob,ext,template});}
  save(changes:Record<string,string>){return this.request<Blob>({changes});}
  dispose(){
    this.stopped=true;
    this.pending?.(Error(failed));
    this.worker.terminate();
  }
}
