import type { Bridge } from "./bridge";
import type { Id, Target } from "./types";
import { previewRange } from "./preview-range";

const formats = new Map(Object.entries({
  mp4:"video/mp4", m4v:"video/mp4", mov:"video/quicktime", webm:"video/webm",
  ogv:"video/ogg", mkv:"video/x-matroska", mp3:"audio/mpeg", m4a:"audio/mp4",
  m4b:"audio/mp4", aac:"audio/aac", oga:"audio/ogg", ogg:"audio/ogg",
  opus:"audio/ogg", flac:"audio/flac", wav:"audio/wav", weba:"audio/webm",
}));
const types = new Set([...formats.values(), "audio/x-wav", "audio/webm"]);
export function playbackType(name: string, media?: string | null) {
  const type = media?.split(";")[0].trim().toLowerCase();
  if (type && types.has(type)) return type;
  return name.includes(".") ? formats.get(name.split(".").pop()!.toLowerCase()) : undefined;
}

const script = "/drive-media.js";
async function control(signal: AbortSignal) {
  const unavailable = new Error("Streaming needs HTTPS and a browser with service workers enabled. You can still download this file.");
  if (!isSecureContext || !navigator.serviceWorker) throw unavailable;
  const sw = navigator.serviceWorker;
  const url = new URL(script, location.origin).href;
  if (sw.controller?.scriptURL === url) return;
  if (sw.controller) throw unavailable;
  const registration = await sw.register(script, {scope: "/", updateViaCache: "none"})
    .catch(() => { throw unavailable; });
  signal.throwIfAborted();
  if (registration.scope !== location.origin + "/") throw unavailable;
  // clients.claim() makes the first play work without reloading the page.
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(fail, 4000);
    function done() {
      clearTimeout(timer);
      sw.removeEventListener("controllerchange", check);
      signal.removeEventListener("abort", fail);
    }
    function fail() { done(); reject(unavailable); }
    function check() {
      if (sw.controller?.scriptURL === url) { done(); resolve(); }
    }
    sw.addEventListener("controllerchange", check);
    signal.addEventListener("abort", fail, {once:true});
    if (!sw.controller && registration.active?.scriptURL === url) {
      try { registration.active.postMessage({driveMediaClaim:true}); } catch { fail(); }
    }
    check();
  });
}

// In private windows and embedded browsers a worker may be unavailable.
// Keep the previous small-file player. Bound both its total size and its
// individual reads, and bind every read to the same signed version.
async function buffered(
  bridge:Pick<Bridge,"preview">, file:Target & {version:Id}, type:string, size:number, signal:AbortSignal,
) {
  const parts:Blob[]=[];
  for (let start=0;start<size;) {
    signal.throwIfAborted();
    const end=Math.min(size,start+4*1024*1024);
    const data=await previewRange(()=>bridge.preview({...file,range:[start,end]},false,signal),end-start,signal);
    parts.push(data);
    start=end;
  }
  signal.throwIfAborted();
  const url=URL.createObjectURL(new Blob(parts,{type}));
  signal.addEventListener("abort",()=>URL.revokeObjectURL(url),{once:true});
  return url;
}

// Every request goes back to the originating tab. The worker receives no
// account identifiers, file IDs or keys. Closing a viewer cancels its reads.
export async function playback(
  bridge: Pick<Bridge,"preview">, file: Target & {version: Id}, type: string, size: number, signal: AbortSignal,
) {
  if (!Number.isSafeInteger(size) || size <= 0) throw new Error("This file has no playable content.");
  // Browser type hints are incomplete for MOV and Matroska. Let the
  // native demuxer inspect the actual tracks before deciding playback.
  if (type === "video/quicktime" && !document.createElement("video").canPlayType(type)) type = "video/mp4";
  if (type === "video/x-matroska" && !document.createElement("video").canPlayType(type)) type = "video/webm";
  try {
    await control(signal);
  } catch (error) {
    signal.throwIfAborted();
    if(size > 128 * 1024 * 1024) throw error;
    return buffered(bridge,file,type,size,signal);
  }
  signal.throwIfAborted();
  const token = crypto.randomUUID().replaceAll("-", "");
  const sw = navigator.serviceWorker;
  sw.addEventListener("message", event => {
    const port = event.ports[0];
    if (!port || event.origin !== location.origin || event.source !== sw.controller || event.data?.driveMedia !== token) return;
    const request = new AbortController();
    let reading = false;
    function cancel() {
      signal.removeEventListener("abort", cancel);
      request.abort();
      port.postMessage(null);
      port.close();
    }
    signal.addEventListener("abort", cancel, {once:true});
    port.onmessageerror = cancel;
    port.onmessage = async ({data}) => {
      const {start, end} = data ?? {};
      if (data?.stop || reading || !Number.isSafeInteger(start) || !Number.isSafeInteger(end)
          || start < 0 || end <= start || end > size || end - start > 4 * 1024 * 1024) return cancel();
      reading = true;
      try {
        const blob=await previewRange(()=>bridge.preview({...file,range:[start,end]},false,request.signal),
          end-start,request.signal);
        const bytes = await blob.arrayBuffer();
        if (!request.signal.aborted) port.postMessage(bytes, [bytes]);
      } catch {
        cancel();
      } finally {
        reading = false;
      }
    };
    port.postMessage({size,type});
  }, {signal});
  return "/.drive-media/" + token;
}
