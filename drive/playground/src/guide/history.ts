import {brief,space,type Snapshot,type Version} from "../model";
import {access,signedBatches} from "../security";
import {client,expect,fact,delta,keys,object,sync,table,type Lesson,type RecordStep,type Target} from "./lesson";

const path="/plan.txt";
const file=(past:RecordStep[])=>({space:String(past[0].values[0].space),path});
function plan(s:Snapshot,id:string){
  const node=space(s.devices[0],id)?.nodes.find(n=>n.name==="plan.txt");
  const row=s.tables.version.rows.find(r=>r.key.startsWith(id)&&r.fields?.version_id===node?.version);
  const manifest=row?.fields?.manifest_id;
  expect(row&&node?.version&&typeof manifest==="string","The guide could not find the latest plan in the folder.");
  return {id:node.version,row,manifest};
}
function epoch(s:Snapshot,id:string){
  const r=access(s,id).findLast(k=>k.fields.kind==="Epoch");
  expect(r&&r.fields.epoch!=null,"The folder has no record of its space key.");
  return r;
}

export const history:Lesson={
  id:"old-drafts",short:"Access to old drafts",scene:"sharing",actors:["Laptop","Sam"],
  title:"How can you share only the latest draft?",
  lead:"You wrote two drafts in the same folder. Sam can join the folder today. Can you keep yesterday’s draft private without uploading today’s file again?",
  intro:()=>({
    title:"Each draft has a key",
    text:"A space has a key that its members share. Each version of a file also has its own key. That lets you give Sam access to one version at a time.\n\nWhen the group gets a new space key, a new period starts. Sync calls each period an epoch and numbers the first one 0.",
    status:["Writes the plan","Keeps the drafts","Waits to join"]
  }),
  steps:[
    {
      label:"Drafts",title:"Choose what Sam can read",prompt:"The first draft says “Day one” and the second says “Day two”. Pick which drafts to share. The guide will let Sam accept the invitation before you give Sam a key.",
      choices:["Just day two","Both days"],button:"Prepare the drafts",
      commands:({input})=>[{op:"share-invite",role:"reader",history:input==="Both days"},{op:"share-accept"}],
      explain:({state,values})=>{
        const id=String(values[0].space);
        const first=plan(state,id);
        const initial=epoch(state,id);
        expect(initial.fields.epoch===0&&initial.fields.parent_copy&&!space(state.devices[2],id),"The first draft needs a key that only the parent folder can open.");
        return {
          title:"The first draft is still private",
          text:"Sam accepted the invitation. Your laptop can open the first draft through the parent folder. Sam has no key for either folder yet.",
          picture:{kind:"path",items:[
            {title:"Your account",name:"Parent folder",detail:"Trip plans",target:keys(String(values[0].parent))},
            {title:"Team folder",name:"Key for epoch 0",detail:"Copy for the parent",target:table("keyring",initial.key)},
            {title:"First draft",name:"Day one",detail:"File key for this draft",target:table("version",first.row.key)}
          ]},
          more:["How does a folder give access?","The Team folder is a space of its own inside Trip plans. The parent has a public key for receiving secrets. Your laptop uses the public key to protect a copy of the Team space key. Members of Trip plans can open this copy with the matching private key. Sync calls this pair the mount key."],
          status:["Can read day one","One draft","No key yet"]
        };
      }
    },
    {
      label:"Edit",title:"Save the second draft",prompt:"After you change the plan to “Day two”, compare the two version IDs. The guide shows the first few characters of each ID.",
      button:"Save day two",
      commands:({past})=>[{op:"put",...file(past),text:"Day two"},...sync(0,1),{op:"versions",...file(past)}],
      explain:({state,past,values})=>{
        const {space:id}=file(past);
        const one=plan(past[0].run.state,id);
        const two=plan(state,id);
        const versions=values.at(-1)!.versions as Version[];
        const b=signedBatches(state,id).flatMap(b=>b.fields.ops).filter(o=>o.kind==="Version");
        expect(versions.length===2&&one.id!==two.id&&two.manifest!==one.manifest&&b.length===2&&b.every(o=>o.epoch===0),"The guide needs two versions from the first epoch.");
        return {
          title:"Both drafts use the first space key",
          text:"Each draft has a different file key. The same space key lets your laptop open both file keys. If you give Sam that space key, Sam can read both drafts.",
          picture:{kind:"rows",columns:["Draft","Version ID","Epoch"],rows:[["Day one",brief(one.id),0],["Day two",brief(two.id),0]]},
          facts:[fact("Stored file for day two",brief(two.manifest,12),object(two.manifest))],
          links:[["See the first version",table("version",one.row.key)],["See the second version",table("version",two.row.key)]],
          status:["Can read both","Two drafts","No key yet"]
        };
      }
    },
    {
      label:"Give keys",title:"Give Sam access",prompt:"Save your choice from the first step. See which keys the laptop gives Sam. Look for a change in the stored file for day two.",
      button:"Give Sam the key",
      commands:()=>({op:"share-complete",keep_draft:true}),
      explain:({run,state,past,values})=>{
        const id=file(past).space;
        const guest=state.devices[2].account;
        const latest=past[0].input==="Just day two";
        const old=plan(run.start,id);
        const now=plan(state,id);
        const record=epoch(state,id);
        const e=record.fields;
        const grant=access(state,id).find(k=>k.fields.action==="add"&&k.fields.member===guest);
        const changed=signedBatches(state,id).find(r=>r.fields.ops.some(o=>o.kind==="Rewrap"&&o.version_id===old.id));
        const writes=run.events.filter(r=>r.kind==="object"&&r.op==="put"&&r.key===old.manifest);
        expect(grant&&old.manifest===now.manifest&&old.id===now.id&&!writes.length&&values[0].versions===(latest?1:2),"The file or the number of shared drafts changed unexpectedly.");
        if(latest)expect(changed&&e.history==="bridge"&&e.wraps?.some(w=>w.member===guest)&&e.bridge_parent&&!e.bridge_wraps?.some(w=>w.member===guest)&&grant.fields.first_epoch===1,"Sync did not keep the previous key for the earlier members.");
        else expect(!changed&&e.epoch===0&&grant.fields.granted?.some(w=>w.type==="epoch"&&w.epoch===0),"Sam did not get a protected copy of the first key.");
        const links:[string,Target][]=[["See who got each key",keys(id)],["See Sam’s record",table("keyring",grant.key)]];
        if(changed)links.push(["See the new copy of the file key",table("log",changed.row.key)]);
        return {
          title:latest?"The laptop made a new space key":"Sam got the first space key",
          text:latest?"Sam got the key for epoch 1. The laptop made a new protected copy of the file key for day two. Sam can now open that copy. The file stayed where it was.\n\nYour laptop needs one more key to go back to epoch 0. This extra key is a bridge key. Only the parent folder got a copy of it.":"The laptop gave Sam a protected copy of the key for epoch 0. Sam can use it to open the key for each draft. The laptop could leave both files and their keys in place.",
          picture:{kind:"rows",columns:["Who got a copy?","Space key "+e.epoch,latest?"Bridge key":"Earlier draft"],rows:[["Parent folder","Yes","Yes"],["Sam","Yes",latest?"No":"Yes"]]},
          facts:[delta("Stored file for day two",brief(old.manifest),brief(now.manifest),object(now.manifest)),fact("New writes of that file",writes.length)],
          more:latest?["What did Sync write instead?","The laptop signed a new record of who can open the space. It also wrote a change called a rewrap. That change carries a new protected copy of a file key. Sync uses the same version ID for day two. The server can also store a new snapshot of the current folder."]:["Where is Sam’s copy?","Look at the record where the laptop added Sam as a member. It holds the copy for Sam. The first record of the space key still lists only the parent folder."],
          links,
          status:["Can read both","Same stored file",latest?"Can read day two":"Can read both"]
        };
      }
    },
    {
      label:"Read",title:"Compare both copies",prompt:"Open the first draft on your laptop. Open each draft that Sam can see on Sam’s device.",
      button:"Read the drafts",
      commands:({past})=>{
        const target=file(past);
        const version=plan(past[0].run.state,target.space).id;
        return [{op:"read",...target,version},{op:"versions",...target,device:2},{op:"read",...target,device:2},
          ...(past[0].input==="Both days"?[{op:"read",...target,device:2,version}]:[])];
      },
      explain:({past,values,state})=>{
        const versions=values[1].versions as Version[];
        const id=file(past).space;
        const latest=past[0].input==="Just day two";
        const first=plan(past[0].run.state,id);
        expect(values[0].text==="Day one"&&values[2].text==="Day two"&&versions.length===(latest?1:2)&&versions.some(v=>v.id===first.id)===!latest&&(latest||values[3].text==="Day one"),"The two devices saw a different set of drafts than expected.");
        return {
          title:latest?"Sam can read only the second draft":"Sam can read both drafts",
          text:latest?"Your laptop can still open day one. Sam’s list starts with day two. Sync calls this point a history break.":"Sam can go back to day one and still open day two. Both devices got the same words when they read the first draft.",
          samples:[{label:"First draft on your laptop",value:String(values[0].text)},...(latest?[]:[{label:"First draft on Sam’s device",value:String(values[3].text)}]),{label:"Current draft on Sam’s device",value:String(values[2].text)}],
          facts:[fact("Drafts on Sam’s device",versions.length,client),fact("Latest space key",epoch(state,id).fields.epoch!,keys(id))],
          status:["Day one","Same two drafts",latest?"Day two":"Both drafts"]
        };
      }
    }
  ],
  takeaway:"You can give someone access to the current file and keep older versions private. A new key cannot take away a copy someone already read."
};
