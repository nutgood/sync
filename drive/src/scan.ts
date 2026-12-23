type Bytes = Uint8Array<ArrayBuffer>;
type Block = [Bytes, Uint32Array | undefined];

// One outstanding block per helper. Completed blocks wait in bounded slots
// until the writer consumes them in order. A missing worker bundle (e.g. an
// offline browser after a deploy) falls back to the regular Rust scanner.
class Slot {
  worker = new Worker(new URL("./scan.worker.ts",import.meta.url),{type:"module",name:"Drive file scanner"});
  result?:Promise<Block|null>;
  cancel?:()=>void;

  schedule(slice:Blob,prefix:number,keys?:Bytes,module?:WebAssembly.Module) {
    this.result = new Promise(resolve=>{
      const finish = (block:Block|null) => {
        clearTimeout(timer);
        this.cancel=undefined;
        resolve(block);
      };
      const timer = setTimeout(()=>finish(null),15000);
      this.cancel=()=>finish(null);
      this.worker.onmessage=({data}:MessageEvent<Block|null>)=>finish(data);
      this.worker.onerror=e=>{e.preventDefault();finish(null);};
      this.worker.onmessageerror=()=>finish(null);
      try { this.worker.postMessage({slice,prefix,keys,module},keys?[keys.buffer]:[]); }
      catch { finish(null); }
    });
  }
  stop() {
    this.cancel?.();
    this.worker.terminate();
    this.result=undefined;
  }
}

export class Scans {
  private slots:Slot[] = [];
  private source?:Blob;

  close() {
    for (const slot of this.slots) slot.stop();
    this.slots=[];
    this.source=undefined;
  }

  private schedule(slot:Slot,start:number,size:number,overlap:number,keys?:Bytes,module?:WebAssembly.Module) {
    const file=this.source!;
    if (start>=file.size) { slot.stop();return; }
    const prefix=Math.min(overlap,start);
    slot.schedule(file.slice(start-prefix,start+size),prefix,keys,module);
  }

  async read(file:Blob,start:number,size:number,overlap:number,keys?:Bytes,module?:WebAssembly.Module):Promise<Block> {
    if (keys) {
      this.close();
      try {
        const memory=(navigator as Navigator & {deviceMemory?:number}).deviceMemory;
        const cores=navigator.hardwareConcurrency||2;
        const cap=memory && memory<=2 ? 2 :
          (memory && memory<=4 ? 4 : (cores>=20 && file.size>=size*64 ? 12 : 8));
        const count=Math.min(Math.max(1,cores-1),cap,Math.ceil(file.size/size));
        if (count>1 && file.size>=size*2 && module) {
          this.source=file;
          for (let i=0;i<count;i++) {
            const slot=new Slot();
            this.slots.push(slot);
            this.schedule(slot,i*size,size,overlap,keys.slice(),module);
          }
        }
      } catch { this.close(); }
      finally { keys.fill(0); }
    }
    if (start>=file.size) {
      this.close();
      return [new Uint8Array(),undefined];
    }
    if (this.source===file && this.slots.length && start%size===0) {
      const slot=this.slots[(start/size)%this.slots.length];
      const block=await slot.result;
      if (block && block[0].length===Math.min(size,file.size-start)) {
        this.schedule(slot,start+this.slots.length*size,size,overlap);
        return block;
      }
      this.close();
    }
    const block = new Uint8Array(await file.slice(start,start+size).arrayBuffer());
    if (block.length!==Math.min(size,file.size-start)) throw new Error("File changed during upload.");
    return [block,undefined];
  }
}
