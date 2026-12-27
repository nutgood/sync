import {brief, fullPath, type Snapshot} from "../model";
import {signedBatches} from "../security";
import {expect,fact,home,client,object,request,sync,table,delta,type Lesson} from "./lesson";

function note(state:Snapshot){
  const n=home(state,1).nodes.find(n=>n.version&&!n.deleted);
  expect(n?.version,"The phone could not find the meeting note.");
  return {...n,version:n.version};
}
function record(s:Snapshot){
  const b=signedBatches(s,s.home).at(-1)!;
  return table("log",b.row.key);
}
function idFacts(s:Snapshot){
  const n=note(s);
  return [fact("File ID",brief(n.id,12),client),fact("Version ID",brief(n.version,12),table("version",s.tables.version.rows[0].key))];
}

export const folders:Lesson={
  id:"folders",short:"Files and folders",title:"Is a file still the same file if you move it?",
  scene:"files",
  lead:"You want to move the meeting note into a folder for your trip. How will the phone know where to find it?",
  intro:s=>({
    title:"A file has a name and a number",
    text:"The app shows you the name welcome.txt. Sync also gives the file a number called an ID. It gives each version of the contents an ID of its own. We show the start of each ID here.",
    facts:idFacts(s),
    more:["What is a node?","A file, a folder or a document can have a place in the same set of folders. Sync calls each item a node. A node has one ID for its whole life. The folder that holds a node is its parent."]
  }),
  steps:[
    {
      label:"Make",title:"Make a folder",prompt:"Create a folder called Trip next to the meeting note. Have the phone look for both items.",
      button:"Create Trip",
      commands:()=>[{op:"mkdir",path:"/Trip"},...sync(0,1)],
      explain:({state,values})=>{
        const folder=home(state,1).nodes.find(n=>n.id===values[0].node);
        const file=note(state);
        expect(folder?.name==="Trip"&&folder.parent===file.parent,"The phone could not find the folder next to the note.");
        return {
          title:"Both items are in Studio",
          text:"Studio is the first folder in this space. Sync calls it the root. The Trip folder and the note both name Studio as their parent.",
          picture:{kind:"rows",columns:["Name","Parent","File contents"],rows:[[folder.name,"Studio","None"],[file.name,"Studio","One version"]]},
          links:[["See the new folder on each device",client],["See the change on the server",record(state)]]
        };
      }
    },
    {
      label:"Move",title:"Move and rename the note",prompt:"The laptop will move welcome.txt into Trip and rename it time.txt. What will happen to the two IDs?",
      choices:["Both stay the same","The version ID changes","Both change"],button:"Move the note",
      commands:({state})=>[{op:"move",node:note(state).id,text:"/Trip"},{op:"rename",node:note(state).id,text:"time.txt"},...sync(0,1)],
      explain:({input,state,run,past})=>{
        const a=note(run.start);
        const b=note(state);
        expect(b.id===a.id&&a.version===b.version&&b.parent===past[0].values[0].node&&b.name==="time.txt","The phone could not match the new name to the original file.");
        return {
          title:input==="Both stay the same"?"Yes, both IDs stay the same":"Both IDs stay the same",
          text:"The phone got a new parent and a new name for the same file. The way to reach it through the folders is its path. The file has a new path, so the app now shows it inside Trip.",
          samples:[{label:"New path on the phone",value:fullPath(b,home(state,1).nodes)}],
          facts:[...idFacts(state),delta("Objects in storage",run.start.objects.length,state.objects.length,object())],
          more:["Does the server see the file ID?","In an encrypted space, the device makes a label from the file ID and a secret called the space tag key. The server can match changes with that label. It cannot read the private name or the path."],
          links:[["See the label",record(state)]]
        };
      }
    },
    {
      label:"Label",title:"Give the note a color",prompt:"An app can keep extra details about a file. Pick a color on the laptop. Check whether the phone gets it.",
      choices:["Blue","Green"],button:"Save the color",
      commands:({state,input})=>[{op:"meta",node:note(state).id,text:input},...sync(0,1)],
      explain:({input,state,run})=>{
        const file=note(state);
        expect(file.metadata["playground.color"]?.includes(input)&&file.version===note(run.start).version,"The phone did not find the new color on this version.");
        return {
          title:"The phone got the color",
          text:"An extra detail such as a color or a star rating is metadata. Sync can send a change to the metadata without a new copy of the file.",
          facts:[fact("Color on the phone",input,client),...idFacts(state)],
          links:[["Find the metadata change",record(state)]]
        };
      }
    },
    {
      label:"Edit",title:"Change the time in the file",prompt:"Change the meeting time to 11. See which ID changes when the phone gets the new text.",
      button:"Change the time",
      commands:()=>[{op:"put",path:"/Trip/time.txt",text:"Meet at 11."},...sync(0,1),{op:"read",device:1,path:"/Trip/time.txt"}],
      explain:({run,state,values})=>{
        const a=note(run.start);
        const b=note(state);
        expect(a.id===b.id&&a.version!==b.version&&values.at(-1)?.text==="Meet at 11.","Sync could not find the new text in the same file.");
        return {
          title:"The same file has a new version",
          text:"The new version points back to the one it replaces. The phone can tell which file changed and which version you started from.",
          facts:[fact("File ID",brief(b.id,10),client),delta("Version ID",brief(a.version,8),brief(b.version,8),table("version")),delta("Saved versions",run.start.tables.version.rows.length,state.tables.version.rows.length,record(state))],
          links:[["See how the phone got the text",request(run.events.find(e=>e.kind==="object"&&e.op==="read"))]]
        };
      }
    }
  ],
  takeaway:"The file ID tells Sync which file you mean. Its path tells you where it is. A version ID tells Sync which copy of the contents you mean."
};
