import { writeDocument } from "./pdf-fixture";
import { expect, register, test } from "./fixtures";
import { button, field, open, screenshot } from "./actions";
import { observe } from "./preview-reads";
import { previewRange } from "../src/preview-range";

declare global { interface Window { offlineReads:boolean; failedReads:number } }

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

test("a PDF recovers on the same page after its connection fails for longer than the retries",async({drive,page},info)=>{
  const name="Harbour plan.pdf";
  const path=info.outputPath(name);
  writeDocument(path,8*1024*1024,4*1024*1024);
  await page.addInitScript(()=>{
    window.failedReads=0;
    for(const proto of [Worker.prototype,MessagePort.prototype]){
      proto.postMessage=new Proxy(proto.postMessage,{
        apply(send,receiver,args){
          const [message]=args, range=message?.request?.range;
          if(message?.request?.op==="read" && message.preview==="previews" && range && window.offlineReads){
            // An empty reply stands for a transfer that was cut off.
            window.failedReads++;
            args[0]={...message,request:{...message.request,range:[range[0],range[0]+1]}};
          }
          return Reflect.apply(send,receiver,args);
        }
      });
    }
  });
  await register(page,drive.setup);
  await field(page,"Select files to upload").setInputFiles(path);
  await expect(open(page,name)).toBeVisible({timeout:60000});
  await expect(page.locator(".transfer")).toHaveCount(0,{timeout:60000});
  await open(page,name).click();
  await expect(page.locator('canvas[aria-label="Page 1"]')).toBeVisible();
  await page.evaluate(()=>{window.offlineReads=true;});
  await field(page,"Go to page").fill("3");
  await field(page,"Go to page").press("Enter");
  const alert=page.getByRole("alert").filter({hasText:"Part of this PDF"});
  await expect(alert).toBeVisible();
  const failed=await page.evaluate(()=>window.failedReads);
  expect(failed).toBeGreaterThanOrEqual(3);
  await button(page,"Retry").click();
  await expect.poll(()=>page.evaluate(()=>window.failedReads)).toBeGreaterThanOrEqual(failed+3);
  await expect(alert).toBeVisible();
  await page.evaluate(()=>{window.offlineReads=false;});
  await button(page,"Retry").click();
  await expect(page.locator('canvas[aria-label="Page 3"]')).toBeVisible();
  await expect(alert).toHaveCount(0);
  await expect(field(page,"Go to page")).toHaveValue("3");
});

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
