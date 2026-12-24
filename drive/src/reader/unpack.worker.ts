import { inflateSync } from "fflate";
import type { Member } from "./zip";
import { crc32 } from "./crc";

const scope=self as unknown as DedicatedWorkerGlobalScope;
scope.onmessage=({data}:{data:{entry:Member;bytes:Uint8Array<ArrayBuffer>}})=>{
  const {bytes,entry}=data;
  try {
    // One extra byte lets us reject output past the advertised size while
    // keeping allocation bounded even for malformed compressed data.
    const raw=entry.method===0?bytes:inflateSync(bytes,{out:new Uint8Array(entry.size+1)});
    scope.postMessage(raw.length===entry.size && crc32(raw)===entry.crc ? new Blob([raw]) : null);
  } catch {scope.postMessage(null);}
};
