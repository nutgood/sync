import { zipSync, strToU8 } from "fflate";
import { formats } from "./formats";
import { textNS,officeNS,tableNS,drawNS } from "./xml";

export type NewFormat="odt"|"ods"|"odp";
const styles="urn:oasis:names:tc:opendocument:xmlns:style:1.0";
const fo="urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0";
const svg="urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0";
const namespace=' xmlns:office="'+officeNS+'" xmlns:style="'+styles+'" xmlns:fo="'+fo+'" xmlns:text="'+textNS+
  '" xmlns:table="'+tableNS+'" xmlns:draw="'+drawNS+'" xmlns:svg="'+svg+'" office:version="1.3"';

const bodies={
  odt:'<office:text><text:h text:outline-level="1" text:style-name="Title">Untitled document</text:h><text:p>Start writing here.</text:p></office:text>',
  ods:'<office:spreadsheet><table:table table:name="Sheet 1"><table:table-column table:number-columns-repeated="8"/>'+
    ('<table:table-row>'+'<table:table-cell><text:p/></table:table-cell>'.repeat(8)+'</table:table-row>').repeat(40)+
    '</table:table></office:spreadsheet>',
  odp:'<office:presentation><draw:page draw:name="Slide 1" draw:master-page-name="Default">'+
    '<draw:frame draw:style-name="TextBox" svg:x="2cm" svg:y="5cm" svg:width="24cm" svg:height="2.8cm"><draw:text-box><text:p text:style-name="SlideTitle"><text:span text:style-name="SlideTitleText">Presentation title</text:span></text:p></draw:text-box></draw:frame>'+
    '<draw:frame draw:style-name="TextBox" svg:x="2cm" svg:y="8cm" svg:width="24cm" svg:height="2cm"><draw:text-box><text:p text:style-name="Subtitle"><text:span text:style-name="SubtitleText">Add a subtitle</text:span></text:p></draw:text-box></draw:frame>'+
    '</draw:page></office:presentation>',
};

// Impress gives unstyled frames a solid fill. Specify both the frame and
// text so a Quick edit title keeps its hierarchy in the full application.
function slideText(name:string,size:string,color:string,bold=false){
  return '<style:style style:name="'+name+'" style:family="paragraph">'+
    '<style:paragraph-properties fo:text-align="center"/></style:style>'+
    '<style:style style:name="'+name+'Text" style:family="text">'+
    '<style:text-properties fo:color="'+color+'" fo:font-size="'+size+'" fo:font-weight="'+(bold?"bold":"normal")+'"/></style:style>';
}

export function blank(format:NewFormat){
  const type=formats[format].mime;
  const title=format==="odp"?"36pt":"23pt";
  const frames=format==="odp" ? '<office:automatic-styles>'+
    '<style:style style:name="TextBox" style:family="graphic">'+
    '<style:graphic-properties draw:stroke="none" draw:fill="none" draw:textarea-vertical-align="middle"/></style:style>'+
    slideText("SlideTitle",title,"#193760",true)+slideText("Subtitle","22pt","#536682")+
    '</office:automatic-styles>' : "";
  const content='<office:document-content'+namespace+'>'+frames+'<office:body>'+bodies[format]+'</office:body></office:document-content>';
  const style='<office:document-styles'+namespace+'><office:styles>'+
    '<style:style style:name="Title" style:family="paragraph"><style:text-properties fo:color="#193760" fo:font-size="'+title+'" fo:font-weight="bold"/></style:style>'+
    '</office:styles><office:automatic-styles><style:page-layout style:name="Screen"><style:page-layout-properties '+
    (format==="odp"?'fo:page-width="28cm" fo:page-height="15.75cm" style:print-orientation="landscape"':'fo:page-width="21cm" fo:page-height="29.7cm" fo:margin="2cm"')+
    '/></style:page-layout></office:automatic-styles>'+
    '<office:master-styles><style:master-page style:name="Default" style:page-layout-name="Screen"/></office:master-styles></office:document-styles>';
  const manifest='<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.3">'+
    '<manifest:file-entry manifest:full-path="/" manifest:version="1.3" manifest:media-type="'+type+'"/>'+
    '<manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/>'+
    '<manifest:file-entry manifest:full-path="styles.xml" manifest:media-type="text/xml"/></manifest:manifest>';
  const data=zipSync({mimetype:[strToU8(type),{level:0}],"content.xml":strToU8(content),"styles.xml":strToU8(style),"META-INF/manifest.xml":strToU8(manifest)});
  return new Blob([data as Uint8Array<ArrayBuffer>],{type});
}
