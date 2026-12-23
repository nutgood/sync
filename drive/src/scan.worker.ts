// A short-lived same-origin helper. It receives an already compiled module,
// only the three scanner keys, and one bounded slice of the upload at a time.
import { FileScanner, initSync } from "./wasm/sync";

const scope = self as unknown as DedicatedWorkerGlobalScope;
let scanner:FileScanner | undefined;
type Job = {keys?:Uint8Array; module?:WebAssembly.Module; slice:Blob; prefix:number};

scope.onmessage = async ({data:{keys,module,slice,prefix}}:MessageEvent<Job>) => {
  try {
    if (module && keys) {
      initSync({ module });
      scanner = new FileScanner(keys);
      keys.fill(0);
    }
    if (!scanner) throw new Error("Missing scanner");
    const data = new Uint8Array(await slice.arrayBuffer());
    const hits = scanner.scan(data,prefix===0);
    const block = data.subarray(prefix);
    scope.postMessage([block,hits],[data.buffer]);
  } catch {
    keys?.fill(0);
    scope.postMessage(null);
  }
};
