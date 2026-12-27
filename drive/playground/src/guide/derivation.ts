import {byPurpose,countCalls} from "../calls";
import {brief, type Run, type Snapshot} from "../model";
import {fileLinks} from "../storage";
import {expect, fact, keys, object, sync, table, type Illustration, type Lesson} from "./lesson";

const size=65536;
const original="/west.bin";
const copy="/east.bin";
const exact="Keep every byte";

function part(s:Snapshot,space:string,path=original){
  const file=fileLinks(s).find(f=>f.space===space&&f.name===path.slice(1));
  const owner=s.tables.space.rows.find(row=>row.key===space)?.fields?.owner;
  const id=file?.parts[0]?.id;
  const count=s.tables.chunk_ref.rows.find(row=>row.key===String(owner)+id);
  expect(file?.parts.length===1&&id&&count?.count,"Sync could not match the file to one stored part.");
  return {id,count,manifest:file.manifest};
}
function diagram(run:Run,focus:string):Illustration{
  const counts=byPurpose(countCalls(run.events).derive);
  expect(counts[focus]>0,"The clients did not record this use of the key.");
  return {kind:"derive",counts,focus};
}
function archive(values:unknown){
  expect(typeof values==="string"&&values.length>0,"The new space did not open.");
  return values;
}

export const derivation:Lesson={
  id:"key-jobs",short:"One key, many jobs",title:"How can two devices make the same key?",
  lead:"Your laptop and phone both have the key to Studio. They need one key to hide a change and another to protect the key for a file. How do they agree on both?",
  scene:"files",
  intro:()=>({
    title:"Name the job",
    text:"Each device starts with the same secret and a short label for the job. It gives them to a function that makes a key. We call this key derivation.\n\nThe same inputs give both devices the same result. A different label gives them a key for a different job.",
    more:["Where do the labels come from?","The protocol gives each job a fixed label. For example, the label for a change is “fsync op key v1”. Every client uses exactly those words. The function that makes the key uses BLAKE3."]
  }),
  steps:[
    {
      label:"Jobs",title:"Make two keys for one file",
      prompt:"Save west.bin in Studio. Select “A change” and “A file” to see what goes into each calculation.",
      button:"Save west.bin",
      commands:()=>[{op:"put",path:original,sample:size},...sync(0,1)],
      explain:({run,state})=>{
        const a=part(state,state.home);
        const chart=diagram(run,"fsync op key v1");
        expect(chart.kind==="derive"&&chart.counts["fsync file key wrap v1"]>0,"The client did not protect the key for this file.");
        return {
          title:"The file ID matters too",
          text:"Both devices can use the space key and a label to make the key for a change. To protect the key for one file, they use a different label and add the file ID. That gives each file a separate wrapping key.",
          picture:chart,
          more:["Why count calls?","Each call means a program asked the function to make a key. It can ask for the same key more than once. The guide counts calls from the commands and requests in this step. It keeps the secret values out of the record."],
          links:[["See the protected file part",object(a.id)],["See the calls",{pane:"calls",op:"derive"}]],
          status:["Saved west.bin","One part","Knows the file"]
        };
      }
    },
    {
      label:"Copy",title:"Can two files use one part?",
      prompt:"Make a second file in Studio. Keep the same data or change one byte in the middle. The laptop will also make an empty space called Archive for the next step.",
      choices:[exact,"Change one byte"],button:"Save east.bin",
      commands:({input})=>[{op:"put",path:copy,sample:size,edit:input===exact?0:1},...sync(0,1),{op:"new-space",text:"Archive"}],
      explain:({run,state,input,values})=>{
        archive(values.at(-1)?.space);
        const a=part(state,state.home), b=part(state,state.home,copy);
        const same=input===exact;
        const writes=run.events.filter(e=>e.kind==="object"&&e.op==="put"&&e.key===b.id);
        expect((a.id===b.id)===same&&a.manifest!==b.manifest&&writes.length===(same?0:1)&&a.count.count===(same?2:1),
          "The stored file parts did not match the choice you made.");
        return {
          title:same?"Two files point to the same part":"The new file needs its own part",
          text:"The space also has a secret called a reuse key. The client uses it to make a short value from the contents of a part. We call this a keyed hash. The reuse key and that hash give the client a key for the part.\n\n"+
            (same?"Both files hold the same bytes. The laptop sent the same encrypted part with the new list. The server saw that this space already had the part and kept just one copy.":"Changing one byte changed the hash and the key. The client had to send a new part.")+" Each file still has its own list of parts.",
          picture:{kind:"rows",columns:["File","List ID","Part ID"],rows:[
            ["west.bin",brief(a.manifest,9),brief(a.id,9)],["east.bin",brief(b.manifest,9),brief(b.id,9)]
          ]},
          facts:[fact("Lists that use the first part",a.count.count!,table("chunk_ref",a.count.key)),fact("New copies of the data part",writes.length,object(b.id))],
          more:["What can the server learn?","The server can see when two lists refer to the same stored bytes. It can count those uses without reading the bytes in the file. Here each part holds one whole file."],
          links:[["Open the first part",object(a.id)],["Open the second list",object(b.manifest)]]
        };
      }
    },
    {
      label:"Space",title:"Save the original in Archive",
      prompt:"Send the exact bytes from west.bin to the new space. Check whether the server can use the part it already has.",
      button:"Save in Archive",
      commands:({past})=>[{op:"put",path:original,space:archive(past[1].values.at(-1)?.space),sample:size},...sync(0,1)],
      explain:({state,run,past})=>{
        const sid=archive(past[1].values.at(-1)?.space);
        const a=part(state,state.home), b=part(state,sid);
        const saved=run.events.find(e=>e.kind==="object"&&e.op==="put"&&e.key===b.id);
        expect(saved&&a.id!==b.id&&b.count.count===1,"The new space did not store a separate part.");
        return {
          title:"Archive started with its own reuse key",
          text:"The laptop used the same file bytes and the same rules in Archive. The new space had a different secret, so the laptop got a different key for the part. The server stored a new copy.",
          picture:diagram(run,"fsync chunk key v1"),
          more:["How does a reader find the key?","The file’s protected list holds the keys for its parts. The phone can get a key from that list before it asks for the data. It does not need the file contents to make the key again.\n\nMaking a new copy here differs from sharing a folder. When you share an existing folder, Sync can keep its stored parts and give the people you choose a new way to open them."],
          links:[["See the new copy",object(b.id)],["See who can open Archive",keys(sid)]],
          status:["Same data","Two different parts","Knows both files"]
        };
      }
    },
    {
      label:"Read",title:"Let the phone compare both copies",
      prompt:"Read both files called west.bin. The guide will compare every byte the phone got.",
      button:"Compare the files",
      commands:({state,past})=>[state.home,archive(past[1].values.at(-1)?.space)].map(space=>({op:"download",space,device:1,path:original})),
      explain:({state,values,past})=>{
        const a=part(state,state.home), b=part(state,archive(past[1].values.at(-1)?.space));
        expect(values[0].bytes===size&&values[1].bytes===size&&typeof values[0].base64==="string"&&values[0].base64===values[1].base64,
          "The phone did not get the same bytes from both spaces.");
        return {
          title:"The phone got the same 65,536 bytes twice",
          text:"The server stored two different encrypted parts. After the phone opened them, every byte matched. You can compare the part IDs and the first digits of the hashes of the files below.",
          picture:{kind:"rows",columns:["Space","Part ID","File hash"],rows:[
            ["Studio",brief(a.id,8),brief(String(values[0].digest),8)],["Archive",brief(b.id,8),brief(String(values[1].digest),8)]
          ]},
          more:["Who knows the file hash?","The phone made this hash after it opened the file. The guide shows it next to the server’s part ID so you can compare the two. The server makes the part ID from the encrypted bytes."],
          links:[["Open the Studio copy",object(a.id)],["Open the Archive copy",object(b.id)]],
          status:["Saved both","Different bytes","Same contents"]
        };
      }
    }
  ],
  takeaway:"A client can make a key again from the same secret, label and extra data. That lets devices agree on a key for each job. A separate reuse key lets a new space store the same file in a different form."
};
