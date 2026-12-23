// The document transfers a private channel before requests start. Only
// this worker and the sync worker ever see the key storage messages.
import { runKeyJob } from "./key-tasks";

const scope = self as unknown as DedicatedWorkerGlobalScope;
scope.onmessage = ({data:port}:MessageEvent<MessagePort>)=>{
  port.onmessage = async ({data})=>{
    try {
      const value=await runKeyJob(data);
      port.postMessage({value},value instanceof Uint8Array ? [value.buffer] : []);
      if (value && "unlock" in value) value.unlock.fill(0);
    } catch (err) {
      port.postMessage({error:err instanceof Error ? err.message : "Could not access this browser’s key storage."});
    } finally {
      if (data.op==="prepare") data.saved.unlock.fill(0);
      port.close();
      scope.close();
    }
  };
};
