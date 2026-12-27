import {brief,quantity,type Snapshot,type ViewResult} from "../model";
import {client,delta,expect,fact,keys,online,sync,table,type Illustration,type Lesson} from "./lesson";

const init=()=>[{op:"app-open"},...sync(0,1,0)];
function app(s:Snapshot,i=0){
  const result=s.devices[i].application;
  expect(result,"The app could not open its recordings on "+s.devices[i].label+".");
  return result;
}
function entries(s:Snapshot):Illustration{
  return {kind:"rows",columns:["Device","Numbers on hand","Total"],rows:[0,1].map(i=>{
    const data=app(s,i);
    return [s.devices[i].label,data.entries.map(r=>r.value).join(" + "),data.count];
  })};
}

export const streams:Lesson={
  id:"streams",short:"Count events",title:"How does an app keep a running total?",scene:"streams",
  lead:"Your app counts how often you play a recording. You want to add plays from two devices. You can give Sync a rule for doing this.",
  intro:()=>({
    title:"Choose what the app remembers",
    text:"Imagine you play a recording twice on the laptop. The laptop can save a message that says “add 2”. Your phone can send its own message for the plays on the phone. Each device adds up the messages it knows about.",
    more:["Where does the rule come from?","The developer gives the rule a name and a version number and supplies the code to run on each device. In the SDK this call is register_type. The server carries the encrypted messages."]
  }),
  steps:[
    {
      label:"Start",title:"Count the first play",prompt:"Open the sample app and send the first play to the phone. The guide counts plays without playing any sound.",
      button:"Start the count",commands:init,
      explain:({state})=>{
        expect(app(state).count===1&&app(state,1).count===1,"Both copies need to start with one play.");
        return {
          title:"One play on both screens",
          text:"The app has a list of messages in order. Sync calls this a stream. The app starts at zero and adds the number in each message. This rule turns the list into a total. The code calls the rule a reducer.",
          picture:entries(state),links:[["Open the records for this space",keys(app(state).space,"signature")]]
        };
      }
    },
    {
      label:"Add",title:"Count plays while the phone is offline",prompt:"Add two plays on the laptop. Choose how many to add on the phone.",
      choices:["3 plays","5 plays"],button:"Add the plays",
      commands:({input})=>[online(1,false),{op:"app-play",count:parseInt(input),device:1},{op:"app-play",count:2},...sync(0)],
      explain:({state,input})=>{
        expect(app(state).count===3&&app(state,1).count===1+parseInt(input)&&app(state,1).entries.some(e=>e.pending),"The offline phone did not keep its own count.");
        return {
          title:"Each device has its own total",
          text:"The phone includes its new plays in the number it shows you. It still has a message to send.",
          picture:entries(state),links:[["See what the phone will send",client]]
        };
      }
    },
    {
      label:"Sync",title:"Exchange the messages",prompt:"Bring the phone online. Both devices can now read the same list.",
      button:"Sync the plays",commands:()=>[online(1,true),...sync(0,1,0)],
      explain:({state,past})=>{
        const a=app(state);
        expect(a.entries.length===3&&a.count===3+parseInt(past[1].input)&&app(state,1).count===a.count,"The totals did not match.");
        return {
          title:"Both devices count "+a.count+" plays",
          text:"The first play appears once in the list. The app uses the same rule on both devices. If you add a third device, it can follow that rule too.",
          picture:entries(state),
          more:["Is this the change log?","The change log holds all the signed changes in the space. The stream picks out just the messages for this part of the app. The SDK keeps messages that are still waiting to go out separate from the changes that the device checked."]
        };
      }
    },
    {
      label:"Shorten",title:"Shorten the list",prompt:"Save the total so that the app can start its next count from there. Compare the app’s list with the log on the server.",
      button:"Save the total",
      commands:({state})=>[{op:"app-compact"},...sync(0,1,0),{op:"app-log",space:app(state).space}],
      explain:({state,past,values})=>{
        const before=app(past[2].run.state),a=app(state),raw=values.at(-1)!.rows as unknown[];
        expect(a.count===before.count&&a.entries.length===1&&app(state,1).count===a.count&&app(state,1).entries.length===1&&raw.length>1,"The saved total differs from the earlier count.");
        return {
          title:"One message now holds the same total",
          text:"The app can start with the saved number and add later plays. It knows which earlier messages the number covers. The server still has the old log entries. The app shortened the list it reads. Sync calls this compaction.",
          picture:entries(state),
          facts:[delta("Messages in the app",before.entries.length,a.entries.length),fact("Changes read from the log",raw.length,table("log")),fact("Saved through change",a.entries[0].through,keys(a.space,"signature"))]
        };
      }
    }
  ],
  takeaway:"An app can give each message a meaning. The same rule on each device turns these messages into the result you see."
};

