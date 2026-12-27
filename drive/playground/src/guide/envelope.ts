import {layout} from "../envelope";
import {brief,type Snapshot} from "../model";
import {signedBatches} from "../security";
import {expect,fact,keys,request,sync,table,type Lesson} from "./lesson";

function latest(s:Snapshot){
  const record=signedBatches(s,s.home).findLast(b=>b.fields.ops.some(o=>o.kind==="Version"));
  const op=record?.fields.ops.find(o=>o.kind==="Version");
  expect(record&&op,"Sync could not find the change for this note.");
  const parts=layout(op,false);
  expect(parts.reduce((n,p)=>n+p.end-p.start,0)===op.encoded_bytes&&parts.some(p=>p.id==="tag"),"The field sizes do not add up to the size of the change.");
  return {record,op};
}
const path="/welcome.txt";
const note="Meet at the studio at 11.";

export const envelope:Lesson={
  id:"envelope",short:"Inside a change",title:"Which bytes can the server read?",
  lead:"Your laptop will change the meeting time. The server needs enough information to store the change. Your phone needs enough information to open it.",
  scene:"devices",
  intro:()=>({
    title:"A file and the change that saved it",
    text:"The laptop sends the file first. Then it sends a record that tells Sync which file changed. The server needs to read part of that record.\n\nIn this lesson you can pick any field in the record. A field is one piece of information, such as the number of the key to use.",
    more:["What does Sync call the record?","One action, such as saving a new version, is an operation. Its record is an envelope. The device can group several operations together and sign the whole group."]
  }),
  steps:[
    {
      label:"Save",title:"Move the meeting to 11",prompt:"Save the new time on the laptop. Leave the phone on the old time for now.",
      button:"Save the new time",
      commands:()=>[{op:"put",path,text:note},...sync(0)],
      explain:({state,requests})=>{
        const {op,record}=latest(state);
        const hidden=op.payload_bytes-op.tag_bytes;
        return {
          title:"The server can see the file label",
          text:"The laptop sent "+op.encoded_bytes+" bytes for this operation. It hid "+hidden+" of them with the change key. The note itself is in a separate object. Select a field to see where it goes. The numbers on the left count bytes from zero.",
          picture:{kind:"envelope",op,readable:false},
          more:["Why does the size come out this way?","Sync adds extra bytes to the hidden part. Together with the 16 bytes for the check, the size of that part is a multiple of 256. This makes it harder to tell the exact length from the size. The visible fields use extra space."],
          links:[["Find this change in the log",table("log",record.row.key)],["See what the laptop sent",request(requests.find(r=>r.method==="POST"&&(r.path?.endsWith("/log")||r.path?.endsWith("/commit"))))]]
        };
      }
    },
    {
      label:"Check",title:"Find the check in the record",prompt:"Select “ct · tag” in the diagram. These bytes help the phone check that the contents and the public fields belong together. Which key does the phone need for this check?",
      choices:["The change key","The session key"],button:"Check on the phone",
      commands:()=>[...sync(1),{op:"read",path,device:1}],
      explain:({state,input,values})=>{
        const {op,record}=latest(state);
        expect(values[1].text===note,"The phone did not open the new meeting time.");
        return {
          title:"The phone used the change key",
          text:(input==="The change key"?"You chose the right key. ":"The session key lets the server check a request. It cannot open a change. ")+"The phone made the change key from the space key. It checked the hidden bytes and the public fields together. Then it opened the file and read the new time.",
          samples:[{label:"On the phone",value:String(values[1].text)}],
          facts:[fact("Key number",op.epoch,keys(state.home)),fact("Check",op.tag_bytes+" bytes"),fact("Public data for the check",op.ad_bytes+" bytes",keys(state.home,"envelope",record.seq))],
          more:["What data goes into the check?","The phone uses a fixed label, the space ID and all the fields apart from ct. These bytes are the associated data. The check itself is the authentication tag. Only a device with the change key can make this check.\n\nOther members also have the change key. To find out which device sent the change, the phone checks a signature too."]
        };
      }
    },
    {
      label:"Compare",title:"Change the time once more",prompt:"Move the meeting to 12. Compare the labels and the IDs of the two versions.",
      button:"Compare the two versions",
      commands:()=>[{op:"put",path,text:"Meet at the studio at 12."},...sync(0,1),{op:"read",path,device:1}],
      explain:({state,past,values})=>{
        const first=latest(past[0].run.state).op;
        const {record,op}=latest(state);
        expect(first.tag===op.tag&&op.version_id&&first.version_id&&op.version_id!==first.version_id&&values.at(-1)?.text==="Meet at the studio at 12.","Sync could not match the two versions to the same note.");
        return {
          title:"One file label, two versions",
          text:"The server can tell that the laptop saved the same note twice. It can also see the sizes and when the changes arrived. It cannot read the time of the meeting.",
          picture:{kind:"rows",columns:["On the phone","File label","Version ID"],rows:[["11",brief(first.tag,8),brief(first.version_id,8)],["12",brief(op.tag,8),brief(op.version_id,8)]]},
          more:["What if I rename the note?","The label comes from a secret for the space and the ID of the note. The ID stays the same when you rename it. This lets the server group versions without seeing the name."],
          links:[["Explore the second record",keys(state.home,"envelope",record.seq)]]
        };
      }
    }
  ],
  takeaway:"The server can group versions by file label. Devices use a secret key to open the change and check that it goes with the public fields."
};
