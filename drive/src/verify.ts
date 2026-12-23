import type { Client } from "./ports";

type Bytes=Uint8Array<ArrayBuffer>;
export type VerifyInput=[Bytes,Bytes,Bytes,number,Bytes];

type Slot={port:MessagePort; cancel?:()=>void};

// One pool per uncached download, with one message per slot. A closed
// tab, missing bundle or failed verifier returns control to the Rust reader
// with the original ciphertext intact for normal local verification.
export class Verifiers {
  private slots:Slot[]=[];
  private waiting:(()=>void)[]=[];
  private stopped=false;

  private abort=()=>this.close();

  constructor(private client:Client,private signal?:AbortSignal) {
    if(signal?.aborted) this.stopped=true;
    else signal?.addEventListener("abort",this.abort,{once:true});
  }

  private start(){
    const {port1,port2}=new MessageChannel();
    this.client.send({verify:port2},[port2]);
    const slot={port:port1};
    this.slots.push(slot);
    return slot;
  }

  async verify(...chunk:VerifyInput):Promise<Bytes|null> {
    const [id,key,nonce,length,body]=chunk;
    try {
      while(!this.stopped && !this.client.closed && this.slots.length===4 && this.slots.every(s=>s.cancel)) {
        await new Promise<void>(resolve=>this.waiting.push(resolve));
      }
      if(this.stopped || this.client.closed) return null;
      const slot:Slot=this.slots.find(s=>!s.cancel) ?? this.start();
      return new Promise(resolve=>{
        const finish=(plain:Bytes|null)=>{
          if(!slot.cancel) return;
          clearTimeout(timer);
          slot.cancel=undefined;
          slot.port.onmessage=slot.port.onmessageerror=null;
          if(!plain) this.close();
          else this.waiting.shift()?.();
          resolve(plain);
        };
        const timer=setTimeout(()=>finish(null),10_000);
        slot.cancel=()=>finish(null);
        slot.port.onmessageerror=slot.cancel;
        slot.port.onmessage=({data}:MessageEvent<Bytes|null>)=>finish(data instanceof Uint8Array && data.length===length ? data : null);
        try {slot.port.postMessage(chunk,[id.buffer,key.buffer,nonce.buffer,body.buffer]);}
        catch {finish(null);}
      });
    } catch {
      this.close();
      return null;
    } finally {
      if(key.byteLength) key.fill(0);
    }
  }

  close(){
    if(this.stopped) return;
    this.stopped=true;
    this.signal?.removeEventListener("abort",this.abort);
    for(const wake of this.waiting.splice(0)) wake();
    for(const slot of this.slots) {
      slot.cancel?.();
      slot.port.close();
    }
    if(this.slots.length) this.client.send({verify:null});
    this.slots=[];
  }
}
