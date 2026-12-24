// Parse books as data. Only these typed blocks reach Svelte. The reader never
// inserts XHTML into a document, follows an external link or runs book code.
import { SaxesParser } from "saxes";
import { picture } from "./packed";
import type { Archive } from "./zip";

type Element={name:string;attributes:Record<string,string>;children:(Element|string)[]};
type Section={path:string;label:string};
export type Book={title:string;author:string;sections:Section[]};
export type Run={text:string;bold?:boolean;italic?:boolean;code?:boolean;to?:string};
export type Block={tag:string;runs:Run[];image?:string;alt?:string;id?:string};
const invalid="This book could not be read. Download the original to open it with an EPUB app.";
const decoder=new TextDecoder("utf-8",{fatal:true});
const local=(name:string)=>name.slice(name.lastIndexOf(":")+1).toLowerCase();

async function xml(archive:Archive,path:string,life:AbortSignal,max=1024*1024){
  const bytes=await archive.extract(path,life,max);
  const root:Element={name:"",attributes:{},children:[]};
  const stack=[root];
  let count=0;
  try{
    const text=decoder.decode(await bytes.arrayBuffer());
    life.throwIfAborted();
    if(/<!ENTITY|<\?xml-stylesheet/i.test(text))throw Error(invalid);
    const parser=new SaxesParser({xmlns:false});
    Object.assign(parser.ENTITIES,{nbsp:"\u00a0",shy:"\u00ad",mdash:"—",ndash:"–",hellip:"…",
      lsquo:"‘",rsquo:"’",ldquo:"“",rdquo:"”",copy:"©",reg:"®",bull:"•"});
    parser.on("opentag",tag=>{
      if(++count>24_000 || stack.length>64)throw Error(invalid);
      const child={name:local(tag.name),attributes:tag.attributes,children:[]};
      stack.at(-1)!.children.push(child);
      stack.push(child);
    });
    parser.on("closetag",()=>{stack.pop();});
    const append=(s:string)=>{
      if(++count>48_000)throw Error(invalid);
      stack.at(-1)!.children.push(s);
    };
    parser.on("text",append);
    parser.on("cdata",append);
    parser.write(text).close();
  }catch{life.throwIfAborted();throw Error(invalid);}
  return root;
}

function* find(el:Element,name:string):Generator<Element>{
  for(const c of el.children)if(typeof c!=="string"){
    if(c.name===name)yield c;
    else yield* find(c,name);
  }
}
function first(el:Element,name:string):Element|undefined{
  return find(el,name).next().value;
}
function label(el:Element|undefined) {
  if(!el)return "";
  let text="";
  function collect(n:Element){
    for(const c of n.children){
      if(text.length>240)return;
      if(typeof c==="string")text+=c.slice(0,240);
      else collect(c);
    }
  }
  collect(el);
  return text.trim().replace(/\s+/g," ").slice(0,240);
}

