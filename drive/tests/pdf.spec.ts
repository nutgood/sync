import { closeSync, openSync, writeSync } from "node:fs";
import { expect, register, test } from "./fixtures";
import { button, field, open, screenshot } from "./actions";
import { observe } from "./preview-reads";
import { previewRange } from "../src/preview-range";

test("a failed preview range retries the same bytes and respects cancellation",async()=>{
  const controller=new AbortController();
  let requests=0;
  const read=async()=>{
    requests++;
    if(requests===1) throw Error("Interrupted");
    return new Blob([requests===2?"a":"abc"]);
  };
  expect(await (await previewRange(read,3,controller.signal)).text()).toBe("abc");
  expect(requests).toBe(3);
  const waiting=previewRange(read,4,controller.signal);
  await Promise.resolve();
  controller.abort(new Error("closed"));
  await expect(waiting).rejects.toThrow("closed");
  expect(requests).toBe(4);
});

test("a short tail read recovers inside the open PDF",async({drive,page},info)=>{
  const name="Storm journal.pdf";
  const path=info.outputPath(name);
  writeDocument(path);
  await page.addInitScript(()=>{
    let tailRead=false;
    window.requestedRanges=[];
    for(const proto of [Worker.prototype,MessagePort.prototype]){
      proto.postMessage=new Proxy(proto.postMessage,{
        apply(send,receiver,args){
          const [message]=args, range=message?.request?.range;
          if(message?.request?.op==="read" && message.preview==="previews" && range?.[0]>64*1024*1024){
            window.requestedRanges.push([...range] as [number,number]);
            if(!tailRead){
              tailRead=true;
              args[0]={...message,request:{...message.request,range:[range[0],range[0]+1]}};
            }
          }
          return Reflect.apply(send,receiver,args);
        }
      });
    }
  });
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(path);
  await open(page,name).click();
  await expect(page.locator('canvas[aria-label="Page 1"]')).toBeVisible();
  const reads=await page.evaluate(()=>window.requestedRanges);
  expect(reads.length).toBeGreaterThan(1);
  expect(reads[1]).toEqual(reads[0]);
  await field(page,"Go to page").fill("2");
  await field(page,"Go to page").press("Enter");
  await expect(page.locator('canvas[aria-label="Page 2"]')).toBeVisible();
  await button(page,"Show selectable text").click();
  await expect(page.getByRole("article")).toContainText("Recording observations");
});

// A valid PDF with a large unreferenced object between two groups of pages.
// Reading its cross-reference table or jumping to the last page should
// never fetch the middle of that unused stream.
function writeDocument(path:string) {
  const fd=openSync(path,"w");
  let offset=0;
  function write(s:string){offset+=writeSync(fd,s,offset,"ascii");}
  const offsets:number[]=[];
  function object(body:string){
    offsets.push(offset);
    write(offsets.length+" 0 obj\n"+body+"\nendobj\n");
  }
  function page(title:string,subtitle:string){
    object("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 600 740] /Resources << /Font << /F1 3 0 R >> >> /Contents "+(offsets.length+2)+" 0 R >>");
    const content="0.10 0.24 0.34 rg 0 560 600 180 re f 0.5 0.96 0.83 rg 45 675 35 5 re f "+
      "BT /F1 26 Tf 1 1 1 rg 45 605 Td ("+title+") Tj ET "+
      "BT /F1 17 Tf 0.16 0.26 0.39 rg 45 490 Td ("+subtitle+") Tj ET\n";
    object("<< /Length "+content.length+" >>\nstream\n"+content+"endstream");
  }
  try {
    write("%PDF-1.7\n");
    object("<< /Type /Catalog /Pages 2 0 R >>");
    object("<< /Type /Pages /Count 3 /Kids [4 0 R 6 0 R 9 0 R] >>");
    object("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
    page("Fieldwork handbook","Planning a coastal survey");
    page("Recording observations","Take one sample at each station.");
    offsets.push(offset);
    const length=68*1024*1024;
    write("8 0 obj\n<< /Length "+length+" >>\nstream\n");
    offset+=length;
    write("\nendstream\nendobj\n");
    page("Weather and tides","Record the highest tide in the logbook.");
    const xref=offset;
    write("xref\n0 "+(offsets.length+1)+"\n0000000000 65535 f \n");
    for(const loc of offsets) write(String(loc).padStart(10,"0")+" 00000 n \n");
    write("trailer\n<< /Root 1 0 R /Size "+(offsets.length+1)+" >>\nstartxref\n"+xref+"\n%%EOF\n");
  } finally {closeSync(fd);}
}

test("large PDFs open by range, search across pages, rotate and show selectable text",async({drive,page},info)=>{
  const name="Coastal survey.pdf";
  const path=info.outputPath(name);
  writeDocument(path);
  await observe(page);
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(path);
  await expect(open(page,name)).toBeVisible({timeout:60000});
  await expect(page.locator(".transfer")).toHaveCount(0,{timeout:60000});
  await open(page,name).click();
  const canvas=page.locator('canvas[aria-label="Page 1"]');
  await expect(canvas).toBeVisible();
  await screenshot(page,"pdf-layout");
  const search=field(page,"Find in PDF");
  await search.fill("highest tide");
  await search.press("Enter");
  await expect(page.locator("article mark")).toHaveText("highest tide");
  await expect(field(page,"Go to page")).toHaveValue("3");
  await field(page,"Go to page").fill("2");
  await field(page,"Go to page").press("Enter");
  await field(page,"Go to page").blur();
  await expect(page.getByRole("article")).toContainText("Recording observations");
  await expect(page.getByText("Found on page 3")).toHaveCount(0);
  await button(page,"Show page layout").click();
  await expect(page.locator('canvas[aria-label="Page 2"]')).toBeVisible();
  await page.setViewportSize({width:390,height:800});
  await expect(search).toBeVisible();
  await expect.poll(()=>page.evaluate(()=>document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await screenshot(page,"pdf-mobile");
  await button(page,"Rotate clockwise").click();
  await expect.poll(()=>page.locator('canvas[aria-label="Page 2"]').evaluate((v:HTMLCanvasElement)=>v.width>v.height)).toBe(true);
  const reads=await page.evaluate(()=>window.requestedRanges);
  expect(reads.length).toBeGreaterThan(0);
  expect(reads).not.toContain(null);
  expect(reads.every(r=>r && (r[1]<=2*1024*1024 || r[0]>=66*1024*1024))).toBe(true);
  console.log("PDF reader and thumbnail bytes requested",reads.reduce((total,r)=>total+(r?r[1]-r[0]:0),0));
});
