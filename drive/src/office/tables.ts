// An Excel table repeats each heading as the name of its column. Excel
// repairs or drops a table whose names and heading cells disagree.
import { all, attr, first, type Cell, type Page } from "./xml";
import { reference } from "./sheets";

const decode=(s:string)=>s.replace(/_x([\da-f]{4})_/gi,(_,hex)=>String.fromCharCode(parseInt(hex,16)));
// Excel escapes line breaks in a name, but not in the heading itself.
const encode=(s:string)=>s.replace(/[\t\n\r]/g,c=>"_x"+c.charCodeAt(0).toString(16).padStart(4,"0")+"_");
const fold=(s:string)=>decode(s).replace(/\s+/g," ").trim().toLowerCase();

// Formulas name columns too, including as text inside INDIRECT. Quick edit
// has no formula parser, so it never renames a column they might use.
export function columnUses(docs:Iterable<Document>){
  let formulas:string[]|undefined;
  return (name:string)=>{
    formulas??=Array.from(docs).flatMap(doc=>["f","calculatedColumnFormula","totalsRowFormula","definedName","formula","formula1","formula2"]
      .flatMap(tag=>all(doc,tag)).map(el=>el.textContent??"").filter(s=>s.includes("[")).map(s=>fold(s.replaceAll("'",""))));
    return formulas.some(s=>s.includes(fold(name.replaceAll("'",""))));
  };
}

// False when the headings can't be matched to columns with certainty.
export function linkTable(table:Element,page:Page,used:(name:string)=>boolean,sliced:boolean,changed:()=>void){
  const [a="",b=a]=(attr(table,"ref")??"").split(":");
  const start=reference(a),end=reference(b);
  const columns=all(table,"tableColumn");
  const names=columns.map(col=>attr(col,"name")??"");
  if(!start || !end || end.x-start.x+1!==columns.length) return false;
  const eachCell=(row:number,visit:(cell:Cell,index:number)=>void)=>{
    for(const cell of page.rows?.find(r=>r.index===row)?.cells??[]){
      if(cell.col>=start.x && cell.col<=end.x) visit(cell,cell.col-start.x);
    }
  };
  if(attr(table,"headerRowCount")!=="0") eachCell(start.y,(cell,i)=>{
    const {write,text}=cell;
    if(!write) return;
    // A heading must be text. Leave an already inconsistent one alone.
    if(cell.numeric || !text){cell.write=undefined;return;}
    cell.literal=true;
    cell.check=value=>{
      if(value===text) return;
      const name=fold(value);
      if(!name) return {error:"A table heading can’t be empty."};
      if(value.length>255) return {error:"A table heading can have up to 255 characters."};
      if(columns.some((col,n)=>n!==i && fold(attr(col,"name")??"")===name)) return {error:"This table already has a column with that name."};
      if(sliced || used(names[i])) return {error:"Formulas or slicers use this table heading. Rename it in the full editor to keep them working."};
    };
    cell.write=value=>{
      const shown=write(value);
      columns[i].setAttribute("name",value===text?names[i]:encode(value));
      changed();
      return shown;
    };
  });
  if(Number(attr(table,"totalsRowCount")??0)>0) eachCell(end.y,(cell,i)=>{
    const {write}=cell;
    const column=columns[i];
    if(!write || !["none",undefined].includes(attr(column,"totalsRowFunction"))) return;
    cell.literal=!cell.numeric;
    cell.write=value=>{
      const shown=write(value);
      if(value) column.setAttribute("totalsRowLabel",encode(value));
      else column.removeAttribute("totalsRowLabel");
      changed();
      return shown;
    };
  });
  return true;
}

// Relationship targets are relative to the sheet or to the package root.
export function tablePaths(sheet:Document,path:string,relations:()=>Document|undefined){
  const ids=all(sheet,"tablePart").map(el=>Array.from(el.attributes).find(a=>a.localName==="id")?.value);
  if(!ids.length) return [];
  const links=relations();
  const items=links?all(links,"Relationship"):[];
  const paths=ids.map(id=>{
    const target=attr(items.find(item=>attr(item,"Id")===id),"Target");
    return target && decodeURIComponent(new URL(target,"http://package/"+path).pathname.slice(1));
  });
  return paths.every(p=>!!p) ? paths as string[] : undefined;
}
export const slicers=(workbook:Document)=>!!first(workbook,"slicerCaches");
