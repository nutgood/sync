// Only verified, public engine bytes go in Cache Storage. Files, previews,
// credentials and drafts all use the account worker's encrypted storage.
import manifest from "./engine.json";

export type Source="off" | "auto" | "ask" | "local";
export type EngineFiles=Record<string,Blob>;
export const assetRoot="/office/v1/";
type Component=typeof manifest[number];
type Received=(item:Component,bytes:number)=>void;
type Status=(phase:string,bytes?:number)=>void;
export const packageSize=manifest.reduce((size,item)=>size+item.size,0);
const cacheName="drive-office-v1";
const key=(item:Component)=>assetRoot+"verified/"+encodeURIComponent(item.sha256);
const lock="drive-office-install";
export class PackageMismatch extends Error {
  constructor(){
    super("The Office download didn’t match this version of Drive. You can still use Quick edit. Ask your administrator to update Drive or restore its matching Office mirror.");
  }
}
const failed="Office couldn’t finish downloading. Check the connection and try again.";

export async function source():Promise<Source> {
  const response=await fetch(assetRoot+"mode",{credentials:"omit",redirect:"error",cache:"no-store"});
  const mode=await response.text();
  if(!response.ok || (mode!=="auto" && mode!=="ask" && mode!=="off" && mode!=="local")) throw Error("Office is unavailable on this host.");
  return mode;
}

async function cache(){
  try {return await caches.open(cacheName);}
  catch {return undefined;}
}

export async function installed():Promise<boolean>{
  try {
    const entries=await (await cache())?.keys();
    return !!entries && manifest.every(asset=>entries.some(r=>new URL(r.url).pathname===key(asset)));
  } catch {return false;}
}

export function uninstall(){
  return navigator.locks.request(lock,()=>caches.delete(cacheName));
}

export function frame(path:"editor"|"download") {
  const iframe=document.createElement("iframe");
  iframe.title=path==="editor"?"Office editor":"Office installation";
  iframe.sandbox.add("allow-scripts");
  iframe.allow="cross-origin-isolated *; camera 'none'; microphone 'none'; geolocation 'none'";
  iframe.referrerPolicy="no-referrer";
  iframe.src=assetRoot+path;
  return iframe;
}

// The installer has a separate network policy. It can request only the
// public files named in its own script. The editor never uses this port.
function download(missing:Component[],signal:AbortSignal,received:Received){
  if(signal.aborted) return Promise.reject(signal.reason);
  const shell=frame("download");
  shell.hidden=true;
  const {port1,port2}=new MessageChannel();
  let cleanup=()=>{};
  return new Promise<EngineFiles>((resolve,reject)=>{
    const cancel=()=>reject(signal.reason);
    signal.addEventListener("abort",cancel,{once:true});
    cleanup=()=>{
      signal.removeEventListener("abort",cancel);
      port1.close();
      shell.remove();
    };
    const files:EngineFiles=Object.create(null);
    shell.onerror=()=>reject(Error(failed));
    shell.onload=()=>shell.contentWindow?.postMessage({components:missing.map(it=>it.name)},"*",[port2]);
    port1.onmessage=({data})=>{
      if(data?.failed){reject(Error(failed));return;}
      const part=missing.find(v=>v.name===data?.name);
      if(!part) return; // An older installer may return the whole package.
      if(Number.isSafeInteger(data.loaded) && data.loaded>=0 && data.loaded<=part.size){
        received(part,data.loaded);
        return;
      }
      if(!(data.blob instanceof Blob) || part.size!==data.blob.size) {
        reject(new PackageMismatch());
        return;
      }
      files[part.name]=data.blob;
      received(part,part.size);
      if(missing.every(v=>files[v.name])) resolve(files);
    };
    document.body.append(shell);
  }).finally(()=>cleanup());
}

function media(name:string){
  return name.endsWith(".js")?"text/javascript":name.endsWith(".wasm")?"application/wasm":"application/octet-stream";
}

async function verified(asset:typeof manifest[number],blob:Blob){
  if(blob.size!==asset.size) return false;
  const hash=await crypto.subtle.digest("SHA-256",await blob.arrayBuffer());
  return btoa(String.fromCharCode(...new Uint8Array(hash)))===asset.sha256;
}

async function read(storage:Cache|undefined,signal:AbortSignal){
  const files:EngineFiles=Object.create(null);
  if(storage) {
    for(const item of manifest){
      signal.throwIfAborted();
      const blob=await storage.match(key(item)).then(entry=>entry?.blob()).catch(()=>undefined);
      if(!blob) continue;
      if(!await verified(item,blob)){
        await storage.delete(key(item)).catch(()=>{});
        continue;
      }
      files[item.name]=blob.slice(0,blob.size,media(item.name));
    }
  }
  return files;
}

