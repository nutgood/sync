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
  try {
    await Promise.all(names.map(async name=>{
      const response=await fetch("https://cdn.zetaoffice.net/zetaoffice_latest/"+name,{
        credentials:"omit",referrerPolicy:"no-referrer",redirect:"error",cache:"no-store",signal:controller.signal,
      });
      if (!response.ok || !response.body) throw Error();
      let size=0, last=0;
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
      port.postMessage({name,blob:await new Response(stream).blob()});
    }));
  } catch {
    controller.abort();
    port.postMessage({failed:true});
  }
};
addEventListener("message",receive);
