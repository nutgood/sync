// The installer receives only a return port and a subset of these four
// public components. No account information or document enters this frame.
"use strict";
const limits={
  "soffice.js":1000000, "soffice.data.js.metadata":1000000,
  "soffice.data":100000000, "soffice.wasm":162000000,
};
const receive = async event => {
  if (window === parent || event.source !== parent || !event.ports[0]) return;
  removeEventListener("message",receive);
  const port=event.ports[0];
  const requested=event.data?.components;
  const names=Object.keys(limits).filter(name=>!Array.isArray(requested) || requested.includes(name));
  const controller=new AbortController();
  addEventListener("pagehide",()=>controller.abort(),{once:true});
  try {
    await Promise.all(names.map(async name=>{
      let blob=await component(name,requested,port,controller.signal);
      if(!blob){
        await new Promise(done=>setTimeout(done,500));
        controller.signal.throwIfAborted();
        blob=await component(name,requested,port,controller.signal);
        if(!blob) throw Error();
      }
      port.postMessage({name,blob});
    }));
  } catch {
    controller.abort();
    port.postMessage({failed:true});
  }
};
addEventListener("message",receive);

// Return null for a transient failure before the first progress report.
// Retrying one component keeps the other files, without silently repeating
// a 160 MB transfer when its last bytes fail to arrive.
async function component(name,requested,port,signal){
  let size=0, last=0;
  try {
    const response=await fetch("https://cdn.zetaoffice.net/zetaoffice_latest/"+name,{
      credentials:"omit",referrerPolicy:"no-referrer",redirect:"error",cache:"no-store",signal,
    });
    if(!response.ok || !response.body){
      await response.body?.cancel().catch(()=>{});
      if([408,500,502,503,504].includes(response.status) && !response.headers.has("Retry-After"))
        return null;
      throw Error();
    }
    const stream=response.body.pipeThrough(new TransformStream({
      transform(part,sink){
        size+=part.byteLength;
        if(size>limits[name]) throw Error();
        if(requested && size-last>=512*1024){
          last=size;
          port.postMessage({name,loaded:size});
        }
        sink.enqueue(part);
      },
    }));
    return await new Response(stream).blob();
  } catch(err){
    // Fetch and response streams use TypeError for network failures.
    if(signal.aborted || size>=512*1024 || !(err instanceof TypeError)) throw err;
    return null;
  }
}
