// A short-lived helper receives either bounded scan slices or complete
// chunks with individual derived keys, directly from the owning worker.
import type { SealInput } from "./chunk-pool";
import { FileScanner, initSync, seal_upload } from "./wasm/sync";

const scope = self as unknown as DedicatedWorkerGlobalScope;
let scanner:FileScanner | undefined;
type Job = {keys?:Uint8Array; slice:Blob; prefix:number} | SealInput;

scope.postMessage("ready");
scope.onmessage = ({data:{port,module}}:MessageEvent<{port:MessagePort; module:WebAssembly.Module}>) => {
  try { initSync({module}); }
  catch { port.postMessage(null);port.close();scope.close();return; }
  port.onmessage = async ({data:job}:MessageEvent<Job|null>) => {
    if (!job) {
      scanner?.free();
      port.close();
      scope.close();
      return;
    }
    if (Array.isArray(job)) {
      const [key,nonce,chunk]=job;
      try {
        const sealed=seal_upload(key,nonce,chunk);
        if(sealed) port.postMessage(sealed,[sealed.buffer]);
        else port.postMessage(null);
      } catch {port.postMessage(null);}
      finally {key.fill(0);}
      return;
    }
    const {keys,slice,prefix} = job;
    try {
      if (keys) {
        scanner = new FileScanner(keys);
        keys.fill(0);
      }
      if (!scanner) throw new Error("Missing scanner");
      const data = new Uint8Array(await slice.arrayBuffer());
      const hits = scanner.scan(data,prefix===0);
      const block = data.subarray(prefix);
      port.postMessage([block,hits],[data.buffer]);
    } catch {
      keys?.fill(0);
      port.postMessage(null);
    }
  };
};
