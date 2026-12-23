import { createHash, randomBytes } from "node:crypto";
import { open as file, stat } from "node:fs/promises";
import type { Page } from "@playwright/test";
import { expect } from "../fixtures";

const blockSize = 4_000_000;

export async function fingerprints(path:string, size:number, generate=false) {
  const write = generate && !(await stat(path).catch(() => null));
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
    const root = await navigator.storage.getDirectory();
    const stored = await (await root.getFileHandle(name)).getFile();
    const result = [];
    for (let i=0;i<stored.size;i+=blockSize) {
      const hash = await crypto.subtle.digest("SHA-256",await stored.slice(i,i+blockSize).arrayBuffer());
      result.push(Array.from(new Uint8Array(hash),n=>n.toString(16).padStart(2,"0")).join(""));
    }
    // Closing the fresh context discards the complete private file system.
    return result;
  },{name,blockSize});
  expect(hashes).toEqual(expected);
}
