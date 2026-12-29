import { unzipSync } from "fflate";
import type { Page } from "@playwright/test";
import { expect, test } from "./modules";
import { odf, tableXlsx, xlsx } from "./office-fixtures";
import { dateKind, showDate, typedDate, typedNumber } from "../src/office/values";

test("numbers and dates are read without guessing a locale",()=>{
  for(const [typed,stored] of [["1250","1250"],["-12.50","-12.50"],["1e5","100000"],["50%","0.5"],["1.1%","0.011"],[" 007 ","7"],[".5","0.5"],["−3","-3"]])
    expect(typedNumber(typed,true)).toEqual({number:stored});
  for(const typed of ["1,250","1.250,5","1 250","2026-01-05","12:30","$5","(3)","1e999"]) expect(typedNumber(typed,true).number,typed).toBeUndefined();
  for(const typed of ["1,250","2026-01-05","12:30","$5"]) expect(typedNumber(typed,true).error,typed).toBeTruthy();
  for(const typed of ["n/a","-","12345678901234567"]) expect(typedNumber(typed,true),typed).toEqual({note:expect.stringContaining("Saved as text")});
  // An empty cell still accepts any text, with a warning for lost numbers.
  expect(typedNumber("1250",false)).toEqual({number:"1250"});
  for(const typed of ["555-0100","2026-01-05","007a","Inlet"]) expect(typedNumber(typed,false)).toEqual({});
  for(const typed of ["1,250","50%"]) expect(typedNumber(typed,false).note).toBeTruthy();

  expect([14,22,45,46,0,2].map(id=>dateKind(id))).toEqual(["date","date","time",undefined,undefined,undefined]);
  expect(["yyyy\\-mm","h:mm AM/PM","[h]:mm","[Red]0.00","0\"d\"","mmm","General"].map(code=>dateKind(170,code)))
    .toEqual(["date","time",undefined,undefined,undefined,"date",undefined]);
  expect(showDate("46027","date",false)).toBe("2026-01-05");
  expect(showDate("44565","date",true)).toBe("2026-01-05");
  expect(showDate("60","date",false)).toBeUndefined();
  expect(showDate("46026.999999999","date",false)).toBe("2026-01-05");
  for(const text of ["2026-01-05","2024-02-29","1900-03-01"]) for(const old of [false,true]){
    const {number}=typedDate(text,"date",old);
    if(!old || text!=="1900-03-01") expect(showDate(number!,"date",old)).toBe(text);
  }
  expect(typedDate("2026-01-05 18:00","date",false)).toEqual({number:"46027.75"});
  expect(typedDate("06:00","time",false)).toEqual({number:"0.25"});
  for(const text of ["2026-02-30","1/5/2026","2026","1900-01-05","25:00"]) expect(typedDate(text,"date",false).error,text).toBeTruthy();
});

type Edits=[ref:string,value:string][];
// Apply edits the way the grid does and return the saved package.
async function quick(page:Page,ext:"xlsx"|"ods",data:Buffer,edits:Edits){
  const out=await page.evaluate(async({ext,data,edits})=>{
    const load=(path:string)=>import(path);
    const [{Basic},{letter}]=await Promise.all([load("/src/office/basic.ts"),load("/src/office/sheets.ts")]);
    const basic=await new Basic(ext).load(new Blob([Uint8Array.from(atob(data),c=>c.charCodeAt(0))]));
    const sheet=basic.pages[0];
    type Item={col:number;text:string;check?:(s:string)=>{error?:string}|undefined;write?:(s:string)=>void};
    const cells=new Map<string,Item>(sheet.rows.flatMap((r:{index:number;cells:Item[]})=>r.cells.map(c=>[letter(c.col)+r.index,c])));
    const view=Object.fromEntries([...cells].map(([ref,c])=>[ref,c.text]));
    const errors:Record<string,string|undefined>={};
    for(const [ref,value] of edits){
      const cell=cells.get(ref)!;
      errors[ref]=cell.write?cell.check?.(value)?.error:"read-only";
      cell.write?.(value);
    }
    const bytes=new Uint8Array(await (await basic.snapshot()).arrayBuffer());
    basic.dispose();
    let text="";
    for(const b of bytes) text+=String.fromCharCode(b);
    return {view,errors,index:sheet.index,title:sheet.title,saved:btoa(text)};
  },{ext,data:data.toString("base64"),edits});
  const parts=Object.fromEntries(Object.entries(unzipSync(Buffer.from(out.saved,"base64"))).map(([k,v])=>[k,new TextDecoder().decode(v)]));
  return {...out,parts};
}
const cellXml=(sheet:string,ref:string)=>sheet.match(new RegExp('<c r="'+ref+'"[^>]*?(?:/>|>.*?</c>)'))?.[0];

