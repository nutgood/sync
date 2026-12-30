import { smallSiblings } from "../../crates/fsync-web/browser/selection";
export { smallFileLimit } from "../../crates/fsync-web/browser/selection";
import type { Bridge } from "./bridge";
import { ROOT, type CallMap, type Entry, type Folder, type Id, type Item, type Space } from "./types";

export type View = "drive" | "recent" | "starred" | "offline" | "shared" | "trash";
export type Location = { view: View; path: Folder[]; library?:import("./filesystem/types").Location };
export const titles = { drive: "My drive", recent: "Recent", starred: "Starred", offline: "Offline files", shared: "Shared", trash: "Trash" };
export const itemKey = (e: Item) => e.space + "/" + e.id;
export const reference = (e: Item) => ({ space: e.space, node: e.id });
// A mount's label and position are in the parent, its contents in the child.
export const target = (e: Item) => e.mount ? { space: e.mount, node: ROOT } : reference(e);
export const isAdmin = (space?: Space) => space?.role === "owner" || space?.role === "admin";
export const writable = (s?: Space) => !!s?.root && s.role !== "reader" && !s.fault;

export async function restoreItem(bridge: Bridge, file: Item, name?: string) {
  const moved = await bridge.call("trash",{...reference(file),deleted:false,name});
  return moved ? "Original folder unavailable. Restored at the top of this drive." : "Restored to the original folder";
}

export function materialize(entry: Entry, space: Id, spaces: Map<Id, Space>): Item {
  const mounted = entry.mount && spaces.get(entry.mount)?.root;
  if (mounted) {
    return { ...entry, space, kind: mounted.kind, size: mounted.size, media: mounted.media,
      modified: mounted.modified, version: mounted.version, documentRevision: mounted.documentRevision,
      conflict: mounted.conflict, pin: mounted.pin };
  }
  return { ...entry, space };
}

function visible(records: Entry[]) {
  const byId = new Map(records.map(e => [e.id, e]));
  const live = new Map<Id, boolean>([[ROOT, true]]);
  return records.filter(entry => {
    if (entry.id === ROOT) return false;
    const path = new Set<Id>();
    let node: Entry | undefined = entry;
    while (node && !live.has(node.id)) {
      if (path.has(node.id) || node.moved || node.deleted || !node.parent) return false;
      path.add(node.id);
      node = byId.get(node.parent);
    }
    const ok = !!node && live.get(node.id) === true;
    for (const id of path) live.set(id, ok);
    return ok;
  });
}

// Only derived views read the full node map. Normal folder navigation uses
// Directory::children. Never follow a mount that was hidden by a trashed ancestor.
export async function browse(bridge: Bridge, spaces: Map<Id, Space>, home: Id, loc: Location,
  viewer: boolean, query: string): Promise<Item[]> {
  const here = loc.path.at(-1) ?? { space: home, node: ROOT };
  const space = spaces.get(here.space);
  if (loc.path.length || loc.view === "drive") {
    if (!space?.root) throw new Error(space?.unavailable || "This drive is unavailable. Check access and sync again.");
    if (!query || viewer) {
      const nodes = space.root.kind === "file" || space.root.kind === "document" ? [space.root] :
        await bridge.call("list", { space: here.space, parent: here.node });
      return nodes.map(e => materialize(e, here.space, spaces));
    }
  }
  if (viewer) return [];
  const all: Item[] = [];
  const seen = new Set<Id>();
  const queue = [...spaces.values()].filter(s => s.root && (!s.parent || !spaces.has(s.parent)));
  for (const s of queue) {
    if (seen.has(s.id) || !s.root) continue;
    seen.add(s.id);
    if (s.id !== home && (!s.parent || !spaces.has(s.parent)) && loc.view !== "trash") {
      all.push(materialize(s.root, s.id, spaces));
    }
    if (s.root.kind === "file" || s.root.kind === "document") continue;
    const rows = await bridge.call("scan", { space: s.id });
    const live = visible(rows);
    if (!query && (loc.view === "trash" || loc.view === "shared")) {
      // Hiding a folder never revokes its child grants. Surface these mounts
      // for access management only, without exposing their contents in search.
      const shown = new Set(live.map(e => e.id));
      const discardedFolders = new Set(rows.filter(e=>e.discarded && e.kind==="folder").map(e=>e.id));
      for (const e of rows) {
        if (shown.has(e.id) || e.moved || e.id === ROOT) continue;
        // A removed shortcut can still manage access from Shared. Never
        // traverse a hidden mount or include a discarded entry in Trash.
        if (e.discarded && loc.view === "trash") continue;
        // A file signed before deletion can land in a discarded folder.
        // Offer to recover this entry at the root or discard it separately.
        const orphan = !e.deleted && e.parent && discardedFolders.has(e.parent);
        if (orphan && loc.view === "trash") {
          all.push({...materialize(e,s.id,spaces),deleted:true});
          continue;
        }
        if (e.mount) {
          const child = spaces.get(e.mount);
          if (child?.root && isAdmin(child)) {
            all.push({...materialize(e,s.id,spaces),deleted:true,hiddenByParent:!e.deleted});
          } else if (loc.view === "trash" && e.deleted) all.push(materialize(e,s.id,spaces));
        } else if (loc.view === "trash" && e.deleted) all.push(materialize(e,s.id,spaces));
      }
    }
    for (const e of live) {
      if (e.mount) {
        const child = spaces.get(e.mount);
        if (child?.root) queue.push(child);
      }
      if (query || loc.view !== "trash") all.push(materialize(e, s.id, spaces));
    }
  }
  if (query) return all;
  switch (loc.view) {
    case "recent": return all.filter(e => (e.kind === "file" || e.kind === "document") && !e.deleted);
    case "starred": return all.filter(e => e.starred);
    case "shared": return all.filter(e => {
      // Mounts also manage hidden shares. An owned top-level space, on the
      // other hand, is private until its keyring grants other people access.
      if (e.mount) return true;
      const space = spaces.get(e.space);
      return e.id === ROOT && !!space && (!space.owned || space.shared);
    });
    default: return all;
  }
}

