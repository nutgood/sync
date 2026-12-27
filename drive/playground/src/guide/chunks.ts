import {bytes,quantity,type Run} from "../model";
import {fileLinks,transferMetrics,type FileLink} from "../storage";
import {client,delta,expect,fact,object,position,request,sync,table,tx,type Lesson,type Illustration} from "./lesson";

const size=2359296;
const names=["A.bin","B.bin","C.bin"];
const offset=1228777;
function parts(run:Run){
  const links=fileLinks(run.state);
  const files=names.map(name=>links.find(f=>f.name===name));
  expect(files.every(f=>f?.parts.length),"Sync could not find all the stored parts.");
  return files as FileLink[];
}
function picture(run:Run,files=parts(run)):Illustration{
  const reads=new Set(run.events.filter(e=>e.kind==="object"&&e.op==="read").map(e=>e.key));
  return {kind:"chunks",files:files.map(f=>({name:f.name,parts:f.parts.map(p=>({id:p.id,read:reads.has(p.id)}))}))};
}
export const chunks:Lesson={
  id:"large-files",short:"Parts of a file",title:"How much needs to travel?",
  scene:"files",
  lead:"Send three files together. Then ask the phone for just 14 bytes from the middle of one file.",
  intro:s=>({
    title:"Large files come in parts",
    text:"The laptop splits a large file into parts called chunks. A small list called a manifest tells the phone which chunks to read and in what order.",
    facts:[fact("Size of each new file",bytes(size)),fact("Files to send",names.length),fact("Objects already on the server",s.objects.length,object())]
  }),
  steps:[
    {
      label:"Upload",title:"Choose three samples",prompt:"Send identical files, change one byte in each copy, or send completely different files. Compare the numbers on the parts below.",
      choices:["Same files","Change one byte","Different files"],button:"Send three files",
      commands:({input})=>[{op:"batch",files:names.map((name,i)=>({
        path:"/"+name,sample:size,edit:input==="Change one byte"?i:0,variant:input==="Different files"?i:0
      }))},...sync(0,1)],
      explain:({run})=>{
        const metrics=transferMetrics(run);
        const links=parts(run);
        const ids=links.flatMap(f=>f.parts.map(part=>part.id));
        const unique=new Set(ids).size;
        const repeated=ids.length-unique;
        const commit=metrics.commits[0];
        expect(metrics.commits.length===1&&commit,"Sync did not record the files together.");
        return {
          title:repeated?"The files share parts":"Each part has its own number",
          text:"The server needs "+quantity(unique,"distinct chunk")+" for "+ids.length+" places in the lists. "+(repeated?"Matching parts can use the same stored bytes. ":"The files have no parts in common. ")+"Each file still has its own list. One entry in the log covers all three files.",
          picture:picture(run,links),
          facts:[fact("Total size of the files",bytes(size*3),client),fact("New bytes in storage",bytes(metrics.stored),object(links[0].manifest)),
            delta("Server change",position(run.start),position(run.state),tx(commit))],
          links:[["Follow the first file",object(links[0].manifest)],["See the lists",table("medge")]]
        };
      }
    },
    {
      label:"Read",title:"Read a small part",prompt:"Imagine you skip ahead in a video. Ask the phone for 14 bytes near the middle of A.bin. See which part it needs.",
      button:"Read 14 bytes",
      commands:()=>({op:"read",device:1,path:"/A.bin",start:offset,end:offset+14}),
      explain:({run,values,requests})=>{
        const metrics=transferMetrics(run);
        const file=parts(run)[0];
        const hit=file.parts.find(p=>run.events.some(e=>e.kind==="object"&&e.op==="read"&&e.key===p.id));
        expect(hit&&values[0].bytes===14&&metrics.read<size,"The phone did not read a small part of the file.");
        return {
          title:"The phone skipped most of the file",
          text:"It first read the list. Then it fetched enough encrypted data to check and open the part you need. The outline marks that part everywhere it appears.",
          picture:picture(run),
          facts:[fact("File size",bytes(file.size),client),fact("Bytes read from storage",bytes(metrics.read),object(hit.id)),fact("Bytes given to the app",Number(values[0].bytes),request(requests.at(-1)))],
          links:[["See the read requests",request()]]
        };
      }
    },
    {
      label:"Repeat",title:"Read the same bytes again",prompt:"The phone can keep data it has already used. Try the same read. Compare how much the server reads this time.",
      button:"Repeat the read",
      commands:()=>({op:"read",device:1,path:"/A.bin",start:offset,end:offset+14}),
      explain:({run,past,values})=>{
        const previous=transferMetrics(past[1].run);
        const now=transferMetrics(run);
        const manifest=parts(run)[0].manifest;
        const readList=run.events.some(e=>e.kind==="object"&&e.op==="read"&&e.key===manifest);
        expect(values[0].hex===past[1].values[0].hex,"The phone read different bytes the second time.");
        return {
          title:"The phone got the same 14 bytes",
          text:(readList?"The phone fetched the list again.":"The phone kept the list in its local store, called a cache.")+(now.read?" The server still read data for the file part.":" The phone had all the data it needed."),
          facts:[delta("Bytes read from storage",previous.read,now.read,request()),
            delta("Requests from the phone",past[1].run.events.filter(e=>e.kind==="request").length,run.events.filter(e=>e.kind==="request").length,request())],
          links:[["See the file and its parts",object(manifest)]]
        };
      }
    }
  ],
  takeaway:"Sync can reuse parts across files. It can also read a small part before it downloads the whole file. Try the other samples to see how the storage cost changes."
};
