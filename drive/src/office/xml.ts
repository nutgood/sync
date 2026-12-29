// XML is data only. No parsed element, link, style or external reference
// from an Office file is inserted into Drive's DOM.
import type { Verdict } from "./values";

export const textNS="urn:oasis:names:tc:opendocument:xmlns:text:1.0";
export const officeNS="urn:oasis:names:tc:opendocument:xmlns:office:1.0";
export const tableNS="urn:oasis:names:tc:opendocument:xmlns:table:1.0";
export const drawNS="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0";
export type Line={
  text:string;
  role?:"heading"|"title"|"subtitle";
  bold?:boolean;
  italic?:boolean;
  tableCell?:Element;
  // Returns the stored form when it differs from what was typed.
  write?:(value:string)=>string|void;
};
export type Cell=Line & {col:number;numeric?:boolean;formula?:string;
  // Something else in the file repeats this cell as text, even if it is a year.
  literal?:boolean;
  check?:(value:string)=>Verdict|undefined};
export type Row={index:number;cells:Cell[]};
// The index counts every sheet or slide in the file, including hidden ones.
export type Page={title:string;lines:Line[];rows?:Row[];index?:number};
export const all=(el:Document|Element,tag:string,ns="*")=>Array.from(el.getElementsByTagNameNS(ns,tag));
export const first=(el:Document|Element,tag:string)=>el.getElementsByTagNameNS("*",tag)[0];
export const attr=(el:Element|undefined,name:string)=>el && Array.from(el.attributes).find(a=>a.localName===name)?.value;
export const create=(parent:Element,name:string,ns=parent.namespaceURI)=>{
  const prefix=ns ? parent.lookupPrefix(ns) : null;
  const node=parent.ownerDocument.createElementNS(ns,prefix?prefix+":"+name:name);
  parent.appendChild(node);
  return node;
};

export function parse(data:string){
  const doc=new DOMParser().parseFromString(data,"application/xml");
  if(first(doc,"parsererror") || doc.doctype) throw Error("A page in this document isn’t readable.");
  return doc;
}

// Read only the visible flow of a paragraph. The enclosing run or link is
// retained as an insertion point, so editing prose doesn't flatten styles.
type Segment={node:Text|Element;text:string};
const skipped=new Set(["annotation","annotation-end","note","tracked-changes","changed-region","deletion",
  "del","moveFrom","txbxContent","drawing","frame","object","notes","ruby-text","binary-data"]);
const protectedRuns=new Set(["fld","fldChar","instrText","fldSimple","ins","sdt","hyperlinkClick","content-control"]);
function embedded(p:Element,root:Element){
  for(let el=p.parentElement;el && el!==root;el=el.parentElement){
    if(skipped.has(el.localName) && !(el.namespaceURI===drawNS && el.localName==="frame" && root.localName==="page")) return true;
    if(el.localName==="p" || el.localName==="h") return true;
  }
  return false;
}
function readRuns(p:Element,word:boolean,odf:boolean){
  const runs:Segment[]=[];
  let editable=true;
  function visit(parent:Element){
    for(const child of parent.childNodes){
      if(child.nodeType===Node.TEXT_NODE && odf){
        runs.push({node:child as Text,text:child.textContent!});
        continue;
      }
      if(child.nodeType!==Node.ELEMENT_NODE) continue;
      const el=child as Element;
      const tag=el.localName;
      if(skipped.has(tag)){editable=false;continue;}
      if(odf){
        if(el.namespaceURI!==textNS){editable=false;continue;}
        if(tag==="s"){
          const count=Number(attr(el,"c")??1);
          // Never expand an untrusted repeat count without a bound.
          const valid=Number.isSafeInteger(count) && count>0 && count<=1024;
          if(!valid) editable=false;
          runs.push({node:el,text:" ".repeat(valid?count:1)});
        } else if(tag==="line-break" || tag==="tab"){
          runs.push({node:el,text:tag==="tab"?"\t":"\n"});
        } else {
          if(tag!=="span" && tag!=="a") editable=false;
          if(tag!=="p" && tag!=="h") visit(el);
        }
        continue;
      }
      if(el.namespaceURI!==p.namespaceURI || tag==="p" || tag.endsWith("Pr")) continue;
      if(protectedRuns.has(tag)) editable=false;
      if(tag==="t"){
        if(parent.localName!=="r" || (!word && first(parent,"t")!==el)) editable=false;
        runs.push({node:word?el:parent,text:el.textContent??""});
      } else if(tag==="br" || tag==="cr" || tag==="tab"){
        if(attr(el,"type")==="page" || attr(el,"type")==="column"){editable=false;continue;}
        runs.push({node:el,text:tag==="tab"?"\t":"\n"});
      } else visit(el);
    }
  }
  visit(p);
  return {runs,editable};
}

