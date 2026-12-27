import {brief,type Snapshot} from "../model";
import {accountChain,keyPeriod} from "../security";
import {delta,expect,fact,keys,request,table,type Lesson} from "./lesson";

function reset(s:Snapshot,id:string){
  const row=s.tables.account.rows.find(r=>r.key===id);
  expect(row?.fields,"Sync could not find the recovery account.");
  return row.fields;
}
export const recovery:Lesson={
  id:"recovery",short:"A lost device",title:"What can you get back?",
  scene:"devices",actors:["Original","Replacement"],
  lead:"Suppose you lose your only device. You can still sign in, but the new device has no keys. How can it open your files?",
  intro:()=>({
    title:"One key to keep apart",
    text:"When you create an account, the app gives you a recovery key. Sync calls this the master key. A new device can use it to get the main account key back.\n\nThis lesson uses a separate account. The guide keeps its recovery key in memory. You do not need a real key.",
    more:["What does the server keep?","The server keeps a protected copy of the main account key. It also keeps public keys that let it check a recovery request. The master key stays with the person who saved it."],
    status:["First device","Separate account","New device"]
  }),
  steps:[
    {
      label:"Save",title:"Save a plan for lunch",prompt:"The first device will send one time to the server. Then it will save another time on the device alone.",
      button:"Save both times",
      commands:()=>({op:"id-backup"}),
      explain:({values,state})=>{
        const {space,account,local,saved}=values[0];
        expect(account!==state.devices[0].account&&local!==saved,"Sync needs a separate account with two drafts.");
        return {
          title:"The first device has the latest time",
          text:"The server holds an encrypted copy of the first draft. The device still needs to send the second draft. Both drafts belong to the same file.",
          samples:[{label:"The draft the device sent",value:String(saved)},{label:"Only on the first device",value:String(local)}],
          facts:[fact("New account",brief(String(account),12),table("account",String(account))),fact("Key for the lunch plan",keyPeriod(state,String(space)),keys(String(space)))],
          more:["What do I save in a real app?","Save the recovery key somewhere you can reach if you lose this device. Sync makes it from 32 random bytes. It adds a short check value so that the app can spot a typing mistake. The printed form starts with FSMK1. The app asks you to confirm parts of the key."],
          status:["Lunch at 1","First draft","No keys"]
        };
      }
    },
    {
      label:"Reset",title:"See what a reset means",prompt:"Suppose you lose the recovery key too. Start a reset on this test account. The next step lets you cancel it before it takes effect.",
      button:"Start a test reset",
      commands:()=>({op:"id-start-reset"}),
      explain:({state,past,values,requests})=>{
        const id=String(past[0].values[0].account);
        const row=reset(state,id);
        const days=(Number(row.reset_effective_ms)-Number(row.reset_requested_ms))/86400000;
        expect(values[0].reset&&days>0,"Sync did not record a waiting period.");
        return {
          title:"A reset starts a wait",
          text:"A reset lets you start again with new keys. Those keys cannot open the old files. The wait gives a device that still has the main account key time to cancel the request.",
          facts:[fact("Time until reset",days+" days",table("account",id)),fact("Status","Waiting",request(requests.find(r=>r.path?.endsWith("/reset"))))],
          links:[["See the two dates",table("account",id)]],
          status:["Can still cancel","Reset pending","No keys"]
        };
      }
    },
    {
      label:"Cancel",title:"Keep this account",prompt:"You found your copy of the recovery key. Cancel the reset while you can still use the first device.",
      button:"Cancel the reset",
      commands:()=>({op:"id-cancel-reset"}),
      explain:({state,past,values,requests})=>{
        const id=String(past[0].values[0].account);
        expect(!values[0].reset&&reset(state,id).reset_effective_ms===null,"The account still has a reset date.");
        return {
          title:"The server cleared the reset date",
          text:"The original keys still work. Now set the first device aside. The new device will use the recovery key to ask for access to the same account.",
          facts:[fact("Reset date","None",table("account",id)),fact("Account",brief(id,12),request(requests.find(r=>r.path?.endsWith("/reset"))))],
          status:["Set aside","No reset","Ready"]
        };
      }
    },
    {
      label:"Recover",title:"Try the recovery key",prompt:"Which time will the new device show? Pick a time. Then use the saved recovery key to open the note.",
      choices:["12","1"],button:"Recover the note",
      commands:()=>({op:"id-recover"}),
      explain:({state,run,values,past,input,requests})=>{
        const {account,saved,space}=past[0].values[0];
        const value=values[0];
        const id=String(account);
        const records=accountChain(state,id);
        const entry=records.find(r=>r.fields?.signer==="master");
        expect(entry&&value.account===id&&value.rotated&&value.text===saved&&value.removed===1,"Sync could not open the saved note on the new device.");
        return {
          title:input==="12"?"Yes, the plan says noon":"The new device only knows about noon",
          text:"The recovery key gave the new device access to the same account. The new device opened the note that the old device sent. It had no way to get the later edit.",
          samples:[{label:"On the new device",value:String(value.text)}],
          facts:[fact("Same account",brief(id,12),table("account",id)),fact("Old devices removed",Number(value.removed),table("chain",entry.key)),delta("Space key number",keyPeriod(run.start,String(space)),keyPeriod(state,String(space)),keys(String(space)))],
          more:["What changed when the device joined?","The new device made two pairs of keys from the recovery key. It used one to open the main account key and the other to sign the record that let it join. The new device removed the lost device. It then replaced the main account key and the recovery key.\n\nA lost device can still have old keys and files. New keys protect later changes. A separate account key that you chose to keep apart from recovery stays out of reach."],
          links:[["Find the recovery request",request(requests.find(r=>r.path?.endsWith("/master-blob")))],["See who signed",table("chain",entry.key)]],
          status:["Removed","Same account","Lunch at 12"]
        };
      }
    }
  ],
  takeaway:"Recovery gives a new device access to the files that reached the server. A reset starts over with new keys. Neither can bring back an edit that stayed on a lost device."
};
