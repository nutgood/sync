// The iframe's UI thread owns the virtual filesystem. No user-controlled
// strings reach the script loader, filesystem, or an external endpoint.
"use strict";
Module.uno_main.then(port=>{
  const drive=Module.drivePort;
  // Calc applies cursor keys asynchronously. A formula typed immediately
  // after one can otherwise start in the previous cell. Let Calc handle the
  // navigation and release the next keystrokes on its selection change.
  let active, path="", pending, timer, awaitingActivation;
  const keys=[];
  function moved(discard=false){
    if(!pending) return;
    const finish=pending;
    pending=undefined;
    clearTimeout(timer);
    const buffered=keys.splice(0);
    if(!discard) for(const [target,event] of buffered) target.dispatchEvent(event);
    finish.done();
  }
  function ordered(event){
    if(!event.isTrusted || !/\.(ods|xlsx)$/.test(path) || event.isComposing) return;
    if(!keys.length && event.type==="keydown" && event.key.startsWith("Arrow")){
      if(!pending){
        let done;
        const ready=new Promise(resolve=>{done=resolve;});
        pending={ready,done};
      }
      clearTimeout(timer);
      // A cursor already at a boundary may never change selection.
      timer=setTimeout(moved,180);
      return;
    }
    if(!pending || (!keys.length && (event.type!=="keydown" || event.key.length!==1 ||
        event.ctrlKey || event.metaKey || event.altKey))) return;
    if(!keys.length) editingCell();
    event.preventDefault();
    event.stopImmediatePropagation();
    keys.push([event.target,new KeyboardEvent(event.type,event)]);
  }
  for(const name of ["keydown","keypress","keyup"]) window.addEventListener(name,ordered,true);
  function erase(name){
    if(!name) return;
    try { FS.unlink(name); } catch { /* Not yet written. */ }
  }
  const clean=()=>{
    moved(true);
    canvas.inert=true;
    awaitingActivation=undefined;
    erase(path);
    erase("/tmp/preview.pdf");
    for(const ext of ["odt","ods","odp"]) erase("/tmp/import."+ext);
    path="";
  };
  const fail=id=>drive.postMessage({id,failed:true});
  drive.onmessage=async({data})=>{
    if(active) {fail(data.id);return;}
    if(data.op==="activate"){
      if(!awaitingActivation || data.id!==awaitingActivation){fail(data.id);return;}
      awaitingActivation=undefined;
      window.dispatchEvent(new Event("resize"));
      canvas.inert=false;
      canvas.focus();
      drive.postMessage({id:data.id});
      return;
    }
    active=data;
    let staged=false;
    try {
      if(keys.length) await pending.ready;
      if(data.op==="open"||data.op==="render"||data.op==="convert") {
        const allowed=data.op==="convert"
          ? /^(doc|dot|dotx|ott|rtf|xls|xlt|xltx|ots|ppt|pps|pot|ppsx|potx|otp)$/
          : /^(docx|odt|xlsx|ods|pptx|odp)$/;
        if(!allowed.test(data.ext) || path) throw Error();
        path="/tmp/drive."+data.ext;
        staged=true;
        FS.writeFile(path,new Uint8Array(await data.blob.arrayBuffer()));
      }
      port.postMessage({id:data.id,op:data.op,ext:data.ext,page:data.page});
    } catch {
      active=null;
      // A rejected command must not erase a document that is already open.
      if(staged) clean();
      fail(data.id);
    }
  };
  port.onmessage=({data})=>{
    if(data.type==="selection"){moved();return;}
    if(data.type){
      if(data.type==="closed") clean();
      drive.postMessage({type:data.type});
      return;
    }
    const {id,op}=active;
    active=null;
    try {
      if(data.failed || data.id!==id) throw Error();
      // Leave the canvas inert until the host has accepted this exact
      // load. A timed-out frame may finish while it is being replaced.
      if(op==="open") awaitingActivation=id;
      if(op==="convert" && !["odt","ods","odp"].includes(data.out)) throw Error();
      const file=op==="save" ? path : op==="convert" ? "/tmp/import."+data.out
        : op==="pdf" || op==="render" ? "/tmp/preview.pdf" : null;
      let blob;
      if(file) {
        if(FS.stat(file).size>64*1024*1024) throw Error();
        blob=new Blob([FS.readFile(file)],{type:op==="save"||op==="convert"?"application/octet-stream":"application/pdf"});
      }
      drive.postMessage({id,blob});
    } catch {
      fail(id);
    } finally {
      erase("/tmp/preview.pdf");
      if(op==="close" || op==="render" || op==="convert" || (op==="open" && data.failed)) clean();
    }
  };
  canvas.addEventListener("wheel",event=>event.preventDefault(),{passive:false});
  // The Calc input line doesn't notify XModifyListener until the user
  // accepts a value. Don't report an earlier saved cell as the current one.
  function editingCell(){
    if(/\.(ods|xlsx)$/.test(path)) drive.postMessage({type:"input"});
  }
  canvas.addEventListener("pointerdown",()=>{
    if(/\.(ods|xlsx)$/.test(path)) drive.postMessage({type:"accepted"});
  },true);
  window.addEventListener("paste",editingCell,true);
  window.addEventListener("compositionstart",editingCell,true);
  window.addEventListener("keydown",event=>{
    if((event.ctrlKey||event.metaKey) && event.code==="KeyS") {
      event.preventDefault();
      event.stopImmediatePropagation();
      drive.postMessage({type:"save"});
    } else if(event.isTrusted && /\.(ods|xlsx)$/.test(path)){
      // Tab belongs to Calc. Browser focus traversal would send the
      // following cell's keystrokes outside the sandbox.
      if(event.key==="Tab") event.preventDefault();
      if(["Escape","Enter","Tab","Delete","ArrowUp","ArrowDown","ArrowRight","ArrowLeft"].includes(event.key)){
        drive.postMessage({type:"accepted"});
      }
      else if((event.key.length===1 && !event.ctrlKey && !event.metaKey) ||
              ["Backspace","F2","Process"].includes(event.key)) editingCell();
    }
  },true);
});
