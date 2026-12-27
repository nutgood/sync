import {space, type Snapshot, type Output} from "../model";
import {isReadable,signedBatches} from "../security";
import {expect, fact, keys, object, prefix, sync, table, type Lesson} from "./lesson";

type File={node:string;space:string};
const example="Tea for two costs $6.";
function storedCopy(state:Snapshot,file:File) {
  const folder=space(state.devices[0],file.space);
  const node=folder?.nodes.find(n=>n.id===file.node);
  const version=state.tables.version.rows.find(r=>r.fields?.version_id===node?.version);
  const blob=state.objects.find(b=>b.key===version?.fields?.manifest_id);
  const spaceRow=state.tables.space.rows.find(r=>r.key===file.space);
  expect(folder&&node&&blob&&spaceRow,"Sync could not find both copies of the receipt.");
  return {blob,folder,node,readable:isReadable(spaceRow)};
}
function receipts(output:Output){return output.files as File[];}

export const privacy:Lesson={
  id:"encryption",group:"Keys and access",short:"What the server sees",title:"Can the server read a file?",
  lead:"Put the same receipt in two places. You want to keep one copy private. You want a program on the server to read the other.",
  scene:"spaces",
  intro:()=>({
    title:"Choose who can read",
    text:"Sync groups files that follow the same access rules. Each group is a space. The Vault space keeps file contents private. The Library space lets the server read them.",
    more:["Which rule does Sync use by default?","New spaces use end-to-end encryption by default. The device that sends a file encrypts it. A device with the right keys can read it. The server has no key to read it.\n\nAn app can choose a space that the server can read when it creates the space. The app cannot turn off encryption for an existing space."],
    status:["Writes the file","Stores the copies","Reads the file"]
  }),
  steps:[
    {
      label:"Save",title:"Save the same receipt twice",
      prompt:"Use the sample receipt or write a short one. Use made-up details. The Library will store the text in a form the server can read.",
      field:{label:"Receipt",initial:example,max:44},button:"Save both copies",
      commands:({input})=>[{op:"compare",text:input},...sync(0,1)],
      explain:({state,values})=>{
        const files=receipts(values[0]);
        const [vault,library]=files.map(f=>storedCopy(state,f));
        expect(!vault.readable&&library.readable,"The two copies need different access rules.");
        return {
          title:"Both copies take up space",
          text:"The server can count how much room each copy takes. It does not need the text to do that. Computers measure the size of a file in bytes.",
          facts:[fact("Your text",vault.node.size+" bytes"),fact("Vault copy on the server",vault.blob.bytes+" bytes",object(vault.blob.key)),fact("Library copy on the server",library.blob.bytes+" bytes",object(library.blob.key))],
          more:["Why do the sizes differ?","These receipts are small enough to fit inside the file record. Each record includes more than the text. The two spaces use different formats to save it. The encrypted copy also has data that the phone uses to make sure that the contents stayed intact."],
          status:["Same text","Two copies","Files listed"]
        };
      }
    },
    {
      label:"Look",title:"Look at the stored copies",prompt:"Which copy can the server read? Pick one. Then look for the words of your receipt in the stored files.",
      choices:["Only the Vault","Only the Library","Both copies"],button:"Show the stored files",
      commands:({past})=>receipts(past[0].values[0]).map(f=>({op:"admin-verify",space:f.space})),
      explain:({input,state,past,values})=>{
        const [vault,library]=receipts(past[0].values[0]).map(f=>storedCopy(state,f));
        const text=past[0].input;
        const stored=Uint8Array.from(library.blob.hex.match(/../g)!,s=>parseInt(s,16));
        const raw=new TextDecoder().decode(stored);
        const begin=raw.indexOf(text);
        expect(begin>=0&&values.every(v=>v.verified),"Sync could not read the Library copy or confirm both signatures.");
        return {
          title:input==="Only the Library"?"Yes, only the Library":"Only the Library lets the server read the words",
          text:"The laptop encrypted the Vault copy before it sent it. The server can pass this copy to the phone, but it cannot turn it back into text. The Library keeps the words in the file record.",
          samples:[{label:"Vault · First 16 bytes as numbers",value:prefix(vault.blob.hex),hex:true},
            {label:"Library · Text in the stored file",value:raw.slice(begin,begin+text.length)}],
          more:["How do we know?","The guide reads the bytes in the server’s file store. It shows two digits for each byte of the encrypted copy. It shows the receipt text from the other copy. The access rules and keys explain the difference. A short sample of bytes alone cannot prove that a file is private."],
          links:[["Open the Vault record",object(vault.blob.key)],["Open the Library record",object(library.blob.key)]]
        };
      }
    },
    {
      label:"Open",title:"Open both copies on the phone",prompt:"The phone has a key for the Vault. Open both files to see what the phone can read.",
      button:"Read both receipts",
      commands:({past})=>receipts(past[0].values[0]).map(f=>({op:"read",device:1,...f})),
      explain:({values,past,state})=>{
        const [vault,library]=receipts(past[0].values[0]);
        expect(values.length===2&&values.every(v=>v.text===past[0].input),"The phone could not read both copies of the receipt.");
        const entry=signedBatches(state,vault.space).at(-1)!;
        return {
          title:"The phone can read both copies",
          text:"The server can still see which account sent the Vault copy, when the change arrived and how big it was. Your phone gets the file name and text from the encrypted data.",
          picture:{kind:"rows",columns:["Who can read it?","Vault","Library"],rows:[["Server","No","Yes"],["Phone",String(values[0].text),String(values[1].text)]]},
          more:["Do both copies have a signature?","Yes. A signature lets a device make sure that a change came from the device that signed it and that the change stayed intact. A signature does not hide the text. Encryption does that."],
          links:[["See what the server knows",table("log",entry.row.key)],["See the Vault keys",keys(vault.space)],["See the Library signature",keys(library.space,"signature")]],
          status:["Same text","Two copies","Both open"]
        };
      }
    }
  ],
  takeaway:"Choose the access rules when you create a space. A server can store a private file and pass it on without reading what it says."
};
