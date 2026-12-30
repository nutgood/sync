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
export const packageParts=manifest.length;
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

async function countParts(){
  const entries=await (await caches.open(cacheName)).keys();
  const paths=new Set(entries.map(r=>new URL(r.url).pathname));
  return manifest.filter(asset=>paths.has(key(asset))).length;
}

export function cachedParts(){
  return countParts().catch(()=>0);
}

export async function uninstall(partial:boolean){
  // Allow a background download in another tab to stop. Never leave the
  // dialog blocked behind an explicit installation or delete it later.
  const signal=AbortSignal.timeout(2000);
  try {
    await navigator.locks.request(lock,{signal},async()=>{
      // A failed inventory cannot authorize deleting a complete package.
      if(partial && await countParts()===packageParts)
        throw Error("Another tab finished installing Office. Choose Remove download to remove the full installation.");
      await caches.delete(cacheName);
    });
  } catch(err){
    if(err===signal.reason && signal.aborted) throw Error("Another tab is setting up Office. Wait for it to finish or cancel the download there, then try again.");
    throw err;
  }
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
function download(missing:Component[],signal:AbortSignal,received:Received,files:EngineFiles){
  if(signal.aborted) return Promise.reject(signal.reason);
  const shell=frame("download");
  shell.hidden=true;
  const {port1,port2}=new MessageChannel();
  let cleanup=()=>{};
  return new Promise<void>((resolve,reject)=>{
    const cancel=()=>reject(signal.reason);
    signal.addEventListener("abort",cancel,{once:true});
    cleanup=()=>{
      signal.removeEventListener("abort",cancel);
      port1.close();
      shell.remove();
    };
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
      if(missing.every(v=>files[v.name])) resolve();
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

async function fromHost(missing:Component[],signal:AbortSignal,received:Received,files:EngineFiles){
  await Promise.all(missing.map(async item=>{
    const r=await fetch(assetRoot+"assets/"+item.name,{credentials:"omit",redirect:"error",signal,cache:"no-store"});
    if(!r.ok || !r.body) throw Error(failed);
    let loaded=0;
    const stream=r.body.pipeThrough(new TransformStream({
      transform(part,sink){
        loaded+=part.byteLength;
        if(loaded>item.size) throw new PackageMismatch();
        if(loaded<item.size) received(item,loaded);
        sink.enqueue(part);
      },
    }));
    files[item.name]=await new Response(stream).blob();
    received(item,loaded);
  }));
}

async function fetchMissing(mode:Exclude<Source,"off">,missing:Component[],signal:AbortSignal,status:Status,files:EngineFiles){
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
    await (mode==="local"?fromHost:download)(missing,attempt.signal,received,files);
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
    const fresh:EngineFiles=Object.create(null);
    let complete=missing;
    let interrupted:Error|undefined;
    try {
      await fetchMissing(mode,missing,signal,status,fresh);
    } catch(err) {
      signal.throwIfAborted();
      if(!storage || !(err instanceof Error) || err instanceof PackageMismatch) throw err;
      // Freeze the set before a cancelled sibling can finish. Only whole
      // files that pass the same checks as a full install can be reused.
      complete=missing.filter(item=>fresh[item.name]);
      if(!complete.length) throw err;
      interrupted=err;
    }
    status("Verifying Office files…");
    // Verify sequentially to limit peak allocations on mobile browsers.
    for(const item of complete){
      signal.throwIfAborted();
      const blob=fresh[item.name];
      let valid:boolean;
      try {valid=await verified(item,blob);}
      catch(err){
        // Saving partial progress is best effort. Skip unreadable blobs
        // without hiding the reason the download stopped.
        signal.throwIfAborted();
        if(interrupted) continue;
        throw err;
      }
      if(!valid) throw new PackageMismatch();
      files[item.name]=blob.slice(0,blob.size,media(item.name));
    }
    let saved=false;
    if(storage) {
      // The old engine may hold the space that the new one needs.
      if(!interrupted) await prune(storage);
      try {
        for(const item of complete){
          signal.throwIfAborted();
          if(!files[item.name]) continue;
          await storage.put(key(item),new Response(files[item.name]));
        }
        saved=true;
      } catch {
        // A full or ephemeral browser can still edit in this tab. Keep
        // verified parts so the next attempt only fetches missing ones.
        signal.throwIfAborted();
      }
    }
    if(interrupted) throw interrupted;
    return {files,cached:saved};
  });
}
