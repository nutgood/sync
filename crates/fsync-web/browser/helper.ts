// Each worker has a direct channel to the owner of a single replica.
// The document can lend workers without receiving file data or keys.
import type { SealInput, VerifyInput } from "./chunk-pool";

type Scanner = { free(): void; scan(data: Uint8Array, first: boolean): Uint32Array | undefined };

interface Bindings {
  initSync(input: {module: WebAssembly.Module}): unknown;
  FileScanner: new (keys: Uint8Array) => Scanner;
  seal_upload(...input: SealInput): Uint8Array | undefined;
  verify_download(...input: VerifyInput): Uint8Array | undefined;
}

type Job = { keys?: Uint8Array; slice: Blob; prefix: number } | SealInput | VerifyInput;
type Start = { port: MessagePort; module: WebAssembly.Module };

export function serveHelper(wasm: Bindings) {
  const scope = self as unknown as DedicatedWorkerGlobalScope;
  let scanner: Scanner | undefined;
  scope.postMessage("ready");
  scope.onmessage = ({data: {port,module}}: MessageEvent<Start>) => {
    try { wasm.initSync({module}); }
    catch { port.postMessage(null); port.close(); scope.close(); return; }
    port.onmessage = async ({data: job}: MessageEvent<Job | null>) => {
      if (!job) {
        scanner?.free();
        port.close();
        scope.close();
        return;
      }
      if (Array.isArray(job)) {
        const key = job.length === 3 ? job[0] : job[1];
        try {
          const output = job.length === 3 ? wasm.seal_upload(...job) : wasm.verify_download(...job);
          if (output) port.postMessage(output, [output.buffer]);
          else port.postMessage(null);
        } catch { port.postMessage(null); }
        finally { key.fill(0); }
        return;
      }
      const {keys, slice, prefix} = job;
      try {
        if (keys) {
          scanner?.free();
          scanner = new wasm.FileScanner(keys);
          keys.fill(0);
        }
        if (!scanner) throw new Error("Missing scanner");
        const data = new Uint8Array(await slice.arrayBuffer());
        const hits = scanner.scan(data, prefix === 0);
        port.postMessage([data.subarray(prefix), hits], [data.buffer]);
      } catch {
        keys?.fill(0);
        port.postMessage(null);
      }
    };
  };
}
