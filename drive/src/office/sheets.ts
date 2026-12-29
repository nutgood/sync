import { dateKind, showDate, typedDate, typedNumber, type DateKind, type Typed } from "./values";
import { type Cell, type Row, type Page, all, first, create, attr, officeNS, textNS, tableNS, paragraph } from "./xml";

export function letter(col:number){
  let label="";
  for(let i=col;i>=0;i=Math.floor(i/26)-1) label=String.fromCharCode(65+(i%26))+label;
  return label;
}
const colNumber=(letters:string)=>Array.from(letters).reduce((n,c)=>n*26+c.charCodeAt(0)-64,0)-1;
function column(cell:Element,next:number){
  const ref=attr(cell,"r")?.match(/^[A-Z]{1,3}/)?.[0];
  return ref ? colNumber(ref) : next;
}
// A phonetic guide repeats the text in kana. It isn't part of the value.
export const inlineText=(el:Element)=>all(el,"t").filter(t=>t.parentElement?.localName!=="rPh").map(t=>t.textContent??"").join("");

export type Dates={kinds:(DateKind|undefined)[];from1904:boolean};
// Dates are ordinary numbers. Only the cell format tells them apart.
export function dateStyles(styles:Document|undefined,workbook:Document):Dates {
  const codes=new Map(styles?all(styles,"numFmt").map(el=>[attr(el,"numFmtId"),attr(el,"formatCode")??""]):[]);
  const formats=styles && first(styles,"cellXfs");
  return {from1904:["1","true"].includes(attr(first(workbook,"workbookPr"),"date1904")??""),
    kinds:formats?Array.from(formats.children).map(el=>{
      const id=attr(el,"numFmtId");
      return dateKind(Number(id),codes.get(id));
    }):[]};
}

// Typing over a value and changing it back must restore the stored cell,
// including digits and character styles that Quick edit doesn't show.
function keep(el:Element){
  const source=el.cloneNode(true) as Element;
  return ()=>{
    for(const {name} of [...el.attributes]) el.removeAttribute(name);
    for(const a of [...source.attributes]) el.setAttributeNodeNS(a.cloneNode() as Attr);
    el.replaceChildren(...(source.cloneNode(true) as Element).childNodes);
  };
}

function cell(el:Element,col:number,strings:string[],matrix:boolean,{kinds,from1904}:Dates):Cell{
  const type=attr(el,"t");
  const raw=first(el,"v")?.textContent??"";
  const formula=first(el,"f");
  const text=type==="s"?strings[Number(raw)]??"":type==="inlineStr"?inlineText(el):type==="b"?(raw==="1"?"TRUE":"FALSE"):raw;
  const numeric=!!raw && (type===undefined||type==="n");
  const kind=numeric || !text ? kinds[Number(attr(el,"s")??0)] : undefined;
  const date=numeric && kind ? showDate(raw,kind,from1904) : undefined;
  const calendar=!!kind && (!!date || !text);
  const typed=(value:string):Typed=>value===shown || (text && !numeric) ? {}
    : calendar ? typedDate(value,kind,from1904) : typedNumber(value,numeric);
  const shown=date??text;
  let restore:(()=>void)|undefined;
  const protectedCell=formula || matrix || type==="b" || type==="e" || type==="d";
  return {text:shown,col,numeric,check:protectedCell?undefined:typed,formula:formula ? "="+formula.textContent : matrix?"Array result":undefined,
    write:protectedCell ? undefined : value=>{
      restore??=keep(el);
      if(value===shown){restore();return;}
      const {number}=typed(value);
      // An edit to a shared string belongs to this cell only. Always
      // treat text beginning with '=' as literal text in the basic editor.
      for(const child of [...el.children]) if(["is","v"].includes(child.localName)) child.remove();
      if(!value) el.removeAttribute("t");
      else if(number!==undefined){
        el.setAttribute("t","n");
        create(el,"v").textContent=number;
      } else {
        el.setAttribute("t","inlineStr");
        const t=create(create(el,"is"),"t");
        t.setAttributeNS("http://www.w3.org/XML/1998/namespace","xml:space","preserve");
        t.textContent=value;
      }
      const ext=first(el,"extLst");
      if(ext) el.appendChild(ext);
      return number!==undefined && calendar ? showDate(number,kind,from1904) : number;
    }};
}

export function grid(doc:Document,title:string,strings:string[],results:Set<Element>,dates:Dates):Page{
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
      if(col<256 && cells.length<256) cells.push(cell(c,col,strings,results.has(c),dates));
    }
    if(cells.length) rows.push({index,cells});
    if(rows.length>=2000) break;
  }
  return {title,lines:[],rows};
}

const extension="urn:org:documentfoundation:names:experimental:calc:xmlns:calcext:1.0";
function clearValue(c:Element){
  for(const attr of ["value-type","value","string-value","date-value","time-value","boolean-value","currency"]){
    c.removeAttributeNS(officeNS,attr);
  }
  c.removeAttributeNS(extension,"value-type");
}
const paragraphs=(c:Element)=>Array.from(c.children).filter(n=>n.namespaceURI===textNS && n.localName==="p");

