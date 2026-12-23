// Only verified, public engine bytes go in Cache Storage. Files, previews,
// credentials and drafts all use the account worker's encrypted storage.
import manifest from "./engine.json";

export type Source="off" | "ask" | "local";
export type EngineFiles=Record<string,Blob>;
export const assetRoot="/office/v1/";
const cacheName="drive-office-v1";
const key=(item:typeof manifest[number])=>assetRoot+"verified/"+encodeURIComponent(item.sha256);
const lock="drive-office-install";
const badPackage="The Office download didn’t match this version of Drive. You can still use Quick edit. Ask your administrator to update Drive or restore its matching Office mirror.";
const failed="Office couldn’t finish downloading. Check the connection and try again.";
const stopped=()=>new DOMException("Cancelled","AbortError");

export async function source():Promise<Source> {
  const response=await fetch(assetRoot+"mode",{credentials:"omit",redirect:"error",cache:"no-store"});
  const mode=await response.text();
  if(!response.ok || (mode!=="ask" && mode!=="off" && mode!=="local")) throw Error("Office is unavailable on this host.");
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

// Only this frame can contact the vendor. Its one-shot input is a reply
// port, with no Drive path, settings or document.
function download(signal:AbortSignal){
  if(signal.aborted) return Promise.reject(stopped());
  const shell=frame("download");
  shell.hidden=true;
  const {port1,port2}=new MessageChannel();
  let cleanup=()=>{};
  return new Promise<EngineFiles>((resolve,reject)=>{
    const cancel=()=>reject(stopped());
    signal.addEventListener("abort",cancel,{once:true});
    const timer=setTimeout(()=>reject(Error(failed)),300000);
    cleanup=()=>{
      clearTimeout(timer);
      signal.removeEventListener("abort",cancel);
      port1.close();
      shell.remove();
    };
    const files:EngineFiles=Object.create(null);
    shell.onerror=()=>reject(Error(failed));
    shell.onload=()=>shell.contentWindow?.postMessage(null,"*",[port2]);
    port1.onmessage=({data})=>{
      const part=manifest.find(v=>v.name===data?.name);
      if(!part || !(data.blob instanceof Blob) || part.size!==data.blob.size) {
        reject(Error(data?.failed?failed:badPackage));
        return;
      }
      files[part.name]=data.blob;
      if(manifest.every(v=>files[v.name])) resolve(files);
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

async function read(cache:Cache|undefined){
  const files:EngineFiles=Object.create(null);
  if(cache) {
    for(const item of manifest){
      const entry=await cache.match(key(item)).catch(()=>undefined);
      if(!entry) return null;
      const blob=await entry.blob();
      if(!await verified(item,blob)){
        await cache.delete(key(item));
        return null;
      }
      files[item.name]=blob.slice(0,blob.size,media(item.name));
    }
    return files;
  }
  return null;
}

async function fromHost(signal:AbortSignal){
  const files:EngineFiles=Object.create(null);
  await Promise.all(manifest.map(async item=>{
    const r=await fetch(assetRoot+"assets/"+item.name,{credentials:"omit",redirect:"error",signal,cache:"no-store"});
    if(!r.ok) throw Error(failed);
    files[item.name]=await r.blob();
  }));
  return files;
}

export function collect(mode:Exclude<Source,"off">, allowDownload:boolean, signal:AbortSignal, status:(text:string)=>void){
  return navigator.locks.request(lock,{signal},async()=>{
    status("Checking Office files…");
    const storage=await cache();
    const cached=await read(storage);
    if(cached) return {files:cached,cached:true};
    if(!allowDownload) throw Error("Install Office on this browser to start the full editor.");
    status("Downloading Office…");
    const files=await (mode==="ask"?download(signal):fromHost(signal));
    status("Verifying Office files…");
    // Verify sequentially to limit peak allocations on mobile browsers.
    for(const item of manifest){
      signal.throwIfAborted();
      const blob=files[item.name];
      if(!await verified(item,blob)) throw Error(badPackage);
      files[item.name]=blob.slice(0,blob.size,media(item.name));
    }
    let saved=false;
    if(storage) {
      try {
        for(const item of manifest) await storage.put(key(item),new Response(files[item.name]));
        saved=true;
      } catch {
        // A full or ephemeral browser can still edit in this tab.
        await caches.delete(cacheName).catch(()=>{});
      }
    }
    return {files,cached:saved};
  });
}
