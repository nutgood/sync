type Bytes = Uint8Array<ArrayBuffer>;
type Block = [Bytes, Uint32Array | undefined];

// One outstanding block per helper. Completed blocks wait in bounded slots
// until the writer consumes them in order. A missing worker bundle (e.g. an
// offline browser after a deploy) falls back to the regular Rust scanner.
class Slot {
  constructor(private worker:MessagePort) {}
  result?:Promise<Block|null>;
  cancel?:()=>void;

  schedule(slice:Blob,prefix:number,keys?:Bytes) {
    this.result = new Promise(resolve=>{
      const finish = (block:Block|null) => {
        clearTimeout(timer);
        this.cancel=undefined;
        resolve(block);
      };
      const timer = setTimeout(()=>finish(null),15000);
      this.cancel=()=>finish(null);
      this.worker.onmessage=({data}:MessageEvent<Block|null>)=>finish(data);
      this.worker.onmessageerror=()=>finish(null);
      try { this.worker.postMessage({slice,prefix,keys},keys?[keys.buffer]:[]); }
      catch { finish(null); }
    });
  }
  stop() {
    this.cancel?.();
    this.worker.postMessage(null);
    this.worker.close();
    this.result=undefined;
  }
}

export class Scans {
  constructor(private spawn:()=>MessagePort) {}
  private slots:Slot[] = [];
  private source?:Blob;
  private keys?:Bytes;
  private first=0;

  // If the tab that lent us scanners closes, only the unconsumed
  // slice window needs to be reissued through another live tab.
  releaseSlots() {
    for (const slot of this.slots) slot.stop();
    this.slots=[];
  }

  close() {
    this.releaseSlots();
    this.source=undefined;
    this.keys?.fill(0);
    this.keys=undefined;
  }

  private schedule(slot:Slot,start:number,size:number,overlap:number,keys?:Bytes) {
    const file=this.source!;
    if (start>=file.size) { slot.stop();return; }
    const prefix=Math.min(overlap,start);
    slot.schedule(file.slice(start-prefix,start+size),prefix,keys);
  }

  async read(file:Blob,start:number,size:number,overlap:number,keys?:Bytes):Promise<Block> {
    if (keys) {
      this.close();
      this.source=file;
      this.keys=keys;
    }
    if (start>=file.size) {
      this.close();
      return [new Uint8Array(),undefined];
    }
    while (this.source===file && this.keys && start%size===0) {
      if (!this.slots.length) {
        const memory=(navigator as Navigator & {deviceMemory?:number}).deviceMemory;
        const cores=navigator.hardwareConcurrency||2;
        const cap=memory && memory<=2 ? 2 :
          (memory && memory<=4 ? 4 : (cores>=20 && file.size>=size*64 ? 12 : 8));
        const count=Math.min(Math.max(1,cores-1),cap,Math.ceil((file.size-start)/size));
        if (count<2 || file.size-start<size*2) break;
        this.first=start;
        try {
          for (let i=0;i<count;i++) {
            const slot=new Slot(this.spawn());
            this.slots.push(slot);
            this.schedule(slot,start+i*size,size,overlap,this.keys.slice());
          }
        } catch { break; }
      }
      const group=this.slots;
      const slot=group[((start-this.first)/size)%group.length];
      const block=await slot.result;
      if (this.slots!==group) continue;
      if (!block || block[0].length!==Math.min(size,file.size-start)) break;
      this.schedule(slot,start+group.length*size,size,overlap);
      return block;
    }
    this.close();
    const block = new Uint8Array(await file.slice(start,start+size).arrayBuffer());
    if (block.length!==Math.min(size,file.size-start)) throw new Error("File changed during upload.");
    return [block,undefined];
  }
}
