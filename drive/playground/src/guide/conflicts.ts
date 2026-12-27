import {type Version, type Snapshot} from "../model";
import {client,counters,delta,expect,fact,home,online,request,sync,table,type Lesson,type Illustration} from "./lesson";

const path="/welcome.txt";
const sides=["Laptop","Phone"];
function branch(s:Snapshot,versions:Version[],end?:Version):Illustration{
  const tips=heads(versions);
  const base=versions.find(v=>v.id===tips[0].parents[0]);
  expect(base,"Sync could not find the version that both devices edited.");
  return {kind:"fork",base:base.seq,branches:sides.map((label,i)=>({
    label,seq:tips.find(v=>v.device===s.devices[i].id)!.seq
  })),resolved:end?.seq};
}
function heads(versions:unknown){
  return (versions as Version[]).filter(v=>v.head);
}
export const conflicts:Lesson={
  id:"conflicts",short:"Two versions",title:"Keep both edits until you choose",
  lead:"Two people change the same meeting time while they are offline. Help them agree on one time.",
  scene:"history",
  intro:s=>({
    title:"Both start with the same file",
    text:"The laptop and the phone each know about welcome.txt. When a device saves an edit, it also records which version it started from.",
    facts:s.devices.slice(0,2).map((d,i)=>fact(d.label+" file",home(s,i).nodes.find(n=>n.name==="welcome.txt")!.name,client)),
    status:counters(s)
  }),
  steps:[
    {
      label:"Read",title:"Check the meeting time",prompt:"Open welcome.txt on both devices. Then take both devices offline.",
      button:"Read and go offline",
      commands:()=>[{op:"read",path},{op:"read",path,device:1},online(0,false),online(1,false)],
      explain:({values,state})=>{
        const original=values[0].text;
        expect(typeof original==="string"&&original===values[1].text,"The devices started with different text.");
        return {title:"The copies match",text:"The laptop and the phone can keep working. Neither one can see the other device’s next edit yet.",
          samples:[{label:"Text on both devices",value:original}],status:counters(state)};
      }
    },
    {
      label:"Edit",title:"Pick a time on the phone",prompt:"The laptop moves the meeting to 11. Pick a different time on the phone so that each device saves its own edit.",
      choices:["Noon","2 pm"],button:"Save both edits",
      commands:({input})=>[
        {op:"put",path,text:"Meet at the studio at 11."},
        {op:"put",path,text:"Meet at the studio at "+input.toLowerCase()+".",device:1},
        {op:"read",path},{op:"read",path,device:1}
      ],
      explain:({values,requests,state})=>({
        title:"One file, two meeting times",
        text:"The laptop and the phone each have a change waiting to go out. The order in which they reconnect tells us nothing about which time the group wants.",
        samples:sides.map((label,i)=>({label,value:String(values[i+2].text)})),
        facts:[fact("Requests while offline",requests.length,request())],
        status:counters(state)
      })
    },
    {
      label:"Compare",title:"Bring both devices online",prompt:"The laptop will send its edit first. See what happens when the phone sends its edit next.",
      button:"Compare versions",
      commands:()=>[online(0,true),online(1,true),...sync(0,1,0),{op:"versions",path}],
      explain:({state,values,past})=>{
        const versions=values.at(-1)!.versions as Version[];
        const latest=heads(versions);
        expect(latest.length===2&&latest[0].parents[0]===latest[1].parents[0],"The two edits did not start from the same version.");
        return {
          title:"Sync kept both versions",
          text:"Each version points back to the same earlier file. Neither edit includes the other. This is a conflict. Each end of the split is called a head.",
          picture:branch(state,versions),
          samples:past[1].result.samples,
          links:[["See the version records",table("version")]],
          status:["2 versions","2 heads","2 versions"]
        };
      }
    },
    {
      label:"Choose",title:"Choose a meeting time",prompt:"Pick the version you want everyone to use. Then open the file on the phone again.",
      choices:["Laptop version","Phone version"],button:"Use this version",
      commands:({input,past,state})=>{
        const author=state.devices[input==="Laptop version"?0:1].id;
        const chosen=heads(past[2].values.at(-1)!.versions).find(v=>v.device===author)!;
        return [{op:"resolve",path,version:chosen.id},...sync(0,1),{op:"read",device:1,path},{op:"versions",path}];
      },
      explain:({state,values,past,input})=>{
        const newest=heads(values.at(-1)!.versions);
        const text=values.at(-2)!.text;
        const selected=past[1].values[input==="Laptop version"?2:3].text;
        expect(newest.length===1&&newest[0].parents.length===2&&typeof text==="string"&&text===selected,"The two devices did not settle on the selected version.");
        return {
          title:"One time, with both edits in its history",
          text:"Sync made a new version with the text you chose. It points back to both earlier edits. The phone can see that it has a decision about both.",
          picture:branch(past[2].run.state,past[2].values.at(-1)!.versions as Version[],newest[0]),
          samples:[{label:"Text on the phone",value:text}],
          facts:[delta("Current versions",heads(past[2].values.at(-1)!.versions).length,newest.length,table("version"))],status:counters(state)
        };
      }
    }
  ],
  takeaway:"When two edits have the same starting point, a later arrival alone cannot decide which one to keep. You can choose a version without losing the history."
};
