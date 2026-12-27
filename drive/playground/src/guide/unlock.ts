import {brief, bytes, quantity, type Snapshot} from "../model";
import {access, accountChain, signedBatches, type Wrap} from "../security";
import {fileLinks} from "../storage";
import {client, expect, fact, keys, object, prefix, request, sync, table, type Lesson} from "./lesson";

const path="/sample.bin";
const size=2359296;
const count=14;

// Follow the same account key ID and generation on both sides. An account
// can have several keys, and an older generation need not open this epoch.
function findKeys(s:Snapshot){
  const phone=s.devices[1];
  const join=accountChain(s,phone.account).find(r=>r.fields?.device_id===phone.id);
  const grant=(join?.fields?.grants as Wrap[]|undefined)?.[0];
  const entry=access(s,s.home).findLast(k=>k.fields.kind==="Epoch");
  const copy=entry?.fields.wraps?.find(w=>w.member===phone.account&&w.key_id===grant?.key_id&&w.generation===grant.generation);
  expect(join&&grant&&entry&&copy,"Sync could not match the phone’s account key to the space key.");
  return {join,grant,entry,copy};
}
function saved(s:Snapshot){
  const file=fileLinks(s).find(f=>f.name===path.slice(1)&&f.space===s.home);
  const record=signedBatches(s,s.home).at(-1);
  const action=record?.fields.ops.find(o=>o.version_id===file?.version.fields?.version_id);
  expect(file?.parts.length&&record&&action,"Sync could not find the parts of the sample file.");
  return {file,record,action};
}

