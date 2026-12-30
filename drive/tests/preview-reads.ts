import { expect, type Page } from "@playwright/test";

export type Span = [number, number];
declare global { interface Window { requestedRanges: (Span|null)[] } }

// Record the actual requests to the preview readers, including any
// accidental whole-file fallback. Never log link URLs or account data.
export async function observe(page: Page) {
  await page.addInitScript(() => {
    window.requestedRanges = [];
    for (const proto of [Worker.prototype, MessagePort.prototype]) {
      proto.postMessage = new Proxy(proto.postMessage, {
        apply(send, receiver, args) {
          const [message] = args;
          if (message?.request?.op === "read" && message.preview === "previews")
            window.requestedRanges.push(message.request.range ?? null);
          if (message?.request?.op === "filesystemRead" && message.preview === "previews") {
            const {offset,length}=message.request.read;
            window.requestedRanges.push([offset,offset+length]);
          }
          return Reflect.apply(send, receiver, args);
        }
      });
    }
  });
}

export async function play(page: Page, size: number, pause=0) {
  const video = page.locator("video");
  await expect(video).toBeVisible();
  await expect(video).toHaveAttribute("src", /^\/\.drive-media\/[a-f0-9]{32}$/);
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.readyState)).toBeGreaterThan(0);
  await video.evaluate((v: HTMLVideoElement) => { void v.play(); });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) => v.currentTime)).toBeGreaterThan(0.05);
  const first = await page.evaluate(() => window.requestedRanges.slice());
  expect(first.length).toBeGreaterThan(0);
  expect(first).not.toContain(null);
  const total = (spans: (Span|null)[]) => spans.reduce((sum,r) => sum + (r ? r[1]-r[0] : size),0);
  expect(total(first)).toBeLessThan(size / 2);
  if(pause>0){
    // Optional long-running coverage for engines that retire idle workers.
    await video.evaluate((v:HTMLVideoElement)=>v.pause());
    await page.waitForTimeout(pause);
    await video.evaluate((v:HTMLVideoElement)=>{void v.play();});
  }
  const seconds = await video.evaluate((v: HTMLVideoElement) => {
    v.currentTime = v.duration * .85;
    return v.duration * .85;
  });
  await expect.poll(() => video.evaluate((v: HTMLVideoElement) =>
    !v.seeking && v.readyState >= 2 ? v.currentTime : 0)).toBeGreaterThan(seconds);
  await video.evaluate((v: HTMLVideoElement) => v.pause());
  const ranges = await page.evaluate(() => window.requestedRanges.slice());
  expect(ranges).not.toContain(null);
  expect(ranges.some(r => r && r[0] > size * .7 && r[0] < size * .95)).toBe(true);
  expect(ranges.every(r => r && r[1] - r[0] <= 4 * 1024 * 1024)).toBe(true);
  expect(total(ranges)).toBeLessThan(size);
  console.log(JSON.stringify({size,firstFrameBytes:total(first),throughSeekBytes:total(ranges),requests:ranges.length}));
}

// Keep the old row clickable while a real save completes in the worker.
export async function holdListings(page:Page) {
  await page.evaluate(()=>{
    for(const proto of [Worker.prototype,MessagePort.prototype]){
      const send=proto.postMessage;
      proto.postMessage=new Proxy(send,{apply(fn,port,args){
        const request=args[0]?.request;
        if(request?.op==="list" || (request?.op==="filesystem" && request.action?.op==="list")){
          document.documentElement.dataset.listing="waiting";
          window.addEventListener("resume-list",()=>{Reflect.apply(fn,port,args);},{once:true});
          return;
        }
        return Reflect.apply(fn,port,args);
      }});
      window.addEventListener("resume-list",()=>{proto.postMessage=send;},{once:true});
    }
  });
  return ()=>page.evaluate(()=>window.dispatchEvent(new Event("resume-list")));
}