// Insert plain content using the same whitespace handling as a Quick edit.
export function appendOdfText(parent:Element,value:string){
  if (/[^\u0009\u000a\u000d\u0020-\ud7ff\ue000-\ufffd\u{10000}-\u{10ffff}]/u.test(value)) {
    throw Error("This document contains a character that cannot be saved in an ODT file.");
  }
  writeRun(parent,undefined,value,false,true);
}

function writeRun(p:Element,previous:Segment|undefined,value:string,word:boolean,odf:boolean){
  const anchor=previous?.node;
  const parent=anchor?.parentElement??p;
  const before=anchor??(!word && !odf ? first(p,"endParaRPr") : null);
  const doc=p.ownerDocument;
  function insert(tag:string,container=parent){
    const ns=odf?textNS:p.namespaceURI;
    const prefix=ns?p.lookupPrefix(ns):null;
    const el=doc.createElementNS(ns,prefix?prefix+":"+tag:tag);
    container.insertBefore(el,container===parent?before??null:null);
    return el;
  }
  if(odf){
    for(const chunk of value.split(/(\n|\t|^ +| +$| {2,})/)){
      if(!chunk) continue;
      if(chunk==="\n" || chunk==="\t") insert(chunk==="\n"?"line-break":"tab");
      else if(/^ +$/.test(chunk)){
        // Keep long user-entered whitespace within the same expansion
        // bound as document input. ODF collapses consecutive literal spaces.
        for(let left=chunk.length;left>0;left-=1024){
          const spaces=insert("s");
          if(left>1) spaces.setAttributeNS(textNS,"text:c",String(Math.min(1024,left)));
        }
      } else parent.insertBefore(doc.createTextNode(chunk),before??null);
    }
  } else if(word){
    const run=anchor?parent:insert("r");
    for(const chunk of value.split(/(\n|\t)/)){
      if(!chunk) continue;
      if(chunk==="\n" || chunk==="\t") insert(chunk==="\n"?"br":"tab",run);
      else {
        const el=insert("t",run);
        if(/^\s|\s$/.test(chunk)) el.setAttributeNS("http://www.w3.org/XML/1998/namespace","xml:space","preserve");
        el.textContent=chunk;
      }
    }
  } else {
    // DrawingML places line breaks between runs, before endParaRPr.
    const style=anchor?.nodeType===Node.ELEMENT_NODE ? first(anchor as Element,"rPr") : null;
    for(const chunk of value.split(/(\n)/)){
      if(!chunk) continue;
      const el=insert(chunk==="\n"?"br":"r");
      if(style) el.appendChild(style.cloneNode(true));
      if(chunk!=="\n") create(el,"t").textContent=chunk;
    }
  }
  anchor?.remove();
}

