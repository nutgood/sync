// Short-lived helper. Only the owning Sync worker sends the single-chunk
// key and receives plaintext. The document only provides a MessagePort.
import { initSync, verify_download } from "./wasm/sync";
import type { VerifyInput } from "./verify";

const scope=self as unknown as DedicatedWorkerGlobalScope;
scope.postMessage("ready");
scope.onmessage=({data:{port,module}}:MessageEvent<{port:MessagePort;module:WebAssembly.Module}>)=>{
  try { initSync({module}); }
  catch { port.postMessage(null);port.close();scope.close();return; }
  port.onmessage=({data}:MessageEvent<VerifyInput>)=>{
    const [id,key,nonce,length,sealed]=data;
    try {
      const plain=verify_download(id,key,nonce,length,sealed);
      if(plain) port.postMessage(plain,[plain.buffer]);
      else port.postMessage(null);
    } catch { port.postMessage(null); }
    finally { key.fill(0); }
  };
};
