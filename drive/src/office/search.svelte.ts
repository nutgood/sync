import { untrack } from "svelte";
import type { Bridge } from "../bridge";
import type { Item } from "../types";
import { key, readCover } from "./covers";
import { supported } from "./formats";

export const normalize=(s:string)=>s.normalize().toLocaleLowerCase();
const step=64;

// The search term never crosses the device boundary. Read only small,
// signed preview objects, never the Office files themselves. An explicit
// next batch keeps a broad search from fetching an entire remote archive.
export class Search {
  private budget=$state(step);
  private found=$state.raw(new Set<string>());
  private index=new Map<string,string>();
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
      const results=new Set<string>();
      if(!entries?.length){this.found=results;return;}
      const pending:Item[]=[];
      for(const item of entries){
        const k=key(item);
        const text=this.index.get(k);
        if(text===undefined) pending.push(item);
        else if(text.includes(q)) results.add(k);
      }
      this.found=new Set(results);
      const controller=new AbortController();
      const {signal}=controller;
      const run=async()=>{
        let examined=entries.length-pending.length;
        const batch=pending.slice(0,limit);
        for(const item of batch){
          if(signal.aborted) return;
          this.progress="Searching inside documents…";
          const preview=await readCover(bridge,item,signal).catch(()=>undefined);
          if(signal.aborted) return;
          if(!preview) continue;
          const text=normalize(preview.text);
          if(this.index.size>=512) this.index.delete(this.index.keys().next().value!);
          this.index.set(key(item),text);
          examined++;
          if(text.includes(q)){
            results.add(key(item));
            this.found=new Set(results);
          }
        }
        if(signal.aborted) return;
        this.remaining=pending.length-batch.length;
        this.progress=examined===0 ? "No searchable document previews yet" :
          "Searched "+examined+" document preview"+(examined>1?"s":"")+" on this device";
      };
      const timer=setTimeout(()=>untrack(()=>void run()),220);
      return ()=>{clearTimeout(timer);controller.abort();};
    });
  }
  matches(file:Item){return this.found.has(key(file));}
  more(){this.budget+=step;}
}
