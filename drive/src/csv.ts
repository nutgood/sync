// TextDocument removes the BOM and normalizes newlines, including the ones
// in quoted fields. The editor puts both back when it saves a version.
export type Separator = "," | "\t";
export const separator = (file:{name:string;media?:string|null}):Separator =>
  /\.tsv$/i.test(file.name) || file.media?.split(";")[0].toLowerCase() === "text/tab-separated-values" ? "\t" : ",";

export const limits={rows:20_000,columns:128,cells:100_000};
export type Sheet = {
  rows:string[][]; raw:string[][]; columns:number; clipped:boolean;
  delimiter:Separator; newline:boolean;
};

export function parseSheet(text:string,delimiter:Separator,maxRows=limits.rows,maxColumns=limits.columns):Sheet|null {
  if (!text.length) return null;
  const rows:string[][] = [], raw:string[][] = [];
  let columns = 0, cells=0, i=0;
  let clipped = false;
  while (i < text.length && rows.length < maxRows && cells < limits.cells) {
    const row:string[] = [], source:string[] = [];
    while (true) {
      const start = i;
      const quoted = text[i] === '"';
      if (quoted) {
        i++;
        while (true) {
          i = text.indexOf('"',i);
          if (i < 0) return null;
          if (text[i+1] !== '"') break;
          i += 2;
        }
        i++;
      } else {
        while (i < text.length && text[i] !== delimiter && text[i] !== '\n') {
          if (text[i] === '"') return null;
          i++;
        }
      }
      if (row.length < maxColumns && cells < limits.cells) {
        const token = text.slice(start,i);
        source.push(token);
        row.push(quoted ? token.slice(1,-1).replaceAll('""','"') : token);
        cells++;
      } else clipped = true;
      if (i === text.length) break;
      const end = text[i++];
      if (end === '\n') break;
      if (end !== delimiter) return null;
    }
    rows.push(row);
    raw.push(source);
    columns = Math.max(columns,row.length);
  }
  return {rows,raw,columns,delimiter,clipped:clipped || i<text.length,newline:text.endsWith("\n")};
}

export function csvTable(text:string,maxRows=200,maxColumns=32,delimiter:Separator=",") {
  const sheet=parseSheet(text,delimiter,maxRows,maxColumns);
  if (!sheet) return null;
  const {rows,columns,clipped}=sheet;
  return {rows,columns,clipped};
}

export function columnName(i:number){
  let name="";
  for(let n=i+1;n>0;n=Math.floor((n-1)/26)) name=String.fromCharCode(65+(n-1)%26)+name;
  return name;
}

type Edit =
  | {kind:"cell";row:number;column:number;value:string}
  | {kind:"appendRow"|"appendColumn"}
  | {kind:"removeRow"|"removeColumn";index:number};

// Keep the spelling, whitespace, ragged rows and quoting of untouched fields.
// A leading '=' or '+' is ordinary text here. No field is interpreted as code.
export function editSheet(sheet:Sheet,edit:Edit){
  if(sheet.clipped) throw Error("Switch to Text to edit this whole file.");
  const {columns,delimiter}=sheet;
  const rows=sheet.raw.slice();
  switch(edit.kind) {
    case "cell": {
      const row=rows[edit.row]=rows[edit.row].slice();
      const {column,value}=edit;
      while(row.length<=column) row.push("");
      const quote=row[column].startsWith('"') || value.includes(delimiter) ||
        /[\n\r"]/.test(value) || (!value && row.length===1);
      row[column]=quote ? '"'+value.replaceAll('"','""')+'"' : value;
      break;
    }
    case "appendRow":
      rows.push(columns===1 ? ['""'] : Array<string>(columns).fill(""));
      break;
    case "appendColumn":
      for (let i=0;i<rows.length;i++) rows[i]=rows[i].concat(Array<string>(columns-rows[i].length+1).fill(""));
      break;
    case "removeRow":
      if (rows.length>1) rows.splice(edit.index,1);
      break;
    case "removeColumn":
      if (columns>1) for (let i=0;i<rows.length;i++) {
        if (rows[i].length>edit.index) rows[i]=rows[i].filter((_,c)=>c!==edit.index);
      }
      break;
  }
  const last=rows.at(-1)!;
  // Preserve a final blank record when there is no terminating line break.
  if ((!sheet.newline || rows.length===1) && last.length<=1 && !last[0]) rows[rows.length-1]=['""'];
  return rows.map(row=>row.join(delimiter)).join("\n")+(sheet.newline?"\n":"");
}
