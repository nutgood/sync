import type { KeyJobs } from "./key-tasks";
import { isLease } from "./tabs";
import type { DriveEvent, Packet, Reply, WorkerMessage } from "./types";

type Port = MessagePort | DedicatedWorkerGlobalScope;
type Handle = (client:Client, packet:Packet) => void;

// Request numbers, cancellation and replies belong to one document.
// Progress, change notifications and session state belong to the device.
export class Client {
  readonly previews = new Map<number,AbortController>();
  private life = new AbortController();
  private leased = false;
  joined = false;

  constructor(private port:Port, receive:Handle, private gone:()=>void) {
    port.onmessage = ({data}:MessageEvent<WorkerMessage>) => {
      if ("detach" in data) return this.close();
      if ("lease" in data) return this.watch(data.lease);
      if ("cancelPreview" in data) return this.previews.get(data.cancelPreview)?.abort();
      receive(this,data);
    };
    port.onmessageerror = () => this.close();
  }

  private watch(key:string) {
    const id = (self as unknown as SharedWorkerGlobalScope).name.split("#")[1];
    if (this.leased || !this.joined || !isLease(key,id)) return;
    this.leased = true;
    // A crashed tab won't send a final message. Its lock is released
    // automatically. No polling timers or background heartbeat needed.
    void navigator.locks.request(key,{signal:this.life.signal},() => this.close()).catch(()=>{});
  }

  get closed() { return this.life.signal.aborted; }
  send(reply:Reply, transfer:Transferable[] = []) {
    if (!this.closed) this.port.postMessage(reply,transfer);
  }

  keyJob<K extends keyof KeyJobs>(op:K, request:KeyJobs[K][0]):Promise<KeyJobs[K][1]> {
    return new Promise((resolve,reject)=>{
      const {port1,port2}=new MessageChannel();
      const failed=()=>finish({error:"Couldn’t access browser storage. Reload Drive and try again."});
      const timer=setTimeout(failed,30_000);
      const finish=({error,value}:{error?:string;value?:KeyJobs[K][1]})=>{
        clearTimeout(timer);
        this.life.signal.removeEventListener("abort",failed);
        port1.close();
        if (error) reject(new Error(error));
        else resolve(value!);
      };
      if (this.closed) return failed();
      this.life.signal.addEventListener("abort",failed,{once:true});
      port1.onmessage=e=>finish(e.data);
      port1.onmessageerror=failed;
      this.send({storage:port2},[port2]);
      port1.postMessage({op,...request});
    });
  }

  close() {
    if (this.closed) return;
    this.life.abort();
    this.port.onmessage = null;
    this.previews.forEach(c=>c.abort());
    this.previews.clear();
    this.gone();
    this.port.close();
  }
}

export class Connections {
  private clients = new Set<Client>();
  private snapshots = new Map<string,Reply>();
  private helper?:Client;

  listen(ready:Promise<boolean>,receive:Handle,onHelperLost:()=>void) {
    const connect = (port:Port) => {
      const client:Client = new Client(port,receive,() => {
        this.clients.delete(client);
        if (client.joined) this.countTabs();
        if (this.helper===client) {
          this.helper=undefined;
          onHelperLost();
        }
        if (!this.clients.size) (self as unknown as SharedWorkerGlobalScope).close();
      });
      this.clients.add(client);
      // Tell the tab that its connection arrived, long before WASM loads.
      client.send({hello:true});
      void ready.then(boot=>client.send({boot}));
    };
    if ("onconnect" in self) {
      (self as unknown as SharedWorkerGlobalScope).onconnect = e => connect(e.ports[0]);
    } else connect(self as unknown as DedicatedWorkerGlobalScope);
  }

  private countTabs() {
    this.notify({tabs:[...this.clients].filter(c=>c.joined).length});
  }

  join(client:Client) {
    client.joined = true;
    this.countTabs();
    this.snapshots.forEach(reply=>client.send(reply));
  }

  notify(reply:Reply,except?:Client) {
    if ("transfers" in reply) this.snapshots.set("transfers",reply);
    if ("event" in reply) {
      const type = reply.event.type;
      if (type==="status" || type==="staging" || type==="progress") this.snapshots.set(type,reply);
      if (type==="reauth" || type==="paused") this.snapshots.set("paused",reply);
      if (type==="resumed") this.snapshots.delete("paused");
    }
    for (const client of this.clients) if (client.joined && client!==except) client.send(reply);
  }

  lockOthers(owner:Client) {
    const event:DriveEvent = {type:"signedOut",message:"Signed out in another tab."};
    for (const client of this.clients) if (client!==owner) {
      client.send({event});
      client.close();
    }
  }

  // Chromium shared workers cannot spawn a Worker. Ask a live document
  // to create one and give it the far end of this direct channel.
  scanner() {
    const host = this.helper ??= [...this.clients].find(c=>c.joined);
    if (!host) throw new Error("No browser is available for parallel scanning.");
    const {port1,port2}=new MessageChannel();
    host.send({scan:port2},[port2]);
    return port1;
  }
  stopScanners() {
    this.helper?.send({scan:null});
    this.helper=undefined;
  }
}
