export const formats={
  docx:{kind:"document",mime:"application/vnd.openxmlformats-officedocument.wordprocessingml.document"},
  odt:{kind:"document",mime:"application/vnd.oasis.opendocument.text"},
  xlsx:{kind:"spreadsheet",mime:"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"},
  ods:{kind:"spreadsheet",mime:"application/vnd.oasis.opendocument.spreadsheet"},
  pptx:{kind:"presentation",mime:"application/vnd.openxmlformats-officedocument.presentationml.presentation"},
  odp:{kind:"presentation",mime:"application/vnd.oasis.opendocument.presentation"},
} as const;

export type Extension=keyof typeof formats;
export const extensions=Object.keys(formats) as Extension[];
export type OfficeKind=typeof formats[Extension]["kind"];
export const maxFile=64*1024*1024;
// PDF.js builds an addressable buffer the size of the document. Limit it
// separately from editable archives and fetch only the ranges it requests.
export const maxPdf=512*1024*1024;

// Import-only documents never pass through the editor's in-place save
// path. Old binaries and templates are converted in a read-only model.
export type Destination="odt"|"ods"|"odp";
export type ImportFormat={
  ext:string; destination:Destination; package?:Extension; flat?:boolean; restricted?:boolean;
};
const imports=new Map<string,ImportFormat>();
function add(exts:string,destination:Destination,options:Partial<ImportFormat>={}){
  for(const ext of exts.split(" ")) imports.set(ext,{ext,destination,...options});
}
add("doc dot rtf","odt");
add("xls xlt","ods");
add("ppt pps pot","odp");
add("ott","odt",{package:"odt"});
add("ots","ods",{package:"ods"});
add("otp","odp",{package:"odp"});
add("dotx","odt",{package:"docx"});
add("xltx","ods",{package:"xlsx"});
add("potx ppsx","odp",{package:"pptx"});
add("fodt","odt",{flat:true});
add("fods","ods",{flat:true});
add("fodp","odp",{flat:true});
add("docm dotm","odt",{package:"docx",restricted:true});
add("xlsm xltm","ods",{package:"xlsx",restricted:true});
add("pptm ppsm potm","odp",{package:"pptx",restricted:true});
const legacyMedia=new Map([
  ["application/msword","doc"],["application/vnd.ms-excel","xls"],
  ["application/vnd.ms-powerpoint","ppt"],["application/rtf","rtf"],["text/rtf","rtf"],
]);
export function ambiguousTemplate(name:string){return /\.(dot|pot)$/i.test(name);}

export function isCompound(header:Uint8Array){
  return [0xd0,0xcf,0x11,0xe0,0xa1,0xb1,0x1a,0xe1].every((b,i)=>header[i]===b);
}

export function importFormat(item:{name:string;media?:string|null}){
  const suffix=item.name.includes(".")?item.name.split(".").at(-1)!.toLowerCase():"";
  if(suffix && Object.hasOwn(formats,suffix)) return;
  const type=item.media?.split(";")[0].trim().toLowerCase();
  // Graphviz graphs and gettext templates share suffixes with old
  // Word and PowerPoint templates. Keep their text editors available.
  if((suffix==="dot" || suffix==="pot") && type?.startsWith("text/")) return;
  // Do not turn a CSV sent as application/vnd.ms-excel into a binary import.
  const fallback=!suffix || suffix==="bin" ? legacyMedia.get(type??"") : undefined;
  return imports.get(fallback??suffix);
}

export function extension(item:{name:string;media?:string|null}):Extension|undefined{
  const suffix=item.name.split(".").at(-1)?.toLowerCase();
  const mime=item.media?.split(";")[0].toLowerCase();
  if(item.name.includes(".") && suffix && Object.hasOwn(formats,suffix)) return suffix as Extension;
  if(importFormat(item)) return;
  return extensions.find(ext=>formats[ext].mime===mime);
}

export function isPdf(file:{name:string;media?:string|null}){
  return file.media?.split(";")[0].toLowerCase()==="application/pdf" || /\.pdf$/i.test(file.name);
}
export function supported(file:{kind:string;name:string;size:number|null;media?:string|null;deleted:boolean}){
  if(file.kind!=="file" || file.deleted || !file.size) return false;
  return extension(file) || importFormat(file) ? file.size<=maxFile : isPdf(file) && file.size<=maxPdf;
}
