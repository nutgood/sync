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
      const get=async delay=>{
        if(delay) await new Promise(done=>setTimeout(done,delay));
        controller.signal.throwIfAborted();
        return component(name,requested,port,controller.signal);
      };
      const first=await get(0);
      let result=first;
      if(!result.blob){
        result=await get(500);
        // Changing networks can drop a stream and then the connection
        // attempt itself. At most two attempts may deliver body bytes.
        // A readable HTTP error never qualifies for the third attempt.
        if(first.disconnected && result.disconnected && (!first.bytes || !result.bytes)){
          result=await get(2000);
        }
      }
      if(!result.blob) throw Error();
      port.postMessage({name,blob:result.blob});
    }));
  } catch {
    controller.abort();
    port.postMessage({failed:true});
  }
};
addEventListener("message",receive);

// A network change can break a response after fetch has returned its
// headers. Retry just that file. Progress counts decoded bytes, so it
// cannot be used as a range offset into a compressed response.
async function component(name,requested,port,signal){
  let size=0, last=0;
  try {
    const response=await fetch("https://cdn.zetaoffice.net/zetaoffice_latest/"+name,{
      credentials:"omit",referrerPolicy:"no-referrer",redirect:"error",cache:"no-store",signal,
    });
    if(!response.ok || !response.body){
      await response.body?.cancel().catch(()=>{});
      if([408,500,502,503,504].includes(response.status) && !response.headers.has("Retry-After"))
        return {temporary:true};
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
    return {blob:await new Response(stream).blob()};
  } catch(err){
    // blob() can report a broken stream as TypeError or AbortError. It
    // can also mask our size error, so check the limit and cancellation
    // independently of the browser's choice of exception.
    const interrupted=err instanceof TypeError || (err instanceof DOMException && err.name==="AbortError");
    if(signal.aborted || size>limits[name] || !interrupted) throw err;
    if(last) port.postMessage({name,loaded:0});
    return {disconnected:true,bytes:size};
  }
}
