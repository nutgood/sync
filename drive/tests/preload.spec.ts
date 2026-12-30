import { test, expect } from "./modules";

test("a viewer can load for over 30 seconds and retry a stalled script", async ({sources:page})=>{
  await page.clock.install();
  const downloads=await page.evaluateHandle(async()=>{
    const path="/src/preload.ts";
    const {preload}=await import(path);
    let attempts=0;
    const status=["loading","loading"];
    window.fetch=async(url,init)=>new Response(new ReadableStream({
      start(controller){
        const signal=init!.signal!;
        signal.addEventListener("abort",()=>controller.error(signal.reason),{once:true});
        // One file stalls on the first attempt. The other keeps making
        // progress, even though it takes more than 30 seconds in total.
        if(String(url).endsWith("retry.js") && !attempts++) return;
        const send=()=>controller.enqueue(new Uint8Array([1]));
        send();
        setTimeout(send,20_000);
        setTimeout(()=>{if(!signal.aborted) controller.close();},40_000);
      },
    }),{headers:{"Content-Type":"text/javascript"}});
    const open=(i:number)=>{
      status[i]="loading";
      preload(async()=>{status[i]="open";},[i?"retry.js":"slow.js"])
        .catch(()=>{status[i]="failed";});
    };
    open(0);
    open(1);
    return {status,open};
  });
  await page.clock.runFor(41_000);
  expect(await downloads.evaluate(d=>d.status)).toEqual(["open","failed"]);
  await downloads.evaluate(d=>d.open(1));
  await page.clock.runFor(41_000);
  expect(await downloads.evaluate(d=>d.status)).toEqual(["open","open"]);
});
