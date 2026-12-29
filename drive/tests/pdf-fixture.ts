import { closeSync, openSync, writeSync } from "node:fs";

// A valid PDF with a large unreferenced object between two groups of pages.
// Reading its cross-reference table or jumping to the last page should
// never fetch the middle of that unused stream.
// PDF.js finds every page on opening. A tail keeps the contents of the last
// one out of that first read, so they load only when it is shown.
export function writeDocument(path:string,length=68*1024*1024,tail=0) {
  const fd=openSync(path,"w");
  let offset=0;
  function write(s:string){offset+=writeSync(fd,s,offset,"ascii");}
  const offsets:number[]=[];
  function object(body:string){
    offsets.push(offset);
    write(offsets.length+" 0 obj\n"+body+"\nendobj\n");
  }
  function page(title:string,subtitle:string,gap=0){
    object("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 740] /Resources << /Font << /F1 3 0 R >> >> /Contents "+(offsets.length+(gap?3:2))+" 0 R >>");
    if(gap) unused(gap);
    const content="0.10 0.24 0.34 rg 0 560 600 180 re f 0.5 0.96 0.83 rg 45 675 35 5 re f "+
      "BT /F1 26 Tf 1 1 1 rg 45 605 Td ("+title+") Tj ET "+
      "BT /F1 17 Tf 0.16 0.26 0.39 rg 45 490 Td ("+subtitle+") Tj ET\n";
    object("<< /Length "+content.length+" >>\nstream\n"+content+"endstream");
    if(gap) unused(gap);
  }
  function unused(length:number){
    offsets.push(offset);
    write(offsets.length+" 0 obj\n<< /Length "+length+" >>\nstream\n");
    offset+=length;
    write("\nendstream\nendobj\n");
  }
  try {
    write("%PDF-1.7\n");
    object("<< /Type /Catalog /Pages 2 0 R >>");
    object("<< /Type /Pages /Count 3 /Kids [4 0 R 6 0 R 9 0 R] >>");
    object("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
    page("Fieldwork handbook","Planning a coastal survey");
    page("Recording observations","Take one sample at each station.");
    unused(length);
    page("Weather and tides","Record the highest tide in the logbook.",tail);
    const xref=offset;
    write("xref\n0 "+(offsets.length+1)+"\n0000000000 65535 f \n");
    for(const loc of offsets) write(String(loc).padStart(10,"0")+" 00000 n \n");
    write("trailer\n<< /Root 1 0 R /Size "+(offsets.length+1)+" >>\nstartxref\n"+xref+"\n%%EOF\n");
  } finally {closeSync(fd);}
}
