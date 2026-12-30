// Drive's entry point has a reload button if it fails. Start its module,
// imports and styles together. A viewer or editor needs to recover without
// replacing the page, which may still have unsaved work.
const loading=new Map<string,Promise<void>>();

async function script(url:string) {
  // Firefox and WebKit can remember a failed import or modulepreload for
  // the life of the document. Check every new script before letting it
  // enter the module map. Drive serves these hashed assets as immutable.
  const response=await fetch(url,{redirect:"error",signal:AbortSignal.timeout(30_000)});
  if (!response.ok || !/(java|ecma)script/i.test(response.headers.get("content-type")??""))
    throw new Error("Couldn’t load a Drive script.");
  await response.blob();
}

function link(url:string,style:boolean) {
  return new Promise<void>((resolve,reject)=>{
    const tag=document.createElement("link");
    tag.rel=style?"stylesheet":"modulepreload";
    if (!style && !tag.relList.supports?.(tag.rel)) return resolve();
    tag.crossOrigin="";
    tag.href=url;
    tag.onload=()=>resolve();
    tag.onerror=()=>{
      tag.remove();
      reject(new Error("Couldn’t load a Drive file."));
    };
    document.head.append(tag);
    // The entry import waits for the actual scripts. A modulepreload
    // hint does not need to report its own load event to start Drive.
    if (!style) resolve();
  });
}

function prepare(file:string,starting:boolean) {
  const current=loading.get(file);
  if (current) return current;
  const url=import.meta.env.BASE_URL+file;
  const style=file.endsWith(".css");
  const task=style || starting ? link(url,style) : script(url);
  loading.set(file,task);
  void task.catch(()=>loading.delete(file));
  return task;
}

export async function preload<T>(open:()=>Promise<T>,files?:string[]):Promise<T> {
  if (!files?.length) return open();
  if (document.getElementById("slow-start")) {
    // open() already requests the entry. Preloading it separately can
    // retain a failed request even after a reload in WebKit.
    const [app]=await Promise.all([open(),...files.slice(1).map(file=>prepare(file,true))]);
    return app;
  }
  await Promise.all(files.map(file=>prepare(file,false)));
  return open();
}
