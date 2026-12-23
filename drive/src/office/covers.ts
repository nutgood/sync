import { SvelteMap } from "svelte/reactivity";
import type { Bridge } from "../bridge";
import { target } from "../model";
import type { Item } from "../types";
import type { Basic } from "./basic";
import type { Pages } from "./pdf";

export type Cover={text:string;pages:number;exact:boolean;image:Blob};
export const key=(file:Item)=>{
  const {space,node}=target(file);
  return space+":"+node+":"+file.version;
};
const recent=new WeakMap<Bridge,SvelteMap<string,Cover>>();
export function cache(bridge:Bridge) {
  let s=recent.get(bridge);
  if(!s) {s=new SvelteMap();recent.set(bridge,s);}
  return s;
}
function keep(bridge:Bridge,item:Item,entry:Cover){
  const s=cache(bridge);
  if(s.size>=100) s.delete(s.keys().next().value!);
  s.set(key(item),entry);
  return entry;
}

export async function readCover(bridge:Bridge,file:Item,signal?:AbortSignal,refresh=false){
  const prev=cache(bridge).get(key(file));
  if(!file.version || (prev && (!refresh || prev.exact))) return prev;
  const blob=await bridge.readPreview({...target(file),version:file.version,part:"cover"},signal);
  if(!blob || blob.size<10 || blob.size>192*1024) return prev;
  const size=new DataView(await blob.slice(0,4).arrayBuffer()).getUint32(0);
  if(size>136*1024 || size>blob.size-8) return prev;
  const {text,pages,exact}=JSON.parse(await blob.slice(4,4+size).text());
  if(typeof text!=="string" || text.length>32_000 || typeof exact!=="boolean" || !Number.isInteger(pages) || pages<1 || pages>1_000_000) return prev;
  const image=blob.slice(4+size,blob.size,"image/jpeg");
  if(new DataView(await image.slice(0,2).arrayBuffer()).getUint16(0)!==0xffd8) return prev;
  signal?.throwIfAborted();
  if(!exact && cache(bridge).get(key(file))?.exact) return cache(bridge).get(key(file));
  return keep(bridge,file,{text,pages,exact,image});
}

export async function saveCover(bridge:Bridge,item:Item,cover:Cover,shared:boolean) {
  if(!item.version) return;
  if(!cover.exact && cache(bridge).get(key(item))?.exact) return;
  keep(bridge,item,cover);
  if(!shared) return;
  const {image,text,pages,exact}=cover;
  const data=new TextEncoder().encode(JSON.stringify({text,pages,exact}));
  const header=new ArrayBuffer(4);
  new DataView(header).setUint32(0,data.byteLength);
  const bytes=new Blob([header,data,image]);
  if(bytes.size<=192*1024) await bridge.call("publishPreview",{...target(item),version:item.version,part:"cover"},bytes);
}

const jpeg=(canvas:HTMLCanvasElement)=>new Promise<Blob>((done,fail)=>canvas.toBlob(b=>b?done(b):fail(Error("Thumbnail unavailable.")),"image/jpeg",.82));
export async function coverOfPdf(pdf:Pages,source?:Basic):Promise<Cover> {
  const canvas=document.createElement("canvas");
  try {
    await pdf.draw(canvas,1,760,960);
    return {pages:pdf.count,exact:true,text:source?.text||await pdf.text(),image:await jpeg(canvas)};
  } finally {canvas.width=0;}
}

export async function coverOfBasic(doc:Basic):Promise<Cover> {
  const page=doc.pages[0];
  const slide=doc.kind==="presentation";
  const sheet=!!page.rows;
  const canvas=document.createElement("canvas");
  canvas.width=640;
  canvas.height=slide?360:sheet?456:808;
  const ctx=canvas.getContext("2d")!;
  ctx.fillStyle="white";
  ctx.fillRect(0,0,canvas.width,canvas.height);
  if(page.rows){
    ctx.font="17px sans-serif";
    for(const [index,row] of page.rows.slice(0,13).entries()){
      const y=index*36;
      for(let col=0;col<4;col++){
        const cell=row.cells.find(c=>c.col===col);
        ctx.fillStyle=index===0?"#e4f2eb":index%2?"#fff":"#f5f9f7";
        ctx.fillRect(col*160,y,159,35);
        ctx.fillStyle="#174e3a";
        ctx.fillText(cell?.text.slice(0,16)??"",col*160+12,y+24,136);
      }
    }
  } else {
    let y=slide?122:40;
    for(const line of page.lines) {
      const big=line.role==="title" || line.role==="heading";
      const size=slide?(big?34:20):big?25:16;
      ctx.font=(big||line.bold?"bold ":"")+size+"px sans-serif";
      ctx.fillStyle=big?"#193760":"#253653";
      let current="";
      for(const word of line.text.slice(0,1800).split(/\s+/)){
        if(current && ctx.measureText(current+word).width>545){
          ctx.fillText(current,42,y+=size*1.38,556);
          current="";
        }
        current+=word+" ";
      }
      ctx.fillText(current,42,y+=size*1.38,556);
      y+=big?14:8;
      if(y>canvas.height) break;
    }
  }
  const image=await jpeg(canvas);
  canvas.width=0;
  return {pages:doc.pages.length,text:doc.text,exact:false,image};
}
