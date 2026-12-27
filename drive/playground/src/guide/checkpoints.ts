import {brief,type Snapshot} from "../model";
import {client,delta,expect,fact,keys,online,position,request,sync,table,tx,type Illustration,type Lesson} from "./lesson";
import {signedBatches} from "../security";

const path="/welcome.txt";
const held=(s:Snapshot)=>signedBatches(s,s.home);
const saved=(s:Snapshot)=>s.tables.checkpoint.rows.find(r=>r.key.startsWith(s.home));
function picture(s:Snapshot):Illustration{
  const checkpoint=saved(s);
  const kept=held(s);
  const seq=Number(checkpoint?.fields?.seq??0);
  const head=position(s);
  return {kind:"timeline",items:Array.from({length:head},(_,i)=>{
    const n=i+1;
    const row=kept.find(b=>b.seq===n)?.row;
    return {n,checkpoint:seq===n,available:!!row,target:row?table("log",row.key):table("log_head")};
  })};
}
const age=(days:number)=>[{op:"advance",seconds:days*86400},{op:"admin-workers",job:"truncation"}];
function edit(hour:number){return [{op:"put",path,text:"Meet at "+hour+"."},...sync(0)]}

export const checkpoints:Lesson={
  id:"checkpoints",short:"Catch up after a break",scene:"maintenance",title:"Can a phone skip old changes?",
  lead:"You put your old phone in a drawer. You keep using the laptop. Three months later, the phone needs to catch up. Some old changes are already gone.",
  intro:s=>({
    title:"The log can grow for years",
    text:"When a device first joins a space, it needs to know what is there. Reading every edit since the day you made the space can take a long time. A device can start from a saved copy instead.",
    facts:[fact("Groups of changes in Studio",held(s).length,table("log"))],
    more:["What does the saved copy include?","It describes the folders, file versions, documents and other data in the space at one point in the log. It can point to file contents that are already in storage."]
  }),
  steps:[
    {
      label:"Edit",title:"Leave the phone offline",prompt:"Change the time on the laptop to 11, then 12, then 13. Send each edit separately.",
      button:"Send three edits",
      commands:()=>[online(1,false),...edit(11),...edit(12),...edit(13)],
      explain:({state,run})=>{
        expect(position(state)===position(run.start)+3,"The laptop did not save three separate changes.");
        return {
          title:"The phone missed three changes",
          text:"Each number below stands for a group of changes in the log. You can open any number to see its record. The server also keeps a record of how far each device said it got.",
          picture:picture(state),
          facts:[delta("Latest change",position(run.start),position(state),table("space_head",state.home))],
          links:[["See the device positions",table("position")]]
        };
      }
    },
    {
      label:"Save",title:"Give the phone a place to start",prompt:"Have the laptop save the current state of Studio and sign a record of it. Sync calls this a checkpoint.",
      button:"Make a checkpoint",
      commands:()=>[{op:"checkpoint"},{op:"checkpoints"}],
      explain:({state,values,past})=>{
        const entry=saved(state);
        expect(entry&&entry.fields?.seq===position(state)&&values[0].seq===position(state)&&held(state).length===held(past[0].run.state).length,"The checkpoint does not match the last change.");
        return {
          title:"The checkpoint covers changes through "+entry.fields.seq,
          text:"The laptop signed a record that says where it stopped in the log and what the space contained. It put that record in the access history, called the keyring. The old changes are still in the log.",
          picture:picture(state),
          facts:[fact("Hash of the log",brief(String(entry.fields.head),14),table("log_head")),fact("Hash of the saved state",brief(String(entry.fields.state_hash),14),table("checkpoint",entry.key)),fact("Objections",Number(values[0].objections),table("objection"))],
          more:["How can a large folder fit?","Sync keeps the folder list in small pages. Each page can point to more pages. The first page is the root of a tree. Sync chooses where pages end from the contents. It calls this a Prolly tree. A device can fetch the pages it needs.\n\nThe laptop uses a key to calculate a hash that describes the whole tree. Another device can check the result against the changes it saw."],
          links:[["Find the signed checkpoint",keys(state.home)],["See the checkpoint row",table("checkpoint",entry.key)]]
        };
      }
    },
    {
      label:"8 days",title:"Move the clock ahead eight days",prompt:"A writer has at least seven days to check a checkpoint. After that time, ask the server to remove any log entries it can spare.",
      button:"Run cleanup on day 8",commands:()=>age(8),
      explain:({state,past})=>{
        const before=held(past[1].run.state).length;
        expect(held(state).length===before,"The server dropped a record the phone still needs.");
        return {
          title:"The phone still counts as active",
          text:"The first week is over. The server also checks how far each recent device got. The phone still counts because the server saw it in the last 90 days. Its last report keeps the older entries here.",
          picture:picture(state),
          facts:[delta("Entries in the log",before,held(state).length,table("log"))],
          more:["What if a device disagrees?","A writer can record an objection if the checkpoint does not match the history it checked. The server cannot use that checkpoint to remove the earlier changes."],
          links:[["Open the position table",table("position")]]
        };
      }
    },
    {
      label:"91 days",title:"Move the clock to day 91",prompt:"Leave both devices idle for another 83 days. Run the same cleanup job.",
      button:"Run cleanup on day 91",commands:()=>age(83),
      explain:({state,run})=>{
        const n=held(run.start).length;
        const cleanup=run.events.find(e=>e.kind==="tx"&&e.ok&&e.ops?.some(o=>o.table==="log"&&o.op==="delete"));
        expect(!held(state).length&&saved(state)&&position(state)===position(run.start),"The server did not keep the checkpoint as a place to start.");
        return {
          title:"The server kept the checkpoint",
          text:"The server removed "+n+" entries from the log. Sync calls this truncation. The server kept the hashes of those entries. The checkpoint still describes the space. Rules for keeping file versions apply separately.",
          picture:picture(state),
          facts:[delta("Entries in the log",n,0,table("log")),fact("Hashes left",state.tables.log_head.rows.length,table("log_head")),fact("File versions left",state.tables.version.rows.length,table("version"))],
          links:cleanup?[["See the database change",tx(cleanup)]]:[["See the saved point",table("checkpoint")]]
        };
      }
    },
    {
      label:"Return",title:"Bring the phone back",prompt:"On the laptop, move the meeting to 14. Bring the phone online and open the note.",
      button:"Catch up on the phone",
      commands:()=>[...sync(0),...edit(14),online(1,true),...sync(1),{op:"read",path,device:1}],
      explain:({state,requests,values})=>{
        const ask=(end:string)=>requests.find(r=>r.device==="Phone"&&r.path?.endsWith(end));
        const points=ask("/checkpoints"),read=ask("/chunks/read"),log=ask("/log");
        expect(points&&read&&log&&values.at(-1)?.text==="Meet at 14."&&held(state).length===1,"The phone could not catch up from the saved point.");
        return {
          title:"The phone only needed one later change",
          text:"The phone got the checkpoint, read the saved pages and applied the one change after it. Both devices now have the same meeting time.",
          samples:[{label:"On the phone",value:String(values.at(-1)?.text)}],
          picture:picture(state),
          links:[["Find the checkpoint",request(points)],["Get the pages",request(read)],["Read what came next",request(log)],["See the devices",client]]
        };
      }
    }
  ],
  takeaway:"A checkpoint gives devices a place to start. The server can shorten the log once the checkpoint is old enough and recent devices no longer need the entries."
};
