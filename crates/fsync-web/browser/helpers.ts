// Workers and their owner must share an agent cluster to clone a compiled
// module. Compile once per document, or reuse the dedicated worker's module.
const modules = new Map<string, Promise<WebAssembly.Module>>();
export function compileModule(url: URL) {
  const existing = modules.get(url.href);
  if (existing) return existing;
  const ready = WebAssembly.compileStreaming(fetch(url, {
    credentials: "omit", mode: "same-origin", redirect: "error",
  })).catch(error => {
    modules.delete(url.href);
    throw error;
  });
  modules.set(url.href, ready);
  return ready;
}

export class Helpers {
  private workers = new Set<Worker>();

  constructor(private compile: () => Promise<WebAssembly.Module>, private spawn: () => Worker) {}

  // The owner can use a port lent by a tab or start its own nested worker.
  connect(port: MessagePort) {
    const fail = () => { port.postMessage(null); port.close(); };
    try {
      const helper = this.spawn();
      this.workers.add(helper);
      helper.onerror = event => { event.preventDefault(); fail(); };
      // Start the first module fetch while the worker loads its script.
      // The document shares one compilation across all of its helpers.
      const ready = this.compile().catch(() => null);
      helper.onmessage = async () => {
        helper.onmessage = null;
        try {
          const module = await ready;
          if (module && this.workers.has(helper)) helper.postMessage({port,module}, [port]);
          else fail();
        } catch { fail(); }
      };
    } catch { fail(); }
  }

  open() {
    const {port1, port2} = new MessageChannel();
    this.connect(port2);
    return port1;
  }

  close() {
    for (const helper of this.workers) helper.terminate();
    this.workers.clear();
  }
}
