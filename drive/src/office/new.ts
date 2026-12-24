import { zipSync, strToU8 } from "fflate";
import { formats } from "./formats";
import type { DocumentState, Style } from "../types";
import { appendOdfText, create, parse, textNS,officeNS,tableNS,drawNS } from "./xml";

export type NewFormat="odt"|"ods"|"odp";
const styles="urn:oasis:names:tc:opendocument:xmlns:style:1.0";
const fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0";
const svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0";
const namespace=' xmlns:office="'+officeNS+'" xmlns:style="'+styles+'" xmlns:fo="'+fo+'" xmlns:text="'+textNS+
  '" xmlns:table="'+tableNS+'" xmlns:draw="'+drawNS+'" xmlns:svg="'+svg+'" office:version="1.3"';

const slideTitle="36pt";
const bodies={
  odt:'<office:text><text:h text:outline-level="1" text:style-name="Title"></text:h><text:p/></office:text>',
  ods:'<office:spreadsheet><table:table table:name="Sheet 1"><table:table-column table:number-columns-repeated="8"/>'+
    ('<table:table-row>'+'<table:table-cell><text:p/></table:table-cell>'.repeat(8)+'</table:table-row>').repeat(40)+
    '</table:table></office:spreadsheet>',
  odp:'<office:presentation><draw:page draw:name="Slide 1" draw:master-page-name="Default">'+
    '<draw:frame draw:style-name="TextBox" svg:x="2cm" svg:y="5cm" svg:width="24cm" svg:height="2.8cm"><draw:text-box><text:p text:style-name="SlideTitle"></text:p></draw:text-box></draw:frame>'+
    '<draw:frame draw:style-name="TextBox" svg:x="2cm" svg:y="8cm" svg:width="24cm" svg:height="2cm"><draw:text-box><text:p text:style-name="Subtitle"></text:p></draw:text-box></draw:frame>'+
    '</draw:page></office:presentation>',
};

// Impress gives unstyled frames a solid fill. Specify both the frame and
// text so a Quick edit title keeps its hierarchy in the full application.
function slideText(name:string,size:string,color:string,bold=false){
  return '<style:style style:name="'+name+'" style:family="paragraph">'+
    '<style:paragraph-properties fo:text-align="center"/>'+
    '<style:text-properties fo:color="'+color+'" fo:font-size="'+size+'" fo:font-weight="'+(bold?"bold":"normal")+'"/></style:style>';
}

export function blank(format:NewFormat){
  const frames=format==="odp" ? '<office:automatic-styles>'+
    '<style:style style:name="TextBox" style:family="graphic">'+
    '<style:graphic-properties draw:stroke="none" draw:fill="none" draw:textarea-vertical-align="middle"/></style:style>'+
    slideText("SlideTitle",slideTitle,"#193760",true)+slideText("Subtitle","22pt","#536682")+
    '</office:automatic-styles>' : "";
  const content='<office:document-content'+namespace+'>'+frames+'<office:body>'+bodies[format]+'</office:body></office:document-content>';
  return pack(format,content);
}

function pack(format:NewFormat,content:string){
  const title=format==="odp"?slideTitle:"23pt";
  const style='<office:document-styles'+namespace+'><office:styles>'+
    '<style:style style:name="Title" style:family="paragraph"><style:text-properties fo:color="#193760" fo:font-size="'+title+'" fo:font-weight="bold"/></style:style>'+
    '</office:styles><office:automatic-styles><style:page-layout style:name="Screen"><style:page-layout-properties '+
    (format==="odp"?'fo:page-width="28cm" fo:page-height="15.75cm" style:print-orientation="landscape"':'fo:page-width="21cm" fo:page-height="29.7cm" fo:margin="2cm"')+
    '/></style:page-layout></office:automatic-styles>'+
    '<office:master-styles><style:master-page style:name="Default" style:page-layout-name="Screen"/></office:master-styles></office:document-styles>';
  return openDocument(format,content,style);
}

export function openDocument(format:NewFormat,content:string,style:string){
  const type=formats[format].mime;
  const manifest='<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'+
    '<manifest:file-entry manifest:full-path="/" manifest:version="1.3" manifest:media-type="'+type+'"/>'+
    '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'+
    '<manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/></manifest:manifest>';
  const data=zipSync({mimetype:[strToU8(type),{level:0}],"content.xml":strToU8(content),"styles.xml":strToU8(style),"META-INF/manifest.xml":strToU8(manifest)});
  return new Blob([data as Uint8Array<ArrayBuffer>],{type});
}

export type WriterSource = {name:string; state:Pick<DocumentState,"runs"|"fields"|"items">};

// A Writer file is a snapshot. Only visible text and supported formatting
// belong in the package. Version history and live cursors stay with Sync.
export function writerCopy({runs,fields,items}:WriterSource["state"]){
  const xml=parse('<office:document-content'+namespace+'/>');
  const automatic=create(xml.documentElement,"automatic-styles");
  const body=create(create(xml.documentElement,"body"),"text");
  const defined=new Map<string,string>();
  function styleFor(marks:Style[]){
    const key=[...marks].sort().join(" ");
    const existing=defined.get(key);
    if(existing) return existing;
    const name="T"+(defined.size+1);
    defined.set(key,name);
    const style=create(automatic,"style",styles);
    style.setAttributeNS(styles,"style:name",name);
    style.setAttributeNS(styles,"style:family","text");
    const props=create(style,"text-properties");
    if(marks.includes("bold")) props.setAttributeNS(fo,"fo:font-weight","bold");
    if(marks.includes("italic")) props.setAttributeNS(fo,"fo:font-style","italic");
    if(marks.includes("underline")) props.setAttributeNS(styles,"style:text-underline-style","solid");
    if(marks.includes("highlight")) props.setAttributeNS(fo,"fo:background-color","#fff1a6");
    if(marks.includes("code")) props.setAttributeNS(fo,"fo:font-family","monospace");
    return name;
  }

  let paragraph=create(body,"p",textNS);
  for(const run of runs){
    const lines=run.text.split(/\r\n?|\n/);
    for(let i=0;i<lines.length;i++){
      if(i) paragraph=create(body,"p",textNS);
      if(!lines[i]) continue;
      const span=run.styles.length ? create(paragraph,"span") : paragraph;
      if(span!==paragraph) span.setAttributeNS(textNS,"text:style-name",styleFor(run.styles));
      appendOdfText(span,lines[i]);
    }
  }
  // As in the plain text export, preserve fields and ordered items as text.
  const entries=Object.entries(fields);
  if(entries.length) create(body,"p",textNS);
  for(const [label,value] of entries) appendOdfText(create(body,"p",textNS),label+": "+value);
  if(items.length) create(body,"p",textNS);
  for(const item of items) appendOdfText(create(body,"p",textNS),"• "+item);
  return pack("odt",new XMLSerializer().serializeToString(xml));
}
