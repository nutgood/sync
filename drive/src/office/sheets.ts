import { dateKind, keptText, showDate, typedDate, typedNumber, typedText, type Format, type Typed } from "./values";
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

const on=(value?:string)=>value==="1" || value==="true";
export type Styles={format:(cell:Element)=>Format|undefined;from1904:boolean};
// Dates are ordinary numbers. Only the cell format tells them apart, and
// only the format says that digits are meant as text. Without a readable
// style sheet, no number is taken for a date and no text for a number.
export function cellStyles(styles:Document|undefined,workbook:Document):Styles {
  const codes=new Map(styles?all(styles,"numFmt").map(el=>[attr(el,"numFmtId"),attr(el,"formatCode")??""]):[]);
  const formats=Array.from((styles && first(styles,"cellXfs"))?.children??[]).map(el=>{
    const id=attr(el,"numFmtId");
    const code=codes.get(id);
    return id==="49" || code?.trim()==="@" || on(attr(el,"quotePrefix")) ? "text" : dateKind(Number(id),code);
  });
  return {from1904:on(attr(first(workbook,"workbookPr"),"date1904")),
    format:cell=>styles ? formats[Number(attr(cell,"s")??0)] : "unknown"};
}

// OpenDocument cells name a style, which can inherit its data style. The
// names of automatic styles are only unique within their own part.
export function odfStyles(content:Document,styles:Document|undefined){
  const parts=[content,styles].map(doc=>({
    cells:new Map(doc?all(doc,"style",styleNS).filter(el=>attr(el,"family")==="table-cell").map(el=>[attr(el,"name"),el]):[]),
    data:new Map(doc?all(doc,"*",numberNS).map(el=>[attr(el,"name"),el.localName]):[]),
  }));
  const known=new Map<string,Format|undefined>();
  const resolve=(name:string,depth=0):Format|undefined=>{
    const at=parts.findIndex(part=>part.cells.has(name));
    const style=parts[at]?.cells.get(name);
    if(!style) return styles?undefined:"unknown";
    const data=attr(style,"data-style-name");
    if(data===undefined){
      const parent=attr(style,"parent-style-name");
      return parent===undefined || depth>20 ? undefined : resolve(parent,depth+1);
    }
    const kind=parts[at].data.get(data)??parts[1-at].data.get(data);
    // Quick edit doesn't write OpenDocument dates. Don't store a plain
    // number where it would be shown as one.
    return kind==="text-style"?"text":!kind || kind==="date-style" || kind==="time-style"?"unknown":undefined;
  };
  return (name="Default")=>{
    if(!known.has(name)) known.set(name,resolve(name));
    return known.get(name);
  };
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

function cell(el:Element,col:number,strings:string[],matrix:boolean,{format,from1904}:Styles):Cell{
  const type=attr(el,"t");
  const raw=first(el,"v")?.textContent??"";
  const formula=first(el,"f");
  const text=type==="s"?strings[Number(raw)]??"":type==="inlineStr"?inlineText(el):type==="b"?(raw==="1"?"TRUE":"FALSE"):raw;
  const numeric=!!raw && (type===undefined||type==="n");
  const style=format(el);
  const kind=style==="date" || style==="time" ? style : undefined;
  const date=numeric && kind ? showDate(raw,kind,from1904) : undefined;
  const calendar=!!kind && (!!date || !numeric);
  const typed=(value:string):Typed=>value===shown ? {} : item.literal ? keptText(value)
    : !numeric ? typedText(value,text,style,from1904)
    : calendar ? typedDate(value,kind,from1904) : typedNumber(value,true);
  // Text fields only hold line feeds.
  const shown=date??text.replace(/\r\n?/g,"\n");
  let restore:(()=>void)|undefined;
  const protectedCell=formula || matrix || type==="b" || type==="e" || type==="d";
  const item:Cell={text:shown,col,numeric,check:protectedCell?undefined:typed,formula:formula ? "="+formula.textContent : matrix?"Array result":undefined,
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
  return item;
}

export function grid(doc:Document,title:string,strings:string[],results:Set<Element>,styles:Styles):Page{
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
      if(col<256 && cells.length<256) cells.push(cell(c,col,strings,results.has(c),styles));
    }
    if(cells.length) rows.push({index,cells});
    if(rows.length>=2000) break;
  }
  return {title,lines:[],rows};
}

const styleNS="urn:oasis:names:tc:opendocument:xmlns:style:1.0";
const numberNS="urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0";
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

// A cell without a style takes the one of its row, or else of its column.
function columnStyles(sheet:Element){
  const names:(string|undefined)[]=[];
  for(const el of all(sheet,"table-column",tableNS)){
    const name=attr(el,"default-cell-style-name");
    for(let n=repeat(el,"columns");n>0 && names.length<256;n--) names.push(name);
  }
  return names;
}

export function table(sheet:Element,n:number,results:Set<Element>,format:ReturnType<typeof odfStyles>):Page{
  const title=attr(sheet,"name")||"Sheet "+n;
  const columns=columnStyles(sheet);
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
      const style=canWrite && !numeric ? format(attr(c,"style-name")??attr(row,"default-cell-style-name")??columns[col]) : undefined;
      const typed=(value:string):Typed=>value===text ? {} : numeric ? typedNumber(value,true) : typedText(value,text,style);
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
