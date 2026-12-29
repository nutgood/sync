import { createHash, randomBytes } from "node:crypto";
import { open as file, readFile, stat, writeFile } from "node:fs/promises";
import { basename } from "node:path";
import { unzipSync } from "fflate";
import type { Page } from "@playwright/test";
import { expect } from "../fixtures";

const blockSize = 4_000_000;

export async function verifyArchive(path: string, inputs: string[], size: number) {
  const contents = unzipSync(await readFile(path));
  expect(Object.keys(contents).sort()).toEqual(inputs.map(input => basename(input)).sort());
  for (const file of inputs) {
    const expected = await readFile(file);
    expect(expected.length).toBe(size);
    expect(expected.equals(contents[basename(file)])).toBe(true);
  }
}

declare global {
  interface Window {
    benchmarkStore?: {
      open(name: string, expected?: number | null): WritableStream<Uint8Array<ArrayBuffer>>;
      block(name: string, index: number): Promise<Uint8Array<ArrayBuffer> | undefined>;
      remove(name: string): Promise<void>;
    };
  }
}

// Some WebKit builds have no StorageManager. Still exercise a real,
// backpressured destination in the temporary receiver profile. Each
// benchmark filename is unique within the profile.
export function prepareOutput(page: Page, requested?: "opfs" | "indexeddb") {
  return page.evaluate(async ({size, requested}) => {
    const available = typeof navigator.storage?.getDirectory === "function" &&
      typeof FileSystemFileHandle !== "undefined" && "createWritable" in FileSystemFileHandle.prototype;
    if (requested !== "indexeddb" && available) return "opfs";
    if (requested === "opfs") throw Error("This browser cannot save to OPFS.");
    if (!window.benchmarkStore) {
      const request = <T>(req: IDBRequest<T>) => new Promise<T>((resolve, reject) => {
        req.onsuccess = () => resolve(req.result);
        req.onerror = () => reject(req.error);
      });
      const opening = indexedDB.open("benchmark-downloads", 1);
      opening.onupgradeneeded = () => opening.result.createObjectStore("blocks");
      const db = await request(opening);
      window.benchmarkStore = {
        open(name, expected) {
          let index = 0, used = 0;
          const buffer = new Uint8Array(Math.max(1, Math.min(size, expected ?? size)));
          function commit() {
            return new Promise<void>((resolve, reject) => {
              const tx = db.transaction("blocks", "readwrite", {durability: "strict"});
              tx.oncomplete = () => resolve();
              tx.onabort = () => reject(tx.error ?? Error("Benchmark save aborted"));
              tx.objectStore("blocks").add(buffer.slice(0, used), [name, index++]);
              used = 0;
            });
          }
          return new WritableStream({
            async write(chunk) {
              let offset = 0;
              while (offset < chunk.length) {
                const n = Math.min(buffer.length - used, chunk.length - offset);
                buffer.set(chunk.subarray(offset, offset + n), used);
                offset += n;
                used += n;
                if (used === buffer.length) await commit();
              }
            },
            async close() { if (used) await commit(); },
          });
        },
        block: (name, index) => request(db.transaction("blocks").objectStore("blocks").get([name, index])),
        remove: name => new Promise((resolve, reject) => {
          const tx = db.transaction("blocks", "readwrite");
          tx.oncomplete = () => resolve();
          tx.onabort = () => reject(tx.error);
          tx.objectStore("blocks").delete(IDBKeyRange.bound([name, 0], [name, Infinity]));
        }),
      };
    }
    return "indexeddb";
  }, {size: blockSize, requested});
}

// A runner that recreates its inputs from a seed supplies every file and sets
// DRIVE_BENCH_GENERATE=0. Fail before measuring instead of filling in new bytes.
const canGenerate = () => process.env.DRIVE_BENCH_GENERATE !== "0";

export async function randomInput(path: string, size: number) {
  if (canGenerate()) {
    try { return await writeFile(path, randomBytes(size), {flag: "wx", mode: 0o600}); }
    catch (e) { if ((e as NodeJS.ErrnoException).code !== "EEXIST") throw e; }
  }
  expect((await stat(path)).size).toBe(size);
}

export async function fingerprints(path:string, size:number, generate=false) {
  const write = generate && canGenerate() && !(await stat(path).catch(() => null));
  const handle = await file(path, write ? "wx" : "r", 0o600);
  const hashes:string[] = [];
  try {
    for (let i=0; i<size; i+=blockSize) {
      const length = Math.min(blockSize,size-i);
      const buf = write ? randomBytes(length) : Buffer.allocUnsafe(length);
      if (write) await handle.writeFile(buf);
      else expect((await handle.read(buf,0,length,i)).bytesRead).toBe(length);
      hashes.push(createHash("sha256").update(buf).digest("hex"));
    }
    expect((await handle.stat()).size).toBe(size);
    return hashes;
  } finally { await handle.close(); }
}

export async function verifySaved(page: Page, name: string, expected: string[]) {
  const hashes = await page.evaluate(async ({name,blockSize}) => {
    async function* blocks() {
      if (window.benchmarkStore) {
        for (let index = 0; ; index++) {
          const bytes = await window.benchmarkStore.block(name, index);
          if (!bytes) return;
          yield bytes;
        }
      }
      const root = await navigator.storage.getDirectory();
      const stored = await (await root.getFileHandle(name)).getFile();
      for (let i = 0; i < stored.size; i += blockSize) yield stored.slice(i, i + blockSize).arrayBuffer();
    }
    const result = [];
    for await (const bytes of blocks()) {
      const hash = await crypto.subtle.digest("SHA-256", bytes);
      result.push(Array.from(new Uint8Array(hash),n=>n.toString(16).padStart(2,"0")).join(""));
    }
    // Release the export after hashing so prior downloads cannot take
    // the space needed by later trials. Leave the Sync replica alone.
    if (window.benchmarkStore) await window.benchmarkStore.remove(name);
    else await (await navigator.storage.getDirectory()).removeEntry(name);
    return result;
  },{name,blockSize});
  expect(hashes).toEqual(expected);
}
