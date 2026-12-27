import type {RichDoc,RichText,Snapshot} from "../model";
import {client,delta,expect,fact,keys,online,position,request,sync,table,type Illustration,type Lesson} from "./lesson";

const original="Sunrise 🌅";
const setup=()=>[{op:"doc-open"},...sync(0,1)];
const content=(s:Snapshot,i=0)=>{
  const d=s.devices[i].document;
  expect(d,"The document did not reach "+s.devices[i].label+".");
  return d;
};
function copies(s:Snapshot,vector=false,peer?:RichDoc["peers"][number]):Illustration{
  return {kind:"documents",vector,copies:[{label:"Laptop",doc:content(s)},{label:"Phone",doc:content(s,1),peer}]};
}

export const documents:Lesson={
  id:"documents",group:"Build an app",short:"Edit together",scene:"documents",title:"Can both edits stay?",
  lead:"You plan a walk at sunrise. Both devices have the plan. You want to add a word on your laptop and a time on your phone. Neither has a signal on the trail.",
  intro:()=>({
    title:"Start with a shared note",
    text:"If you save two different copies of a file, you may need to choose between them. An app that knows how you edited the words can often keep both edits. Try it with a document.",
    more:["What else can a document hold?","This note has a line of text, a place and a list of things to bring. The app can edit these parts separately. It can also make words bold and keep names for earlier drafts."]
  }),
  steps:[
    {
      label:"Open",title:"Open the plan on both devices",prompt:"Make a plan on the laptop. The laptop will name this draft “Itinerary” and send it to the phone.",
      button:"Share the first draft",commands:setup,
      explain:({state})=>{
        const a=content(state),b=content(state,1);
        expect(a.node===b.node&&a.text===original&&a.text===b.text&&b.tags.includes("Itinerary"),"The two devices need the same first draft.");
        return {
          title:"The two copies match",
          text:"Both devices show the same words. The app also remembers the edits each device has seen. That lets it work out which words you change next.",
          picture:copies(state),
          facts:[fact("Place",b.content.fields.location),fact("Pack",b.content.items[0]),fact("Draft",b.tags[0])],
          links:[["See the devices",client]]
        };
      }
    },
    {
      label:"Edit",title:"Make two edits offline",prompt:"Add “Watch” at the start on the laptop. Pick a time to add at the end on the phone.",
      choices:["at 6","at 7"],button:"Edit both copies",
      commands:({state,input})=>[online(0,false),online(1,false),
        {op:"doc-edit",base:content(state).content.frontier,text:"Watch "+original},
        {op:"doc-edit",device:1,base:content(state,1).content.frontier,text:original+" "+input}],
      explain:({state,past,input})=>{
        expect(content(state).text==="Watch "+original&&content(state,1).text===original+" "+input&&position(state)===position(past[0].run.state),"The offline copies did not change as expected.");
        return {
          title:"Each device knows about a different edit",
          text:"The laptop only knows about the new word. The phone only knows about the new time. Look at the small numbers under each copy. Each pair shows the end of a writer’s ID and a count of the changes it made that this copy knows about.",
          picture:copies(state,true),
          more:["What do these counts mean?","The document gives each writer an ID so that it can count each writer’s changes separately. A writer can use several numbers to add several letters. Together the counts describe a particular draft. Sync calls this set of counts a version vector. The code calls it a frontier."],
          status:["Added a word","Still has the first draft","Added the time"],
          links:[["See the waiting edits",client]]
        };
      }
    },
    {
      label:"Merge",title:"Bring both devices online",prompt:"Send both edits. Watch what happens to the words and the numbers.",
      button:"Bring the edits together",commands:()=>[online(0,true),online(1,true),...sync(0,1,0)],
      explain:({state,past})=>{
        const a=content(state),b=content(state,1);
        const same=JSON.stringify(a.content)===JSON.stringify(b.content);
        expect(same&&a.text==="Watch "+original+" "+past[1].input&&b.content.runs.some(r=>r.text==="Sunrise"&&r.styles.includes("bold")),"The two copies did not agree on the edited text and style.");
        return {
          title:"Both edits fit",
          text:"Each device applied the edit it lacked. Both copies now have the same words, the same style and the same counts. The server stored the encrypted changes, but the devices put the words together.",
          picture:copies(state,true),
          facts:[fact("Writers",Object.keys(a.content.frontier).length),fact("Place",a.content.fields.location),fact("Pack",a.content.items[0])],
          more:["How do the devices agree?","Each device keeps its own copy. Both follow the same rules for combining edits. When they know the same edits, they get the same result. A data type that does this is a conflict-free replicated data type, or CRDT. Sync uses a library called Loro for this document.\n\nThis rule gives both devices the same text. You may still need to read it to make sure it says what you meant."],
          links:[["See the encrypted edits",keys(state.home,"envelope")]]
        };
      }
    },
    {
      label:"Drafts",title:"Return to the first draft",prompt:"Give the combined plan the name “Plan B”. Restore “Itinerary” on the phone. Then open Plan B on the laptop.",
      button:"Restore the first draft",
      commands:()=>[{op:"doc-tag",text:"Plan B"},...sync(0,1),{op:"doc-restore",text:"Itinerary",device:1},...sync(1,0),{op:"doc-read-tag",text:"Plan B"}],
      explain:({state,past,values})=>{
        const draft=values.at(-1) as unknown as RichText;
        const saved=draft.runs.map(r=>r.text).join("");
        expect(content(state).text===original&&content(state,1).text===original&&saved===content(past[2].run.state).text,"The saved draft differs from the combined plan.");
        return {
          title:"Plan B still exists",
          text:"Restoring the old text added a new change. Both devices show the original words again. The laptop can still open the draft you named Plan B.",
          samples:[{label:"Current plan",value:content(state).text},{label:"Plan B",value:saved}],
          facts:[delta("Latest change",position(past[2].run.state),position(state),table("space_head",state.home))],
          more:["What if I need two plans?","You can also make a copy. It gets its own ID. From then on, edits to one plan leave the other plan alone."]
        };
      }
    }
  ],
  takeaway:"Sync can send edits to a document. Each device uses the same rules to put the edits together."
};

