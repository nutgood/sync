// Separate one-shot installer. No file names or URLs come from Drive.
"use strict";
const receive = async event => {
  if (window === parent || event.source !== parent || !event.ports[0]) return;
  removeEventListener("message",receive);
  const port=event.ports[0];
  try {
    await Promise.all(["soffice.js","soffice.data.js.metadata","soffice.data","soffice.wasm"].map(async name=>{
      const response=await fetch("https://cdn.zetaoffice.net/zetaoffice_latest/"+name,{
        credentials:"omit",referrerPolicy:"no-referrer",redirect:"error",cache:"no-store",
      });
      if (!response.ok || !response.body) throw Error();
      const reader=response.body.getReader();
      const parts=[];
      const limit=name==="soffice.wasm"?162000000:name==="soffice.data"?100000000:1000000;
      let size=0;
      for (;;) {
        const {done,value}=await reader.read();
        if (done) break;
        size+=value.length;
        if (size>limit) {await reader.cancel(); throw Error();}
        parts.push(value);
      }
      port.postMessage({name,blob:new Blob(parts)});
    }));
  } catch {
    port.postMessage({failed:true});
  }
};
addEventListener("message",receive);