test("Excel dates, phonetic guides and table headings survive Quick edit",async({sources:page})=>{
  const {view,index,title,errors,parts}=await quick(page,"xlsx",tableXlsx(),[
    ["A1","Port & pier"],["C2","2026-03-01"],["C3","2026-01-05"],["D2","06:30"],["B3","1e1"],["D3","1250"],
  ]);
  expect({index,title}).toEqual({index:1,title:"Log"});
  expect(view).toMatchObject({A2:"東京港",B2:"0.30000000000000004",C2:"2026-01-05",D2:"12:00",E2:"1.5",F2:"2026-01-05 18:00",C3:""});
  expect(Object.values(errors).filter(Boolean)).toEqual([]);
  const sheet=parts["xl/worksheets/sheet2.xml"];
  expect(sheet).toContain("Port &amp; pier");
  expect(parts["xl/tables/table1.xml"]).toContain('name="Port &amp; pier"');
  expect(cellXml(sheet,"C2")).toBe('<c r="C2" s="1" t="n"><v>46082</v></c>');
  expect(cellXml(sheet,"C3")).toBe('<c r="C3" s="1" t="n"><v>46027</v></c>');
  expect(cellXml(sheet,"D2")).toContain("<v>0.2708333333333333</v>");
  expect(cellXml(sheet,"B3")).toContain("<v>10</v>");
  expect(cellXml(sheet,"D3")).toContain("<v>1250</v>");
  expect(cellXml(sheet,"A2")).toBe('<c r="A2" t="s"><v>0</v></c>');
  expect(parts["xl/sharedStrings.xml"]).toContain("トウキョウ");
});

test("rejected values and unsafe heading changes leave the stored cells alone",async({sources:page})=>{
  const {errors,parts}=await quick(page,"xlsx",tableXlsx(),[
    ["A1","height"],["A1"," "],["B1","Depth"],["B2","1,250"],["C2","5 January"],
  ]);
  expect(errors).toEqual({A1:expect.stringContaining("empty"),B1:expect.stringContaining("Formulas"),
    B2:expect.stringContaining("plain number"),C2:expect.stringContaining("YYYY-MM-DD")});
  const original=unzipSync(tableXlsx());
  for(const path of ["xl/worksheets/sheet2.xml","xl/tables/table1.xml"]) expect(parts[path]).toBe(new TextDecoder().decode(original[path]));
});

test("changing a cell back restores its exact stored value",async({sources:page})=>{
  const {parts}=await quick(page,"xlsx",tableXlsx(),[
    ["B2","5"],["B2","0.30000000000000004"],["A2","Port"],["A2","東京港"],["A1","Quay"],["A1","Harbor"],["C2","2026-01-06"],["C2","2026-01-05"],
  ]);
  const sheet=parts["xl/worksheets/sheet2.xml"];
  expect(cellXml(sheet,"B2")).toBe('<c r="B2"><v>0.30000000000000004</v></c>');
  expect(cellXml(sheet,"A2")).toBe('<c r="A2" t="s"><v>0</v></c>');
  expect(cellXml(sheet,"C2")).toBe('<c r="C2" s="1"><v>46027</v></c>');
  expect(parts["xl/tables/table1.xml"]).toContain('name="Harbor"');
});

test("a workbook whose table can't be matched is not edited",async({sources:page})=>{
  const {errors}=await quick(page,"xlsx",tableXlsx({"xl/tables/table1.xml":'<table xmlns="x" ref="A1:B3"><tableColumns/></table>'}),[["B3","1"]]);
  expect(errors.B3).toBe("read-only");
  const plain=await quick(page,"xlsx",xlsx(),[["B1","13"]]);
  expect(plain.errors.B1).toBeUndefined();
});

test("OpenDocument numbers stay numbers and restore exactly",async({sources:page})=>{
  const cells='<table:table-cell office:value-type="float" office:value="14.000000000000001"><text:p>14</text:p></table:table-cell>'+
    '<table:table-cell office:value-type="float" office:value="3"><text:p>3</text:p></table:table-cell><table:table-cell/>';
  const data=await odf("ods",s=>s.replace("<table:table-row>","<table:table-row>"+cells));
  const {errors,parts}=await quick(page,"ods",data,[["A1","5"],["A1","14.000000000000001"],["B1","50%"],["C1","1,5"],["C1","1.5"]]);
  expect(Object.values(errors).filter(Boolean)).toEqual([]);
  const xml=parts["content.xml"];
  expect(xml).toContain('office:value-type="float" office:value="14.000000000000001"><text:p>14</text:p>');
  expect(xml).toMatch(/office:value="0\.5"[^>]*><text:p>0\.5</);
  expect(xml).toMatch(/office:value="1\.5"[^>]*><text:p>1\.5</);
  const rejected=await quick(page,"ods",data,[["B1","1,250"]]);
  expect(rejected.errors.B1).toBeTruthy();
  expect(rejected.parts["content.xml"]).toContain('office:value="3"');
});
