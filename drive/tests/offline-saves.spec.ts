import { expect, test } from "./modules";

// The first component compiles while its other modules wait for the server.
test.use({actionTimeout:60_000});

test("an offline save can be cancelled without stopping the next one",async({sources:page})=>{
  const result=await page.evaluate(async()=>{
    const load=(path:string)=>import(path);
    const [{OfflineSaves},{CancelledError,OfflineError}]=await Promise.all([
      load("/src/offline-saves.svelte.ts"),load("/src/bridge.ts")]);
    const calls:string[]=[];
    const running=new Map<string,{done:(value:unknown)=>void; fail:(error:Error)=>void}>();
    let refuse=false;
    const saves=new OfflineSaves({call(_:string,{node,on}:{node:string;on:boolean}){
      calls.push((on?"save ":"remove ")+node);
      if(on) return new Promise((done,fail)=>running.set(node,{done,fail}));
      if(refuse) return Promise.reject(new Error("Storage is busy"));
      running.get(node)?.fail(new CancelledError("cancelled"));
      return Promise.resolve(null);
    }});
    const tick=()=>new Promise(done=>setTimeout(done));
    const at=(node:string)=>({space:"s",node});
    const shown=()=>saves.items.map((item:{node:string})=>item.node).join();
    const out:Record<string,unknown>={};

    const first=saves.save(at("a"),"A",true), second=saves.save(at("b"),"B",true), third=saves.save(at("c"),"C",true);
    await tick();
    out.oneAtATime=calls.join();
    await saves.cancel(saves.find(at("b")));
    out.waiting=shown();
    await saves.cancel(saves.find(at("a")));
    out.cancelled=[await first,await second];
    await tick();
    out.afterCancel=calls.join();
    running.get("c")!.done({state:"ready"});
    out.third=await third;

    // A saved copy must survive a retry, so there is nothing to cancel.
    calls.length=0;
    const retry=saves.save(at("d"),"D",false);
    await tick();
    await saves.cancel(saves.find(at("d")));
    running.get("d")!.fail(new OfflineError("offline"));
    out.retry=[await retry.catch((error:Error)=>error instanceof OfflineError),calls.join()];

    // It can finish at the moment of the cancellation.
    calls.length=0;
    const late=saves.save(at("e"),"E",true);
    await tick();
    const {done}=running.get("e")!;
    running.delete("e");
    const cancelling=saves.cancel(saves.find(at("e")));
    done({state:"ready"});
    await cancelling;
    out.late=[await late,calls.join()];

    calls.length=0;
    refuse=true;
    const kept=saves.save(at("f"),"F",true);
    await tick();
    out.refused=await saves.cancel(saves.find(at("f"))).catch((error:Error)=>error.message);
    running.get("f")!.done({state:"ready"});
    out.kept=await kept;
    out.left=shown();
    return out;
  });
  expect(result).toEqual({
    oneAtATime:"save a",
    waiting:"a,c",
    cancelled:[undefined,undefined],
    afterCancel:"save a,remove b,remove a,save c",
    third:{state:"ready"},
    retry:[true,"save d"],
    late:[undefined,"save e,remove e,remove e"],
    refused:"Storage is busy",
    kept:{state:"ready"},
    left:"",
  });
});

test("a copy over the shared limit suggests freeing space and can be retried",async({sources:page})=>{
  // Unbundled, the icon package is thousands of requests.
  const icons=["ChevronRight","CircleMinus","CircleCheck","CloudAlert","Database","HardDriveDownload","LoaderCircle"];
  await page.route("**/@lucide/svelte/dist/lucide-svelte.js*",route=>route.fulfill({
    contentType:"text/javascript",body:icons.map(name=>`export const ${name}=()=>{};`).join("\n")}));
  await page.evaluate(async()=>{
    const load=(path:string)=>import(path);
    const [{mount},{default:Summary}]=await Promise.all([load("/@id/svelte"),load("/src/OfflineSummary.svelte")]);
    const state=window as unknown as {saved:unknown[]};
    state.saved=[];
    const item={space:"home",node:"n",files:1,documents:0,bytes:9,skipped:0,state:"tooLarge",entry:{id:"n",name:"Field trip"}};
    mount(Summary,{target:document.body,props:{
      offline:{used:10,limit:10,items:[item],databases:[{space:"home",name:"trips",version:1,state:"tooLarge",bytes:1,events:1}]},
      home:"home",busy:false,canSave:true,spaces:new Map(),saving:()=>false,
      save:({space,node}:{space:string;node:string},name:string,first:boolean)=>state.saved.push([space,node,name,first]),
      remove:()=>{},openDatabase:()=>{},removeDatabase:()=>{},
    }});
  });
  const issue=page.getByRole("status").filter({hasText:"Field trip"});
  await expect(issue).toContainText("Not enough offline space");
  await expect(issue).toContainText("Remove another offline copy");
  await expect(page.locator(".db-status")).toContainText("Remove another offline copy and try again");
  await issue.getByRole("button",{name:"Try again"}).click();
  expect(await page.evaluate(()=>(window as unknown as {saved:unknown[]}).saved)).toEqual([["home","n","Field trip",false]]);
});