// A single input may be referenced across sheets. Preserve the formulas
// themselves and never present an old cached total as a new calculation.
export function invalidate(doc:Document,odf:boolean,results:Set<Element>){
  let changed=false;
  if(odf){
    for(const c of all(doc,"table-cell",tableNS)){
      if(!c.hasAttributeNS(tableNS,"formula") && !results.has(c)) continue;
      clearValue(c);
      for(const p of paragraphs(c)) p.remove();
      changed=true;
    }
  } else {
    for(const cell of all(doc,"c",doc.documentElement.namespaceURI??"*")){
      if(!first(cell,"f") && !results.has(cell)) continue;
      first(cell,"v")?.remove();
      if(results.has(cell)){
        first(cell,"is")?.remove();
        cell.removeAttribute("t");
      }
      changed=true;
    }
  }
  return changed;
}

const repeat=(el:Element,axis:string)=>{
  const raw=attr(el,"number-"+axis+"-repeated");
  if(!raw) return 1;
  const n=Number(raw);
  return Number.isSafeInteger(n) && n>=1 ? Math.min(1048576,n) : 1048576;
};
// Only the anchor of a matrix or spilled result carries the formula.
// Track rectangles in sheet coordinates without expanding a sparse sheet.
type Rect={left:number;right:number;top:number;bottom:number};
export function reference(value:string){
  const match=value.replaceAll("$","").match(/^([A-Z]{1,3})([1-9]\d{0,6})$/);
  if(!match) return;
  return {x:colNumber(match[1]),y:Number(match[2])};
}
export function protectMatrices(doc:Document,odf:boolean,results:Set<Element>){
  const sheets=odf?all(doc,"table",tableNS):[first(doc,"sheetData")];
  let budget=2_000_000;
  for(const sheet of sheets){
    if(!sheet) continue;
    const areas:Rect[]=[];
    const cells:{element:Element;rect:Rect}[]=[];
    let next=1;
    for(const row of all(sheet,odf?"table-row":"row")){
      const top=odf?next:Number(attr(row,"r"))||next;
      const height=odf?repeat(row,"rows"):1;
      next=top+height;
      let pos=0;
      for(const element of row.children){
        if(odf ? !["table-cell","covered-table-cell"].includes(element.localName) : element.localName!=="c") continue;
        const left=odf?pos:column(element,pos);
        const width=odf?repeat(element,"columns"):1;
        pos=left+width;
        cells.push({element,rect:{left,top,right:pos-1,bottom:next-1}});
        if(odf){
          const x=Number(attr(element,"number-matrix-columns-spanned")??1);
          const y=Number(attr(element,"number-matrix-rows-spanned")??1);
          if(x===1 && y===1) continue;
          if(width!==1 || height!==1 || !Number.isSafeInteger(x) || !Number.isSafeInteger(y) || x<1 || y<1) return false;
          areas.push({left,top,right:left+x-1,bottom:top+y-1});
        } else {
          const formula=first(element,"f");
          const type=attr(formula,"t");
          if(type!=="array" && type!=="dataTable") continue;
          const [a,b=a,...extra]=(attr(formula,"ref")??"").split(":");
          const start=reference(a),end=reference(b);
          if(extra.length || start?.x!==left || start.y!==top || !end || end.x<left || end.y<top) return false;
          areas.push({left,top,right:end.x,bottom:end.y});
        }
      }
    }
    if(!areas.length) continue;
    budget-=areas.length*cells.length;
    if(budget<0) return false;
    for(const {rect:c,element} of cells){
      for(const r of areas){
        if(c.right<r.left || c.left>r.right || c.bottom<r.top || c.top>r.bottom) continue;
        // Repeated ODF cells may straddle a range. Leave these workbooks
        // to the full editor to avoid clearing unrelated values.
        if(c.left<r.left || c.right>r.right || c.top<r.top || c.bottom>r.bottom) return false;
        results.add(element);
        break;
      }
    }
  }
  return true;
}

export function table(sheet:Element,n:number,results:Set<Element>):Page{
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
      const type=c.getAttributeNS(officeNS,"value-type");
      const formula=c.getAttributeNS(tableNS,"formula")??(results.has(c)?"Array result":undefined);
      const p=paragraphs(c);
      const lines=p.map(el=>paragraph(el,false,true));
      let line=p.length===1?lines[0]:undefined;
      const numeric=type==="float";
      const text=numeric ? attr(c,"value")??"" : lines.map(l=>l.text).join(" ") || attr(c,"string-value") || "";
      const canWrite=!formula && count===1 && many===1 && c.localName==="table-cell" && p.length<=1 &&
        (!type || type==="string" || numeric) && (!p.length || !!line?.write);
      const typed=(value:string):Typed=>value===text || (text && !numeric) ? {} : typedNumber(value,numeric);
      let restore:(()=>void)|undefined;
      if(text || canWrite || formula) cells.push({col,text,numeric,formula,check:canWrite?typed:undefined,write:canWrite ? value=>{
        restore??=keep(c);
        if(value===text){
          restore();
          const [first]=paragraphs(c);
          line=first && paragraph(first,false,true);
          return;
        }
        const {number}=typed(value);
        const type=number===undefined?"string":"float";
        const extended=c.hasAttributeNS(extension,"value-type");
        clearValue(c);
        if(!value){
          for(const el of paragraphs(c)) el.remove();
          line=undefined;
          return;
        }
        c.setAttributeNS(officeNS,"office:value-type",type);
        if(extended) c.setAttributeNS(extension,"calcext:value-type",type);
        if(number!==undefined) c.setAttributeNS(officeNS,"office:value",number);
        line??=paragraph(create(c,"p",textNS),false,true);
        line.write!(number??value);
        return number;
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