// Change only runs touched by the replacement, including an inserted break.
function replace(p:Element,nodes:Segment[],value:string,word:boolean,odf:boolean){
  if(!nodes.length){writeRun(p,undefined,value,word,odf);return;}
  const old=nodes.map(n=>n.text).join("");
  let start=0,end=0;
  while(start<Math.min(old.length,value.length) && old[start]===value[start]) start++;
  while(end<Math.min(old.length,value.length)-start && old[old.length-end-1]===value[value.length-end-1]) end++;
  if(start===old.length && start===value.length) return;
  if(start>0 && /[\ud800-\udbff]/.test(old[start-1])) start--;
  if(end>0 && /[\udc00-\udfff]/.test(old[old.length-end])) end--;
  let cursor=0,inserted=false;
  for(const node of nodes){
    const s=node.text;
    const next=cursor+s.length;
    if(next>=start && cursor<=old.length-end){
      const before=s.slice(0,Math.max(0,start-cursor));
      const after=s.slice(Math.max(0,old.length-end-cursor));
      const part=before+(inserted?"":value.slice(start,value.length-end))+after;
      if(part!==s) writeRun(p,node,part,word,odf);
      inserted=true;
    }
    cursor=next;
  }
}

export function paragraph(p:Element,word:boolean,odf:boolean):Line {
  let {runs,editable}=readRuns(p,word,odf);
  const text=runs.map(n=>n.text).join("");
  const style=odf?attr(p,"style-name"):attr(first(p,"pStyle"),"val");
  const heading=p.localName==="h"||/^heading/i.test(style??"");
  const role=heading?"heading":/^title/i.test(style??"")?"title":/^subtitle/i.test(style??"")?"subtitle":undefined;
  const write=editable ? (value:string)=>{
    replace(p,runs,value,word,odf);
    runs=readRuns(p,word,odf).runs;
  } : undefined;
  return {text,role,bold:!!first(p,"b"),italic:!!first(p,"i"),write};
}

export function documentPages(doc:Document,odf:boolean){
  const pages:Page[]=[];
  let count=0;
  function next(){
    count=0;
    const page:Page={title:"Page "+(pages.length+1),lines:[]};
    pages.push(page);
    return page;
  }
  let page=next();
  const root=first(doc,odf?"text":"body");
  if(!root) throw Error("This isn’t a word processing document.");
  for(const p of all(root,"*")){
    if((p.localName!=="p" && (!odf || p.localName!=="h")) || (odf && p.namespaceURI!==textNS)) continue;
    if(!odf && p.namespaceURI!==root.namespaceURI) continue;
    if(embedded(p,root)) continue;
    const line=paragraph(p,!odf,odf);
    const cell=p.parentElement;
    if(cell?.localName===(odf?"table-cell":"tc") && cell.parentElement?.localName===(odf?"table-row":"tr")){
      line.tableCell=cell;
    }
    for(let el=p.parentElement;el && el!==root;el=el.parentElement){
      if(protectedRuns.has(el.localName) || attr(el,"protected")==="true") line.write=undefined;
    }
    const sameRow=line.tableCell && line.tableCell.parentElement===page.lines.at(-1)?.tableCell?.parentElement;
    const n=sameRow?0:(Math.max(1,Math.ceil(line.text.length/88))+(line.role?1:0));
    if(count && (count+n>42 || first(p,"pageBreakBefore") || first(p,"lastRenderedPageBreak") || first(p,"soft-page-break"))) page=next();
    if(line.text || !first(p,"br")) {page.lines.push(line);count+=n;}
    if(all(p,"br").some(b=>attr(b,"type")==="page")) page=next();
  }
  if(pages.length>1 && !page.lines.length) pages.pop();
  return pages;
}

export function slide(slide:Element,n:number,odf:boolean):Page {
  const lines:Line[]=[];
  for(const p of all(slide,"p",odf?textNS:"*")){
    if(embedded(p,slide)) continue;
    const line=paragraph(p,false,odf);
    if(!lines.length) line.role="title";
    lines.push(line);
  }
  return {title:attr(slide,"name") || "Slide "+n,lines};
}
