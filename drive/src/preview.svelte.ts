import type { Bridge } from "./bridge";
import { message } from "./bridge";
import { fileType } from "./common";
import { canText } from "./content";
import { target } from "./model";
import { playback, playbackType } from "./playback";
import type { Item } from "./types";

export type TextDocument = { body: string; bom: boolean; newline: string | null };
export type Content = { text?: TextDocument; url?: string; loading?: boolean; error?: string };

export async function readText(blob: Blob) {
  let text: string;
  try {
    text = new TextDecoder("utf-8", {fatal:true,ignoreBOM:true}).decode(await blob.arrayBuffer());
  } catch {
    throw new Error("This file isn’t UTF-8. Download it to open it in another editor.");
  }
  if (text.includes("\0")) throw new Error("Download this binary file to open it on your device.");
  const bom = text.startsWith("\ufeff");
  const endings = new Set(text.match(/\r\n|\r|\n/g));
  const newline = endings.size > 1 ? null : endings.values().next().value ?? "\n";
  return {body: text.slice(Number(bom)).replace(/\r\n?/g,"\n"), bom, newline};
}

async function thumbnail(blob: Blob) {
  const bitmap = await createImageBitmap(blob, { resizeWidth: 540, resizeQuality: "high" });
  const canvas = document.createElement("canvas");
  try {
    canvas.width = bitmap.width;
    canvas.height = Math.min(bitmap.height, 1200);
    canvas.getContext("2d")!.drawImage(bitmap, 0, (canvas.height - bitmap.height) / 2);
  } finally { bitmap.close(); }
  return new Promise<Blob>((done, fail) => canvas.toBlob(b => b ? done(b) : fail(), "image/webp", .85));
}

// Decode only passive media and UTF-8 text. Never embed a collaborator's markup.
// Track identity and revision separately from a refreshed folder snapshot.
// Read the listed revision so an editor can't base its save on newer text.
export function preview(client: () => Pick<Bridge,"preview">, get: () => Item, thumb: boolean, enabled: () => boolean = () => true) {
  let data = $state.raw<Content>({});
  const space = $derived(target(get()).space);
  const node = $derived(target(get()).node);
  const version = $derived(get().version);
  const media = $derived(get().media?.split(";")[0].toLowerCase());
  const format = $derived(playbackType(get().name, media));
  const bytes = $derived(get().size);
  const text = $derived(canText(get()));
  const allowed = $derived.by(() => {
    const item = get();
    if (!enabled() || item.kind !== "file" || item.deleted) return false;
    const kind = fileType(item);
    const size = (item.size ?? Infinity) / (1024 * 1024);
    return text || (kind === "image" && size < (thumb ? 2 : 32)) ||
      (!thumb && (kind === "audio" || kind === "video"));
  });
  $effect(() => {
    if (!allowed) { data = {}; return; }
    void version;
    const type = media;
    const asText = text;
    const controller = new AbortController();
    const { signal } = controller;
    let url = "";
    data = {loading:true};
    if (!thumb && !asText && format) {
      if (!version || !bytes) { data = {error:"This file has no playable content."}; return; }
      void playback(client(), {space,node,version}, format, bytes, signal).then(src => {
        if (!signal.aborted) data = {url:src};
      }).catch(err => { if (!signal.aborted) data = {error:message(err)}; });
      return () => controller.abort();
    }
    void client().preview({space,node,version:version ?? undefined},thumb,signal).then(async blob => {
      if (signal.aborted) return;
      if (asText) {
        const doc = await readText(blob);
        if (!signal.aborted) data = {text:thumb ? {...doc,body:doc.body.slice(0,500)} : doc};
      } else {
        if (thumb) blob = await thumbnail(blob);
        if (signal.aborted) return;
        url = URL.createObjectURL(blob.slice(0,blob.size,thumb ? blob.type : type));
        data = {url};
      }
    }).catch(err => { if (!signal.aborted) data = {error:message(err)}; });
    return () => { controller.abort(); if (url) URL.revokeObjectURL(url); };
  });
  return () => data;
}