// Resolve only internal references against the containing entry, including
// percent-encoded spaces. No scheme, authority or escaping the package root.
function resolve(from:string,href?:string){
  if(!href || /^(?:[a-z][a-z0-9+.\-]*:|\/)|[\\\0]/i.test(href))return;
  const rel=href.split(/[?#]/,1)[0];
  if(!rel)return from;
  const parts=from.split("/");
  parts.pop();
  for(const chunk of rel.split("/")){
    let decoded:string;
    try{decoded=decodeURIComponent(chunk);}catch{return;}
    if(!decoded || /[\\/\0]/.test(decoded))return;
    if(decoded===".")continue;
    if(decoded===".."){if(!parts.pop())return;}
    else parts.push(decoded);
  }
  return parts.join("/");
}

async function names(file:Archive,path:string,life:AbortSignal){
  const map=new Map<string,string>();
  try{
    const toc=await xml(file,path,life);
    const nav=Array.from(find(toc,"nav")).find(el=>
      (el.attributes["epub:type"]??"").split(/\s+/).includes("toc") || el.attributes.role==="doc-toc");
    const add=(href:string,title:string)=>{
      const link=resolve(path,href);
      if(link && title && !map.has(link))map.set(link,title);
    };
    if(nav){
      for(const a of find(nav,"a"))add(a.attributes.href,label(a));
    }else{
      for(const a of find(toc,"navpoint"))add(first(a,"content")?.attributes.src??"",label(first(a,"navlabel")));
    }
  }catch{life.throwIfAborted();} // Navigation is optional. The spine is authoritative.
  return map;
}

export async function openBook(archive:Archive,life:AbortSignal):Promise<Book>{
  const container=await xml(archive,"META-INF/container.xml",life,64*1024);
  const path=first(container,"rootfile")?.attributes["full-path"];
  if(!path)throw Error(invalid);
  const doc=await xml(archive,path,life);
  const manifest=first(doc,"manifest"), spine=first(doc,"spine");
  if(!manifest || !spine)throw Error(invalid);
  const files=new Map<string,string>();
  let nav:string|undefined;
  for(const {attributes:a} of find(manifest,"item")){
    const name=resolve(path,a.href);
    if(!a.id || !name || !archive.members.has(name))continue;
    files.set(a.id,name);
    if(a.properties?.split(/\s+/).includes("nav"))nav=name;
  }
  nav??=files.get(spine.attributes.toc);
  const titles=nav?await names(archive,nav,life):new Map<string,string>();
  const sections:Section[]=[];
  for(const ref of find(spine,"itemref")){
    const part=files.get(ref.attributes.idref);
    if(!part)continue;
    sections.push({path:part,label:titles.get(part)||part.split("/").at(-1)!.replace(/\.[^.]*$/,"").replaceAll("_"," ")});
    if(sections.length>3000)throw Error(invalid);
  }
  if(!sections.length)throw Error(invalid);
  return {title:label(first(doc,"title")),author:label(first(doc,"creator")),sections};
}

const flow=new Set("address article aside blockquote div dl dt dd figure figcaption footer h1 h2 h3 h4 h5 h6 header hr li main nav ol p pre section table tr ul".split(" "));
const ignore=new Set("script style link meta object embed frame iframe video audio source canvas noscript form input button template".split(" "));
const blocks=new Set("h1 h2 h3 h4 h5 h6 p li dt dd pre blockquote tr figcaption".split(" "));

export async function readChapter(file:Archive,path:string,life:AbortSignal):Promise<Block[]>{
  const doc=await xml(file,path,life,2*1024*1024);
  const body=first(doc,"body")??first(doc,"svg");
  if(!body)throw Error(invalid);
  const items:Block[]=[];
  let runs:Run[]=[];
  let tag="p",id:string|undefined;
  let left=16*1024*1024,images=0;
  function flush(){
    if(runs.some(r=>r.text.trim())){
      if(items.length>7000)throw Error(invalid);
      items.push({tag,runs,id});
      id=undefined;
    }
    runs=[];
  }
  function visit(n:Element,style:Omit<Run,"text">){
    const {name,attributes:a}=n;
    if(ignore.has(name) || Object.hasOwn(a,"hidden"))return;
    if(name==="img" || name==="image"){
      const href=resolve(path,a.src||a.href||a["xlink:href"]);
      const size=href && picture(href)?file.members.get(href)?.size:undefined;
      const alt=a.alt||a.title||"";
      if(href && size && size<=left && size<=8*1024*1024 && images<16){
        flush();items.push({tag:"img",image:href,alt,id,runs:[]});id=undefined;left-=size;images++;
      }else if(alt)runs.push({text:alt,italic:true});
      return;
    }
    const separate=flow.has(name);
    const previous=tag;
    if(separate){
      flush();
      if(blocks.has(name) && !(name==="p" && tag!=="p"))tag=name;
    }
    if(!id && a.id && a.id.length<256)id=a.id;
    if(name==="br")runs.push({text:"\n"});
    if(name==="td" || name==="th")runs.push({text:"   "});
    const next={...style};
    if(name==="strong"||name==="b"||name==="th")next.bold=true;
    if(name==="em"||name==="i")next.italic=true;
    if(name==="code"||name==="kbd")next.code=true;
    if(name==="a" && a.href && a.href.length<2048){
      const subject=resolve(path,a.href);
      if(subject)next.to=subject+(a.href.includes("#")?"#"+a.href.split("#")[1]:"");
    }
    for(const c of n.children){
      if(typeof c==="string")runs.push({...next,text:tag==="pre"?c:c.replace(/[ \t\r\n]+/g," ")});
      else visit(c,next);
    }
    if(separate){flush();tag=previous;}
  }
  visit(body,{});
  flush();
  if(!items.length)throw Error("This section has no readable content. Try the next section.");
  return items;
}