export const cursors:Lesson={
  id:"cursors",short:"Share a cursor",scene:"documents",title:"What happens when you select a word?",
  lead:"You want a friend to see where you are in a document. Your friend needs to see the selection now. Nobody needs a list of every place your cursor went.",
  intro:()=>({
    title:"What needs to last?",
    text:"A change to the words needs to reach people who open the plan tomorrow. A cursor only matters to someone who has the plan open now. The two devices in this lesson use the same account so you can watch both screens."
  }),
  steps:[
    {
      label:"Open",title:"Open a document",prompt:"Send the plan from the laptop to the phone. Take note of the last change number.",
      button:"Open the plan",commands:setup,
      explain:({state})=>({
        title:"Both devices can read the plan",
        text:"The server gave a number to each group of saved changes. Together these records form the change log. A device can ask for the changes after the last number it saw.",
        picture:copies(state),facts:[fact("Last saved change",position(state),table("log"))]
      })
    },
    {
      label:"Point",title:"Show the phone your selection",prompt:"Choose what to select on the laptop. The guide will connect both devices and wait for the phone to get the message. Then it will close the connections.",
      choices:["Sunrise","🌅"],button:"Send the selection",
      commands:({state,input})=>[
        {op:"live",on:true},{op:"live",device:1,on:true},{op:"wait-live"},{op:"wait-live",device:1},
        {op:"doc-cursor",text:content(state).text,anchor:input==="Sunrise"?0:8,focus:input==="Sunrise"?7:9},
        {op:"doc-observe",device:1},{op:"doc-cursor",leave:true},{op:"live",on:false},{op:"live",on:false,device:1}],
      explain:({state,run,past,values,input})=>{
        const {device,anchor,focus}=values[5];
        const live=run.events.find(e=>e.kind==="frame"&&e.frame==="LIVE"&&e.direction==="down"&&e.device==="Phone");
        const peer={device:String(device),anchor:Number(anchor),focus:Number(focus)};
        const selected=Array.from(content(state,1).text).slice(peer.anchor,peer.focus).join("");
        expect(live&&selected===input&&device===state.devices[0].id&&position(state)===position(past[0].run.state),"The phone did not receive the selection on the same draft.");
        return {
          title:"The selection arrived without a new log entry",
          text:"This is what the phone saw when the message arrived. The server passed the encrypted message to the phone. The last saved change number stayed the same.",
          picture:copies(state,false,peer),
          facts:[delta("Last saved change",position(past[0].run.state),position(state),table("log")),fact("Live message",live.bytes+" bytes",request(live)),fact("Selection",selected)],
          more:["Who can make this message?","Members of the space can make the key for these messages. The phone checks the message, its number and the draft it belongs to. The check tells the phone that a member sent it. A member can make the check for any device in the space. The phone treats the selection as temporary."],
          links:[["Follow the live message",request(live)]]
        };
      }
    },
    {
      label:"Save",title:"Save a change to the words",prompt:"Add “at 7” on the laptop and send the edit. Look for a new change number.",
      button:"Save the time",
      commands:({state})=>[{op:"doc-edit",base:content(state).content.frontier,text:original+" at 7"},...sync(0,1),{op:"admin-verify"}],
      explain:({state,past,values})=>{
        const previous=position(past[1].run.state),current=position(state);
        const proof=values.at(-1)!;
        expect(current>previous&&content(state,1).text===original+" at 7"&&proof.verified&&proof.device===state.devices[0].id,"The phone could not confirm the saved edit.");
        return {
          title:"The words will still be there tomorrow",
          text:"The server kept this change. The phone could read it after the live connection closed. This time the laptop signed the change with its own private key.",
          picture:copies(state),
          facts:[delta("Last saved change",previous,current,table("log")),fact("Signature",proof.signature+" bytes",keys(state.home,"signature",current))],
          links:[["Check the signing device",keys(state.home,"signature",current)]]
        };
      }
    }
  ],
  takeaway:"A live message can show a selection right away. A signed change lets a device catch up later and check who saved the edit."
};
