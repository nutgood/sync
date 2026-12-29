import { condense, splice } from "../src/document";
import type { Edit } from "../src/types";
import { expect, test } from "./modules";
import type { Page } from "@playwright/test";

// The worker's side of a document: one text, applied exactly as submitted.
async function session(page:Page,text="Hello"){
  return page.evaluateHandle(async text=>{
    const load=(path:string)=>import(path);
    const [{DocumentSession},{RejectedError}]=await Promise.all([load("/src/document-session.svelte.ts"),load("/src/bridge.ts")]);
    const host={text,revision:0,fields:{} as Record<string,string>,sent:[] as Edit[][],reads:0,
      unread:0,failReads:0,wait:undefined as Promise<void>|undefined};
    const content=()=>({runs:host.text?[{text:host.text,marks:{}}]:[],fields:{...host.fields},items:[],
      frontier:{[host.revision]:1},tags:[],presence:[]});
    const bridge={async call(op:string,args:{edits:Edit[]}){
      if(op==="document"){
        host.reads++;
        if(host.failReads-->0) throw Error("Browser storage is busy");
        return content();
      }
      const {edits}=args;
      host.sent.push(edits);
      await host.wait;
      let next=[...host.text];
      const fields={...host.fields};
      for(const edit of edits){
        if(edit.op==="splice") next=next.slice(0,edit.at).concat([...edit.insert],next.slice(edit.at+edit.delete));
        if(edit.op==="field") fields[edit.key]=edit.value!;
        // As the engine does, refuse the batch at its first oversized step.
        const size=(value:string)=>new TextEncoder().encode(value).length;
        if(size(next.join(""))>512*1024 || Object.values(fields).some(value=>size(value)>512*1024))
          throw new RejectedError("This edit exceeds the document limits.");
      }
      host.text=next.join("");host.fields=fields;host.revision++;
      const editedFrontier={[host.revision]:1};
      return host.unread-->0?{editedFrontier}:{...content(),editedFrontier};
    }};
    const doc=new DocumentSession(bridge,{space:"s",id:"n"},()=>{});
    await doc.refresh();
    return {doc,host};
  },text);
}

test("condensed edits keep the net text and move formatting with it",()=>{
  const edits:Edit[]=[
    {op:"format",start:0,end:5,style:"bold",enabled:true},
    {op:"splice",at:0,delete:0,insert:"x".repeat(50)},
    {op:"splice",at:0,delete:50,insert:""},
    {op:"splice",at:0,delete:0,insert:"🌄 "},
  ];
  expect(condense(edits,"Hello","🌄 Hello")).toEqual([
    splice("Hello","🌄 Hello"),{op:"format",start:2,end:7,style:"bold",enabled:true},
  ]);
  expect(condense(edits.slice(1,3),"Hello","Hello")).toEqual([]);
});

test("undoing an oversized paste lets later typing save",async({sources})=>{
  const handle=await session(sources);
  const state=await handle.evaluate(async({doc,host})=>{
    doc.text("Hello"+"x".repeat(600_000),600_005);
    const oversized=await doc.save(),failure=doc.failure,sent=host.sent.length;
    doc.text("Hello",5);
    const undone=await doc.save(),cleared=doc.failure;
    doc.text("Hello there",11);
    const typed=await doc.save();
    return {oversized,failure,sent,undone,cleared,typed,text:host.text,edits:host.sent};
  });
  expect(state).toMatchObject({oversized:false,sent:0,undone:true,cleared:"",typed:true,text:"Hello there"});
  expect(state.failure).toContain("512 KB");
  expect(state.edits).toEqual([[{op:"splice",at:5,delete:0,insert:" there"}]]);
});

test("text the engine refuses is replaced by its net change",async({sources})=>{
  const handle=await session(sources);
  // Both steps arrive in one batch. Only the final text fits.
  const state=await handle.evaluate(async({doc,host})=>{
    doc.text("Hello"+"x".repeat(600_000),600_005);
    doc.text("Hello!",6);
    const first=await doc.save(),failure=doc.failure;
    const retried=await doc.save();
    return {first,failure,retried,text:host.text,dirty:doc.dirty};
  });
  expect(state).toEqual({first:false,failure:"This edit exceeds the document limits.",retried:true,text:"Hello!",dirty:false});
});

test("a refused field is rolled back and doesn’t block the text",async({sources})=>{
  const handle=await session(sources);
  const state=await handle.evaluate(async({doc,host})=>{
    doc.enqueue({op:"field",key:"Summary",value:"x".repeat(600_000)});
    await doc.save();
    const refused={dirty:doc.dirty,failure:doc.failure,notice:doc.notice};
    // The regular poll must not hide why the change is missing.
    await doc.refresh();
    const polled=doc.notice;
    doc.text("Hello there",11);
    return {refused,polled,saved:await doc.save(),notice:doc.notice,text:host.text,fields:host.fields};
  });
  expect(state).toEqual({refused:{dirty:false,failure:"",notice:"This edit exceeds the document limits."},
    polled:"This edit exceeds the document limits.",saved:true,notice:"",text:"Hello there",fields:{}});
});

test("a stored edit isn’t repeated when the document can’t be read back",async({sources})=>{
  const handle=await session(sources);
  const state=await handle.evaluate(async({doc,host})=>{
    host.unread=1;host.failReads=1;
    doc.text("Hello there",11);
    const stored=await doc.save();
    await new Promise(resolve=>setTimeout(resolve));
    const after={dirty:doc.dirty,stale:doc.stale,draft:doc.draft};
    doc.text("Hello there!",12);
    const saved=await doc.save();
    return {stored,after,saved,stale:doc.stale,text:host.text,edits:host.sent.flat()};
  });
  expect(state).toMatchObject({stored:true,after:{dirty:false,stale:true,draft:"Hello there"},saved:true,stale:false,text:"Hello there!"});
  expect(state.edits).toEqual([{op:"splice",at:5,delete:0,insert:" there"},{op:"splice",at:11,delete:0,insert:"!"}]);
});

test("typing during a save continues from the stored text when it can’t be read back",async({sources})=>{
  const handle=await session(sources);
  const state=await handle.evaluate(async({doc,host})=>{
    let release!:()=>void;
    host.unread=1;host.wait=new Promise<void>(resolve=>release=resolve);
    doc.text("Hello there",11);
    const saving=doc.save();
    doc.text("Hello there!",12);
    release();
    return {saved:await saving,text:host.text,stale:doc.stale,sent:host.sent.length};
  });
  expect(state).toEqual({saved:true,text:"Hello there!",stale:false,sent:2});
});
