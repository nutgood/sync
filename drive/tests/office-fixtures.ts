// Deliberately small document parts for the lightweight editor. No fixture
// contains a vendor binary or a real user's files.
import { strToU8, unzipSync, zipSync, type Zippable } from "fflate";
import { blank, type NewFormat } from "../src/office/new";

// Give imported examples real content without putting sample words in new files.
export async function odf(format:NewFormat,rewrite:(xml:string)=>string=xml=>xml){
  const files=unzipSync(new Uint8Array(await blank(format).arrayBuffer()));
  const parts:Zippable={...files,mimetype:[files.mimetype,{level:0}]};
  const sample=new TextDecoder().decode(files["content.xml"])
    .replace("</text:h><text:p/>","Fieldwork</text:h><text:p>Monitor the tide at the pier.</text:p>")
    .replace('text:style-name="SlideTitle"></text:p>', 'text:style-name="SlideTitle">Survey results</text:p>');
  parts["content.xml"]=strToU8(rewrite(sample));
  return Buffer.from(zipSync(parts));
}

const main="http://schemas.openxmlformats.org/";
const word=main+"wordprocessingml/2006/main";
const xls=main+"spreadsheetml/2006/main";
const slides=main+"presentationml/2006/main";
const drawing=main+"drawingml/2006/main";
const rels=main+"officeDocument/2006/relationships";
const links=(body:string)=>'<Relationships xmlns="'+main+'package/2006/relationships">'+body+'</Relationships>';
const rel=(id:string,kind:string,target:string)=>'<Relationship Id="'+id+'" Type="'+rels+'/'+kind+'" Target="'+target+'"/>';

export function packageBytes(root:string,parts:Record<string,string>){
  const type=root==="word/document.xml"?"wordprocessingml.document":root==="xl/workbook.xml"?"spreadsheetml.sheet":"presentationml.presentation";
  const files={
    "[Content_Types].xml":'<Types xmlns="'+main+'package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/'+root+'" ContentType="application/vnd.openxmlformats-officedocument.'+type+'.main+xml"/></Types>',
    "_rels/.rels":links(rel("office","officeDocument",root)),...parts,
  };
  return Buffer.from(zipSync(Object.fromEntries(Object.entries(files).map(([k,v])=>[k,strToU8(v)]))));
}

export function docx(extra:Record<string,string>={}) {
  return packageBytes("word/document.xml",{
    "word/document.xml":'<w:document xmlns:w="'+word+'"><w:body>'+
      '<w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t xml:space="preserve">Survey </w:t></w:r><w:r><w:rPr><w:b/></w:rPr><w:t>notes</w:t></w:r></w:p>'+
      '<w:p><w:r><w:t>Meet at the north pier.</w:t></w:r></w:p>'+
      '<w:p><w:r><w:br w:type="page"/></w:r></w:p>'+
      '<w:p><w:r><w:t>Second page</w:t></w:r></w:p></w:body></w:document>',
    "customXml/item1.xml":"<record>Preserve this content</record>",
    ...extra,
  });
}

export function xlsx(){
  return packageBytes("xl/workbook.xml",{
    "xl/workbook.xml":'<workbook xmlns="'+xls+'" xmlns:r="'+rels+'"><sheets><sheet name="Survey" sheetId="1" r:id="grid"/><sheet name="Notes" sheetId="2" state="hidden" r:id="other"/></sheets></workbook>',
    "xl/_rels/workbook.xml.rels":links(rel("grid","worksheet","worksheets/sheet2.xml")+rel("other","worksheet","worksheets/sheet3.xml")+rel("strings","sharedStrings","sharedStrings.xml")),
    "xl/worksheets/sheet3.xml":'<worksheet xmlns="'+xls+'"><sheetData><row r="1"><c r="A1"><f>Survey!B3</f><v>16</v></c></row></sheetData></worksheet>',
    "xl/sharedStrings.xml":'<sst xmlns="'+xls+'"><si><t>North inlet</t></si></sst>',
    "xl/worksheets/sheet2.xml":'<worksheet xmlns="'+xls+'"><sheetData>'+
      '<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><v>12</v></c><c r="C1"><f t="array" ref="C1:C3">B1:B3*2</f><v>24</v></c></row>'+
      '<row r="2"><c r="A2" t="s"><v>0</v></c><c r="B2"><v>4</v></c><c r="C2"><v>8</v></c></row>'+
      '<row r="3"><c r="B3"><f>SUM(B1:B2)</f><v>16</v></c><c r="C3"><v>32</v></c></row>'+
      '</sheetData></worksheet>',
  });
}

