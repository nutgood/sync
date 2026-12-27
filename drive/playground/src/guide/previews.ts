import {brief,type Output} from "../model";
import {delta,expect,fact,keys,request,sync,table,type Lesson} from "./lesson";

const path="/welcome.txt";
const write=(slot:number,text:string)=>({op:"preview-write",path,slot,text});
const read=()=>[...sync(0,1),{op:"preview-read",path,device:1,slot:0},{op:"preview-read",path,device:1,slot:1},{op:"read",path,device:1}];
function results(values:Output[]){
  const [first,second,note]=values.slice(-3);
  return {first:first.text,second:second.text,version:String(first.version),samples:[
    {label:"Original note",value:String(note.text)},
    {label:"Preview in slot 0",value:String(first.text??"None")},
    {label:"Preview in slot 1",value:String(second.text??"None")}
  ]};
}
export const previews:Lesson={
  id:"previews",short:"File previews",scene:"files",title:"Can a preview get out of date?",
  lead:"A photo app can show a small image before it opens the full photo. A notes app can show the first few words of a note.",
  intro:()=>({
    title:"Keep the original",
    text:"A preview is something the app can make again from the original. A file version has room for two of these. Sync calls each place a slot. Here you will put a few words in each slot.",
    more:["What does an app use the slots for?","Drive can use the first slot for a small picture and text for search. It can use the second for a PDF of a document. Sync calls these copies derivatives. The app needs to keep anything you cannot make again in the original."]
  }),
  steps:[
    {
      label:"Add",title:"Give the meeting note two previews",prompt:"Put the meeting time in the first slot and the place in the second. Open both on the phone.",
      button:"Add both previews",commands:()=>[write(0,"10 o’clock"),...sync(0),write(1,"Studio"),...read()],
      explain:({state,values,requests})=>{
        const result=results(values);
        expect(result.first==="10 o’clock"&&result.second==="Studio"&&values[0].version===values[2].version,"The phone did not receive both previews for the same version.");
        return {
          title:"One version has two previews",
          text:"These two short lines point to the same version of the note. Your phone can ask for either one.",
          samples:result.samples,
          facts:[fact("Version ID",brief(result.version,14),table("version")),fact("File versions",state.tables.version.rows.length)],
          links:[["See the request for slot 0",request(requests.find(r=>r.path?.includes("/derived/")))]]
        };
      }
    },
    {
      label:"Replace",title:"Change how the time looks",prompt:"Use numbers for the time. Replace only the preview in the first slot.",
      button:"Show 10:00",commands:()=>[write(0,"10:00"),...read()],
      explain:({state,past,values})=>{
        const before=results(past[0].values),current=results(values);
        expect(current.version===before.version&&current.first==="10:00"&&current.second===before.second&&state.tables.version.rows.length===1,"The preview changed the file or the other slot.");
        return {
          title:"The place stayed in the second slot",
          text:"The author changed a preview. The note itself kept the same version ID. The phone can still ask for the place.",
          samples:current.samples,links:[["See what the author signed",keys(state.home,"signature")]]
        };
      }
    },
    {
      label:"Edit",title:"Change the original",prompt:"Move the meeting to 11. Ask the phone for the note and both previews again.",
      button:"Move the meeting to 11",commands:()=>[{op:"put",path,text:"Meet at the studio at 11."},...read()],
      explain:({past,values})=>{
        const current=results(values),before=results(past[1].values);
        expect(before.version!==current.version&&current.first===null&&current.second===null,"The app still showed a preview for the old version.");
        return {
          title:"The phone hides both old previews",
          text:"The time in the old preview is now wrong. The place still happens to be right. The phone checks the version ID for each preview. Both belong to the earlier note.",
          samples:current.samples,
          facts:[delta("Version ID",brief(before.version,8),brief(current.version,8),table("version"))],
          more:["How does the phone check a preview?","The preview includes the ID of the file version inside the encrypted data. The phone checks this ID and the account that signed the change. If they do not match the current version and its author, the app can open the original instead."]
        };
      }
    },
    {
      label:"Refresh",title:"Make a new preview",prompt:"Read the new meeting time on the laptop. Then send a preview for that version.",
      button:"Send 11:00",commands:()=>[{op:"read",path},write(0,"11:00"),...read()],
      explain:({values})=>{
        const current=results(values);
        expect(current.first==="11:00"&&current.second===null&&values[0].text===values.at(-1)?.text,"The new preview did not match the note.");
        return {
          title:"The phone can show the new time",
          text:"The first slot now has a preview for this version. The second slot can wait. To try it yourself, open a file’s history in the playground and choose “File previews”.",
          samples:current.samples
        };
      }
    }
  ],
  takeaway:"A preview belongs to a specific version. The app can replace it or make it again from the original."
};
