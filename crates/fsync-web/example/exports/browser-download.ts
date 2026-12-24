// Export a small file or selection from the root of one space to the
// browser's download manager. The application owns the ZIP format.
import type { Space, TransferOptions } from "@fsync/browser";
import { zipSync } from "fflate";

function save(data: Blob, name: string) {
  const link = document.createElement("a");
  link.href = URL.createObjectURL(data);
  link.download = name;
  document.body.append(link);
  try {
    link.click();
  } finally {
    link.remove();
    setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
  }
}

// This convenience path materializes the result. Use readTo and a file
// handle or other writable stream for large files.
export async function downloadFiles(space: Space, names: readonly string[], options: TransferOptions = {}) {
  options.signal?.throwIfAborted();
  if (!names.length || names.length > 256 || new Set(names).size !== names.length ||
      names.some(name => !name || name === "." || name === ".." || name === "__proto__" ||
        /[\\/:\x00-\x1f\u202a-\u202e\u2066-\u2069]/.test(name)))
    throw new Error("Choose distinct file names in the root folder.");
  if (names.length === 1) {
    const path = "/" + names[0];
    const info = await space.stat(path);
    if (!info?.version || info.size === null || info.size > 128 * 1024 * 1024)
      throw new Error("Choose a file up to 128 MiB.");
    const data = await space.read(path, {
      signal: options.signal, onProgress: options.onProgress, version: info.version,
    });
    if (data.size !== info.size) throw new Error("Incomplete file.");
    options.signal?.throwIfAborted();
    save(data, names[0]);
    return data.size;
  }

  const entries: Record<string, Uint8Array> = Object.create(null);
  let left = 8 * 1024 * 1024;
  const total = await space.readManyTo(names.map(name => ({
    path: "/" + name,
    open({size}) {
      if (size === null || size > left) throw new Error("Choose up to 8 MiB for a ZIP.");
      left -= size;
      const bytes = new Uint8Array(size);
      entries[name] = bytes;
      let offset = 0;
      return new WritableStream({
        write(chunk) { bytes.set(chunk, offset); offset += chunk.length; },
        close() { if (offset !== size) throw new Error("Incomplete file."); },
      });
    },
  })), options);
  options.signal?.throwIfAborted();
  save(new Blob([zipSync(entries, {level: 0})], {type: "application/zip"}), "Files.zip");
  return total;
}