function recordings(list:ViewResult):Illustration{
  return {kind:"rows",columns:["Recording","Place","Stars"],rows:list.rows.map(r=>[r.name,r.place,r.stars])};
}
const boats=(s:Snapshot)=>{
  const file=app(s).index.rows.find(f=>f.name==="Boats.cue");
  expect(file,"The recording called Boats is missing.");
  return file;
};
const list={op:"app-index",device:1,mode:"verify",place:"Breakwater",min:2,limit:1};
export const views:Lesson={
  id:"views",short:"Find a recording",title:"How does an app find things quickly?",scene:"streams",
  lead:"You keep notes about sounds you heard on a walk. You want to find recordings by place and sort them by how much you liked them.",
  intro:()=>({
    title:"Save facts with a file",
    text:"A photo can have a date. A recording can have a place and a rating. An app can tell Sync which details to keep and what kind of value each one needs."
  }),
  steps:[
    {
      label:"List",title:"Find recordings by place",prompt:"Open the sample library. List the recordings in order of place, then number of stars.",
      button:"List the recordings",commands:init,
      explain:({state})=>{
        const data=app(state,1);
        expect(data.index.rows.length===3&&data.index.source==="Local","The phone did not build a local list.");
        return {
          title:"Two recordings came from the breakwater",
          text:"The place and the rating are details about a file. Sync calls them metadata. An app can make a list from those details. This list is a view. The phone built it from its own data.",
          picture:recordings(data.index),facts:[fact("Built on",data.index.source==="Local"?"Phone":data.index.source),fact("ID for Boats",brief(boats(state).id,10))]
        };
      }
    },
    {
      label:"Rate",title:"Change the rating for Boats",prompt:"After you read the attached note, try to save “five” as the rating. Then save a number instead.",
      choices:["3 stars","5 stars"],button:"Try both ratings",
      commands:({state,input})=>[{op:"app-note",device:1,node:boats(state).id},{op:"app-invalid",node:boats(state).id},{op:"app-rate",node:boats(state).id,stars:parseInt(input)},...sync(0,1)],
      explain:({state,input,values})=>{
        const rating=boats(state);
        expect(values[1].rejected&&values[0].text&&rating.stars===parseInt(input),"The app did not check the rating or load the note.");
        return {
          title:"The app accepted the number",
          text:"The app refused the word because a rating must be a whole number. The new rating changed the list, but the recording kept its ID.",
          picture:recordings(app(state,1).index),
          samples:[{label:"Note for Boats",value:String(values[0].text)}],
          more:["Where does the note live?","The app can attach a small file to the item. Here it uses a separate text file. The place and the stars stay in the fields that the list reads."]
        };
      }
    },
    {
      label:"Publish",title:"Let the phone use a list from the laptop",prompt:"Ask the laptop to save the view for members of this space. On the phone, get the first result for Breakwater.",
      button:"Publish and check the list",
      commands:()=>[{op:"app-publish"},...sync(0,1,0),list],
      explain:({state,values})=>{
        const v=values.at(-1) as unknown as ViewResult;
        expect(v.source==="Verified"&&v.matching===2&&v.next&&v.rows.length===1,"The phone could not check the published list.");
        return {
          title:"The phone checked the list",
          text:"The laptop put the list in "+quantity(Number(values[0].pages),"encrypted page")+". Publishing here means sharing with members of the space. The phone checked the result against its own data. It asked for just one match.",
          picture:recordings(v),facts:[fact("Matches",v.matching),fact("In this result",v.rows.length),fact("Saved at change",Number(v.published),keys(app(state).space,"envelope"))],
          more:["Where is the key?","A device makes a key from the space key, the name of the view and the version of the rule that builds the list. Here the app calls its view byPlace and uses version 1."]
        };
      }
    },
    {
      label:"Next",title:"Get the next result",prompt:"The first reply tells the phone where it stopped. Use that value to ask for the rest.",
      button:"Get the next recording",commands:({past})=>({...list,after:past[2].values.at(-1)!.next}),
      explain:({past,values})=>{
        const first=past[2].values.at(-1) as unknown as ViewResult;
        const second=values[0] as unknown as ViewResult;
        expect(second.source==="Verified"&&!second.next&&second.rows.length===1&&first.rows[0].id!==second.rows[0].id,"The phone could not get the next recording.");
        return {
          title:"The list ends here",
          text:"The phone got a different recording. The place marker for the next request is called a cursor. This reply had no next cursor, so the phone knows when to stop.",
          picture:recordings({...second,rows:[...first.rows,...second.rows]}),
          facts:[fact("First cursor",brief(String(first.next),12)),fact("Next cursor","None")]
        };
      }
    }
  ],
  takeaway:"A view is a list for a particular job. A device can build it locally or check a copy that another device shared."
};
