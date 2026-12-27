import {bytes,type Output} from "../model";
import {client,delta,expect,fact,online,position,request,sync,table,tx,type Lesson} from "./lesson";

type Usage={account:{quota:number;reserved:number;used:number}};
const limit=65536, size=1048576;
const path="/photo.bin";
const usage=(out:Output)=>(out as unknown as Usage).account;
export const limits:Lesson={
  id:"limits",short:"A full account",group:"Run a server",scene:"spaces",title:"What if a file won’t fit?",
  lead:"A laptop wants to send a photo. The server must check if the owner has room for it, even though it cannot open the photo.",
  intro:()=>({
    title:"Make a small account",
    text:"The operator of a server can limit the amount of data an account can store. This limit is a quota. You will change the limit for the test account in this lesson.",
    more:["Whose account pays for a shared folder?","The owner of the space pays for the data that the members put there. The server also keeps a count for each writer. An admin can set a limit for one writer."]
  }),
  steps:[
    {
      label:"Cancel",title:"Try a change and cancel it",prompt:"Set a small limit in the database. Cancel the change before the server saves it. Then ask the server for the limit again.",
      button:"Try a rollback",commands:()=>[{op:"usage"},{op:"admin-rollback",bytes:limit},{op:"usage"}],
      explain:({values,run})=>{
        const changed=run.events.find(e=>e.kind==="tx"&&!e.ok&&e.ops?.some(o=>o.table==="account"&&o.op==="put"));
        const before=usage(values[0]),after=usage(values[2]);
        expect(changed&&before.quota===after.quota&&values[1].rolledBack,"The server did not cancel the change to the limit.");
        return {
          title:"The old limit stayed in place",
          text:"The database let the server try a new value. The database threw away the write because the server canceled the transaction. Sync calls this a rollback.",
          picture:{kind:"rows",columns:["Before","Tried to set","After"],rows:[[bytes(before.quota),bytes(limit),bytes(after.quota)]]},
          links:[["See the canceled write",tx(changed)]]
        };
      }
    },
    {
      label:"Limit",title:"Save the smaller limit",prompt:"This time save the new limit. Then take the laptop offline and put a sample file in its outbox.",
      button:"Set the limit and queue a file",
      commands:()=>[{op:"admin-quota",bytes:limit},{op:"usage"},online(0,false),{op:"put",path,sample:size}],
      explain:({state,values})=>{
        const meter=usage(values[1]);
        expect(meter.quota===limit&&state.devices[0].outbox?.length===1&&meter.used<limit,"The new limit or the local file is missing.");
        return {
          title:"The file needs more room",
          text:"Your account has "+bytes(limit-meter.used)+" free. The new file takes "+bytes(size)+" before the laptop prepares it for storage. The laptop saved its own copy while it was offline.",
          facts:[fact("Limit",bytes(meter.quota),table("account")),fact("Used",bytes(meter.used)),fact("Files waiting",1,client)],
          more:["What takes up room?","The server counts stored file parts and saved records. Older versions and files in the trash can still use space. If two files use the same part, the owner pays for those bytes once."]
        };
      }
    },
    {
      label:"Send",title:"Try to upload the file",prompt:"Bring the laptop online. Find out what the server does before the laptop sends the file.",
      button:"Try the upload",commands:()=>[online(0,true),...sync(0),{op:"usage"}],
      explain:({state,run,values,past,requests})=>{
        const answer=run.events.find(e=>e.kind==="response"&&e.code==="quota_exceeded");
        const writes=requests.filter(r=>r.method==="PUT"&&r.path?.endsWith("/chunks"));
        const item=state.devices[0].outbox?.[0];
        const meter=usage(values[2]);
        expect(answer&&item?.blocked==="quota_exceeded"&&!writes.length&&meter.reserved===0&&position(state)===position(past[1].run.state),"The server did not stop the upload at the space check.");
        return {
          title:"The server turned down the request for room",
          text:"The laptop asked the server to set some space aside for the file. This is a reservation. The server refused, so the file will stay on the laptop until you try again.",
          facts:[fact("Server reply",answer.code!,request(answer)),fact("Requests to send parts",writes.length),fact("Room set aside",bytes(meter.reserved),table("reservation"))],
          links:[["See the request",request(answer)],["Find the file in the outbox",client]]
        };
      }
    },
    {
      label:"Retry",title:"Make room and try again",prompt:"Raise the limit to four times the file size. Ask the laptop to send the waiting change. Open the file on the phone.",
      button:"Raise the limit and retry",
      commands:()=>[{op:"admin-quota",bytes:size*4},{op:"retry-blocked"},...sync(0,1),{op:"usage"},{op:"read",device:1,path}],
      explain:({state,values,requests,past})=>{
        const before=usage(past[2].values[2]),after=usage(values[4]);
        const reserve=requests.find(e=>e.path?.endsWith("/reservations"));
        expect(reserve&&after.used>before.used&&state.devices[0].outbox?.length===0&&values[5].bytes===size,"The phone could not read the file after the retry.");
        return {
          title:"The phone opened the file",
          text:"The server agreed to set aside room. The laptop sent the parts and saved the change. The server now counts those bytes against the owner’s limit. The laptop cleared the file from its outbox.",
          facts:[delta("Used",bytes(before.used),bytes(after.used),table("account")),delta("Files waiting",1,0,client),fact("Read by phone",bytes(size))],
          links:[["See the new reservation",request(reserve)]]
        };
      }
    }
  ],
  takeaway:"A device can save a change locally even when the server has no room. Once there is room, the device can retry that change."
};
