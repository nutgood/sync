import {inflateSync,strFromU8} from "fflate";

type Source={name:string;path:string;body:string;line:number};
declare const __RUST_SOURCES__:{index:Record<string,[string,number][]>;data:string};
const {index,data}=__RUST_SOURCES__;
export const hasSource=(topic:string)=>Object.hasOwn(index,topic);

let snippets:Source[];
export function examples(topic:string){
  snippets??=JSON.parse(strFromU8(inflateSync(Uint8Array.from(atob(data),c=>c.charCodeAt(0)))));
  return (index[topic]??[]).map(([role,id])=>({...snippets[id],role}));
}

// An optional colour hint for plain text. Svelte escapes every fragment.
// This is neither a Rust parser nor an HTML generator.
export function tokens(line:string){
  return line.split(/(\/\/.*|b?"(?:\\.|[^"\\])*"|\b(?:fn|async|pub|struct|impl|if|else|let|mut|return|move|match|for|in|await|where|as|use|self|crate|super|true|false|loop|break|continue|const|type)\b|\b[A-Z]\w*)/g)
    .map((text,i)=>({text,style:i%2===0?"":text.startsWith("//")?"comment":text.includes('"')?"literal":/^[A-Z]/.test(text)?"name":"kw"}));
}
