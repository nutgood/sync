import { Archive, type PackageParts } from "./archive";
import { formats, type Extension } from "./formats";
import { all, attr, create, documentPages, drawNS, first, parse, slide, tableNS, type Cell, type Line, type Page } from "./xml";
import { cellStyles, grid, inlineText, invalidate, odfStyles, protectMatrices, table } from "./sheets";
import { columnUses, linkTable, slicers, tablePaths } from "./tables";

function ordered(meta:Document,relations:Document|undefined,presentation:boolean){
  const nodes=all(meta,presentation?"sldId":"sheet");
  const map=new Map<string,string>();
  for(const item of relations?all(relations,"Relationship"):[]){
    const target=attr(item,"Target")?.replace(/^\/?(ppt|xl)\//,"");
    if(target && attr(item,"TargetMode")!=="External") map.set(attr(item,"Id")??"",target);
  }
  return nodes.flatMap((n,index)=>{
    const hidden=attr(n,"state")?.toLowerCase().includes("hidden");
    const id=Array.from(n.attributes).find(a=>a.localName==="id" && !!a.namespaceURI);
    const path=map.get(id?.value??"") ?? (presentation?"slides/slide":"worksheets/sheet")+(index+1)+".xml";
    const title=attr(n,"name")||"Sheet "+(index+1);
    return [{path:(presentation?"ppt/":"xl/")+path,title,hidden,index}];
  });
}

export function pageText(page:Page){
  return page.rows ? [page.title,...page.rows.map(row=>row.cells.map(c=>c.text).join("  "))].join("\n")
    : page.lines.map(line=>line.text).join("\n");
}

// Styles have no effect on the size budget. A workbook with too many of
// them still opens, with its dates shown as serial numbers.
function stylesheet(xml:string|undefined){
  if(xml===undefined || xml.split("<",100_001).length>100_000) return;
  try {return parse(xml||"<styles/>");}
  catch { /* The full editor can still make sense of them. */ }
}

export class Basic {
  private files=new Archive();
  private docs=new Map<string,Document>();
  private changes=new Set<string>();
  pages:Page[]=[];
  readonly=false;
  limited=false;
  constructor(public ext:Extension){}
  async load(blob:Blob,template=false){
    try {
      const pkg=await this.files.open(blob,this.ext,template);
      this.readonly=pkg.readonly;
      this.limited=pkg.limited;
      if(!this.limited) this.read(pkg);
      if(!this.pages.length) this.limited=true;
      return this;
    } catch(error){this.dispose();throw error;}
  }
  private read({parts,styles}:PackageParts){
    let budget=35_000;
    const doc=(path:string)=>{
      const xml=parts[path];
      if(!xml) {this.limited=true;return;}
      // Large or exceptionally dense XML is left for the full suite.
      budget-=xml.split("<",budget+2).length;
      if(budget<0) {this.limited=true;return;}
      const d=parse(xml);
      this.docs.set(path,d);
      return d;
    };
    const results=new Set<Element>();
    let invalidated=false;
    const dirty=()=>{
      if(invalidated || this.kind!=="spreadsheet") return;
      invalidated=true;
      for(const [path,part] of this.docs){
        if(path==="xl/workbook.xml"){
          let calc=first(part,"calcPr");
          if(!calc){
            calc=create(part.documentElement,"calcPr");
            const after=["oleSize","customWorkbookViews","pivotCaches","smartTagPr","smartTagTypes","webPublishing","fileRecoveryPr","webPublishObjects","extLst"];
            const next=Array.from(part.documentElement.children).find(item=>after.includes(item.localName));
            if(next) next.before(calc);
          }
          calc.setAttribute("fullCalcOnLoad","1");
          this.changes.add(path);
        } else if(invalidate(part,this.ext==="ods",results)) this.changes.add(path);
      }
      for(const page of this.pages) for(const row of page.rows??[]) for(const cell of row.cells){
        if(cell.formula) cell.text="";
      }
    };
    function disableCells(pages:Page[]){
      for(const page of pages) for(const row of page.rows??[]) for(const cell of row.cells) cell.write=undefined;
    }
    const accept=(path:string,pages:Page[])=>{
      for(const page of pages){
        const watch=(line:Line & Pick<Cell,"check">)=>{
          const write=line.write;
          if(!write || this.readonly) {line.write=undefined;return;}
          line.write=value=>{
            if(value===line.text) return;
            const clean=value.replace(/[\x00-\x08\x0b\x0c\x0e-\x1f]/g,"");
            if(line.check?.(clean)?.error) return;
            const stored=write(clean);
            dirty();
            this.changes.add(path);
            line.text=stored??clean;
          };
        };
        for(const line of page.lines) watch(line);
        for(const row of page.rows??[]) for(const c of row.cells) watch(c);
        if(page.rows && (page.rows.length>=2000 || page.rows.some(r=>r.cells.some(c=>c.col>=255)))) this.limited=true;
        this.pages.push(page);
      }
    };
    const ext=this.ext;
    if(ext==="odt" || ext==="ods" || ext==="odp" || ext==="docx"){
      const path=ext==="docx"?"word/document.xml":"content.xml";
      const content=doc(path);
      if(!content) return;
      const safe=ext!=="ods" || protectMatrices(content,true,results);
      const format=ext==="ods" && odfStyles(content,stylesheet(styles));
      const pages=ext==="odp" ? all(content,"page",drawNS).map((p,i)=>({...slide(p,i+1,true),index:i})) :
        format ? all(content,"table",tableNS).map((t,i)=>({...table(t,i+1,results,format),index:i})) : documentPages(content,ext==="odt");
      if(!safe) disableCells(pages);
      accept(path,pages);
      return;
    }
    const presentation=ext==="pptx";
    const main=presentation?"ppt/presentation.xml":"xl/workbook.xml";
    const meta=doc(main);
    if(!meta) return;
    const refs=doc(presentation?"ppt/_rels/presentation.xml.rels":"xl/_rels/workbook.xml.rels");
    const shared=parts["xl/sharedStrings.xml"] && doc("xl/sharedStrings.xml");
    const strings=shared ? all(shared,"si").map(inlineText) : [];
    const look=presentation?undefined:cellStyles(stylesheet(styles),meta);
    const used=columnUses(this.docs.values());
    let incomplete=false;
    for(const {path,title,hidden,index} of ordered(meta,refs,presentation)){
      const part=doc(path);
      if(!part){incomplete=true;continue;}
      if(!presentation && !protectMatrices(part,false,results)) incomplete=true;
      if(hidden) continue;
      if(presentation && attr(part.documentElement,"show")==="0") continue;
      if(!look){accept(path,[{...slide(part.documentElement,this.pages.length+1,false),index}]);continue;}
      const page={...grid(part,title,strings,results,look),index};
      const tables=tablePaths(part,path,()=>doc(path.replace(/[^/]+$/,"_rels/$&.rels")));
      for(const name of tables??[]){
        const table=doc(name);
        if(!table || !linkTable(table.documentElement,page,used,slicers(meta),()=>this.changes.add(name))) incomplete=true;
      }
      if(!tables) incomplete=true;
      accept(path,[page]);
    }
    // Don't edit inputs if we couldn't inspect every dependent sheet.
    if(!presentation && incomplete) disableCells(this.pages);
  }
  get text(){return this.pages.map(pageText).join("\n").slice(0,32_000);}
  get editable(){
    return !this.readonly && this.pages.some(page=>page.lines.some(l=>l.write)||page.rows?.some(row=>row.cells.some(c=>c.write)));
  }
  get kind(){return formats[this.ext].kind;}
  parts(){
    const serializer=new XMLSerializer();
    const changes:Record<string,string>={};
    for(const path of this.changes) changes[path]=serializer.serializeToString(this.docs.get(path)!);
    return changes;
  }
  snapshot(changes=this.parts()){
    return this.files.save(changes);
  }
  dispose(){
    this.files.dispose();
    this.docs.clear();
  }
}
