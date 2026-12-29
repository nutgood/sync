import type { Page } from "@playwright/test";
import { expect, test } from "./modules";

type Sent = {request?:{op:string}; detach?:boolean};
type Peer = {sent:Sent[]; port:MessagePort};
type Lab = {peers:Peer[]; made:number};

// Stand in for the browser's side of a shared worker. The test decides
// which connections are ever answered.
async function lab(page:Page) {
  await page.clock.install();
  await page.evaluate(()=>{
    const lab:Lab={peers:[],made:0};
    Object.assign(window,{lab});
    window.SharedWorker=class {
      port:MessagePort;
      onerror=null;
      constructor() {
        const {port1,port2}=new MessageChannel();
        this.port=port1;
        const sent:Sent[]=[];
        port2.onmessage=({data})=>sent.push(data);
        lab.made++;
        lab.peers.push({sent,port:port2});
      }
    } as unknown as typeof SharedWorker;
  });
}
const made=(page:Page)=>page.evaluate(()=>(window as unknown as {lab:Lab}).lab.made);
const sent=(page:Page)=>page.evaluate(()=>(window as unknown as {lab:Lab}).lab.peers.map(p=>
  p.sent.map(m=>m.request?.op ?? (m.detach ? "detach" : "other"))));
const answer=(page:Page,index:number,reply:object)=>page.evaluate(([i,reply])=>
  (window as unknown as {lab:Lab}).lab.peers[i].port.postMessage(reply),[index,reply] as const);
const hello=(page:Page,index:number)=>answer(page,index,{hello:true});

function resume(page:Page) {
  return page.evaluateHandle(async()=>{
    const load=(path:string)=>import(path);
    const {Bridge}=await load("/src/bridge.ts");
    const bridge=new Bridge({session:crypto.randomUUID()});
    const state={result:undefined as unknown,error:""};
    bridge.call("resume",{handoff:{id:"pass",iv:[],sealed:[]}})
      .then((value:unknown)=>{state.result=value;},(err:Error)=>{state.error=err.message;});
    return {bridge,state};
  });
}

test("a lost connection is replaced and never receives the one-use pass",async({sources:page})=>{
  await lab(page);
  const tab=await resume(page);
  await page.clock.runFor(900);
  expect(await made(page)).toBe(1);
  await page.clock.runFor(200);
  expect(await made(page)).toBe(2);
  // The first connection stays until another one is answered.
  expect(await sent(page)).toEqual([[],[]]);
  await hello(page,1);
  await expect.poll(()=>sent(page)).toEqual([["detach"],["resume"]]);
  await answer(page,1,{id:1,value:"open"});
  await expect.poll(()=>tab.evaluate(({state})=>state.result)).toBe("open");
  await page.clock.runFor(300_000);
  expect(await made(page)).toBe(2);
});

test("a slow worker keeps its first connection when it finally answers",async({sources:page})=>{
  await lab(page);
  await resume(page);
  await page.clock.runFor(1100);
  expect(await made(page)).toBe(2);
  await hello(page,0);
  await expect.poll(()=>sent(page)).toEqual([["resume"],["detach"]]);
  // A late answer from the connection that was let go changes nothing.
  await hello(page,1);
  await page.clock.runFor(300_000);
  expect(await sent(page)).toEqual([["resume"],["detach"]]);
});

test("waits grow and end in a start error instead of an endless spinner",async({sources:page})=>{
  await lab(page);
  const tab=await resume(page);
  for (const [seconds,count] of [[1,2],[2,3],[4,4],[8,5],[16,6],[32,7]]) {
    await page.clock.runFor(seconds*1000);
    expect(await made(page)).toBe(count);
  }
  expect(await tab.evaluate(({state})=>state.error)).toBe("");
  await page.clock.runFor(64_000);
  await expect.poll(()=>tab.evaluate(({state})=>state.error)).toContain("Drive couldn’t start");
  expect((await sent(page)).flat()).not.toContain("resume");
});

test("a tab that is joining learns that another tab signed out",async({sources:page})=>{
  await lab(page);
  const tab=await resume(page);
  await hello(page,0);
  await expect.poll(()=>sent(page)).toEqual([["resume"]]);
  await answer(page,0,{event:{type:"signedOut",message:"Signed out in another tab."}});
  await expect.poll(()=>tab.evaluate(({state})=>state.error)).toBe("Signed out in another tab.");
  expect(await tab.evaluate(({bridge})=>bridge.call("home").catch((err:Error)=>err.message))).toBe("Signed out in another tab.");
});
