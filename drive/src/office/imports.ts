import { Basic } from "./basic";
import { formats, type ImportFormat } from "./formats";
import { openDocument } from "./new";
import { officeNS, parse } from "./xml";
import type { Runtime } from "./runtime.svelte";

const invalid="Drive couldn’t verify the format of this file. Download the original to open it on your device.";

// Flat OpenDocument stores the same content and styles in one XML file.
// Repackage just the document data. Never include scripts or user settings.
async function flat(blob:Blob,format:ImportFormat) {
  if(blob.size>6*1024*1024) throw Error("This flat document is too large to convert in Drive.");
  const xml=new TextDecoder("utf-8",{fatal:true}).decode(await blob.arrayBuffer());
  if(/<!DOCTYPE|<!ENTITY|<\?xml-stylesheet|\0/i.test(xml) || xml.split("<",35002).length>35001) throw Error(invalid);
  const doc=parse(xml);
  const root=doc.documentElement;
  if(root.localName!=="document" || root.namespaceURI!==officeNS ||
    root.getAttributeNS(officeNS,"mimetype")!==formats[format.destination].mime) throw Error(invalid);
  const child=(name:string)=>Array.from(root.children).find(el=>el.namespaceURI===officeNS&&el.localName===name);
  const kind={odt:"text",ods:"spreadsheet",odp:"presentation"}[format.destination];
  const body=child("body")?.firstElementChild;
  if(body?.namespaceURI!==officeNS || body.localName!==kind) throw Error(invalid);
  // LibreOffice emits an empty Basic library even for a blank document.
  // Only accept that empty placeholder. No scripts go into the new file.
  for(const scripts of Array.from(root.getElementsByTagNameNS(officeNS,"scripts"))){
    if(scripts.textContent?.trim()) throw Error(invalid);
    for(const script of Array.from(scripts.children)) {
      const libraries=script.firstElementChild;
      if(script.namespaceURI!==officeNS || script.localName!=="script" ||
        script.childElementCount!==1 || libraries?.localName!=="libraries" ||
        libraries.namespaceURI!=="http://openoffice.org/2004/office" ||
        libraries.childElementCount || libraries.hasAttributeNS("http://www.w3.org/1999/xlink","href")) throw Error(invalid);
    }
  }
  function part(name:string,nodes:string[]){
    const target=doc.createElementNS(officeNS,"office:document-"+name);
    for(const attr of Array.from(root.attributes)){
      if(attr.namespaceURI==="http://www.w3.org/2000/xmlns/")
        target.setAttributeNS(attr.namespaceURI,attr.name,attr.value);
    }
    // Match the ODF package manifest. The installed suite rejects mixed
    // manifest and part versions (in particular, a flat 1.4 document).
    target.setAttributeNS(officeNS,"office:version","1.3");
    for(const item of nodes){
      const node=child(item);
      if(node) target.appendChild(node.cloneNode(true));
    }
    return new XMLSerializer().serializeToString(target);
  }
  return openDocument(format.destination,
    part("content",["font-face-decls","automatic-styles","body"]),
    part("styles",["font-face-decls","styles","automatic-styles","master-styles"]));
}

export async function inspectSource(format:ImportFormat,blob:Blob) {
  if(format.flat) return {converted:await flat(blob,format)};
  if(format.package){
    const basic=await new Basic(format.package).load(blob,format.package.startsWith("o"));
    if(format.restricted) basic.readonly=true;
    return {basic};
  }
  const header=new Uint8Array(await blob.slice(0,8).arrayBuffer());
  const compound=[0xd0,0xcf,0x11,0xe0,0xa1,0xb1,0x1a,0xe1];
  if(format.ext==="rtf" ? !new TextDecoder().decode(header).startsWith("{\\rtf") :
     !compound.every((b,i)=>header[i]===b)) throw Error(invalid);
  return {};
}

export async function convert(format:ImportFormat,source:Blob,runtime:Runtime,signal:AbortSignal,flatFile?:Blob){
  if(format.restricted) throw Error("This document is limited to a text preview.");
  const out=flatFile??await runtime.convert(source,format.ext);
  signal.throwIfAborted();
  const blob=out.slice(0,out.size,formats[format.destination].mime);
  // Treat the output of the isolated editor like another imported file.
  const basic=await new Basic(format.destination).load(blob);
  if(signal.aborted || basic.readonly){
    basic.dispose();
    signal.throwIfAborted();
    throw Error("The converted file is protected. Download the original to continue.");
  }
  return {basic,blob};
}
