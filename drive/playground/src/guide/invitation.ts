import {countCalls, totalFor} from "../calls";
import {space} from "../model";
import {access} from "../security";
import {client,expect,fact,keys,request,table,type Lesson} from "./lesson";

const direct="Give Sam the link yourself";
const allow="Give Sam access";

export const invitation:Lesson={
  id:"check-an-invite",short:"Check an invitation",title:"Who answered the invitation?",
  scene:"sharing",actors:["Laptop","Sam"],
  lead:"Sam sits next to you. You want to share a folder. How can you check that the account about to get the key belongs to Sam?",
  intro:()=>({
    title:"An email address and an account",
    text:"You can send an invitation to Sam’s email address. When Sam replies, you get the ID of the account that answered. Take a moment to check that account before you give it a copy of the folder key.",
    more:["What does the guide send?","A mailbox inside this page takes the place of email. If you give Sam a link yourself, the guide passes it straight to Sam’s client. The invitation never leaves this page."],
    status:["Owns Team","Keeps the files","No access"]
  }),
  steps:[
    {
      label:"Send",title:"How will Sam get the invitation?",
      prompt:"Let the server put a message in the test mailbox. Or pass Sam a link that includes a secret. Both choices invite Sam to read the plan in Team.",
      choices:[direct,"Use the test mailbox"],button:"Send the invitation",
      commands:({input})=>[{op:"share-invite",role:"reader",direct:input===direct},{op:"share-inspect"}],
      explain:({input,values,state,requests})=>{
        const self=input===direct;
        const invite=values[0];
        const row=access(state,String(invite.space)).find(r=>r.fields.invite_id===invite.id&&r.fields.invitation==="create");
        const copies=row?.fields.check_count;
        const mail=requests.find(e=>e.path?.endsWith("/send"));
        expect(row&&copies!=null&&invite.direct===self&&invite.delivered===!self&&!!mail===!self&&(copies>0)===self&&values[1].role==="reader",
          "The server did not record the delivery method you chose.");
        return {
          title:self?"Sam got a link with a secret":"Sam got a message from the server",
          text:self?
            "The part of the link after # holds a secret. Sam’s client keeps that part out of its request to the server. The laptop saves a protected copy of a key that it can use to check Sam’s reply.":
            "The server sent a link to the test mailbox. It tells Sam where to find the invitation. This link has no extra secret. Sam still needs to sign the reply.",
          facts:[fact("Messages in the test mailbox",invite.delivered?1:0,mail?request(mail):table("invite")),fact("Copies of the check key",copies,table("keyring",row.key))],
          more:["Is this a link to the file?","This link lets Sam answer an invitation. Sam still needs an account and your approval to read the plan. The next lesson shows a different kind of link. It lets a visitor read a file without an account."],
          links:[["Open the invitation record",table("keyring",row.key)]],
          status:["Sent an invitation","Saved the offer","Can reply"]
        };
      }
    },
    {
      label:"Check",title:"Let Sam reply",
      prompt:"Sam will sign the reply. Compare the number from the reply with the number for the two accounts in front of you.",
      button:"Accept as Sam",
      commands:()=>({op:"share-accept"}),
      explain:({past,values,state,run,requests})=>{
        const answer=values[0];
        const self=past[0].input===direct;
        const invite=past[0].values[0];
        const report=countCalls(run.events);
        const mac=totalFor(report.mac,"fsync invite accept v1","command");
        const signs=totalFor(report.sign,"fsync invite acceptance v1","command");
        const checks=totalFor(report.verify,"fsync invite acceptance v1","command");
        expect(typeof answer.checked==="string"&&/^\d{5}( \d{5}){11}$/.test(answer.checked)&&answer.checked===answer.present&&
          answer.status==="accepted"&&answer.recipient===state.devices[2].account&&!space(state.devices[2],String(invite.space))&&
          signs>0&&checks>0&&(self?mac>=2:mac===0),"Sync could not confirm Sam’s reply. The guide stopped before it shared the key.");
        return {
          title:"The numbers match. Sam still needs a key.",
          text:"The laptop checked the signature on Sam’s reply. It used your account ID and the ID in that reply to make a safety number. The guide also made the number from the accounts on the two devices.\n\n"+
            (self?"Sam’s client used the link secret to add a check to the reply. The laptop got the same result. That tells you the sender had the secret. Anyone with a copy of the full link could do that.":
              "Sam’s signature tells you which account replied. Comparing the numbers with Sam helps you check that the account belongs to the person you meant to invite."),
          picture:{kind:"safety",first:answer.checked,second:String(answer.present),labels:["From the signed reply","From the two accounts here"]},
          facts:[fact("Signatures on the reply",signs,{pane:"calls",op:"sign"}),fact("Times the clients made the extra check",mac,{pane:"calls",op:"mac"})],
          more:["How do the devices make the same number?","Sync puts the two account IDs in order. It uses a hash of each ID to make six groups of five digits. That gives you 12 groups to compare.\n\nIn a real app, compare the whole number with the other person in a way you trust. If any group differs, stop and check who replied."],
          links:[["See Sam’s request",request(requests.find(r=>r.path?.endsWith("/accept")))],["See the member list",table("member")]],
          status:["Checked the reply","Saved the reply","Waiting for a key"]
        };
      }
    },
    {
      label:"Decide",title:"Will you share the folder?",
      prompt:"You can still cancel. If you share the folder, both clients will read their own member lists and make the safety number again.",
      choices:[allow,"Cancel the invitation"],button:"Apply my choice",
      commands:({input})=>input===allow?[{op:"share-complete",keep_draft:true},{op:"share-safety"}]:{op:"share-cancel"},
      explain:({input,past,state,values})=>{
        const invite=past[0].values[0];
        const sid=String(invite.space);
        const record=access(state,sid);
        const member=record.find(r=>r.fields.action==="add"&&r.fields.member===invite.recipient);
        if(input!==allow){
          const cancel=record.find(r=>r.fields.invitation==="cancel"&&r.fields.invite_id===invite.id);
          expect(cancel&&values[0].cancelled&&!member&&!space(state.devices[2],sid),"Sync could not confirm the cancellation.");
          return {
            title:"Sam never got a copy of the key",
            text:"The server kept a record of the cancellation. Sam answered the invitation, but Sam’s account never joined Team. You can start again and try the other choice.",
            facts:[fact("Copies for Sam",0,table("keyring",cancel.key))],
            links:[["Check who can read Team",keys(sid)]],
            status:["Cancelled","Saved the decision","No access"]
          };
        }
        const checks=values[1];
        expect(member&&checks.laptop===checks.sam&&checks.sam===past[1].values[0].checked&&values[0].text==="Day one",
          "The new members did not see the accounts you checked.");
        return {
          title:"Both member lists give the same number",
          text:"The laptop checked the account ID again before it gave Sam a key. Now both devices can read the list of members. Each made the same safety number you saw before you shared the folder.",
          picture:{kind:"safety",first:String(checks.laptop),second:String(checks.sam),labels:["Laptop’s member list","Sam’s member list"]},
          samples:[{label:"Sam read",value:String(values[0].text)}],
          links:[["See the entry for Sam",table("keyring",member.key)],["See both devices",client]],
          status:["Shared Team","Saved the new member","Read the plan"]
        };
      }
    }
  ],
  takeaway:"A signature tells you which account answered. A check with the link secret tells you that the sender had the link. Compare the safety number with Sam to check the account before you share."
};