export const unlock:Lesson={
  id:"file-keys",short:"How the keys fit",title:"How does the phone open a file?",
  lead:"You add a file to Studio on the laptop. The phone can read the file. The server keeps the file and protected copies of the keys. Why can’t it read the file too?",
  scene:"devices",
  intro:()=>({
    title:"Start with the key on the phone",
    text:"When the phone joined your account, it made a pair of keys to receive secrets. Anyone can use the public key to send a secret to the phone. Only the phone keeps the private key that opens its copy.\n\nThe laptop used the public key to send another key to the phone. Let’s follow the copies one at a time.",
    more:["Why does one key open another?","Imagine you add a second phone. You can give that phone a copy of one account key. You do not have to send a new copy of each file. Sync calls an encrypted copy of a key a wrap."],
    status:["Gives access","Keeps copies","Has a private key"]
  }),
  steps:[
    {
      label:"Device",title:"Find the phone’s record",prompt:"Ask the server for the devices on your account. Look at the record that the laptop signed when it let the phone join.",
      button:"Find the phone",
      commands:()=>({op:"id-devices"}),
      explain:({state,values})=>{
        const {join,grant}=findKeys(state);
        expect((values[0].devices as {id:string}[]).some(d=>d.id===state.devices[1].id)&&join.fields?.signer===state.devices[0].id,"The signed record did not match the phone.");
        return {
          title:"The phone got a copy of your account key",
          text:"The server keeps that copy in a record of who joined the account. It also keeps the phone’s public key. It needs neither private key to pass the copy to the phone.",
          picture:{kind:"path",items:[
            {title:"Private device key",name:"DKem",detail:"Stays on the phone.",target:client},
            {title:"Account key",name:"AKem",detail:"The copy for the phone takes "+grant.wrapped_bytes+" bytes on the server.",target:table("chain",join.key)}
          ]},
          facts:[fact("Account key ID",brief(grant.key_id,14),table("chain",join.key))],
          more:["How did the laptop send the secret?","The laptop used the phone’s public key to make a shared secret. The phone used its private key and a message from the laptop to get the same secret. Sync calls this method a key encapsulation mechanism, or KEM.\n\nSync combines two methods, ECDH with P-384 and ML-KEM-768. The shared secret gives the devices a key to protect the private part of the account key. The copy also ties the account, the key ID, its generation and the phone’s ID together."],
          links:[["Open the signed record",table("chain",join.key)]]
        };
      }
    },
    {
      label:"Space",title:"Find the key to Studio",prompt:"Open the meeting note on the phone. Compare the ID of the account key on the phone with the ID in the access record for Studio.",
      button:"Open the meeting note",
      commands:()=>({op:"read",device:1,path:"/welcome.txt"}),
      explain:({state,values})=>{
        const {grant,join,entry,copy}=findKeys(state);
        expect(values[0].text==="Meet at the studio at 10.","The phone could not open the meeting note.");
        return {
          title:"The IDs match",
          text:"Studio has its own secret called a space key. The laptop used your public account key to protect a copy for your account. The phone opened that copy with the private part of the same account key.",
          facts:[fact("ID in the phone’s record",brief(grant.key_id,14),table("chain",join.key)),fact("ID in the Studio record",brief(copy.key_id,14),table("keyring",entry.key)),fact("Size of the protected copy",copy.wrapped_bytes+" bytes",keys(state.home))],
          samples:[{label:"On the phone",value:String(values[0].text)}],
          more:["Does the space keep one key forever?","No. A new key starts a period called an epoch. This space uses key number "+entry.fields.epoch+". Sync calls it the space epoch key, or SEK. The client makes a fresh 32-byte secret for each epoch. The server stores the access records in order. Sync calls this list a keyring."],
          status:["Same account","Key IDs match","Note open"]
        };
      }
    },
    {
      label:"File",title:"Add a larger file",prompt:"The meeting note fits in one small record. Send a file of "+bytes(size)+" to see how the phone can open just part of it.",
      button:"Send a sample file",
      commands:()=>[{op:"put",path,sample:size},...sync(0,1)],
      explain:({state})=>{
        const {file,record,action}=saved(state);
        return {
          title:"This version has its own key",
          text:"The laptop chose a file key at random for this version. To send the file key to the phone, it protected a copy with a second key. Both devices can make this wrapping key from the space key and the file’s ID.",
          picture:{kind:"path",items:[
            {title:"Space key "+action.epoch,name:"SEK",detail:"The phone uses it to make a key for each job.",target:keys(state.home,"secrets")},
            {title:"Wrapping key",name:"K_fk",detail:"Opens the protected copy of the file key.",target:table("log",record.row.key)},
            {title:"File key",name:"FK",detail:"It gives the phone a key to open this version’s list of parts.",target:table("version",file.version.key)},
            {title:"List of parts",name:"Manifest",detail:"Lists "+quantity(file.parts.length,"part")+" in order and gives a key for each one.",target:object(file.manifest)}
          ]},
          more:["Where does the phone get the file’s ID?","The laptop includes the ID in the private part of a change. To read it, the phone makes a key called K_op from the space key. The phone then uses the file’s ID and a different label in the same calculation to make the wrapping key K_fk.\n\nSync calls this way of making keys key derivation. A public label tells the calculation which job the key will do. BLAKE3 is the function Sync uses for this calculation."],
          links:[["See the list on the server",table("medge",file.parts[0].edge)]],
          status:["File sent","Encrypted parts","Knows the file"]
        };
      }
    },
    {
      label:"Part",title:"Pick a part to open",prompt:"Ask the phone to read 14 bytes at one end of the file. See how much data it needs to check those bytes.",
      choices:["First 14 bytes","Last 14 bytes"],button:"Open this part",
      commands:({input})=>{
        const start=input==="First 14 bytes"?0:size-count;
        return {op:"read",path,device:1,start,end:start+count};
      },
      explain:({state,run,values,input})=>{
        const {file}=saved(state);
        const part=input==="First 14 bytes"?file.parts[0]:file.parts.at(-1)!;
        const read=run.events.find(e=>e.kind==="object"&&e.op==="read"&&e.key===part.id);
        const manifest=run.events.find(e=>e.kind==="object"&&e.op==="read"&&e.key===file.manifest);
        expect(read?.bytes&&manifest?.bytes&&values[0].bytes===count,"The phone could not open the requested part.");
        return {
          title:"The phone checked more than 14 bytes",
          text:"Each part, or chunk, has a key in the list. Sync divides a chunk into smaller pieces called segments. The phone uses the chunk key to check a whole segment before it gives the app the bytes you asked for.",
          facts:[fact("List of parts",manifest.bytes+" bytes",request(manifest)),fact("Read from chunk "+(part.index+1),read.bytes+" bytes",request(read)),fact("To the app",count+" bytes",client)],
          samples:[{label:"Bytes the app got",value:prefix(String(values[0].hex)),hex:true}],
          more:["What does the phone check?","Each segment holds up to 65,536 bytes of data. The sender adds 16 bytes called a tag. The phone checks the tag as it opens the segment. Sync uses XChaCha20-Poly1305 for both jobs.\n\nThe check covers the data, the file format and the set of algorithms. It also depends on the position of the segment and whether it is the last one. The server can send just the segment the phone needs."],
          links:[["See the stored chunk",object(part.id)],["See both requests",request()]],
          status:["File sent","Sent part of the file","14 bytes"]
        };
      }
    }
  ],
  takeaway:"The server can hand out protected copies of keys. To use one, the phone needs a key it already holds. That path starts with a private key on the phone."
};
