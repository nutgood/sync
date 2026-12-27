import {fileLinks} from "../storage";
import type {Snapshot} from "../model";
import {expect,fact,object,request,sync,type Lesson} from "./lesson";

const show=(n:number)=>n.toLocaleString("en-US");
const lengths=[65531,65532,65533];
function file(state:Snapshot,i:number){
  const name=["A","B","C"][i]+".bin";
  const link=fileLinks(state).find(f=>f.space===state.home&&f.name===name);
  const part=link?.parts[0];
  const stored=state.objects.find(o=>o.key===part?.id);
  const frame=link?.frame;
  expect(link&&link.parts.length===1&&frame&&frame.file===lengths[i]&&stored?.bytes===frame.total,
    "The size of the file part on the server differs from the size the client calculated.");
  return {name,frame,stored,manifest:link.manifest};
}

export const framing:Lesson={
  id:"padding",short:"What size reveals",title:"Can the server tell how big a file is?",
  scene:"files",
  lead:"The server needs room for your file. Does it know exactly how many bytes you wrote?",
  intro:()=>({
    title:"Start with two files",
    text:"File B has all the bytes in file A and one more byte at the end. Each file fits in one part. We’ll measure the space each part takes on the server.",
    more:["What else does the server keep?","The phone also needs a list that tells it which parts to fetch. Sync calls this list a manifest. We’ll count the list separately when the phone reads the file."]
  }),
  steps:[
    {
      label:"Compare",title:"Save two files",prompt:"Send both files. Select A.bin and B.bin to see what the laptop added before it sent each part.",
      button:"Compare two sizes",
      commands:()=>[{op:"batch",files:[{path:"/A.bin",sample:lengths[0]},{path:"/B.bin",sample:lengths[1]}]},...sync(0,1)],
      explain:({state})=>{
        const a=file(state,0), b=file(state,1);
        expect(a.stored.key!==b.stored.key&&a.stored.bytes===b.stored.bytes&&a.frame.padding===b.frame.padding+1,
          "These two files need to fall in the same size group.");
        return {
          title:"Different files, same size on the server",
          text:"The laptop writes the length of each file part in four bytes. Then it adds extra bytes to round the size up. We call these extra bytes padding.\n\nFor A, the laptop added one byte of padding. For B, it needed none. After encryption, both parts take "+show(a.stored.bytes)+" bytes. The server can see that size. The phone can also read the true length inside.",
          picture:{kind:"frame",items:[a,b]},
          more:["How does Sync choose a size?","A rule called Padmé puts nearby lengths into groups. The laptop rounds each length up to the top of its group. With larger parts, more lengths can fit in one group. The size still gives the server an idea of how much you saved.\n\nThese files use the rule for file parts. A change in the log uses a different rule that rounds to a multiple of 256 bytes."],
          links:[["Open part A",object(a.stored.key)],["Open part B",object(b.stored.key)]],
          status:["Two lengths","Same size","Knows the names"]
        };
      }
    },
    {
      label:"Add",title:"Add one more byte",prompt:"File C has all the bytes in B and one more. See how much space that last byte takes.",
      button:"Save file C",
      commands:()=>[{op:"put",path:"/C.bin",sample:lengths[2]},...sync(0,1)],
      explain:({state})=>{
        const b=file(state,1), c=file(state,2);
        expect(b.frame.segments===1&&c.frame.segments===2,"The file did not cross the segment boundary.");
        return {
          title:"One extra byte took "+show(c.frame.total-b.frame.total)+" more bytes",
          text:"Sync protects up to "+show(c.frame.limit)+" bytes at a time. Each piece is a segment. File B filled one segment once the laptop added the four bytes for the length.\n\nThe last byte of C starts a new segment. Padding adds "+show(c.frame.padding)+" bytes. The new segment also needs its own 16-byte check.",
          picture:{kind:"frame",items:[c,b],segment:1},
          more:["What do the colors mean?","The purple part shows file data and the field for its length. The gold part of each bar shows the padding. Each bar can hold one full segment, but its byte count also includes the check. The two bytes at the start of the stored part give the format and suite."],
          links:[["Find file C on the server",object(c.stored.key)]],
          status:["One extra byte","Two segments","Ready to read"]
        };
      }
    },
    {
      label:"Read",title:"Ask for one byte of C",prompt:"The phone can get just the segment it needs. Pick a byte to read.",
      choices:["The last byte","The first byte"],button:"Read one byte",
      commands:({input})=>{
        const start=input==="The last byte"?lengths[2]-1:0;
        return {op:"read",device:1,path:"/C.bin",start,end:start+1};
      },
      explain:({input,run,values,state})=>{
        const c=file(state,2);
        const f=c.frame;
        const last=input==="The last byte";
        const reads=run.events.filter(e=>e.kind==="object"&&e.op==="read");
        const list=reads.find(e=>e.key===c.manifest);
        const data=reads.find(e=>e.key===c.stored.key);
        const expected=last?f.padding+1+f.tag:f.header+f.limit+f.tag;
        expect(values[0].bytes===1&&list?.bytes&&data?.bytes===expected&&reads.length===2,"The phone did not read the list and one segment.");
        return {
          title:"The app got one byte",
          text:"First the phone got the list of parts. Then it asked for the "+(last?"last":"first")+" segment. "+(last?"The phone checked the segment and set aside the padding.":"The server included the two bytes at the start of the part. The phone checked the segment and read the length.")+" The app got the byte you picked.",
          picture:{kind:"frame",items:[c],segment:last?1:0},
          facts:[fact("List of parts",show(list.bytes)+" bytes",request(list)),fact(last?"Last segment":"First segment and header",show(data.bytes)+" bytes",request(data))],
          more:["How can the phone check only one piece?","Each segment has its own check, or tag. The client uses a number called a nonce for each segment. The first 19 bytes are common to this part. The next four give the position. The last byte marks whether this is the last segment.\n\nThe client can use that number and the chunk key to check the segment on its own. It also checks the format and suite."],
          links:[["See the requests",request()],["See the list",object(c.manifest)]],
          status:["Saved the file","Sent one segment","Read one byte"]
        };
      }
    }
  ],
  takeaway:"Padding hides some detail about file sizes. The server still knows how much it stores and which parts the phone asks for. Restart to try the other end of file C."
};
