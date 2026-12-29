import type { Bridge } from "./bridge";
import { materialize, safeName, smallFileLimit, smallReadBudget, target, type UploadFile, zipReadWindow } from "./model";
import { ROOT, type Folder, type Item, type Space, type Version } from "./types";
import plane from "./art/flight.webp";
import boat from "./art/rowboat.jpg";
import { fileType, saveBlob } from "./common";
import { documentBlob, documentName } from "./document";
import { importFormat } from "./office/formats";
import { assetError, load } from "./release";
export async function samples(): Promise<UploadFile[]> {
  const files: UploadFile[] = [];
  const add = (name: string, data: BlobPart, type: string, ...path: string[]) =>
    files.push({ file: new File([data], name, { type }), path });
  const art = await Promise.all([plane, boat].map(async url => {
    const r = await fetch(url, { mode: "same-origin", redirect: "error" }).catch(() => undefined);
    if (!r?.ok) throw await assetError(new Error("Could not load sample files. Check your connection and try again."));
    return r.blob();
  }));
  add("Field notes.txt", "Summer in the Dolomites\n\nPlan a quiet morning on the lake, then follow the trail up through the pines. Bring the wide-angle lens for the last stretch.\n\n• Meet at the boathouse at 07:30\n• Pick up a map and lunch in town\n• Photograph the ridge at sunset\n", "text/plain");
  add("First light.jpg", art[1], "image/jpeg");
  add("Alpine flight.webp", art[0], "image/webp");
  add("Trip budget.csv", "Category,Estimated,Spent\nTrain,120,116\nCabin,320,320\nFood,150,92\nRowboat,40,36\n", "text/csv");
  add("Packing list.txt", "For the trail\n\nRain jacket\nWater bottle\nHiking boots\nMap and compass\nSunscreen\nHeadlamp\n", "text/plain", "Travel plans");
  add("Print plan.md", "# Summer exhibition\n\n- Choose the cover photograph\n- Check the blue tones on a test print\n- Order six 30 × 40 cm frames\n", "text/markdown", "Projects");
  add("Shot list.txt", "01   Blue hour at the jetty\n02   The last snow on the summit\n03   Wildflowers at the edge of the forest\n", "text/plain", "Photography");
  add("Welcome.txt", "Welcome to Drive\n\nThese are real files encrypted by this browser. Try editing a note and opening its version history. You can also share one file, open the link in a private window and revoke it here.\n\nKeep your recovery key somewhere outside this drive.\n", "text/plain", "Getting started");
  return files;
}

type Picker = (opts: { suggestedName: string }) => Promise<{createWritable: () => Promise<WritableStream>}>;

export async function download(bridge: Bridge, file: Item, version?: Version) {
  if (file.kind === "document") {
    saveBlob(documentBlob(await bridge.call("document", target(file))),documentName(file.name));
    return;
  }
  const params = { ...target(file), version: version?.id };
  const name = version?.name || file.name;
  const size = version?.size ?? file.size ?? 0;
  await saveDownload(name, size, stream => bridge.call("read", {...params,downloadSize:size}, undefined, stream));
}

export async function saveDownload(name: string, size: number, receive: (stream?: WritableStream) => Promise<Blob>) {
  const picker = (window as unknown as {showSaveFilePicker?: Picker}).showSaveFilePicker;
  if (picker && size > 64 * 1024 * 1024) {
    const handle = await picker({ suggestedName: name });
    // FileSystemWritableFileStream itself cannot cross the worker boundary.
    // Transfer a plain stream instead, propagate backpressure and wait for
    // the local file to commit before reporting completion.
    const { readable, writable } = new TransformStream<Uint8Array>();
    const controller = new AbortController();
    const saved = readable.pipeTo(await handle.createWritable(), {signal:controller.signal});
    try {
      await Promise.all([receive(writable), saved]);
    } catch (err) {
      // This also covers a terminated worker or a failed postMessage.
      controller.abort();
      await saved.catch(() => {});
      throw err;
    }
  } else {
    saveBlob(await receive(), name);
  }
}

