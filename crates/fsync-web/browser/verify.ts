import { ChunkPool, type VerifyInput } from "./chunk-pool";

export type { VerifyInput };

export interface HelperOwner {
  readonly closed: boolean;
  send(message: {verify: MessagePort | null}, transfer?: Transferable[]): void;
}

// One pool per uncached download. The owning document can cancel it
// independently of other tabs reading the same file.
export class Verifiers {
  private pool:ChunkPool;
  private abort=()=>this.close();

  constructor(private client:HelperOwner, private signal?:AbortSignal) {
    this.pool=new ChunkPool(()=>{
      const {port1,port2}=new MessageChannel();
      this.client.send({verify:port2},[port2]);
      return port1;
    },4,()=>this.client.send({verify:null}));
    if(signal?.aborted) this.close();
    else signal?.addEventListener("abort",this.abort,{once:true});
  }

  verify(...chunk:VerifyInput) {
    if(this.client.closed) this.close();
    return this.pool.run(chunk);
  }

  close(){
    this.signal?.removeEventListener("abort",this.abort);
    this.pool.close();
  }
}