// A dated table with a phonetic name, a hidden first sheet and a formula
// that names one of the columns.
export function tableXlsx(extra:Record<string,string>={}){
  const cell=(ref:string,text:string)=>'<c r="'+ref+'" t="inlineStr"><is><t>'+text+'</t></is></c>';
  return packageBytes("xl/workbook.xml",{
    "xl/workbook.xml":'<workbook xmlns="'+xls+'" xmlns:r="'+rels+'"><workbookPr/><sheets><sheet name="Lookup" sheetId="1" state="hidden" r:id="a"/><sheet name="Log" sheetId="2" r:id="b"/><sheet name="Notes" sheetId="3" r:id="c"/></sheets></workbook>',
    "xl/_rels/workbook.xml.rels":links(rel("a","worksheet","worksheets/sheet1.xml")+rel("b","worksheet","worksheets/sheet2.xml")+rel("c","worksheet","worksheets/sheet3.xml")+
      rel("strings","sharedStrings","sharedStrings.xml")+rel("styles","styles","styles.xml")),
    "xl/sharedStrings.xml":'<sst xmlns="'+xls+'"><si><r><t>東京</t></r><r><t>港</t></r><rPh sb="0" eb="2"><t>トウキョウ</t></rPh><phoneticPr fontId="1"/></si></sst>',
    "xl/styles.xml":'<styleSheet xmlns="'+xls+'"><numFmts count="2"><numFmt numFmtId="164" formatCode="[$-409]d&quot; day &quot;mmm\\ yyyy;@"/><numFmt numFmtId="165" formatCode="[h]:mm"/></numFmts>'+
      '<cellStyleXfs count="1"><xf numFmtId="14"/></cellStyleXfs><cellXfs count="5"><xf numFmtId="0"/><xf numFmtId="164"/><xf numFmtId="20"/><xf numFmtId="165"/><xf numFmtId="22"/></cellXfs></styleSheet>',
    "xl/worksheets/sheet1.xml":'<worksheet xmlns="'+xls+'"><sheetData><row r="1"><c r="A1"><f>SUM(Tides[Height])</f><v>16</v></c></row></sheetData></worksheet>',
    "xl/worksheets/sheet3.xml":'<worksheet xmlns="'+xls+'"><sheetData><row r="1">'+cell("A1","Remarks")+'</row></sheetData></worksheet>',
    "xl/worksheets/sheet2.xml":'<worksheet xmlns="'+xls+'" xmlns:r="'+rels+'"><sheetData>'+
      '<row r="1">'+cell("A1","Harbor")+cell("B1","Height")+cell("C1","Observed")+'</row>'+
      '<row r="2"><c r="A2" t="s"><v>0</v></c><c r="B2"><v>0.30000000000000004</v></c><c r="C2" s="1"><v>46027</v></c><c r="D2" s="2"><v>0.5</v></c><c r="E2" s="3"><v>1.5</v></c><c r="F2" s="4"><v>46027.75</v></c></row>'+
      '<row r="3"><c r="B3"><v>4</v></c><c r="C3" s="1"/><c r="D3"/></row></sheetData><tableParts count="1"><tablePart r:id="t"/></tableParts></worksheet>',
    "xl/worksheets/_rels/sheet2.xml.rels":links(rel("t","table","../tables/table1.xml")),
    "xl/tables/table1.xml":'<table xmlns="'+xls+'" id="1" name="Tides" displayName="Tides" ref="A1:C3"><autoFilter ref="A1:C3"/><tableColumns count="3">'+
      '<tableColumn id="1" name="Harbor"/><tableColumn id="2" name="Height"/><tableColumn id="3" name="Observed"/></tableColumns></table>',
    ...extra,
  });
}

export function pptx(){
  const slide=(s:string)=>'<p:sld xmlns:p="'+slides+'" xmlns:a="'+drawing+'"><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>'+s+'</a:t></a:r></a:p><a:p><a:endParaRPr lang="en-US"/></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>';
  return packageBytes("ppt/presentation.xml",{
    "ppt/presentation.xml":'<p:presentation xmlns:p="'+slides+'" xmlns:r="'+rels+'"><p:sldIdLst><p:sldId id="257" r:id="last"/><p:sldId id="256" r:id="first"/></p:sldIdLst></p:presentation>',
    "ppt/_rels/presentation.xml.rels":links(rel("first","slide","slides/slide1.xml")+rel("last","slide","slides/slide2.xml")),
    "ppt/slides/slide1.xml":slide("Last slide"),
    "ppt/slides/slide2.xml":slide("Welcome"),
  });
}