export function safeName(name: string) {
  if (!name.trim() || name === "." || name === ".." || /[\/\\\x00-\x1f]/.test(name)) {
    throw new Error("Use a name without slashes or control characters.");
  }
  if (new TextEncoder().encode(name).length > 255) throw new Error("Choose a shorter name (up to 255 bytes).");
  return name;
}

export type UploadFile = { file: File; path: string[] };

export function fromPicker(files: FileList | null): UploadFile[] {
  return Array.from(files ?? [], file => ({ file, path: file.webkitRelativePath?.split("/").slice(0, -1) ?? [] }));
}

// With a skipped list, one unreadable item doesn't discard the rest.
export async function fromDrop(data: DataTransfer, skipped?: string[], signal?: AbortSignal): Promise<UploadFile[]> {
  const entries = Array.from(data.items).map(i => i.webkitGetAsEntry?.()).filter(e => !!e);
  if (!entries.length) return fromPicker(data.files);
  const files: UploadFile[] = [];
  async function read<T>(name: string[], run: (done: (value: T) => void, fail: (err: DOMException) => void) => void) {
    signal?.throwIfAborted();
    try { return await new Promise<T>(run); }
    catch (err) {
      if (!skipped) throw err;
      skipped.push(name.join("/") + " — Could not read this item");
    }
  }
  async function collect(entry: FileSystemEntry, path: string[]) {
    const name = [...path, entry.name];
    if (entry.isDirectory) {
      const reader = (entry as FileSystemDirectoryEntry).createReader();
      for (;;) {
        const children = await read<FileSystemEntry[]>(name, (done, fail) => reader.readEntries(done, fail));
        if (!children?.length) break;
        for (const child of children) await collect(child, name);
      }
    } else {
      const file = await read<File>(name, (done, fail) => (entry as FileSystemFileEntry).file(done, fail));
      if (file) files.push({ file, path });
    }
  }
  for (const entry of entries) await collect(entry, []);
  return files;
}

type UploadCommand = <K extends "list"|"mkdir"|"upload">(op:K,fields:CallMap[K][0],blob?:Blob)=>Promise<CallMap[K][1]>;
export { smallReadBudget, smallReadWindow as zipReadWindow } from "../../crates/fsync-web/browser/selection";

export async function upload(call: UploadCommand, here: Folder, files: UploadFile[],
  progress: (file: File, index: number) => void,
  batch: (space: Id, parent: Id, group: File[], first: number) => Promise<void>, replace?: Item) {
  const created = new Map<string, Id>();
  const directories = new Map<Id, Entry[]>();
  const errors: string[] = [];
  let separateUntil=0;
  for (let i = 0; i < files.length; i++) {
    const { file, path } = files[i];
    progress(file, i);
    try {
      const { space, node } = replace ? target(replace) : here;
      let parent = replace ? replace.parent ?? ROOT : here.node;
      let prefix = "";
      for (const part of path) {
        prefix += "/" + safeName(part);
        if (!created.has(prefix)) {
          // Permit re-selecting a partially staged directory. Never silently
          // merge into another share or choose between ambiguous siblings.
          if (!directories.has(parent)) directories.set(parent,await call("list",{space,parent}));
          const matches = directories.get(parent)!.filter(e => e.name === part);
          if (matches.length > 1) throw new Error("Multiple items match " + part + ". Rename one and try again.");
          if (matches.length) {
            const child = matches[0];
            if (child.kind !== "folder" || child.mount || child.moved || child.deleted) {
              throw new Error("Cannot merge into " + part + ". Choose a separate folder.");
            }
            created.set(prefix,child.id);
          } else {
            const id = await call("mkdir",{space,parent,name:part});
            created.set(prefix,id);
            directories.set(id,[]);
          }
        }
        parent = created.get(prefix)!;
      }
      if (!replace && i>=separateUntil) {
        const siblings=smallSiblings(files,i);
        if (siblings.length>1) {
          try {
            await batch(space,parent,siblings,i);
            i+=siblings.length-1;
            continue;
          } catch {
            // A failed group commits nothing. Retry each sibling once so
            // one duplicate or unreadable input never hides the rest.
            separateUntil=i+siblings.length;
            progress(file,i);
          }
        }
      }
      if (replace && !replace.version) throw new Error("The current version is unavailable.");
      await call("upload", {
        space, parent, name: safeName(replace?.name ?? file.name),
        media: file.type || undefined, modified: Math.max(0, file.lastModified),
        replace: replace ? [node, replace.version!] : undefined,
      }, file);
    } catch (err) {
      if (replace || files.length === 1) throw err;
      errors.push([...path,file.name].join("/") + " — " + (err instanceof Error ? err.message : "Could not upload"));
    }
  }
  return errors;
}
