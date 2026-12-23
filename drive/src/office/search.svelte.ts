import { untrack } from "svelte";
import type { Bridge } from "../bridge";
import type { Item } from "../types";
import { key, readCover } from "./covers";
import { supported } from "./formats";

import { normalize, PreviewIndex } from "./preview-index";
export { normalize };
const step=64;

// The search term never crosses the device boundary. Read only small,
// signed preview objects, never the Office files themselves. An explicit
// next batch keeps a broad search from fetching an entire remote archive.
export class Search {
  private budget=$state(step);
  private found=$state.raw(new Set<string>());
  private index=new PreviewIndex();
  progress=$state("");
  remaining=$state(0);

  constructor(bridge:Bridge,query:()=>string,files:()=>Item[]|undefined){
    const phrase=$derived(normalize(query().trim()));
    $effect(()=>{
      void phrase;
      this.budget=step;
    });
    $effect(()=>{
      const q=phrase;
      const entries=q.length>=2 ? files()?.filter(f=>supported(f)&&f.version) : undefined;
      const limit=this.budget;
      this.progress="";
      this.remaining=0;
      const {batch,hits,searched,remaining}=this.index.page(q,entries??[],key,limit);
      this.found=new Set(hits);
      if(!entries?.length) return;
      const controller=new AbortController();
      const {signal}=controller;
      const run=async()=>{
        let examined=searched,failed=0;
        for(const item of batch){
          if(signal.aborted) return;
          this.progress="Searching inside documents…";
          let preview;
          try {preview=await readCover(bridge,item,signal);}
          catch {
            if(signal.aborted) return;
            this.index.failed();
            failed++;
            continue;
          }
          if(signal.aborted) return;
          const matched=this.index.record(key(item),preview?.text);
          if(matched!==null) examined++;
          if(matched){
            hits.add(key(item));
            this.found=new Set(hits);
          }
        }
        if(signal.aborted) return;
        this.remaining=remaining+failed;
        this.progress=failed ? "Some document previews couldn’t be read. Search more to retry." :
          examined===0 ? "No searchable document previews yet" :
          "Searched "+examined+" document preview"+(examined>1?"s":"")+" on this device";
      };
      const timer=setTimeout(()=>untrack(()=>void run()),220);
      return ()=>{clearTimeout(timer);controller.abort();};
    });
  }
  matches(file:Item){return this.found.has(key(file));}
  more(){this.budget+=step;}
}
