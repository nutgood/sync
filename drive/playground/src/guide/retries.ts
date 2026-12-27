import {transferMetrics} from "../storage";
import {client,counters,delta,expect,fact,online,position,request,sync,table,tx,type Lesson} from "./lesson";

const path="/message.txt";
export const retries:Lesson={
  id:"lost-reply",short:"A lost reply",title:"Did the server save it?",
  lead:"The signal drops just as the server sends a reply. Find out if the laptop needs to send the file again.",
  scene:"offline",
  intro:s=>({
    title:"Sending and hearing back",
    text:"The laptop sends a request. The server does the work and replies. The laptop can lose that reply even when the server saved the change.",
    facts:[fact("Latest server change",position(s),table("space_head",s.home))],
    status:counters(s)
  }),
  steps:[
    {
      label:"Write",title:"Make one change",prompt:"Save a message on the laptop while it has no signal.",
      field:{label:"Text in message.txt",initial:"The train arrives at 7."},button:"Save the message",
      commands:({input})=>[online(0,false),{op:"put",path,text:input}],
      explain:({state})=>{
        const p=state.devices[0].outbox?.[0];
        expect(p,"The message did not reach the outbox.");
        return {
          title:"The laptop can tell this change apart",
          text:"The laptop keeps your message and gives this change a number. It can use that number to track the change until it learns what the server saved.",
          facts:[fact("Local change number",p.intent,client),fact("Waiting to send",state.devices[0].pending,client)],
          status:counters(state)
        };
      }
    },
    {
      label:"Send",title:"Lose the reply",prompt:"Send the message. We’ll drop the reply that says the server saved it. Watch what the laptop asks for next.",
      button:"Send and drop the reply",
      commands:()=>[online(0,true),{op:"lose-ack"},...sync(0),{op:"lose-ack",on:false}],
      explain:({run,requests,state})=>{
        const lost=run.events.find(e=>e.lost);
        const commit=transferMetrics(run).commits[0];
        const check=requests.find(e=>lost&&e.id>lost.id&&e.path?.endsWith("/log")&&e.method==="GET");
        expect(lost&&commit&&check,"Sync did not record the lost reply and the check that followed it.");
        return {
          title:"The laptop checked the list",
          text:"The server added one entry to the log. When the reply went missing, the laptop asked for the latest changes. It found the entry for your message and cleared its outbox.",
          picture:{kind:"wire",peer:"Laptop",messages:[
            {caption:"Save my change",right:true,target:request(lost)},
            {caption:"Saved",lost:true,target:request(lost)},
            {caption:"What changed?",right:true,target:request(check)},
            {caption:"Change "+position(state),target:tx(commit)}
          ]},
          facts:[delta("Waiting in the outbox",run.start.devices[0].pending,state.devices[0].pending,client),
            delta("Log entries",run.start.tables.log.rows.length,state.tables.log.rows.length,tx(commit))],
          links:[["Find the lost reply",request(lost)]],status:counters(state)
        };
      }
    },
    {
      label:"Check",title:"Sync again",prompt:"If the laptop checks again, how many copies of your message will the phone get?",
      choices:["One copy","Two copies"],button:"Check both devices",
      commands:()=>[...sync(0,1),{op:"read",path,device:1}],
      explain:({state,run,past,values,input})=>{
        const copies=state.devices[1].spaces.flatMap(s=>s.nodes.filter(n=>n.name==="message.txt"));
        const text=values.at(-1)?.text;
        expect(copies.length===1&&text===past[0].input&&position(state)===position(run.start),"The phone did not get exactly one copy.");
        return {
          title:input==="One copy"?"Yes. One message arrived.":"Sync found the first copy",
          text:"The laptop had nothing left to send. The log stayed at change "+position(state)+". The phone got that change and opened your file.",
          samples:[{label:"Text on the phone",value:text}],
          facts:[fact("Copies on the phone",copies.length,client),fact("New log entries",transferMetrics(run).commits.length,table("log"))],
          status:counters(state)
        };
      }
    }
  ],
  takeaway:"Silence does not tell you whether a save worked. Sync checks the server’s record before it tries again."
};
