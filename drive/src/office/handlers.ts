import type { Item } from "../types";
import { Basic } from "./basic";
import { type Cover, coverOfBasic, coverOfPdf } from "./covers";
import { extension, importFormat, isPdf } from "./formats";
import { load } from "../release";
import type { Pages } from "./pdf";
import type { Runtime } from "./runtime.svelte";

export interface Preview {dispose():void}
export type Editor={
  commit?:()=>Promise<void>;
  checkpoint?:()=>{base:Blob;parts:Record<string,string>};
  snapshot(parts?:Record<string,string>):Promise<Blob>;
  close():Promise<void>;
  exportPdf?:()=>Promise<Blob>;
};
export type EditOptions={runtime:Runtime;page:number;full:boolean};

// Implementations receive local bytes, never credentials or a server URL.
// The workspace owns locking, draft recovery, versions and publication.
export interface FileHandler<T extends Preview> {
  supports(file:Item):boolean;
  preview(file:Item,source:Blob):Promise<T>;
  thumbnail(view:T):Promise<Cover>;
  open?(file:Item,source:Blob,view:T,options:EditOptions):Promise<Editor>;
  export?(file:Item,source:Blob,view:T,runtime:Runtime):Promise<Blob>;
}

export const office:FileHandler<Basic>={
  supports:file=>!!(extension(file)||importFormat(file)),
  preview:(file,source)=>new Basic(extension(file)!).load(source),
  thumbnail:coverOfBasic,
  async open(file,source,view,{runtime,full,page}){
    if(view.readonly) throw Error("This file is read-only.");
    if(full){
      await runtime.open(source,extension(file)!,page);
      return {
        commit:()=>runtime.commit(),
        snapshot:()=>runtime.snapshot(), close:()=>runtime.close(), exportPdf:()=>runtime.exportPdf(),
      };
    }
    if(!view.editable) throw Error("Use the full editor to change this file.");
    return {
      checkpoint:()=>({base:source,parts:view.parts()}),
      snapshot:parts=>view.snapshot(parts), async close(){},
    };
  },
  async export(file,source,view,runtime){
    if(view.readonly) throw Error("This document is restricted to text preview.");
    return runtime.render(source,extension(file)!);
  },
};
export const pdf:FileHandler<Pages>={
  supports:isPdf,
  async preview(_file,blob){return (await load(()=>import("./pdf"))).openPdf(blob);},
  thumbnail:coverOfPdf,
};
const handlers=[office,pdf];
export function handlerFor(file:Item){
  const handler=handlers.find(h=>h.supports(file));
  if(!handler) throw Error("There isn’t a viewer for this file.");
  return handler;
}
