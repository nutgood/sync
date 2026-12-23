import type { WorkerMessage } from "../src/types";
import { expect, inspectWorker, register, test } from "./fixtures";
import { button, sync } from "./actions";

test("an idle folder refreshes immediately and a burst during a slow listing causes one catch-up",async({drive,page})=>{
  await inspectWorker(page);
  // Install before navigation. Replacing performance.now() after the
  // first listing would move the engine's refresh deadline into the future.
  await page.clock.install();
  await page.addInitScript(()=>{
    const Base=window.Worker;
    window.Worker=class extends Base {
      private listening=false;
      postMessage(packet:WorkerMessage, options?:StructuredSerializeOptions|Transferable[]) {
        const send=()=>super.postMessage(packet,Array.isArray(options)?{transfer:options}:options);
        if("request" in packet && packet.request.op==="spaces"){
          if(!this.listening){
            this.listening=true;
            window.addEventListener("folder-change",()=>{
              this.dispatchEvent(new MessageEvent("message",{data:{event:{type:"changed"}}}));
            });
          }
          const log=document.documentElement.dataset;
          if(log.listings!==undefined){
            log.listings=String(Number(log.listings)+1);
            if(log.listings==="1"){
              window.addEventListener("finish-listing",send,{once:true});
              return;
            }
          }
        }
        send();
      }
    };
  });
  await register(page,drive.setup);
  await sync(page);
  // Wait for an actual listing to complete, not just the network sync.
  await button(page,"Starred").click();
  await expect(page.getByText("No starred items",{exact:true})).toBeVisible();
  await page.clock.pauseAt(await page.evaluate(()=>Date.now()+2000));
  const listings=()=>page.locator("html").getAttribute("data-listings");
  await page.evaluate(()=>{
    document.documentElement.dataset.listings="0";
    window.dispatchEvent(new Event("folder-change"));
  });
  // No timer has fired since the change event.
  expect(await listings()).toBe("1");
  await page.evaluate(()=>{
    for(let i=0;i<20;i++) window.dispatchEvent(new Event("folder-change"));
  });
  await page.clock.fastForward(1000);
  expect(await listings()).toBe("1");
  await page.evaluate(()=>{window.dispatchEvent(new Event("finish-listing"));});
  await expect.poll(listings).toBe("2");
  await page.clock.fastForward(1000);
  expect(await listings()).toBe("2");
  await page.clock.resume();
});