// Package only verified files. Separate names that would otherwise collide when
// a concurrent edit gives two children the same name, including on Windows.
export async function downloadZip(bridge: Bridge, files: Item[], spaces: Map<string, Space>,
  progress?: (count:number, bytes:number)=>void) {
  const { Zip, ZipPassThrough } = await load(() => import("fflate"));
  const chunks: BlobPart[] = [];
  let total = 0;
  const max = 256 * 1024 * 1024;
  const used = new Set<string>();
  const zip = new Zip((error, data) => {
    if (error) throw error;
    chunks.push(new Uint8Array(data));
  });
  const queued: {path:string;space:string;node:string;size:number}[]=[];
  let count=0;
  const append = (path:string,data:ArrayBuffer) => {
    total+=data.byteLength;
    if (total>max) throw new Error("The selection is too large for a browser ZIP.");
    const part = new ZipPassThrough(path);
    zip.add(part);
    part.push(new Uint8Array(data), true);
    progress?.(++count,total);
  };
  const flush = async () => {
    if (!queued.length) return;
    const items=queued.map(({space,node,size})=>({space,node,size}));
    const buffers=await bridge.call("readZip",{items});
    for (const [i,entry] of queued.entries()) append(entry.path,buffers[i]);
    queued.length=0;
  };
  const visit = async (file: Item, base: string, stack: Set<string>) => {
    if (used.size >= 10000 || stack.size > 256) throw new Error("Choose a smaller folder for this ZIP.");
    const { space, node } = target(file);
    const key = space + "/" + node;
    if (stack.has(key)) throw new Error("A cycle prevents downloading this folder.");
    let name = safeName(file.name).replace(/[<>:"|?*\u202a-\u202e\u2066-\u2069]/g, "_").replace(/[ .]+$/g, "") || "item";
    if (file.kind === "document") name = documentName(name);
    if (/^(con|prn|aux|nul|com\d|lpt\d)(\.|$)/i.test(name)) name = "_" + name;
    let path = base + name;
    for (let i = 2; used.has(path.toLowerCase()); i++) path = base + i + "-" + name;
    used.add(path.toLowerCase());
    if (file.kind === "folder") {
      await flush();
      const folder = new ZipPassThrough(path + "/");
      zip.add(folder);
      folder.push(new Uint8Array(), true);
      const children = await bridge.call("list", { space, parent: node });
      for (const e of children) {
        await visit(materialize(e, space, spaces), path + "/", new Set(stack).add(key));
      }
    } else if (file.kind === "file" || file.kind === "document") {
      const reserved=queued.reduce((n,item)=>n+item.size,0);
      if (total + reserved + (file.size ?? 0) > max) throw new Error("ZIP exports are limited to 256 MB. Download large files individually.");
      if (file.kind==="file" && file.size!=null && file.size<=smallFileLimit) {
        if (reserved + file.size > smallReadBudget) await flush();
        queued.push({space,node,path,size:file.size});
        if (queued.length===zipReadWindow) await flush();
      } else {
        await flush();
        const data = file.kind === "document" ? documentBlob(await bridge.call("document", {space,node})) :
          await bridge.call("read", { space, node });
        if (total+data.size>max) throw new Error("The selection is too large for a browser ZIP.");
        append(path,await data.arrayBuffer());
      }
    } else {
      throw new Error("This folder includes an item that is unavailable in this view.");
    }
  };
  for (const file of files) await visit(file, "", new Set());
  await flush();
  zip.end();
  saveBlob(new Blob(chunks, { type: "application/zip" }), (files.length === 1 ? files[0].name : "Drive files") + ".zip");
}

export function canText(item: Item) {
  return !importFormat(item) && ["text","code","sheet"].includes(fileType(item)) &&
    !/\.(xlsx?|ods|numbers|rtf)$/i.test(item.name) && (item.size ?? Infinity) <= 1024 * 1024;
}

export interface SheetProps {
  bridge: Bridge;
  close: () => void;
  changed: () => void;
  success: (message: string) => void;
}
