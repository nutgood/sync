// Only local bytes enter PDF.js. Paint into a bounded canvas, without
// annotations, scripting, form controls, HTML or URL-based navigation.
import { getDocument, GlobalWorkerOptions, PDFDataRangeTransport, type PDFDocumentProxy } from "pdfjs-dist";
import worker from "pdfjs-dist/build/pdf.worker.min.mjs?worker&url";
import { previewRange } from "../preview-range";
import { assetError } from "../release";

GlobalWorkerOptions.workerSrc=worker;
const pixels=6_000_000;

// PDF.js never starts a worker again after its script once failed to load.
let started:Promise<void>|undefined;
function startable() {
  return started??=fetch(worker,{redirect:"error"}).then(async r=>{
    if(!r.ok) throw Error();
    await r.arrayBuffer();
  }).catch(async()=>{started=undefined;throw await assetError();});
}

const chunk=256*1024;
type Read=(start:number,end:number,signal:AbortSignal)=>Promise<Blob>;
// With hold, a failed read waits for a retry instead of closing the document.
// Only a visible reader can offer one. Background jobs must fail instead.
export type RangeSource={size:number;read:Read;signal:AbortSignal;hold?:boolean};

class Ranges extends PDFDataRangeTransport {
  private life=new AbortController();
  private held:[number,number][]=[];
  private watchers=new Set<(stalled:boolean)=>void>();
  hold=false;
  failed?:()=>void;
  constructor(private source:RangeSource, first:Uint8Array) {
    super(source.size,first);
  }
  override abort() {
    this.life.abort();
    this.held=[];
    this.watchers.clear();
  }
  watch(fn:(stalled:boolean)=>void) {
    this.watchers.add(fn);
    fn(!!this.held.length);
    return ()=>{this.watchers.delete(fn);};
  }
  retry=()=>{
    if(!this.held.length) return;
    const waiting=this.held;
    this.held=[];
    this.notify();
    for(const [begin,end] of waiting) this.requestDataRange(begin,end);
  };
  private notify() { for(const fn of this.watchers) fn(!!this.held.length); }
  override requestDataRange(begin:number,end:number) {
    const signal=this.life.signal;
    if(signal.aborted) return;
    void this.read(begin,end).then(data=>{
      if(signal.aborted) return;
      this.onDataRange(begin,data);
      this.retry();
    }).catch(()=>{
      if(signal.aborted) return;
      if(!this.hold) { this.failed?.(); return; }
      this.held.push([begin,end]);
      this.notify();
    });
  }
  private async read(begin:number,end:number) {
    if(!Number.isSafeInteger(begin)||!Number.isSafeInteger(end)||begin<0||end>this.length||begin>=end)
      throw Error("Invalid PDF range");
    // PDF.js can merge adjacent range requests for a page containing a
    // large image. Bound individual reads even for a merged request.
    const bytes=new Uint8Array(end-begin);
    const {signal}=this.life;
    for(let offset=begin;offset<end;){
      signal.throwIfAborted();
      const limit=Math.min(offset+4*1024*1024,end);
      const piece=await previewRange(()=>this.source.read(offset,limit,signal),limit-offset,signal);
      bytes.set(new Uint8Array(await piece.arrayBuffer()),offset-begin);
      offset=limit;
    }
    return bytes;
  }
}

export async function openPdf(source:Blob|RangeSource) {
  const file=source instanceof Blob?undefined:source;
  const first=source instanceof Blob?source:await previewRange(
    ()=>source.read(0,Math.min(chunk,source.size),source.signal),Math.min(chunk,source.size),source.signal);
  const bytes=new Uint8Array(await first.arrayBuffer());
  file?.signal.throwIfAborted();
  if(file && bytes.length!==Math.min(chunk,file.size)) throw Error("The PDF changed. Reopen it to continue.");
  await startable();
  file?.signal.throwIfAborted();
  const range=file?new Ranges(file,bytes):undefined;
  const task=getDocument({
    ...(range?{range,rangeChunkSize:chunk,disableAutoFetch:true,disableStream:true}:{data:bytes}),
    useWorkerFetch:false, useWasm:false, enableXfa:false, maxImageSize:32_000_000,
    canvasMaxAreaInBytes:96*1024*1024, useSystemFonts:true, isOffscreenCanvasSupported:false,
  });
  let closed=false, unreachable=false;
  const dispose=()=>{
    if(closed) return;
    closed=true;
    file?.signal.removeEventListener("abort",dispose);
    if(range) removeEventListener("online",range.retry);
    range?.abort();
    void task.destroy().catch(()=>{});
  };
  if(range) range.failed=()=>{unreachable=true;dispose();};
  file?.signal.addEventListener("abort",dispose,{once:true});
  try {
    const doc=await task.promise;
    if(range && file?.hold) {
      range.hold=true;
      addEventListener("online",range.retry);
    }
    return new Pages(doc,dispose,range);
  } catch {
    dispose();
    if(unreachable) throw Error("This PDF couldn’t be loaded. Check your connection and open it again.");
    throw Error("This PDF can’t be previewed. Download the original to open it locally.");
  }
}

export class Pages {
  constructor(private doc:PDFDocumentProxy,readonly dispose:()=>void,private range?:Ranges){}
  get ranged(){return !!this.range;}
  // Tells a reader when pages wait for bytes that couldn't be loaded.
  watch(fn:(stalled:boolean)=>void){return this.range?.watch(fn) ?? (()=>{});}
  retry(){this.range?.retry();}
  get count(){return this.doc.numPages;}
  async draw(canvas:HTMLCanvasElement,index:number,width:number,height:number,signal?:AbortSignal,turn=0) {
    const page=await this.doc.getPage(index);
    signal?.throwIfAborted();
    const rotation=(page.rotate+turn)%360;
    const {width:w,height:h}=page.getViewport({scale:1,rotation});
    const scale=Math.min(width/w,height/h,Math.sqrt(pixels/w/h),8192/w,8192/h);
    if(!Number.isFinite(scale)||scale<=0) throw Error("This page has an invalid size.");
    const viewport=page.getViewport({scale,rotation});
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
  async pageText(index:number,limit=256_000) {
    const page=await this.doc.getPage(index);
    let text="";
    try {
      const content=await page.getTextContent();
      for(const line of content.items) {
        if("str" in line) text+=line.str+(line.hasEOL?"\n":" ");
        if(text.length>=limit) break;
      }
      return text.slice(0,limit).trim();
    } finally {page.cleanup();}
  }
  async text(limit=32_000){
    let text="";
    // A thumbnail should not silently prefetch the rest of a large PDF.
    const pages=this.ranged?1:Math.min(this.count,80);
    for(let i=1;i<=pages && text.length<limit;i++) text+=await this.pageText(i,limit-text.length)+"\n";
    return text.slice(0,limit);
  }
}
