// Opaque frame. Bootstrap only the local, verified components passed by
// the parent. All later messages travel over a single private port.
"use strict";
const canvas = document.getElementById("qtcanvas");
// Qt tries to focus its canvas during startup, even inside a hidden
// frame. Keep keystrokes in Quick edit until the document has opened.
canvas.inert=true;
var Module;
const start = event => {
  if (window === parent || event.source !== parent || !event.ports[0]) return;
  removeEventListener("message",start);
  const port = event.ports[0];
  const fail = () => port.postMessage({type:"failed"});
  if (!crossOriginIsolated || typeof SharedArrayBuffer !== "function") {
    port.postMessage({type:"unavailable"});
    return;
  }
  // Qt runs its renderer on a pthread. Main-thread WebGL alone is not
  // enough. Check the actual sandbox before downloading a large package.
  const probe = URL.createObjectURL(new Blob([
    'let ok=false; try { ok=!!new OffscreenCanvas(8,8).getContext("webgl"); } catch {} postMessage(ok);'
  ],{type:"text/javascript"}));
  const worker = new Worker(probe);
  const answer = ok => {
    worker.terminate();
    URL.revokeObjectURL(probe);
    if (ok) port.onmessage = e => {
      port.onmessage = null;
      load(port,e.data,fail);
    };
    port.postMessage({type:ok?"supported":"unavailable"});
  };
  worker.onmessage = e => answer(e.data===true);
  worker.onerror = () => answer(false);
};
function load(port,packageFiles,fail){
  const files = new Map(Object.entries(packageFiles).map(([name,blob])=>[name,URL.createObjectURL(blob)]));
  Module = {
    canvas, drivePort:port, onAbort:fail,
    mainScriptUrlOrBlob:files.get("soffice.js"),
    uno_scripts:[files.get("zeta.js"),files.get("document.js")],
    locateFile:name=>files.get(name),
  };
  // Suppress all runtime diagnostics. Even a parse error can contain
  // strings from an untrusted document.
  Module.print = Module.printErr = () => {};
  const script = name => new Promise((resolve,reject)=>{
    const s=document.createElement("script");
    s.onload=resolve;
    s.onerror=reject;
    s.src=files.get(name);
    document.body.append(s);
  });
  script("soffice.js").then(()=>script("editor.js")).catch(fail);
}
addEventListener("message",start);
