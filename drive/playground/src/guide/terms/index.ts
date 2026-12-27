import {basics} from "./basics.ts";
import {accessTerms} from "./access.ts";
import {logs} from "./log.ts";
import {storageTerms} from "./storage.ts";
import {appTerms} from "./apps.ts";
import {privacy} from "./privacy.ts";

const normalize=(s:string)=>s.toLowerCase().replace(/[^a-z0-9]/g,"");
const topics=[...basics,...logs,...privacy,...storageTerms,...accessTerms,...appTerms];
export const terms=topics.flatMap(section=>section.terms.map(t=>{
  const names=[t.name,...t.also.split(" · "),t.table??""].map(normalize);
  return {...t,group:section.title,names,text:normalize(section.title+" "+t.example+" "+t.detail)};
}));
export const named=new Map(terms.map(t=>[t.name,t]));
export type Definition=typeof terms[number];

export function findTerms(q:string,lesson?:string){
  const word=normalize(q);
  if(!word)return lesson?terms.filter(t=>t.lesson===lesson):terms;
  // A short symbol like DK, FK or h should beat incidental matches in
  // everyday words. A group name also finds all the terms in the group.
  return terms.map(t=>({t,score:
    t.names[0]===word?5:
    t.names.includes(word)?4:
    t.names.some(n=>n.startsWith(word))?3:
    t.names.some(n=>n.includes(word))?2:
    word.length>2&&t.text.includes(word)?1:0
  })).filter(row=>row.score).sort((a,b)=>b.score-a.score).map(row=>row.t);
}