// Drive asks only for the hashes in its own manifest, so an upgrade would
// otherwise leave the whole previous engine in storage for good.
async function prune(storage:Cache|undefined){
  try {
    for(const entry of await storage?.keys()??[]){
      const path=new URL(entry.url).pathname;
      if(!manifest.some(item=>key(item)===path)) await storage!.delete(entry);
    }
  } catch {/* The next start tries again. */}
}

async function fromHost(missing:Component[],signal:AbortSignal,received:Received){
  const files:EngineFiles=Object.create(null);
  await Promise.all(missing.map(async item=>{
    const r=await fetch(assetRoot+"assets/"+item.name,{credentials:"omit",redirect:"error",signal,cache:"no-store"});
    if(!r.ok || !r.body) throw Error(failed);
    let loaded=0;
    const stream=r.body.pipeThrough(new TransformStream({
      transform(part,sink){
        loaded+=part.byteLength;
        if(loaded>item.size) throw new PackageMismatch();
        received(item,loaded);
        sink.enqueue(part);
      },
    }));
    files[item.name]=await new Response(stream).blob();
  }));
  return files;
}

async function fetchMissing(mode:Exclude<Source,"off">,missing:Component[],signal:AbortSignal,status:Status){
  const attempt=new AbortController();
  const stop=()=>attempt.abort(signal.reason);
  signal.throwIfAborted();
  signal.addEventListener("abort",stop,{once:true});
  // Bound stalls, not the total time on a slow connection. Report decoded
  // bytes so gzip mirrors and direct downloads share the same denominator.
  let timer:ReturnType<typeof setTimeout>;
  const progress=(loaded:number)=>{
    clearTimeout(timer);
    timer=setTimeout(()=>attempt.abort(Error(failed)),120_000);
    status("Downloading Office…",loaded);
  };
  const parts=new Map<string,number>();
  let total=packageSize-missing.reduce((sum,item)=>sum+item.size,0);
  progress(total);
  const received:Received=(item,n)=>{
    // Other streams may still drain a queued chunk after one asset fails.
    // Do not restart the stall timer or overwrite the retry prompt.
    if(attempt.signal.aborted) return;
    const last=parts.get(item.name)??0;
    // The installer discards the interrupted file before trying it again.
    // Count the new attempt from zero, even on a very slow connection.
    const restarted=n===0 && last>0;
    if(!restarted && n-last<512*1024 && n!==item.size) return;
    parts.set(item.name,n);
    total+=n-last;
    progress(total);
  };
  try {
    return await (mode==="local"?fromHost:download)(missing,attempt.signal,received);
  } catch(err){
    if(attempt.signal.aborted) throw attempt.signal.reason;
    throw err instanceof PackageMismatch?err:Error(failed);
  } finally {
    clearTimeout(timer!);
    signal.removeEventListener("abort",stop);
    attempt.abort();
  }
}

export function collect(mode:Exclude<Source,"off">, allowDownload:()=>boolean, signal:AbortSignal, status:Status){
  status("Waiting for Office…");
  return navigator.locks.request(lock,{signal},async()=>{
    status("Checking Office files…");
    const storage=await cache();
    const files=await read(storage,signal);
    const missing=manifest.filter(item=>!files[item.name]);
    if(!missing.length){
      await prune(storage);
      return {files,cached:true};
    }
    if(!allowDownload()) throw Error("Install Office on this browser to start the full editor.");
    const fresh=await fetchMissing(mode,missing,signal,status);
    status("Verifying Office files…");
    // Verify sequentially to limit peak allocations on mobile browsers.
    for(const item of missing){
      signal.throwIfAborted();
      const blob=fresh[item.name];
      if(!await verified(item,blob)) throw new PackageMismatch();
      files[item.name]=blob.slice(0,blob.size,media(item.name));
    }
    let saved=false;
    if(storage) {
      // The old engine may hold the space that the new one needs.
      await prune(storage);
      try {
        for(const item of missing){
          signal.throwIfAborted();
          await storage.put(key(item),new Response(files[item.name]));
        }
        saved=true;
      } catch {
        // A full or ephemeral browser can still edit in this tab. Keep
        // verified parts so the next attempt only fetches missing ones.
        signal.throwIfAborted();
      }
    }
    return {files,cached:saved};
  });
}
