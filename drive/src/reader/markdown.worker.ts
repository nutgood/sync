// Parse away from the Drive UI. Return data only. The Svelte renderer never
// accepts HTML, styles, scripts, embedded images or a parser-generated DOM.
import { lexer, walkTokens, type Token } from "marked";

const worker=self as unknown as DedicatedWorkerGlobalScope;
worker.onmessage=({data}:{data:string})=>{
  try{
    const tokens=lexer(data,{gfm:true});
    let count=0,characters=0;
    walkTokens(tokens,(t:Token)=>{
      characters+=t.raw.length;
      if(++count>12_000 || characters>3_000_000) throw Error();
    });
    worker.postMessage(tokens);
  } catch {worker.postMessage(null);}
};
// The parser's time budget starts once the script has loaded.
worker.postMessage("ready");
