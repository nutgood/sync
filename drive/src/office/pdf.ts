// Only local bytes enter PDF.js. Paint into a bounded canvas, without
// annotations, scripting, form controls, HTML or URL-based navigation.
import { getDocument, GlobalWorkerOptions, type PDFDocumentLoadingTask, type PDFDocumentProxy } from "pdfjs-dist";
import worker from "pdfjs-dist/build/pdf.worker.min.mjs?worker&url";

GlobalWorkerOptions.workerSrc=worker;
const pixels=6_000_000;

export async function openPdf(source:Blob) {
  const data=new Uint8Array(await source.arrayBuffer());
  const task=getDocument({
    data, useWorkerFetch:false, useWasm:false, enableXfa:false, maxImageSize:32_000_000,
    canvasMaxAreaInBytes:96*1024*1024, useSystemFonts:true, isOffscreenCanvasSupported:false,
  });
  try {
    const doc=await task.promise;
    return new Pages(task,doc);
  } catch {
    await task.destroy();
    throw Error("This PDF can’t be previewed. Download the original to open it locally.");
  }
}

export class Pages {
  constructor(private task:PDFDocumentLoadingTask,private doc:PDFDocumentProxy){}
  get count(){return this.doc.numPages;}
  async draw(canvas:HTMLCanvasElement,index:number,width:number,height:number,signal?:AbortSignal) {
    const page=await this.doc.getPage(index);
    signal?.throwIfAborted();
    const {width:w,height:h}=page.getViewport({scale:1});
    const scale=Math.min(width/w,height/h,Math.sqrt(pixels/w/h),8192/w,8192/h);
    if(!Number.isFinite(scale)||scale<=0) throw Error("This page has an invalid size.");
    const viewport=page.getViewport({scale});
    canvas.width=Math.max(1,Math.ceil(viewport.width));
    canvas.height=Math.max(1,Math.ceil(viewport.height));
    const render=page.render({canvas,viewport,annotationMode:0,background:"#fff"});
    const cancel=()=>render.cancel();
    signal?.addEventListener("abort",cancel,{once:true});
    try {await render.promise;}
    finally {
      signal?.removeEventListener("abort",cancel);
      page.cleanup();
    }
  }
  async text(limit=32_000){
    let text="";
    for(let i=1;i<=Math.min(this.count,80) && text.length<limit;i++){
      const page=await this.doc.getPage(i);
      const content=await page.getTextContent();
      for(const line of content.items) {
        if("str" in line) text+=line.str+(line.hasEOL?"\n":" ");
        if(text.length>=limit) break;
      }
      page.cleanup();
    }
    return text.slice(0,limit);
  }
  dispose(){void this.task.destroy().catch(()=>{});}
}
