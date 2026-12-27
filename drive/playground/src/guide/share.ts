import {space} from "../model";
import {access,keyPeriod,signedBatches} from "../security";
import {client,delta,expect,fact,keys,request,sync,table,type Lesson} from "./lesson";
export const share:Lesson={
  id:"sharing",group:"Sharing",short:"Share a folder",title:"Share one folder with Sam",
  lead:"You and Sam are planning a trip. You want Sam to edit the plan. You also have a private note in the same account.",
  scene:"sharing",actors:["Laptop","Sam"],
  intro:()=>({
    title:"What will Sam see?",
    text:"The folder called Team holds the plan. Your private note sits outside Team. When you share just Team, Sync gives the folder its own space with its own key.",
    more:["Where does the folder go?","The folder stays in the same place on your laptop. Your app follows a link from the old space to the new one. Sync calls this link a mount. Members of the new space do not gain access to the folder above it."]
  }),
  steps:[
    {
      label:"Invite",title:"Choose which versions to share",prompt:"The first draft says “Day one”. You will change it to “Day two” before Sam gets access. Decide if Sam can also read the first draft.",
      choices:["Only the latest draft","Both drafts"],button:"Invite Sam",
      commands:({input})=>[{op:"share-invite",role:"writer",history:input==="Both drafts"},{op:"share-inspect"}],
      explain:({values,state})=>{
        const invite=values[0];
        expect(invite.delivered&&values[1].found,"Sam did not receive the invitation.");
        return {
          title:"Sam got an invitation",
          text:"The guide sent the invitation to a mailbox inside this page. Sam can see the offer to edit. Sam still needs a key for the folder.",
          facts:[fact("Can edit after joining","Yes",table("invite",String(invite.id))),fact("Can open Team now",space(state.devices[2],String(invite.space))?"Yes":"No",client)],
          links:[["See the folder’s access rules",keys(String(invite.space))]],
          status:["Owner","Invitation sent","Invited"]
        };
      }
    },
    {
      label:"Accept",title:"Accept the invitation as Sam",prompt:"Accept the offer. See what the laptop learns about the person who answered.",
      button:"Accept as Sam",
      commands:()=>({op:"share-accept"}),
      explain:({values,state,past,requests})=>{
        expect(values[0].recipient===past[0].values[0].recipient&&values[0].status==="accepted","The person who answered did not match the invitation.");
        return {
          title:"The laptop found Sam’s account",
          text:"Sam accepted the invitation, but the laptop still needs to give Sam the key. This gives you a chance to make sure that the right person answered.",
          facts:[fact("Account matches the invitation","Yes"),fact("Can open Team now",space(state.devices[2],String(past[0].values[0].space))?"Yes":"No",client)],
          links:[["See Sam’s answer",request(requests.find(r=>r.path?.endsWith("/accept")))]],
          status:["Owner","Offer accepted","Waiting for key"]
        };
      }
    },
    {
      label:"Share",title:"Give Sam the key",prompt:"Select “Share the plan”. The laptop will save the second draft before it gives Sam access. Then Sam will add a reply.",
      button:"Share the plan",
      commands:()=>[{op:"share-complete"},{op:"share-reply",text:"I can come on day two."}],
      explain:({values,past,state})=>{
        const r=values[0];
        const id=String(r.space);
        const latest=past[0].input==="Only the latest draft";
        const period=access(state,id).findLast(k=>k.fields.kind==="Epoch");
        expect(!r.privateVisible&&r.versions===(latest?1:2)&&r.ownerVersions===2&&r.text==="Day two","Sam’s access differs from the choice on the invitation.");
        return {
          title:latest?"Sam can read the latest plan":"Sam can read both plans",
          text:"Sam opened “"+r.text+"” and sent a reply. Your private note stayed outside the shared folder. "+(latest?"The old draft still exists, but Sam did not get the key for it.":"Sam also got access to the old draft."),
          picture:{kind:"rows",columns:["Person","Drafts","Private note"],rows:[["You",Number(r.ownerVersions),"Yes"],["Sam",Number(r.versions),r.privateVisible?"Yes":"No"]]},
          samples:[{label:"Sam’s reply on the laptop",value:String(values[1].received)}],
          more:["What happens to the old keys?",latest?"Sync starts a new period with a new key. Only earlier members can get from that key to the old one. Sync gives the new group a way to open each current file without sharing older versions.":"Sam joins with access to the current key and the earlier history. When a group changes keys, the new key can usually open the old one. A person who joins without history gets a different limit."],
          links:[["See who got the key",keys(id)],["Open the key record",table("keyring",period?.key)]],
          status:["Reply received","Shared plan","Can edit"]
        };
      }
    },
    {
      label:"Remove",title:"Stop sharing with Sam",prompt:"Once you remove Sam from the folder, the laptop will write a new plan. See what each person can open.",
      button:"Remove Sam and edit",
      commands:({past})=>{
        const space=past[0].values[0].space;
        const path="/plan.txt";
        return [{op:"share-remove"},{op:"put",path,space,text:"Day three"},...sync(0,2),{op:"read",space,path}];
      },
      explain:({state,past,run,values})=>{
        const id=String(past[0].values[0].space);
        const old=keyPeriod(run.start,id);
        const next=keyPeriod(state,id);
        const saved=signedBatches(state,id).at(-1);
        const text=values.at(-1)!.text;
        expect(next>old&&!space(state.devices[2],id)&&saved&&text==="Day three","The change in folder access did not finish.");
        return {
          title:"Sam can keep a copy of the old plan",
          text:"The laptop gave the folder a new key and used it for the new plan. Sam did not get that key. The folder disappeared from Sam’s device. A copy that Sam saved elsewhere can still say “Day two”.",
          facts:[delta("Key number for Team",old,next,keys(id)),fact("New plan on the laptop",text,client),fact("Team on Sam’s device","No",client)],
          links:[["See the key change",keys(id)],["See who signed the new plan",keys(id,"signature",saved.seq)]],
          status:["New plan","New key","No access"]
        };
      }
    }
  ],
  takeaway:"An invitation can give someone access to one folder. You choose whether to include its history. Removing a person protects later changes."
};
