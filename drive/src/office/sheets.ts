import { type Cell, type Row, type Page, all, first, create, attr, officeNS, textNS, tableNS, paragraph } from "./xml";

export function letter(col:number){
  let label="";
  for(let i=col;i>=0;i=Math.floor(i/26)-1) label=String.fromCharCode(65+(i%26))+label;
  return label;
}
function column(cell:Element,next:number){
  const ref=attr(cell,"r")?.match(/^[A-Z]{1,3}/)?.[0];
  return ref ? Array.from(ref).reduce((n,c)=>n*26+c.charCodeAt(0)-64,0)-1 : next;
}
const decimal=(s:string)=>/^-?(?:0|[1-9]\d*)(?:\.\d+)?$/.test(s) && s.replace(/[^0-9]/g,"").length<=15;
export const inlineText=(el:Element)=>all(el,"t").map(t=>t.textContent??"").join("");

function cell(el:Element,col:number,strings:string[],dirty:()=>void):Cell{
  const type=attr(el,"t");
  const raw=first(el,"v")?.textContent??"";
  const formula=first(el,"f");
  const text=type==="s"?strings[Number(raw)]??"":type==="inlineStr"?inlineText(el):type==="b"?(raw==="1"?"TRUE":"FALSE"):raw;
  const numeric=!!raw && (type===undefined||type==="n");
  const protectedCell=formula || type==="b" || type==="e" || type==="d";
  return {text,col,numeric,formula:formula ? "="+formula.textContent : undefined,
    write:protectedCell ? undefined : value=>{
      // An edit to a shared string belongs to this cell only. Always
      // treat text beginning with '=' as literal text in the basic editor.
      for(const child of [...el.children]) if(["is","v"].includes(child.localName)) child.remove();
      if((numeric || !text) && decimal(value)){
        el.setAttribute("t","n");
        create(el,"v").textContent=value;
      } else {
        el.setAttribute("t","inlineStr");
        const t=create(create(el,"is"),"t");
        t.setAttributeNS("http://www.w3.org/XML/1998/namespace","xml:space","preserve");
        t.textContent=value;
      }
      dirty();
    }};
}

export function grid(doc:Document,title:string,strings:string[],dirty:()=>void):Page{
  const rows:Row[]=[];
  const sheet=first(doc,"sheetData");
  if(!sheet) throw Error("This worksheet is missing its grid.");
  for(const el of all(sheet,"row")){
    if(attr(el,"hidden")==="1") continue;
    const index=Number(attr(el,"r")) || rows.length+1;
    const cells:Cell[]=[];
    let position=0;
    for(const c of all(el,"c")){
      const col=column(c,position);
      position=col+1;
      if(col<256 && cells.length<256) cells.push(cell(c,col,strings,dirty));
    }
    if(cells.length) rows.push({index,cells});
    if(rows.length>=2000) break;
  }
  return {title,lines:[],rows};
}

const repeat=(el:Element,axis:string)=>{
  const raw=attr(el,"number-"+axis+"-repeated");
  if(!raw) return 1;
  const n=Number(raw);
  return Number.isSafeInteger(n) && n>=1 ? Math.min(1048576,n) : 1048576;
};
export function table(sheet:Element,n:number):Page{
  const title=attr(sheet,"name")||"Sheet "+n;
  const rows:Row[]=[];
  let index=1;
  for(const row of all(sheet,"table-row",tableNS)){
    const cells:Cell[]=[];
    const many=repeat(row,"rows");
    let col=0;
    for(const c of row.children){
      if(!["table-cell","covered-table-cell"].includes(c.localName)) continue;
      const count=repeat(c,"columns");
      const type=attr(c,"value-type");
      const formula=attr(c,"formula");
      const p=all(c,"p",textNS);
      const line=p.length===1?paragraph(p[0],false,true):undefined;
      const numeric=type==="float";
      const text=numeric ? attr(c,"value")??"" : p.map(el=>el.textContent).join(" ") || attr(c,"string-value") || "";
      const canWrite=!formula && count===1 && many===1 && c.localName==="table-cell" && p.length<=1 &&
        (!type || type==="string" || numeric) && (!p.length || !!line?.write);
      if(text || canWrite || formula) cells.push({col,text,numeric,formula,write:canWrite ? value=>{
        const number=(numeric||!text) && decimal(value);
        c.setAttributeNS(officeNS,"office:value-type",number?"float":"string");
        c.removeAttributeNS(officeNS,"string-value");
        if(number) c.setAttributeNS(officeNS,"office:value",value);
        else c.removeAttributeNS(officeNS,"value");
        if(line) line.write!(value);
        else create(c,"p",textNS).textContent=value;
      } : undefined});
      col+=count;
      if(col>=256) break;
    }
    if(cells.length) rows.push({index,cells});
    index+=many;
    if(rows.length>=2000) break;
  }
  return {title,lines:[],rows};
}
