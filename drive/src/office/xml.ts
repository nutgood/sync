// XML is data only. No parsed element, link, style or external reference
// from an Office file is inserted into Drive's DOM.
export const textNS="urn:oasis:names:tc:opendocument:xmlns:text:1.0";
export const officeNS="urn:oasis:names:tc:opendocument:xmlns:office:1.0";
export const tableNS="urn:oasis:names:tc:opendocument:xmlns:table:1.0";
export const drawNS="urn:oasis:names:tc:opendocument:xmlns:drawing:1.0";
export type Line={
  text:string;
  role?:"heading"|"title"|"subtitle";
  bold?:boolean;
  italic?:boolean;
  write?:(value:string)=>void;
};
export type Cell=Line & {col:number;numeric?:boolean;formula?:string};
export type Row={index:number;cells:Cell[]};
export type Page={title:string;lines:Line[];rows?:Row[]};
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

// Retain unmodified text runs, hyperlinks and formatting around the
// edited substring. Write only text nodes. Never interpret input as XML.
function replace(nodes:Text[],value:string,word:boolean){
  const old=nodes.map(n=>n.data).join("");
  let start=0,end=0;
  while(start<Math.min(old.length,value.length) && old[start]===value[start]) start++;
  while(end<Math.min(old.length,value.length)-start && old[old.length-end-1]===value[value.length-end-1]) end++;
  if(start===old.length && start===value.length) return;
  // Don't split a UTF-16 surrogate pair across different XML elements.
  if(start>0 && /[\ud800-\udbff]/.test(old[start-1])) start--;
  if(end>0 && /[\udc00-\udfff]/.test(old[old.length-end])) end--;
  let cursor=0,inserted=false;
  for(const node of nodes){
    const s=node.data;
    const next=cursor+s.length;
    if(next>=start && cursor<=old.length-end){
      const before=s.slice(0,Math.max(0,start-cursor));
      const after=s.slice(Math.max(0,old.length-end-cursor));
      node.data=before+(inserted?"":value.slice(start,value.length-end))+after;
      if(word && /^\s|\s$/.test(node.data)) node.parentElement?.setAttributeNS("http://www.w3.org/XML/1998/namespace","xml:space","preserve");
      inserted=true;
    }
    cursor=next;
  }
}

export function paragraph(p:Element,word:boolean,odf:boolean):Line {
  const nodes:Text[]=[];
  if(odf) {
    const tree=p.ownerDocument.createTreeWalker(p,NodeFilter.SHOW_TEXT);
    while(tree.nextNode()) nodes.push(tree.currentNode as Text);
  } else {
    for(const t of all(p,"t",p.namespaceURI??"*")){
      if(t.closest("*|p")!==p) continue;
      if(t.firstChild?.nodeType===Node.TEXT_NODE) nodes.push(t.firstChild as Text);
    }
  }
  const text=nodes.map(n=>n.data).join("");
  const style=odf?attr(p,"style-name"):attr(first(p,"pStyle"),"val");
  const heading=p.localName==="h"||/^heading/i.test(style??"");
  const role=heading?"heading":/^title/i.test(style??"")?"title":/^subtitle/i.test(style??"")?"subtitle":undefined;
  const breaks=odf ? ["tab","line-break","s"] : ["br","tab","fldChar","instrText"];
  const mixed=breaks.some(k=>first(p,k));
  // Explicit breaks, fields, and protected form content stay read-only.
  const edit=mixed ? undefined : (value:string)=>{
    if(!nodes.length) {
      const parent=odf?p:create(create(p,"r"),"t");
      const blank=p.ownerDocument.createTextNode("");
      parent.appendChild(blank);
      nodes.push(blank);
    }
    replace(nodes,value,word);
  };
  return {text,role,bold:!!first(p,"b"),italic:!!first(p,"i"),write:edit};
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
    const line=paragraph(p,!odf,odf);
    const n=Math.max(1,Math.ceil(line.text.length/88))+(line.role?1:0);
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
    const line=paragraph(p,false,odf);
    if(!lines.length) line.role="title";
    lines.push(line);
  }
  return {title:attr(slide,"name") || "Slide "+n,lines};
}
