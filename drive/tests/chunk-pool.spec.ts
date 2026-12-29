import { expect, test } from "@playwright/test";
import { ChunkPool, type SealInput } from "../../crates/fsync-web/browser/chunk-pool";
import { Helpers } from "../../crates/fsync-web/browser/helpers";
import { Scans } from "../../crates/fsync-web/browser/scan";

test("worker startup overlaps compilation and closing the pool discards a late module", async () => {
  const compiled = new WebAssembly.Module(Uint8Array.of(0,97,115,109,1,0,0,0));
  let messages = 0;
  const worker = {onmessage: null as null | (() => Promise<void>), terminate() {}, postMessage() { messages++; }};
  let finish: ((module: WebAssembly.Module) => void) | undefined;
  const helpers = new Helpers(() => new Promise(resolve => { finish = resolve; }), () => worker as unknown as Worker);
  const port = helpers.open();
  try {
    expect(finish).toBeDefined();
    const fallback = new Promise<unknown>(resolve => { port.onmessage = e => resolve(e.data); });
    const started = worker.onmessage!();
    helpers.close();
    finish!(compiled);
    await started;
    expect(messages).toBe(0);
    expect(await fallback).toBeNull();
  } finally { port.close(); helpers.close(); }
});

function chunk(n:number):SealInput {
  return [new Uint8Array(32).fill(n),new Uint8Array(19),new Uint8Array([n])];
}

test("a helper slot is reused only after its own reply and the next task waits",async()=>{
  const workers:MessagePort[]=[];
  const pool=new ChunkPool(()=>{
    const {port1,port2}=new MessageChannel();
    workers.push(port2);
    return port1;
  },2);
  try {
    const pending=[1,2,3].map(n=>pool.run(chunk(n)));
    expect(workers.length).toBe(2);
    // Complete the second request first. The waiting request must be
    // dispatched on its port without displacing the first request.
    const seen:number[]=[];
    workers[1].onmessage=({data}:MessageEvent<SealInput>)=>{
      seen.push(data[2][0]);
      workers[1].postMessage(data[2]);
    };
    expect((await pending[2])?.[0]).toBe(3);
    expect((await pending[1])?.[0]).toBe(2);
    expect(seen).toEqual([2,3]);
    workers[0].postMessage(new Uint8Array([1]));
    expect((await pending[0])?.[0]).toBe(1);
  } finally {
    pool.close();
    workers.forEach(w=>w.close());
  }
});

test("a failed bundle or a closed tab drains pending work and clears keys still held locally",async()=>{
  for (const failure of ["startup","close","message"]){
    const {port1,port2}=new MessageChannel();
    let stops=0;
    const pool=new ChunkPool(()=>{
      if(failure==="startup") throw new Error("Worker is unavailable");
      return port1;
    },1,()=>{stops++;});
    try {
      const first=chunk(1),waiting=chunk(2);
      const pending=[pool.run(first),pool.run(waiting)];
      if(failure==="message") port2.postMessage(null);
      else pool.close();
      expect(await Promise.all(pending)).toEqual([null,null]);
      expect(waiting[0].every(n=>n===0)).toBe(true);
      if(failure==="startup") expect(first[0].every(n=>n===0)).toBe(true);
      else expect(first[0].byteLength).toBe(0);
      expect(await pool.run(chunk(3))).toBeNull();
      pool.close();
      expect(stops).toBe(failure==="startup"?0:1);
    } finally {pool.close();port1.close();port2.close();}
  }
});

test("a small save reads beside a large upload without taking its scanners",async()=>{
  const size=1024;
  const helpers:MessagePort[]=[];
  const scans=new Scans(()=>{
    const {port1,port2}=new MessageChannel();
    helpers.push(port2);
    port2.onmessage=async({data}:MessageEvent<{slice:Blob;prefix:number}|null>)=>{
      if (!data) { port2.close(); return; }
      const bytes=new Uint8Array(await data.slice.arrayBuffer());
      port2.postMessage([bytes.subarray(data.prefix),new Uint32Array([7])]);
    };
    return port1;
  });
  const large=new Blob([new Uint8Array(size*8).fill(1)]);
  const small=new Blob([new Uint8Array(size*3).fill(2)]);
  const keys=()=>new Uint8Array(176).fill(9);
  const block=async(file:Blob,n:number,key?:Uint8Array<ArrayBuffer>)=>{
    const [bytes,hints]=await scans.read(file,n*size,size,16,key);
    return {length:bytes.length,value:bytes[0],parallel:!!hints};
  };
  try {
    expect(await block(large,0,keys())).toEqual({length:size,value:1,parallel:true});
    const opened=helpers.length;
    expect(await block(small,0,keys())).toEqual({length:size,value:2,parallel:false});
    expect(await block(large,1)).toEqual({length:size,value:1,parallel:true});
    expect(await block(small,1)).toEqual({length:size,value:2,parallel:false});
    expect(scans.release(small)).toBe(false);
    expect(await block(large,2)).toEqual({length:size,value:1,parallel:true});
    expect(helpers.length).toBe(opened);
    expect(scans.release(large)).toBe(true);
    // A larger file takes over from a small one, which finishes on its own.
    expect((await block(small,0,keys())).parallel).toBe(true);
    expect((await block(large,0,keys())).parallel).toBe(true);
    expect(await block(small,1)).toEqual({length:size,value:2,parallel:false});
    expect((await block(large,1)).parallel).toBe(true);
  } finally { scans.close(); helpers.forEach(port=>port.close()); }
});
