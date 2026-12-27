import {countCalls,totalFor} from "../calls";
import type {Primitive, Run} from "../model";
import {signedBatches} from "../security";
import {expect,fact,keys,object,request,sync,table,type Illustration,type Lesson} from "./lesson";

const path="/list.txt";
const batch="fsync batch v1";

function chart(run:Run,device:string,...ops:Primitive[]):Illustration{
  const report=countCalls(run.events);
  return {kind:"calls",labels:[device,"Server"],rows:ops.map(op=>report[op])};
}

export const save:Lesson={
  id:"one-save",short:"Follow the encryption",title:"Who uses a key when you save a file?",
  lead:"Write a shopping list on the laptop. Watch the laptop, the server and the phone take turns. Which of them needs a key to read your list?",
  scene:"files",
  intro:()=>({
    title:"Start with the laptop",
    text:"When the app needs to encrypt some text, it asks a small part of the program to do that job. Programmers call that part a function. Each time the app asks it to do the job, we count one call.\n\nYou can select a row of the chart after each step. The chart uses counts from your copy of Sync.",
    more:["What do the numbers tell me?","They show how much of each kind of work the programs do in this step. One call can protect a few words or a large piece of a file. The chart counts calls to the functions we chose. It leaves out work that runs separately in the background."],
    status:["Writes the list","Waits","Waits"]
  }),
  steps:[
    {
      label:"Write",title:"Write the list",prompt:"Choose what to buy. Save the list on the laptop. Wait until the next step to send it.",
      field:{label:"Shopping list",initial:"Bread, apples and tea",max:60},button:"Save on laptop",
      commands:({input})=>({op:"put",path,text:input}),
      explain:({input,run,requests})=>{
        const r=countCalls(run.events);
        expect(!requests.length&&r.seal.command>0&&totalFor(r.derive,"fsync manifest key v1","command"),"The laptop did not prepare the list before sending it.");
        return {
          title:"The laptop encrypted the list",
          text:"Look at the first row. The laptop already ran the function that hides your words. The server got no request.\n\nThe app also made a short value that identifies the bytes it will send. We call this value a hash.",
          picture:chart(run,"Laptop","seal","hash","sign"),
          samples:[{label:"On the laptop",value:input}],
          more:["Which key did the laptop use?","The app made a random key for this version of the file. From that key it made another key for a list of file parts. We call the list of parts a manifest. Your shopping list is small enough to fit inside that manifest. The laptop encrypted the whole manifest."],
          status:["List ready","No request","Waiting"]
        };
      }
    },
    {
      label:"Send",title:"Send the list",prompt:"A signature tells the server which device sent the change. Does the server need to open your list to check the signature?",
      choices:["No, it can use the hidden bytes","Yes, it needs the words"],button:"Send the list",
      commands:()=>sync(0),
      explain:({state,run,input})=>{
        const r=countCalls(run.events);
        const check=r.verify.calls.find(call=>call.event.kind==="request"&&call.context===batch);
        const item=signedBatches(state,state.home).at(-1);
        expect(check&&item&&totalFor(r.sign,batch,"command")&&r.open.http===0,"The server did not check the signature as expected.");
        return {
          title:"The server checked the signature without opening the list",
          text:(input.startsWith("No")?"You got it. ":"The server can use the hidden bytes. ")+"The laptop signed a group of changes. The server used the laptop’s public key to check the signature. It also saved a record of the change in its database.\n\nThe laptop opened a copy too. It reads back its own changes as it brings its records up to date.",
          picture:chart(run,"Laptop","sign","verify","open","seal"),
          more:["Why does the laptop encrypt more than once?","The server needs a way to pass on the file name and the key for this version. The laptop encrypts a copy of that key. It also encrypts the details of each change, such as the name of the file. The file itself stays in the manifest that the laptop made in the first step."],
          links:[["See the request",request(check.event)],["See the signed record",table("log",item.row.key)],["Look inside the change",keys(state.home,"envelope",item.seq)]],
          status:["Sent","Signature checked","Waiting"]
        };
      }
    },
    {
      label:"Catch up",title:"Get the name first",prompt:"Ask the phone for the names of the files. Leave the shopping list closed for now.",
      button:"Get the file names",
      commands:()=>sync(1),
      explain:({state,run,requests})=>{
        const r=countCalls(run.events);
        const node=state.devices[1].spaces.find(s=>s.id===state.home)?.nodes.find(n=>"/"+n.name===path);
        const missingKey=totalFor(r.derive,"fsync manifest key v1","command");
        const opens=totalFor(r.derive,"fsync op key v1","command");
        expect(node&&opens&&totalFor(r.verify,batch,"command")&&!missingKey,"The phone could not read the name separately from the file.");
        return {
          title:"The phone knows the name",
          text:"The phone checked the signature too. Then it opened the changes. They gave it the file name and the key for this version.\n\nThe phone can show the name before you ask for the file. It still needs to open the manifest to read your shopping list.",
          picture:chart(run,"Phone","verify","open","derive"),
          facts:[fact("Name on phone",node.name),fact("Calls to make the manifest key",missingKey,{pane:"calls",op:"derive"})],
          more:["How can the phone open the changes?","The laptop and the phone both have the secret for this space. They use it and a name for the job to make a key. Making a key this way is called key derivation. The name for a job is a purpose label.\n\nSelect “Make a key” to see the labels. The label “fsync op key v1” gives both devices the key that opens changes."],
          links:[["See how the phone caught up",request(requests.find(e=>e.path?.endsWith("/log")))]],
          status:["Sent","Sent the changes","Knows the name"]
        };
      }
    },
    {
      label:"Open",title:"Read the list",prompt:"Open list.txt on the phone. Look for the call that makes the manifest key.",
      button:"Read the shopping list",
      commands:()=>({op:"read",device:1,path}),
      explain:({run,values,past})=>{
        const r=countCalls(run.events);
        const n=totalFor(r.derive,"fsync manifest key v1","command");
        const stored=run.events.find(e=>e.kind==="object"&&e.key);
        expect(values[0].text===past[0].input&&n&&r.open.command&&!r.open.http,"The phone did not open the same shopping list.");
        return {
          title:"The phone can read your list",
          text:"The phone got the encrypted manifest from the server. It used the key for this version to make the manifest key. That key let it open your list.",
          samples:[{label:"On the phone",value:String(values[0].text)}],
          picture:chart(run,"Phone","derive","open","hash"),
          facts:[fact("Calls to make the manifest key",n,{pane:"calls",op:"derive"})],
          more:["Did the server use any keys at all?","Yes. The phone and the server use a short-lived key for their conversation. The phone sends a value with each request that the server can check with that key. The key for the conversation cannot open the manifest."],
          links:[["See the server’s copy",object(stored?.key)],["See how the request uses a key",{pane:"calls",op:"mac"}]],
          status:["Has the list","Sent the file","Has the list"]
        };
      }
    }
  ],
  takeaway:"The server needed a public key to check the signature. It also used a key for the conversation. Only the laptop and phone in this example had the keys to read your list."
};
