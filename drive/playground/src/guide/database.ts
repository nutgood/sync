import {bytes, writes} from "../model";
import {transferMetrics} from "../storage";
import {delta, expect, fact, object, online, position, sync, table, tx, type Lesson} from "./lesson";

const mb=1024*1024;
export const database:Lesson={
  id:"database",group:"How changes travel",short:"Inside the database",title:"What counts as a saved change?",
  lead:"Follow a file as the laptop sends it to the server. Then stop a change to the database halfway through.",
  scene:"spaces",
  intro:s=>({
    title:"Two places to look",
    text:"The server puts file bytes in a store for files and file parts. Sync calls each stored piece an object. The database keeps track of which objects belong to each file.",
    facts:[fact("Objects in storage",s.objects.length,object()),fact("File versions in the database",s.tables.version.rows.length,table("version"))],
    links:[["Look inside the database",table("space_head",s.home)]]
  }),
  steps:[
    {
      label:"Upload",title:"Send a file",prompt:"The server needs the new bytes before it can tell the phone about a change. Watch which comes first.",
      button:"Upload list.txt",
      commands:()=>[online(0,false),{op:"put",path:"/list.txt",text:"Bread, apples, coffee"},online(0,true),...sync(0)],
      explain:({run,state})=>{
        const {commits}=transferMetrics(run);
        const put=run.events.find(e=>e.kind==="object"&&e.op==="put");
        const commit=commits[0];
        expect(put&&commit&&put.id<commit.id,"The server did not store the file before it added the change.");
        const tables=new Set(commit.ops?.filter(o=>writes.has(o.op)).map(o=>o.table));
        return {
          title:"First the bytes, then the change",
          text:"The server stored the file at event "+put.id+". At event "+commit.id+" it updated "+tables.size+" tables together. The list of changes is called the log. Sync added a row to the log and moved the latest change number forward.",
          facts:[
            delta("Stored objects",run.start.objects.length,state.objects.length,object(put.key)),
            delta("Rows in the log",run.start.tables.log.rows.length,state.tables.log.rows.length,table("log",commit.ops?.find(c=>c.table==="log"&&c.op==="put")?.key)),
            delta("Latest change",position(run.start),position(state),table("space_head",state.home))
          ],
          links:[["See the tables change together",tx(commit)]]
        };
      }
    },
    {
      label:"Commit",title:"Save a storage limit",prompt:"The database can save a group of edits as one unit. This unit is a transaction. Set a limit on the account and let the transaction finish.",
      choices:["4 MiB","8 MiB"],button:"Save the limit",
      commands:({input})=>[{op:"admin-quota",bytes:parseInt(input)*mb},{op:"usage"}],
      explain:({run,values})=>{
        const commit=run.events.find(e=>e.kind==="tx"&&e.write&&e.ok&&e.ops?.some(o=>o.table==="account"&&o.op==="put"));
        expect(commit,"The database did not save the limit.");
        const a=(values[1] as {account:{quota:number;used:number}}).account;
        return {
          title:"The new limit is in effect",
          text:"When the database saves all the edits in a transaction, it commits them. The server checked the limit again after this commit. This setting belongs to the account, so the folder log stayed the same.",
          facts:[fact("Limit the server read",bytes(a.quota),table("account",String(values[0].id))),fact("Storage in use",bytes(a.used),table("ns_used")),delta("Latest change",position(run.start),position(run.state),table("log"))],
          links:[["See the commit",tx(commit)]]
        };
      }
    },
    {
      label:"Roll back",title:"Stop the next change",prompt:"Try to lower the limit to 2 MiB. This time the server will stop after it writes the row, before it commits. Which limit will you see?",
      choices:["2 MiB","The previous limit"],button:"Stop before commit",
      commands:()=>[{op:"admin-rollback",bytes:2*mb},{op:"usage"}],
      explain:({run,values,past,input})=>{
        const abort=run.events.find(e=>e.kind==="tx"&&!e.ok&&e.ops?.some(o=>o.table==="account"&&o.op==="put"));
        const quota=(values[1] as {account:{quota:number}}).account.quota;
        expect(abort&&values[0].rolledBack&&quota===parseInt(past[1].input)*mb,"The database did not keep the previous limit.");
        return {
          title:input==="2 MiB"?"The old limit still applies":"You got it. The old limit stayed.",
          text:"The database undid the unfinished edits because the server stopped the transaction. We call this a rollback. The same rule protects an upload, so the phone cannot see half of its database changes.",
          facts:[fact("Limit the server tried to set",bytes(2*mb),tx(abort)),fact("Limit the server read",bytes(quota),table("account",String(values[0].id)))],
          links:[["Compare the saved and canceled edits",tx(abort)]]
        };
      }
    }
  ],
  takeaway:"An upload can leave bytes in storage before the change is visible. A commit makes the related database edits visible together."
};
