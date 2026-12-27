import {brief,bytes,type Output,type Snapshot} from "../model";
import {postcard} from "../postcard";
import type {Graph} from "../references";
import {delta,expect,fact,request,table,type Illustration,type Lesson} from "./lesson";

const photo=(dusk=false)=>({op:dusk?"ref-replace":"ref-open",base64:postcard(dusk),mime:"image/png",
  title:"Morning light",text:dusk?"Evening light":"Morning light"});
const read=(index=0)=>({op:"ref-read",index});
const graph=(v:Output)=>v as unknown as Graph;
const records=(state:Snapshot,g:Graph,kind:string)=>state.tables.reference.rows.filter(r=>r.fields?.library_id===g.library&&r.fields?.record===kind);
function picture(s:Snapshot,g:Graph,read:Output):Illustration{
  expect(typeof read.base64==="string"&&g.bytes===read.bytes,"The photo did not arrive in full.");
  return {kind:"albums",id:brief(g.id,12),image:read.base64,links:g.albums.map(a=>({
    name:a.name,caption:a.caption??"Link removed",open:a.reader.state==="available",
    target:table("reference",records(s,g,"album").find(r=>r.fields?.entity_id===a.id)?.key)
  }))};
}

export const albums:Lesson={
  id:"albums",short:"One photo, two albums",scene:"references",actors:["Laptop","Sam"],
  title:"Can you share one photo in two albums?",
  lead:"Sam belongs to two albums called Family and Vacation. Both albums need the same photo, but each needs a different caption.",
  intro:()=>({
    title:"Keep the photo in one place",
    text:"The app keeps a private library of photos. Each album holds a link to a photo in the library. Sync calls this a shared object reference. Sam can open the photo through either album without seeing the rest of the library.",
    more:["Who gets to see the photo?","In this example the owner agrees to share the current photo with people who belong to either album now or join one later. Each album has a space that defines its readers. Sync calls this group the audience. The server can see the links between IDs. The photo and captions stay encrypted."],
    status:["Owns the library","Keeps the links","In both albums"]
  }),
  steps:[
    {
      label:"Share",title:"Add one photo to both albums",prompt:"Use the sample picture. Publish one link for Family and one for Vacation. Ask Sam to open both.",
      button:"Share the sample photo",commands:()=>[photo(),read(),read(1)],
      explain:({state,values})=>{
        const g=graph(values[0]),items=records(state,g,"object"),links=records(state,g,"link");
        expect(items.length===1&&links.length===2&&g.albums.every(a=>a.reader.manifest===g.manifest)&&values[1].base64===values[2].base64,"The two albums did not open the same photo.");
        return {
          title:"Sam got exactly the same bytes twice",
          text:"The photo has one ID, but each link keeps its own caption. The app asked for two downloads so you can compare the results. It only had to store one photo.",
          picture:picture(state,g,values[1]),
          facts:[fact("Photos",items.length,table("reference",items[0].key)),fact("Links",links.length,table("reference",links[0].key)),fact("Size of each download",bytes(Number(values[1].bytes)))],
          more:["What does the app call these parts?","The SDK calls the photo an object and an album a collection. A link joins the object to the collection. A link can allow a read, or it can just help an app find the object. This example allows a read."],
          status:["One photo","Two links","Opened both"]
        };
      }
    },
    {
      label:"Caption",title:"Write a caption for Family",prompt:"Change the caption for Family to see if the Vacation caption stays the same.",
      field:{label:"Family caption",initial:"Our first morning by the lake",max:44},button:"Change one caption",
      commands:({input})=>[{op:"ref-caption",text:input,index:0},read()],
      explain:({state,values,past})=>{
        const before=graph(past[0].values[0]),g=graph(values[0]);
        expect(g.manifest===before.manifest&&g.albums[1].caption===before.albums[1].caption&&values[1].digest===past[0].values[1].digest,"The other album or the photo changed with the caption.");
        return {
          title:"The photo stayed the same",
          text:"The caption belongs to the link in Family. Sync saved the words with that link. The stored file still has the same list of parts.",
          picture:picture(state,g,values[1]),
          facts:[fact("ID of the list",brief(String(g.manifest),14)),fact("Check on the bytes",String(values[1].digest))]
        };
      }
    },
    {
      label:"Replace",title:"Replace the photo in the library",prompt:"Choose the evening picture in place of the morning picture. Ask Sam to open both albums again.",
      button:"Use the evening picture",
      commands:()=>[photo(true),read(),read(1)],
      explain:({state,values,past})=>{
        const before=graph(past[1].values[0]),g=graph(values[0]);
        expect(before.id===g.id&&before.manifest!==g.manifest&&g.albums.every(a=>a.reader.manifest===g.manifest)&&values[1].base64===values[2].base64,"The two links did not lead to the new picture.");
        return {
          title:"Both albums show the evening picture",
          text:"The object kept its ID even though its contents changed, so both links point to the current version. The captions still belong to the two links.",
          picture:picture(state,g,values[1]),
          facts:[delta("File list",brief(String(before.manifest),8),brief(String(g.manifest),8)),fact("Object ID",brief(g.id,12))],
          more:["When does Sam get the key?","A signed record gives Sam permission to read through a link. The owner’s device also needs to send the protected key for the photo. If the permission arrives first, the app can show “Preparing” until Sam has the key."]
        };
      }
    },
    {
      label:"Unlink",title:"Remove the link in Family",prompt:"Will Sam still be able to open the photo? Pick an answer before Sam tries both ways.",
      choices:["Yes, through Vacation","No, Sam loses access"],button:"Remove the Family link",
      commands:()=>[{op:"ref-unlink",index:0},read(1)],
      explain:({state,values,run,input})=>{
        const g=graph(values[0]);
        const denied=run.events.find(e=>e.kind==="response"&&e.status===404);
        expect(g.albums[0].reader.state==="unavailable"&&g.albums[1].reader.state==="available","The two albums did not show separate access.");
        return {
          title:"Sam can still read through Vacation",
          text:(input.startsWith("Yes")?"You got it. ":"")+"The server checked the two links separately, so removing one left the other in place. Removing both cannot take back a copy that Sam already saved.",
          picture:picture(state,g,values[1]),
          links:denied?[["See the reply for Family",request(denied)]]:[["See the links",table("reference")]],
          status:["Has the original","One link left","Opened Vacation"]
        };
      }
    },
    {
      label:"Restore",title:"Delete the photo and bring it back",prompt:"Move the photo to the trash in your private library. Restore it. Find out if the old links start working again.",
      button:"Trash and restore the photo",commands:()=>[{op:"ref-trash"},{op:"ref-restore"}],
      explain:({state,past,values})=>{
        const before=graph(past[3].values[0]),g=graph(values[1]);
        expect(graph(values[0]).trashed&&g.id===before.id&&g.incarnation===before.incarnation+1&&g.albums.every(a=>!a.active&&a.reader.state==="unavailable"),"Restoring the photo did not give it a fresh start.");
        return {
          title:"You have the photo back. Sam needs a new link.",
          text:"Sync kept the photo ID and changed a second number. It calls that number the incarnation. Each old link names the earlier number. You can now decide where to share the restored photo.",
          facts:[fact("Photo ID",brief(g.id,12),table("reference",records(state,g,"object")[0]?.key)),delta("Incarnation",before.incarnation,g.incarnation),delta("Albums Sam can use",1,0)],
          status:["Restored the photo","Old links closed","No current access"]
        };
      }
    }
  ],
  takeaway:"An album can hold a link to a shared object. The object can change once for every album. Removing a link only closes that way in."
};
