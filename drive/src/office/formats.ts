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

export function extension(item:{name:string;media?:string|null}):Extension|undefined{
  const suffix=item.name.split(".").at(-1)?.toLowerCase();
  const mime=item.media?.split(";")[0].toLowerCase();
  if(item.name.includes(".") && suffix && Object.hasOwn(formats,suffix)) return suffix as Extension;
  return extensions.find(ext=>formats[ext].mime===mime);
}

export function isPdf(file:{name:string;media?:string|null}){
  return file.media?.split(";")[0].toLowerCase()==="application/pdf" || /\.pdf$/i.test(file.name);
}
export function supported(file:{kind:string;name:string;size:number|null;media?:string|null;deleted:boolean}){
  if(file.kind!=="file" || file.deleted || !file.size) return false;
  return extension(file) ? file.size<=maxFile : isPdf(file) && file.size<=maxPdf;
}
