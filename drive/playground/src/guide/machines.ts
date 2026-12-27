import {brief} from "../model";
import {accountChain,keyPeriod} from "../security";
import {delta,expect,fact,keys,request,table,type Lesson} from "./lesson";

const choices=["Read the agenda","Read and write a report"];
export const machines:Lesson={
  id:"services",short:"Give an app access",title:"Let a program read one folder",
  scene:"devices",actors:["Laptop","Indexer"],
  lead:"You want a program to list the files in the Team folder. You keep a private note outside that folder. How can the program do its work without getting your account key?",
  intro:()=>({
    title:"Give the program its own account",
    text:"We’ll call the program Indexer. It runs on its own, so it needs a way to sign in without you. A service account lets a program use its own keys. Sync also calls this a machine account.",
    more:["Who can read the files?","Indexer can read the files you share with it. If it runs on another computer, you have to trust that computer with those files. You can leave everything else in a private space."],
    status:["Owner","No access yet","New program"]
  }),
  steps:[
    {
      label:"Add",title:"Register Indexer",prompt:"Let Indexer make its keys. Ask the laptop to sign a record that names your account as its owner.",
      button:"Register the program",
      commands:()=>({op:"machine-register"}),
      explain:({state,values,requests})=>{
        const id=String(values[0].id);
        const owner=state.devices[0].account!;
        const entry=accountChain(state,owner).at(-1);
        const proof=requests.find(r=>r.device==="Indexer"&&r.path?.endsWith("/prove"));
        expect(proof&&entry&&id!==owner,"The program could not sign in with its own account.");
        return {
          title:"Two accounts can now sign in",
          text:"Indexer proved it holds its own signing key. It has no files yet. You still choose what it can open.",
          facts:[fact("Your account",brief(owner,12),table("chain",entry.key)),fact("Indexer’s account",brief(id,12),table("account",id))],
          links:[["See the sign-in proof",request(proof)]],
          status:["Owner","Two accounts","Signed in"]
        };
      }
    },
    {
      label:"Grant",title:"Set a limit",prompt:"Give Indexer access to Team for 15 minutes. Choose whether it can also write a report in that folder.",
      choices,button:"Grant access",
      commands:({input})=>({op:"machine-grant",role:input===choices[0]?"reader":"writer",minutes:15,...(input===choices[1]?{bytes:1048576}:{})}),
      explain:({values,state})=>{
        const r=values[0];
        const id=String(r.space);
        const member=state.tables.member.rows.find(m=>m.key===id+r.id);
        expect(member&&member.fields?.role===r.role&&member.fields?.kind==="machine"&&r.parentVisible===false,"The access record did not match the folder you chose.");
        const writer=r.role==="writer";
        return {
          title:"The folder above Team stays private",
          text:"The laptop put Team in a space of its own. It gave Indexer a copy of the key for that space. Indexer tried to open the folder above Team. It could not.",
          picture:{kind:"rows",columns:["What can Indexer do?","Team","Folder above"],rows:[["Read files","Yes","No"],["Write files",writer?"Yes":"No","No"]]},
          facts:[fact("Role",writer?"Writer":"Reader",table("member",member.key)),fact("Time limit","15 minutes",table("member",member.key))],
          more:["What can I limit?","You can grant access to one space and set a time for it to end. For a writer, you can also set a limit on how much data it can store. In this example a writer can store 1 MiB, but a reader can only read. Neither can invite more people."],
          links:[["See the folder keys",keys(id)]],
          status:["Private note","Team only",writer?"Writer":"Reader"]
        };
      }
    },
    {
      label:"Run",title:"Run the program",prompt:"Ask Indexer to read the agenda. If you gave it permission to write, it will also save a report for the laptop.",
      button:"Run Indexer",
      commands:({past})=>[{op:"machine-read"},...(past[1].values[0].role==="writer"?[{op:"machine-write",text:"I found one agenda."}]:[])],
      explain:({values,past,requests})=>{
        const [read,write]=values;
        const id=String(past[1].values[0].space);
        expect(read.text&&(!write||write.author===read.id),"The report did not match Indexer’s account.");
        return {
          title:write?"The laptop got a report":"Indexer read the agenda",
          text:write?"Indexer signed the change with its own key. The saved version lists Indexer as the author.":"Indexer used its copy of the folder key to read the agenda. Its role lets it read the file. It cannot add a report.",
          samples:[{label:"Agenda on Indexer",value:String(read.text)},...(write?[{label:"Report on the laptop",value:String(write.text)}]:[])],
          links:write?[["Check who signed",keys(id,"signature")]]:[["See a read request",request(requests.find(r=>r.device==="Indexer"&&r.path?.includes("/chunks/")))]],
          status:[write?"Got a report":"No report","Team only","Read the agenda"]
        };
      }
    },
    {
      label:"Stop",title:"Stop the program’s access",prompt:"Revoke the service account before the 15 minutes run out. Let Indexer try to sign in again.",
      button:"Revoke access",
      commands:()=>({op:"machine-revoke"}),
      explain:({state,run,past,values})=>{
        const id=String(past[1].values[0].space);
        const denied=run.events.findLast(e=>e.kind==="response"&&e.device==="Indexer"&&e.status===401);
        expect(denied&&values[0].removed===1&&!values[0].signedIn&&values[0].revoked,"Sync could not confirm that the server refused the program.");
        return {
          title:"Indexer can no longer sign in",
          text:"The server ended the program’s access. The laptop removed it from Team and made a new space key. Indexer can still keep data it read before you stopped it.",
          facts:[fact("Access records removed",Number(values[0].removed),table("member")),delta("Team key number",keyPeriod(run.start,id),keyPeriod(state,id),keys(id)),fact("Server reply","401",request(denied))],
          status:["Owner","Access ended","Cannot sign in"]
        };
      }
    }
  ],
  takeaway:"A service account gives a program its own identity. You can choose the folder, the work it can do and how long it can do it."
};
