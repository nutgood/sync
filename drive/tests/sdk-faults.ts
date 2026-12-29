// Faults for the standalone browser client. They act on the page's own
// storage and worker connection, never on the SDK's internals.
import type { Page } from "@playwright/test";

declare global {
  interface Window {
    /** The last connection opened by the SDK, after trackWorker. */
    workerPort: MessagePort | Worker;
    closing: Promise<string>;
    releaseStore?: () => void;
  }
}

export function trackWorker(page: Page) {
  return page.addInitScript(() => {
    const {SharedWorker: Shared, Worker: Dedicated} = window;
    if (Shared) window.SharedWorker = class extends Shared {
      constructor(url: string | URL, options?: string | WorkerOptions) {
        super(url, options);
        window.workerPort = this.port;
      }
    };
    window.Worker = class extends Dedicated {
      constructor(url: string | URL, options?: WorkerOptions) {
        super(url, options);
        if (options?.name === "Sync") window.workerPort = this;
      }
    };
  });
}

// Occupy the replica's store, like a slow disk, so that a commit stays
// queued. Returns a function that lets it continue.
export async function holdStore(page: Page) {
  await page.evaluate(async () => {
    const name = (await indexedDB.databases()).map(db => db.name!).find(db => db.startsWith("sync-v1-"))!;
    const blocker = await new Promise<IDBDatabase>((resolve, reject) => {
      const request = indexedDB.open(name);
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
    let held = true;
    const store = blocker.transaction(["rows", "blobs"], "readwrite").objectStore("rows");
    await new Promise<void>(resolve => {
      const hold = () => { resolve(); if (held) store.count().onsuccess = hold; };
      store.count().onsuccess = hold;
    });
    window.releaseStore = () => { held = false; blocker.close(); };
  });
  return () => page.evaluate(() => window.releaseStore?.());
}
