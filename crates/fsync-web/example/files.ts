// A complete file data path for a browser application. The caller owns
// authentication, device enrollment and the choice of files/destination.
import { openSync, type Options, type Space, type TransferOptions } from "@fsync/browser";

export function connect(options: Omit<Options, "clientId" | "namespace">) {
  return openSync({...options, clientId: "transfer-example", namespace: "org.example.transfer"});
}

export async function upload(space: Space, files: readonly File[], options?: TransferOptions) {
  if (files.length === 1) return space.put("/" + files[0].name, files[0], options);
  return space.putMany(files.map(file => ({path: "/" + file.name, file})), options);
}

export async function download(space: Space, name: string, handle: FileSystemFileHandle, options?: TransferOptions) {
  return space.readTo("/" + name, await handle.createWritable(), options);
}

// Use distinct root-level file names and a destination chosen for these
// files. A successful save replaces a same-named file in that directory.
export function downloadSelection(
  space: Space, names: readonly string[], directory: FileSystemDirectoryHandle, options?: TransferOptions,
) {
  return space.readManyTo(names.map(name => ({
    path: "/" + name,
    open: async () => (await directory.getFileHandle(name, {create: true})).createWritable(),
  })), options);
}
