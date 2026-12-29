// Keep inflation, integrity checks and re-compression off the UI thread. Never
// extract a user path to disk or run any package-provided script.
import { unzipSync, zipSync, strToU8, type Unzipped, type Zippable } from "fflate";
import { maxFile, formats, type Extension } from "./formats";
import { crc32 } from "../reader/crc";

const scope=self as unknown as DedicatedWorkerGlobalScope;
const xml=/^(word\/document|xl\/(workbook|sharedStrings|worksheets\/sheet[0-9]+|tables\/[^/]+)|ppt\/(presentation|slides\/slide[0-9]+)|content)\.xml$|^(xl\/_rels\/workbook|xl\/worksheets\/_rels\/sheet[0-9]+|ppt\/_rels\/presentation)\.xml\.rels$/;
const unsupported="Drive can’t open this package. Download the original to use a desktop editor.";
const large="This file is too complex for the browser editor. Download it to open it on your device.";
const decoder=new TextDecoder("utf-8",{fatal:true});
const names=new Set<string>();
let files:Unzipped;
let type:string;
let readonly=false;

// Check the actual bytes against the central directory before ever
// writing a package back. This also catches truncated entries.
function verify(data:Uint8Array,entries:Unzipped){
  const view=new DataView(data.buffer,data.byteOffset,data.byteLength);
  const u16=(off:number)=>view.getUint16(off,true);
  const u32=(off:number)=>view.getUint32(off,true);
  let end=data.length-22;
  while(end>=0 && u32(end)!==0x06054b50) end--;
  if(end<0 || u16(end+8)!==names.size || u16(end+10)!==names.size || u16(end+4) || u16(end+6)) throw Error(unsupported);
  let offset=u32(end+16);
  for(const path of names){
    if(u32(offset)!==0x02014b50 || u16(offset+8)&1) throw Error(unsupported);
    const local=u32(offset+42);
    const start=local+30;
    if(u32(local)!==0x04034b50 || u16(local+6)&1 || u16(local+8)!==u16(offset+10) ||
      decoder.decode(data.subarray(start,start+u16(local+26)))!==path) throw Error(unsupported);
    const bytes=entries[path];
    if(bytes.length!==u32(offset+24)) throw Error(unsupported);
    if(crc32(bytes)!==u32(offset+16)) throw Error("A file in this document failed its integrity check.");
    offset+=46+u16(offset+28)+u16(offset+30)+u16(offset+32);
  }
}

async function open(blob:Blob, ext:Extension,template=false) {
  if(blob.size>maxFile) throw Error(large);
  const raw=new Uint8Array(await blob.arrayBuffer());
  type=formats[ext].mime+(template?"-template":"");
  let bytes=0;
  files=unzipSync(raw,{filter:entry=>{
    const path=entry.name;
    if(path.length>1024 || path.startsWith("/") || /[\\\0]/.test(path) ||
       path.split("/").some(v=>v==="." || v==="..") || names.has(path)) throw Error(unsupported);
    names.add(path);
    bytes+=entry.originalSize;
    if(names.size>6000 || entry.originalSize>maxFile || bytes>192*1024*1024) throw Error(large);
    if(entry.compression===0 && entry.size!==entry.originalSize) throw Error(unsupported);
    if(/(^|\/)(vbaproject\.bin|activex|basic|scripts|_xmlsignatures|documentsignatures\.xml|macrosignatures\.xml)(\/|$)/i.test(path)) readonly=true;
    return true;
  }});
  verify(raw,files);
  const parts:Record<string,string>=Object.create(null);
  const odf=ext.startsWith("o");
  const main=odf?"content.xml":ext==="docx"?"word/document.xml":ext==="xlsx"?"xl/workbook.xml":"ppt/presentation.xml";
  if(!files[main] || (odf && decoder.decode(files.mimetype??new Uint8Array()).trim()!==type) ||
    (!odf && !files["[Content_Types].xml"])) throw Error(unsupported);
  let length=0;
  for(const path of names) {
    if(!/\.(xml|rels)$/i.test(path)) continue;
    const source=decoder.decode(files[path]);
    if(/<!DOCTYPE|<!ENTITY|<\?xml-stylesheet|\0/i.test(source)) throw Error(unsupported);
    if(/(?:macroEnabled|vbaProject|:encryption-data|:scripts\b[^>]*[^/]>[^<]*<[^/]|:protection-key=|<(?:\w+:)?(?:documentProtection|sheetProtection|workbookProtection)\b(?=[^>]*=))/i.test(source)) readonly=true;
    if(xml.test(path)){
      length+=source.length;
      if(length<=10*1024*1024 && source.length<=6*1024*1024) parts[path]=source;
    }
  }
  // Undefined when there are too many styles to read, empty without any.
  const sheet=ext==="xlsx"?files["xl/styles.xml"]:ext==="ods"?files["styles.xml"]:undefined;
  const styles=!sheet?"":sheet.length<=4*1024*1024?decoder.decode(sheet):undefined;
  return {parts,styles,readonly,limited:length>10*1024*1024 || !parts[main]};
}

function save(changes:Record<string,string>){
  if(!files || readonly) throw Error(unsupported);
  const entries:Zippable=Object.create(null);
  // The ODF media type must be the first entry, without compression.
  if(files.mimetype) entries.mimetype=[files.mimetype,{level:0}];
  for(const name of names){
    if(name==="mimetype") continue;
    if(xml.test(name) && Object.hasOwn(changes,name)) files[name]=strToU8(changes[name]);
    // Recompressing embedded photos or audio on each save is expensive
    // and usually makes these already compressed formats slightly larger.
    entries[name]=/\.(?:jpe?g|png|webp|gif|avif|mp[34]|mov|m4a|ogg|webm|zip)$/i.test(name)
      ? [files[name],{level:0}] : files[name];
  }
  const bytes=zipSync(entries,{level:2});
  if(bytes.length>maxFile) throw Error(large);
  return new Blob([bytes as Uint8Array<ArrayBuffer>],{type});
}

scope.onmessage=async({data})=>{
  try {
    const value=data.blob ? await open(data.blob,data.ext,data.template) : save(data.changes);
    scope.postMessage({value});
  } catch(err) {
    scope.postMessage({error:err instanceof Error && [large,unsupported,"A file in this document failed its integrity check."].includes(err.message) ? err.message : unsupported});
  }
};
