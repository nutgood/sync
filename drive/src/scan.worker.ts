// A short-lived same-origin helper. It receives an already compiled module,
// only the three scanner keys, and one bounded slice of the upload at a time.
import { FileScanner, initSync } from "./wasm/sync";

const scope = self as unknown as DedicatedWorkerGlobalScope;
let scanner:FileScanner | undefined;
type Job = {keys?:Uint8Array; slice:Blob; prefix:number};

scope.postMessage("ready");
scope.onmessage = ({data:{port,module}}:MessageEvent<{port:MessagePort; module:WebAssembly.Module}>) => {
  port.onmessage = async ({data:job}:MessageEvent<Job|null>) => {
    if (!job) {
      scanner?.free();
      port.close();
      scope.close();
      return;
    }
    const {keys,slice,prefix} = job;
    try {
      if (keys) {
        initSync({ module });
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
