// Runs on the UNO thread in the sandbox, separately from the UI thread.
// Use a fixed in-memory path. A Drive name is never a path or a URL here.
"use strict";
Module.zetajs.then(z=>{
  const css=z.uno.com.sun.star;
  const desktop=css.frame.Desktop.create(z.getUnoComponentContext());
  const port=z.mainPort;
  const report=message=>port.postMessage(message);
  const prop=(Name,Value)=>new css.beans.PropertyValue({Name,Value});
  const short=n=>new z.Any(z.type.short,n);
  const kinds={
    docx:["writer","text.TextDocument"], odt:["writer","text.TextDocument"],
    xlsx:["calc","sheet.SpreadsheetDocument"], ods:["calc","sheet.SpreadsheetDocument"],
    pptx:["impress","presentation.PresentationDocument"], odp:["impress","presentation.PresentationDocument"],
  };
  const imports={
    doc:"odt",dot:"odt",dotx:"odt",ott:"odt",rtf:"odt",
    xls:"ods",xlt:"ods",xltx:"ods",ots:"ods",
    ppt:"odp",pps:"odp",pot:"odp",ppsx:"odp",potx:"odp",otp:"odp",
  };
  let doc=null, kind, generation=0, listener, writing=false;
  const close=()=>{
    if(!doc) return;
    generation++;
    const current=doc;
    doc=null;
    listener=null;
    current.setModified(false);
    current.close(true);
  };
  function listen(model){
    const active=++generation;
    // A change can arrive during an export. Use an edit counter in Drive
    // and acknowledge only edits captured by that particular snapshot.
    listener=z.unoObject([css.util.XModifyListener, css.document.XDocumentEventListener, css.view.XSelectionChangeListener],{
      selectionChanged(){if(active===generation) report({type:"selection"});},
      modified(){
        if(active===generation && !writing && model.isModified()) report({type:"modified"});
      },
      documentEventOccured(e){
        if(active===generation && !writing && e.EventName==="OnSaveDone") report({type:"save"});
      },
      disposing(){
        if(active===generation) {
          generation++;
          doc=null;
          report({type:"closed"});
        }
      },
    });
    if(kind==="calc") model.getCurrentController().addSelectionChangeListener(listener);
    model.addModifyListener(listener);
    model.addDocumentEventListener(listener);
  }
  function load(ext,hidden,page,convert=false) {
    if(!Object.hasOwn(convert?imports:kinds,ext)) throw Error();
    const [type,service]=kinds[convert?imports[ext]:ext];
    kind=type;
    const model=desktop.loadComponentFromURL("file:///tmp/drive."+ext,"_blank",0,[
      prop("Hidden",hidden),prop("Silent",true),
      prop("MacroExecutionMode",short(css.document.MacroExecMode.NEVER_EXECUTE)),
      prop("UpdateDocMode",short(css.document.UpdateDocMode.NO_UPDATE)),
      prop("ReadOnly",hidden),prop("AsTemplate",false),
    ]);
    if(!model) throw Error();
    doc=model;
    if(!doc.supportsService("com.sun.star."+service)) {
      close();
      throw Error();
    }
    if(hidden) return;
    const ctrl=doc.getCurrentController();
    ctrl.getFrame().getContainerWindow().FullScreen=true;
    // Zero keeps the position saved in the file. Writer already starts on
    // its first page, and moving its cursor there would be redundant.
    if(page>(kind==="writer"?1:0)) {
      try {
        if(kind==="writer") ctrl.getViewCursor().jumpToPage(page);
        if(kind==="impress") ctrl.setCurrentPage(doc.getDrawPages().getByIndex(page-1));
        if(kind==="calc") ctrl.setActiveSheet(doc.getSheets().getByIndex(page-1));
      } catch { /* Page positions change during layout and pagination. */ }
    }
    // Finish deferred layout before announcing that input can begin.
    css.awt.Toolkit.create(z.getUnoComponentContext()).processEventsToIdle();
    listen(doc);
  }
  function pdf(){
    doc.storeToURL("file:///tmp/preview.pdf",[
      prop("FilterName",kind+"_pdf_Export"),prop("Overwrite",true)
    ]);
  }
  port.onmessage=({data:{id,op,ext,page}})=>{
    try {
      switch(op) {
        case "convert":
          // The original is read-only and never becomes the save target.
          try {
            load(ext,true,1,true);
            doc.storeToURL("file:///tmp/import."+imports[ext],[
              prop("FilterName",kind+"8"),prop("Overwrite",true)
            ]);
          } finally {close();}
          break;
        case "open": load(ext,false,page); break;
        case "render":
          try {load(ext,true,1); pdf();}
          finally {close();}
          break;
        case "pdf": pdf(); break;
        case "commit":
          // Input reaches Qt before its modification notices reach Drive.
          // Drain those events before Drive decides it has nothing to save.
          css.awt.Toolkit.create(z.getUnoComponentContext()).processEventsToIdle();
          if(kind==="calc"){
            // XStorable.store() only sees committed cell values.
            css.frame.DispatchHelper.create(z.getUnoComponentContext()).executeDispatch(
              doc.getCurrentController().getFrame(),".uno:AcceptFormula","",0,[]);
            css.awt.Toolkit.create(z.getUnoComponentContext()).processEventsToIdle();
          }
          break;
        case "save":
          writing=true;
          try {doc.store();}
          finally {writing=false;}
          break;
        case "close": close(); break;
        default: throw Error();
      }
      report({id,op,out:op==="convert"?imports[ext]:undefined});
    } catch {
      if(op==="open") {
        try {close();} catch { /* The loader already disposed the model. */ }
      }
      report({id,failed:true});
    }
  };
  report({type:"ready"});
});
