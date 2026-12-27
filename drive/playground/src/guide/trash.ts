import {bytes,quantity,type Snapshot} from "../model";
import {fileLinks} from "../storage";
import {client,delta,expect,fact,home,object,request,sync,table,type Lesson} from "./lesson";

const path="/welcome.txt";
function phone(s:Snapshot){return home(s,1).nodes.find(n=>n.name==="welcome.txt");}
function objects(s:Snapshot){return s.objects.length;}

export const trash:Lesson={
  id:"trash",short:"Trash and restore",title:"When does a file disappear?",
  scene:"files",
  lead:"You move the meeting note to the trash. Can you put it back? What if you empty the trash too?",
  intro:s=>({
    title:"The phone needs to hear about a deletion",
    text:"If the laptop simply forgot the note, the phone could send it right back. The laptop has to tell the phone which file to remove.",
    facts:[fact("Note on the phone",phone(s)!.name,client),fact("Size of the text",bytes(phone(s)!.size),client)]
  }),
  steps:[
    {
      label:"Trash",title:"Put the note in the trash",prompt:"Move the note to the trash on the laptop. Let the phone get that change.",
      button:"Move to trash",
      commands:()=>[{op:"trash",path},...sync(0,1)],
      explain:({state,run})=>{
        const gone=phone(state);
        const marker=state.tables.version.rows.find(r=>r.fields?.version_id===gone?.version);
        expect(gone?.deleted&&marker,"The phone did not put the note in the trash.");
        return {
          title:"The phone got a record of the deletion",
          text:"The laptop sent a new version that marks the file as deleted. Sync calls that record a tombstone. The server still has the earlier version and the bytes it needs.",
          facts:[fact("Where the phone put the note","Trash",client),delta("Version records",run.start.tables.version.rows.length,state.tables.version.rows.length,table("version",marker.key)),delta("Stored objects",objects(run.start),objects(state),object())],
          more:["Why keep the old data?","The app gives you a chance to undo a deletion. A rule for keeping old versions sets how long an older copy can stay. Sync calls this a retention rule."]
        };
      }
    },
    {
      label:"Undo",title:"Restore the note",prompt:"Take the note out of the trash on the laptop. Open it again on the phone.",
      button:"Restore and read",
      commands:({state})=>[{op:"untrash",node:phone(state)!.id},...sync(0,1),{op:"read",device:1,path}],
      explain:({run,state,values})=>{
        const file=phone(state);
        const records=fileLinks(state).filter(r=>r.name==="welcome.txt");
        const uploads=run.events.filter(e=>e.kind==="object"&&e.op==="put");
        expect(file&&!file.deleted&&file.id===phone(run.start)?.id&&values.at(-1)?.text==="Meet at the studio at 10."&&records.length,"The phone could not open the restored note.");
        return {
          title:"The note is back",
          text:"The laptop added another version to tell the phone which copy to use. That version points to the bytes the server already had.",
          samples:[{label:"On the phone",value:String(values.at(-1)?.text)}],
          facts:[fact("File uploads",uploads.length),fact("Saved objects",objects(state),object(records[0].manifest))],
          links:[["See the version records",table("version")]]
        };
      }
    },
    {
      label:"Empty",title:"Empty the trash",prompt:"Put this test note in the trash again. Empty the trash as the owner. This removes the note from the history you can restore.",
      button:"Discard the test note",
      commands:()=>[{op:"trash",path},...sync(0),{op:"empty-trash"},...sync(0,1)],
      explain:({state,run,values,requests})=>{
        const discard=requests.find(e=>e.path?.endsWith("/trash/log"));
        expect(discard&&values[2].removed===1&&!phone(state)&&state.tables.version.rows.length===0,"Sync did not remove the note and its versions.");
        return {
          title:"The phone can no longer restore the file",
          text:"The server removed the version records for the note. It can still have bytes to clean up. Those bytes can also belong to another file. "+(objects(state)?"This server still holds "+quantity(objects(state),"object")+".":"This server has no objects left."),
          facts:[delta("Version records",run.start.tables.version.rows.length,0,table("version")),delta("Stored objects",objects(run.start),objects(state),object())],
          more:["Why does the owner send a separate request?","The owner first checks which items are in the trash. The final request names the items to discard and the last change the owner saw. If the list of changes moves ahead, Sync can ask the owner to check again. A saved copy outside Sync can still exist."],
          links:[["See the owner’s request",request(discard)]]
        };
      }
    }
  ],
  takeaway:"You can restore a file from the trash, but you lose that choice when you empty the trash. The server removes unused bytes in a separate step."
};
