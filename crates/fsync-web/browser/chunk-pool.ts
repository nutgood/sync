type Bytes = Uint8Array<ArrayBuffer>;
export type SealInput = [key:Bytes, nonce:Bytes, data:Bytes];
export type VerifyInput = [id:Bytes, key:Bytes, nonce:Bytes, length:number, body:Bytes];
type Slot = {port:MessagePort; cancel?:()=>void};

// The owning worker keeps the original chunk until completion. Send a
// single task at a time per port. A missing bundle, closed tab or stalled
// helper releases all callers to finish locally, in the original order.
export class ChunkPool {
  private slots:Slot[]=[];
  private waiting:(()=>void)[]=[];
  private stopped=false;

  constructor(private spawn:()=>MessagePort, private limit:number, private stop?:()=>void) {}

  private start() {
    const slot={port:this.spawn()};
    this.slots.push(slot);
    return slot;
  }

  async run(chunk:SealInput|VerifyInput):Promise<Bytes|null> {
    const key=chunk.length===3 ? chunk[0] : chunk[1];
    try {
      while(!this.stopped && this.slots.length===this.limit && this.slots.every(s=>s.cancel)) {
        await new Promise<void>(resolve=>this.waiting.push(resolve));
      }
      if (this.stopped) return null;
      const slot:Slot=this.slots.find(s=>!s.cancel) ?? this.start();
      return new Promise(resolve=>{
        const finish=(result:Bytes|null)=>{
          if(!slot.cancel) return;
          clearTimeout(timer);
          slot.cancel=undefined;
          slot.port.onmessage=slot.port.onmessageerror=null;
          if(!result) this.close();
          else this.waiting.shift()?.();
          resolve(result);
        };
        const timer=setTimeout(()=>finish(null),10_000);
        slot.cancel=()=>finish(null);
        slot.port.onmessageerror=slot.cancel;
        slot.port.onmessage=({data}:MessageEvent<Bytes|null>)=>{
          // The Rust writer checks container lengths before accepting them.
          const valid=data instanceof Uint8Array && (chunk.length===3 || data.length===chunk[3]);
          finish(valid ? data : null);
        };
        try { slot.port.postMessage(chunk,chunk.flatMap(b=>typeof b==="number" ? [] : [b.buffer])); }
        catch { finish(null); }
      });
    } catch {
      this.close();
      return null;
    } finally {
      if(key.byteLength) key.fill(0);
    }
  }

  close() {
    if(this.stopped) return;
    this.stopped=true;
    for(const wake of this.waiting.splice(0)) wake();
    for(const slot of this.slots) {
      slot.cancel?.();
      slot.port.close();
    }
    if(this.slots.length) this.stop?.();
    this.slots=[];
  }
}
