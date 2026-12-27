import {bytes, total} from "../model";
import {transferMetrics} from "../storage";
import {client, counters, delta, expect, fact, home, object, online, position, prefix, request, sync, table, tx, type Lesson} from "./lesson";

const path="/plan.txt";
export const note:Lesson={
  id:"first-file",short:"Your first note",title:"Send a note to your phone",
  lead:"Imagine you’re on a train with no signal. Save a note on your laptop so that you can read it on your phone later.",
  scene:"files",
  intro:s=>({
    title:"Meet the two devices",
    text:"Both devices use the same account and share a folder called Studio. The server keeps a list of changes to that folder. Each device remembers the last change it saw.",
    facts:[
      fact("Last change on the server",position(s),table("space_head",s.home)),
      fact("Last change on the phone",home(s,1).seq,client),
    ],
    status:counters(s)
  }),
  steps:[
    {
      label:"Save",title:"Write a note",prompt:"Use the example or write your own. We’ll take the laptop offline before it saves plan.txt.",
      button:"Save on laptop",field:{label:"Text in plan.txt",initial:"Meet me by the lake at six."},
      commands:({input})=>[online(0,false),{op:"put",path,text:input}],
      explain:({run,state,requests})=>{
        const queue=state.devices[0].outbox;
        expect(queue?.length&&!requests.length,"The laptop did not save the note offline.");
        return {
          title:"Only the laptop has the note",
          text:"The laptop keeps a list of changes to send later. Sync calls this list the outbox. The server has no new rows because the laptop sent no requests.",
          facts:[
            delta("Waiting in the outbox",run.start.devices[0].pending,queue.length,client),
            fact("Requests to the server",requests.length,request()),
            delta("Rows in the database",total(run.start.tables),total(state.tables),table("log"))
          ],
          status:counters(state)
        };
      }
    },
    {
      label:"Send",title:"Get back online",prompt:"When you reconnect the laptop, it will send the note to the server. Watch the change number on each device.",
      button:"Send to server",
      commands:()=>[online(0,true),...sync(0)],
      explain:({run,state})=>{
        const put=run.events.find(e=>e.kind==="object"&&e.op==="put");
        const stored=state.objects.find(o=>o.key===put?.key);
        const commit=transferMetrics(run).commits[0];
        expect(stored&&commit,"The server did not record the upload.");
        const send=run.events.find(e=>e.kind==="request"&&e.id===commit.request&&e.path?.endsWith("/commit"));
        const reserve=send&&run.events.find(e=>e.kind==="tx"&&e.ok&&e.request===send.id&&
          e.ops?.some(o=>o.table==="reservation"&&o.op==="put"));
        return {
          title:"The server has an encrypted copy",
          text:"The laptop scrambled your text with a key before it sent the note. This is encryption. The server stored the bytes and added change "+position(state)+" to its list. The phone is still at change "+home(state,1).seq+".",
          picture:reserve?{kind:"path",items:[
            {title:"First transaction",name:"Set aside space",detail:"The server makes room for the note.",target:tx(reserve)},
            {title:"File storage",name:"Save the bytes",detail:bytes(stored.bytes)+" of encrypted data",target:object(stored.key)},
            {title:"Second transaction",name:"Add the change",detail:"The phone can now get the note.",target:tx(commit)}
          ]}:undefined,
          more:send&&reserve?["Why does one request take two transactions?","A transaction saves a group of changes in the database together. The first one reserves room for your note so that other uploads can’t use that room. The server then saves the encrypted bytes outside the database.\n\nBefore the server adds the note to the list, it makes sure that you still have permission to write. The second transaction adds the change and updates your storage total together. If the upload stops halfway, your phone never sees an unfinished note."]:undefined,
          samples:[{label:"First bytes on the server",value:prefix(stored.hex),hex:true}],
          facts:[
            delta("Server change",position(run.start),position(state),tx(commit)),
            delta("Waiting in the outbox",run.start.devices[0].pending,state.devices[0].pending,client)
          ],
          links:send&&reserve?[["See the upload request",request(send)]]:[["See the stored bytes",object(stored.key)],["See the database change",tx(commit)]],
          status:counters(state)
        };
      }
    },
    {
      label:"Sync",title:"Update the phone",prompt:"What will the phone get when it asks for changes? Choose your guess. Then try it.",
      choices:["File details only","The whole note"],button:"Sync phone",
      commands:()=>sync(1),
      explain:({run,state,requests,input})=>{
        const listing=home(state,1).nodes.find(n=>n.name==="plan.txt");
        expect(listing&&transferMetrics(run).read===0,"The phone did not get the expected file details.");
        return {
          title:input==="File details only"?"You got it. The phone has the details.":"The text can wait",
          text:"The phone asked for changes since number "+home(run.start,1).seq+". It can now show the name and size of the file. It has yet to fetch the text. This saves data when a folder has many files.",
          facts:[
            delta("Phone change",home(run.start,1).seq,home(state,1).seq,client),
            fact(listing.name,bytes(listing.size),client),
            fact("File bytes read from storage",transferMetrics(run).read,request())
          ],
          links:[["See the request for changes",request(requests.find(e=>e.path?.endsWith("/log")))]],
          status:["Saved","Encrypted copy","File listed"]
        };
      }
    },
    {
      label:"Open",title:"Read the note",prompt:"Open plan.txt on the phone. The phone has a key that lets it turn the stored bytes back into text.",
      button:"Open on phone",
      commands:()=>({op:"read",device:1,path}),
      explain:({run,values,past})=>{
        const text=values[0].text;
        const read=run.events.find(e=>e.kind==="object"&&e.op==="read");
        expect(read&&text===past[0].input,"The text on the phone differs from the note on the laptop.");
        return {
          title:"The text matches",
          text:"The phone fetched the encrypted bytes. It checked them and used its key to read the note. The server never needed the words you wrote.",
          samples:[{label:"Text on the phone",value:text}],
          facts:[fact("Bytes the server read",bytes(read.bytes),object(read.key)),fact("Size of your text",bytes(Number(values[0].bytes)),client)],
          links:[["See the download request",request(read)]],
          status:["Saved","Encrypted copy","Note open"]
        };
      }
    }
  ],
  takeaway:"Sync can show the name of a file on both devices before the second device downloads the file."
};
