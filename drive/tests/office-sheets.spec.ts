import { unzipSync } from "fflate";
import type { Page } from "@playwright/test";
import { expect, test } from "./modules";
import { odf, tableXlsx, xlsx } from "./office-fixtures";
import { dateKind, showDate, typedDate, typedNumber, typedText } from "../src/office/values";

test("numbers and dates are read without guessing a locale",()=>{
  for(const [typed,stored] of [["1250","1250"],["-12.50","-12.50"],["1e5","100000"],["50%","0.5"],["1.1%","0.011"],[" 007 ","7"],[".5","0.5"],["−3","-3"]])
    expect(typedNumber(typed,true)).toEqual({number:stored});
  for(const typed of ["1,250","1.250,5","1 250","2026-01-05","12:30","$5","(3)","1e999"]) expect(typedNumber(typed,true).number,typed).toBeUndefined();
  for(const typed of ["1,250","2026-01-05","12:30","$5"]) expect(typedNumber(typed,true).error,typed).toBeTruthy();
  for(const typed of ["n/a","-","12345678901234567"]) expect(typedNumber(typed,true),typed).toEqual({note:expect.stringContaining("Saved as text")});
  // An empty cell still accepts any text, with a warning for lost numbers.
  expect(typedNumber("1250",false)).toEqual({number:"1250"});
  for(const typed of ["555-0100","2026-02-30","007a","Inlet"]) expect(typedNumber(typed,false)).toEqual({});
  for(const typed of ["1,250","50%","2026-01-05","12345678901234567"]) expect(typedNumber(typed,false).note).toBeTruthy();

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

test("typing over text only makes a number or date where neither can be meant as text",()=>{
  expect(typedText("1250","n/a")).toEqual({number:"1250"});
  for(const typed of ["n/a?","Week 12","Tide 3"]) expect(typedText(typed,"n/a"),typed).toEqual({});
  for(const typed of ["1,250","50%","2026-03-01"]) expect(typedText(typed,"n/a").note,typed).toContain("Saved as text");
  // Digits that are already text are an ID or a code, as is any text cell.
  for(const old of ["1249","00123","555-0100","2025/26"]) expect(typedText("1250",old),old).toEqual({note:expect.stringContaining("SUM")});
  for(const typed of ["1250","00124","2026-03-01"]) expect(typedText(typed,"n/a","text"),typed).toEqual({});
  expect(typedText("1250","n/a","unknown")).toEqual({note:expect.stringContaining("SUM")});
  expect(typedText("2026-03-01","TBD","date")).toEqual({number:"46082"});
  expect(typedText("06:30","TBD","time")).toEqual({number:"0.2708333333333333"});
  expect(typedText("3/1/2026","TBD","date").error).toContain("YYYY-MM-DD");
  expect(typedText("March 1, 2026","TBD","date").note).toContain("date");
  for(const typed of ["Pending",""]) expect(typedText(typed,"TBD","date"),typed).toEqual({});
});

type Edits=[ref:string,value:string][];
function unzip(data:Buffer){
  return Object.fromEntries(Object.entries(unzipSync(data)).map(([k,v])=>[k,new TextDecoder().decode(v)]));
}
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
const text=(ref:string,s:string,style="")=>'<c r="'+ref+'"'+style+' t="inlineStr"><is><t>'+s+'</t></is></c>';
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

test("a number or date typed over a placeholder is stored as one",async({sources:page})=>{
  const sheet=unzip(tableXlsx())["xl/worksheets/sheet2.xml"];
  const styles=unzip(tableXlsx())["xl/styles.xml"];
  const data=tableXlsx({
    "xl/styles.xml":styles.replace('</cellXfs>','<xf numFmtId="49"/><xf numFmtId="0" quotePrefix="1"/></cellXfs>'),
    "xl/worksheets/sheet2.xml":sheet.replace('</sheetData>','<row r="4">'+text("A4","n/a")+text("B4","TBD",' s="1"')+text("C4","A-17",' s="5"')+
      text("D4","00123")+'<c r="E4" s="5"/>'+text("F4","n/a",' s="6"')+text("G4","n/a")+'</row></sheetData>'),
  });
  const {errors,parts}=await quick(page,"xlsx",data,[
    ["A4","1"],["A4","12"],["A4","1250"],["B4","2026-03-01"],["C4","1250"],["D4","00124"],["E4","1250"],["F4","1250"],["G4","5"],["G4","n/a"],["A1","2026"],
  ]);
  expect(Object.values(errors).filter(Boolean)).toEqual([]);
  const saved=parts["xl/worksheets/sheet2.xml"];
  expect(cellXml(saved,"A4")).toBe('<c r="A4" t="n"><v>1250</v></c>');
  expect(cellXml(saved,"B4")).toBe('<c r="B4" s="1" t="n"><v>46082</v></c>');
  for(const [ref,value] of [["C4","1250"],["D4","00124"],["E4","1250"],["F4","1250"]]){
    expect(cellXml(saved,ref),ref).toContain('t="inlineStr"');
    expect(cellXml(saved,ref),ref).toContain(">"+value+"</t>");
  }
  expect(cellXml(saved,"G4")).toBe(text("G4","n/a"));
  // The table repeats its heading as text. A number would break the pair.
  expect(cellXml(saved,"A1")).toContain('t="inlineStr"');
  expect(parts["xl/tables/table1.xml"]).toContain('name="2026"');
  // Without readable styles, an ID can't be told from a placeholder.
  const heavy=await quick(page,"xlsx",tableXlsx({"xl/styles.xml":styles.replace("</styleSheet>","<x/>".repeat(100_001)+"</styleSheet>"),
    "xl/worksheets/sheet2.xml":sheet.replace('</sheetData>','<row r="4">'+text("A4","n/a")+'</row></sheetData>')}),[["A4","1250"]]);
  expect(cellXml(heavy.parts["xl/worksheets/sheet2.xml"],"A4")).toContain('t="inlineStr"');
});

test("an OpenDocument placeholder gives way to a number except in a text cell",async({sources:page})=>{
  const cell=(s:string,style="")=>'<table:table-cell'+(style&&' table:style-name="'+style+'"')+' office:value-type="string"><text:p>'+s+'</text:p></table:table-cell>';
  const ns=' xmlns:style="urn:oasis:names:tc:opendocument:xmlns:style:1.0" xmlns:number="urn:oasis:names:tc:opendocument:xmlns:datastyle:1.0"';
  const style=(name:string,extra:string)=>'<style:style style:name="'+name+'" style:family="table-cell" '+extra+'/>';
  const data=await odf("ods",s=>s.replace("<office:body>",'<office:automatic-styles'+ns+'><number:text-style style:name="N100"/><number:date-style style:name="N37"/><number:number-style style:name="N2"/>'+
      style("code",'style:data-style-name="N100"')+style("child",'style:parent-style-name="code"')+style("day",'style:data-style-name="N37"')+style("sum",'style:data-style-name="N2"')+'</office:automatic-styles><office:body>')
    .replace(/<table:table-column.*?(?=<table:table-row>)/,'<table:table-column table:number-columns-repeated="5"/><table:table-column table:default-cell-style-name="code"/>')
    .replace("<table:table-row>","<table:table-row>"+
      cell("n/a")+cell("n/a","code")+cell("n/a","child")+cell("TBD","day")+cell("n/a","sum")+cell("n/a")));
  const {parts}=await quick(page,"ods",data,["A1","B1","C1","D1","E1","F1"].map(ref=>[ref,"1250"]));
  const cells=[...parts["content.xml"].matchAll(/<table:table-cell[^>]*>(?=<text:p>1250<)/g)].map(m=>/value-type="float" office:value="1250"/.test(m[0]));
  expect(cells).toEqual([true,false,false,false,true,false]);
});

// Mount the grid itself. The browser field between the user and the cell
// is part of what has to preserve the value.
async function grid(page:Page,ext:"xlsx"|"ods",data:Buffer){
  return page.evaluateHandle(async({ext,data})=>{
    const load=(path:string)=>import(path);
    const [{Basic},{default:Sheet},{mount}]=await Promise.all([load("/src/office/basic.ts"),load("/src/office/Sheet.svelte"),load("/@id/svelte")]);
    const basic=await new Basic(ext).load(new Blob([Uint8Array.from(atob(data),c=>c.charCodeAt(0))]));
    mount(Sheet,{target:document.body,props:{rows:basic.pages[0].rows,change:(cell:{write?:(s:string)=>void},s:string)=>cell.write?.(s)}});
    return basic;
  },{ext,data:data.toString("base64")});
}

test("typing in a cell keeps its line breaks",async({sources:page})=>{
  const sheet=unzip(tableXlsx())["xl/worksheets/sheet2.xml"];
  const xlsx=await grid(page,"xlsx",tableXlsx({"xl/worksheets/sheet2.xml":sheet.replace(">Harbor<",">Harbor\nname<")
      .replace('</sheetData>','<row r="4">'+text("A4","One&#13;&#10;Two")+text("B4","Pier 4\nHarbour Rd\n\nInlet")+'</row></sheetData>'),
    "xl/tables/table1.xml":unzip(tableXlsx())["xl/tables/table1.xml"].replace('name="Harbor"','name="Harbor_x000a_name"')}));
  const cell=(ref:string)=>page.getByLabel(ref,{exact:true});
  await cell("B4").focus();
  await page.keyboard.press("Control+End");
  await page.keyboard.type("s");
  await expect(cell("B4")).toHaveValue("Pier 4\nHarbour Rd\n\nInlets");
  // Arrows move between lines first. Enter moves on and never adds a line.
  await page.keyboard.press("Control+Home");
  await page.keyboard.press("ArrowDown");
  await expect(cell("B4")).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await expect(cell("B3")).toBeFocused();
  await cell("A4").focus();
  await page.keyboard.press("Enter");
  await expect(cell("A4")).toHaveValue("One\nTwo");
  await cell("A1").focus();
  await page.keyboard.press("Control+End");
  await page.keyboard.type("s");
  await cell("B3").focus();
  await page.keyboard.press("Control+End");
  for(const [key,typed] of [["Shift+Enter","m"],["Alt+Enter","n"]]){
    await page.keyboard.press(key);
    await page.keyboard.type(typed);
  }
  await expect(cell("B3")).toHaveValue("4\nm\nn");
  const parts=await xlsx.evaluate(basic=>basic.parts());
  const saved=parts["xl/worksheets/sheet2.xml"];
  expect(cellXml(saved.replaceAll("\n","|"),"B4")).toContain(">Pier 4|Harbour Rd||Inlets</t>");
  expect(cellXml(saved.replaceAll("\n","|"),"B3")).toContain(">4|m|n</t>");
  expect(saved.replaceAll("\n","|")).toContain(">Harbor|names</t>");
  expect(parts["xl/tables/table1.xml"]).toContain('name="Harbor_x000a_names"');

  await page.evaluate(()=>document.body.replaceChildren());
  const ods=await grid(page,"ods",await odf("ods",s=>s.replace("<table:table-row>",
    '<table:table-row><table:table-cell office:value-type="string"><text:p>North<text:line-break/>South</text:p></table:table-cell>')));
  await cell("A1").focus();
  await page.keyboard.press("Control+End");
  await page.keyboard.type("!");
  expect((await ods.evaluate(basic=>basic.parts()))["content.xml"]).toContain("<text:p>North<text:line-break/>South!</text:p>");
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
