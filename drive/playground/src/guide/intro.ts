import {transferMetrics} from "../storage";
import {client,expect,object,online,request,sync,tx,type Lesson,type Evidence} from "./lesson";

const path="/welcome.txt";
const read=(device:number)=>({op:"read",path,device});

function copies(a:unknown,b:unknown):Evidence["samples"]{
  expect(typeof a==="string"&&typeof b==="string","One device could not read the note.");
  return [{label:"Laptop",value:a},{label:"Phone",value:b}];
}

export const intro:Lesson={
  id:"start",group:"Start here",short:"Introduction to Sync",title:"Introduction to Sync",
  lead:"Suppose you change the time of a meeting on your laptop. How does your phone get the new time if you close the laptop before you turn on the phone?",
  opening:"Sync gives apps a set of rules for sharing changes. We call these rules the Sync protocol.",
  scene:"files",
  intro:()=>({
    title:"How the apps share a change",
    text:"Your laptop and phone each run an app. The part of the app that sends and receives changes is a client. Each client keeps its own copy of the data it needs.\n\nThe clients talk to a third program called a server. The server keeps a copy of each change so that one client can send it now and another can get it later.",
    status:["Sends a change","Keeps a copy","Gets the change"]
  }),
  steps:[
    {
      label:"Open",title:"Try it here",prompt:"This page runs both clients and the server in your browser, so you can try every step without an internet connection. When you reload the page, you start over.\n\nOpen the same note on both devices. In this guide, the phone will then go offline.",
      button:"Open both copies",
      commands:()=>[read(0),read(1),online(1,false)],
      explain:({values,state})=>{
        expect(values[0].text===values[1].text&&values[0].text==="Meet at the studio at 10."&&!state.devices[1].online,"The devices did not start with the same meeting time.");
        return {
          title:"Both devices have a copy",
          text:"Both copies give the meeting time as 10. The phone can still show you its copy while it is offline. A device is offline when it cannot reach the server.",
          samples:copies(values[0].text,values[1].text),
          status:["10 o’clock","Saved","10 o’clock · Offline"],
          links:[["See the files on each device",client]]
        };
      }
    },
    {
      label:"Change",title:"Change the meeting time",prompt:"Pick a new time on the laptop. Select “Send change” to save the new time on the server.",
      choices:["11","12"],button:"Send change",
      commands:({input})=>[{op:"put",path,text:"Meet at the studio at "+input+"."},...sync(0),read(0),read(1)],
      explain:({input,values,run,past})=>{
        const {commits}=transferMetrics(run);
        const stored=run.events.find(e=>e.kind==="object"&&e.op==="put");
        expect(stored&&commits.length===1&&values[2].text==="Meet at the studio at "+input+"."&&values[3].text===past[0].values[1].text,"The server did not save the new meeting time.");
        return {
          title:"The phone still has the old time",
          text:"The laptop now shows the new time, but the phone still shows 10 because it is offline.\n\nHow can the server save a note without reading it? Before it sends the note, the laptop uses a secret number called a key to hide the text from the server. We call this encryption.",
          samples:copies(values[2].text,values[3].text),
          status:[input+" o’clock","New copy","10 o’clock · Offline"],
          links:[["See what the server stored",object(stored.key)],["See the database change",tx(commits[0])]]
        };
      }
    },
    {
      label:"Read",title:"Read the note on the phone",prompt:"The guide will disconnect the laptop before it connects the phone to the server. Open the note on the phone to see which time it shows.",
      button:"Open on phone",
      commands:()=>[online(0,false),online(1,true),...sync(1),read(1),read(0)],
      explain:({state,values,requests,past})=>{
        expect(!state.devices[0].online&&values[3].text===past[1].values[2].text&&values[3].text===values[4].text,"The phone did not get the new note.");
        const time=past[1].input+" o’clock";
        return {
          title:"The times match again",
          text:"The phone asked the server what changed. It got the new copy and used its key to read the text, so both devices now show the same time.",
          samples:copies(values[4].text,values[3].text),
          status:[time+" · Offline","New copy",time],
          links:[["See what the phone asked for",request(requests.find(e=>e.path?.endsWith("/log")))]]
        };
      }
    }
  ],
  conclusion:"Why it works",
  takeaway:"The laptop sent the change before it went offline. The phone got the change later, so the two devices never needed a direct connection."
};
