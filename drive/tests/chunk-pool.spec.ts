import { expect, test } from "@playwright/test";
import { ChunkPool, type SealInput } from "../../crates/fsync-web/browser/chunk-pool";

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
