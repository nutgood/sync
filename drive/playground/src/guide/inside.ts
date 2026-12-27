import {brief, type Snapshot} from "../model";
import {access, accountChain, signedBatches, type Wrap} from "../security";
import {deviceCopy, publicKeys, signature, spaceCopies, split, type Encoding} from "../key-layout";
import {fileLinks} from "../storage";
import {delta, expect, fact, keys, object, request, sync, table, type Illustration, type Lesson} from "./lesson";

function diagram(items:Encoding[]):Illustration {
  expect(items.every(item=>split(item).length),"The sizes in the database do not match the format in this lesson.");
  return {kind:"key-layout",items};
}

function receipt(state:Snapshot) {
  const owner=state.devices[0].account;
  const approval=accountChain(state,owner).findLast(row=>row.fields?.kind==="enroll-device");
  const grant=(approval?.fields?.grants as Wrap[]|undefined)?.[0];
  const epoch=access(state,state.home).findLast(k=>k.fields.kind==="Epoch");
  const copy=epoch?.fields.wraps?.find(w=>w.member===owner&&w.key_id===grant?.key_id&&w.generation===grant.generation);
  expect(approval&&grant&&copy&&epoch,"Sync could not find both copies for this device.");
  return {approval,grant,epoch,copy};
}

export const inside:Lesson={
  id:"inside-a-key",short:"Inside a key",title:"Why does a 32-byte key take up so much room?",
  lead:"A tablet needs a key to read your meeting note. The key takes 32 bytes, but how many bytes does the laptop send?",
  actors:["Laptop","Tablet"],scene:"devices",
  intro:()=>({
    title:"A key to receive and a key to sign",
    text:"The tablet needs two pairs of keys because it uses one pair to receive secrets and the other to sign its work.\n\nThe tablet can give the laptop the public key from each pair. It keeps the two private keys.",
    more:["Why two pairs?","Anyone with the public receiving key can send a secret to the tablet. That alone tells the tablet very little about who sent it. A signature gives the reader a way to check which device sent a change."]
  }),
  steps:[
    {
      label:"Join",title:"Look at the public keys",
      prompt:"Let the tablet join Studio. The guide will compare the code and fingerprint on both devices before the laptop approves the request.",
      button:"Add the tablet",
      commands:()=>[{op:"id-request",own:false},{op:"id-approve"},{op:"id-devices"}],
      explain:({state,values})=>{
        const {approval}=receipt(state);
        const tablet=(values[2].devices as {label:string;id:string}[]).find(d=>d.label==="Tablet");
        expect(values[1].approved&&tablet&&approval.fields?.device_id===tablet.id&&approval.fields.signer===state.devices[0].id,
          "The laptop did not sign the entry for this tablet.");
        return {
          title:"The laptop signed both public keys",
          text:"Each public key has two parts and a number that tells Sync how to use them. Select a key to see its parts. The sizes come from the entry that the laptop just signed.",
          picture:diagram(publicKeys(approval)),
          more:["Why are there two parts in each key?","Sync uses two methods together for each job. To send a secret, it combines the results of ML-KEM-768 and ECDH P-384. To sign a change, it uses ML-DSA-65 and ECDSA P-384. Both signatures have to pass the check.\n\nThese rules belong to a set called Suite 1. The first byte of each public key gives the suite number."],
          links:[["See the signed entry",table("chain",approval.key)]],
          status:["Approved","Saved the public keys","Joined"]
        };
      }
    },
    {
      label:"Open",title:"Open the note on the tablet",
      prompt:"Follow the account key to the key for Studio. Compare the size of each copy with the size of a key that Studio uses to label files.",
      button:"Read on the tablet",
      commands:()=>({op:"id-tablet-read"}),
      explain:({state,values,requests})=>{
        const {approval,epoch,copy}=receipt(state);
        expect(values[0].text==="Meet at the studio at 10.","The tablet could not read the meeting note.");
        return {
          title:"Where do the 1,234 bytes go?",
          text:"The laptop and tablet need a secret they both know. The first 1,186 bytes let the tablet work out that secret. The next 32 bytes carry the hidden account key. The last 16 let the tablet check it. This protected copy is a wrap.\n\nThe tablet uses the account key to open a second wrap for Studio. All members of Studio can use the space key to make the same key for space secrets. With that key, the tablet can open a much smaller wrap. It holds the key for file labels.",
          picture:diagram([deviceCopy(approval),...spaceCopies(epoch,copy)]),
          samples:[{label:"The tablet read",value:values[0].text}],
          more:["Where does the smaller wrap save space?","With a public key, the sender and reader each work out two secrets. They combine the secrets and the two public P-384 values with SHA3-256. They use the result and the label “fsync kem wrap key v1” with BLAKE3 to make a 32-byte key and a 24-byte number called a nonce.\n\nWith a key they already share, the sender can leave out the whole agreement. It sends one byte for the suite and a fresh 24-byte nonce. Both kinds of wrap use XChaCha20-Poly1305 to hide the 32 bytes and make the 16-byte check."],
          links:[["See the account copy",table("chain",approval.key)],["See the space and label copies",table("keyring",epoch.key)],["See the tablet’s request",request(requests.find(e=>e.device==="Tablet"))]],
          status:["Shared a key","Sent the file","Read the note"]
        };
      }
    },
    {
      label:"Sign",title:"Send a change from the tablet",
      prompt:"Pick a new time. The tablet will sign the change. Then the laptop will check it and read the note.",
      choices:["9","11"],button:"Sign and send",
      commands:({input})=>[{op:"id-tablet-write",text:"Meet at the studio at "+input+"."},...sync(0),{op:"read"}],
      explain:({state,values,input})=>{
        const {approval}=receipt(state);
        const batch=signedBatches(state,state.home).at(-1);
        expect(batch&&batch.fields.device_id===approval.fields?.device_id&&values[2].text===values[0].text&&values[0].text==="Meet at the studio at "+input+".",
          "The laptop did not get the tablet’s signed change.");
        return {
          title:"The laptop checked both parts",
          text:"The laptop used the tablet’s public signing key from the first step. It checked both parts of the signature before it accepted the change. The private signing key stayed on the tablet.",
          picture:diagram([signature(batch.fields.signature_bytes,batch.fields.suite),publicKeys(approval)[1]]),
          samples:[{label:"The laptop read",value:String(values[2].text)}],
          more:["What did the tablet sign?","The tablet signed a record of the change. The record includes a hash that covers all the operations in this batch. A hash is a short value that depends on the bytes you give it.\n\nBoth parts of the signature use a SHA-512 hash of a purpose label and the record. The label tells Sync what kind of record the device signed."],
          links:[["Inspect the signature",keys(state.home,"signature",batch.seq)],["See the signed change",table("log",batch.row.key)]],
          status:["Checked the signature","Saved the change","Signed"]
        };
      }
    },
    {
      label:"Replace",title:"Remove the tablet",
      prompt:"Remove the tablet from the account. See who gets a new key and whether Sync has to send the whole note again.",
      button:"Replace the account key",
      commands:()=>[{op:"id-revoke"},...sync(0,1),{op:"read",device:1}],
      explain:({state,run,values,past})=>{
        const {approval,epoch,grant}=receipt(run.start);
        const rotation=accountChain(state,state.devices[0].account).findLast(row=>row.fields?.kind==="rotate-key");
        const copies=rotation?.fields?.copies as {device:string;wrapped_bytes:number}[]|undefined;
        const current=access(state,state.home).findLast(r=>r.fields.kind==="Epoch");
        const next=current?.fields.wraps?.find(w=>w.key_id===grant.key_id&&w.generation===grant.generation+1);
        // The phone can still have the old version with the same name.
        const version=signedBatches(run.start,state.home).at(-1)?.fields.ops.find(o=>o.kind==="Version")?.version_id;
        const note=(s:Snapshot)=>fileLinks(s).find(f=>f.version.fields?.version_id===version&&f.space===s.home)?.manifest;
        const id=note(state);
        expect(rotation&&rotation.fields?.key_id===grant.key_id&&next&&current&&copies?.length===2&&
          state.devices.slice(0,2).every(d=>copies.some(c=>c.device===d.id))&&values[0].revoked===approval.fields?.device_id&&
          version&&id&&note(run.start)===id&&!run.events.some(e=>e.kind==="object"&&e.op==="put"&&e.key===id)&&values[3].text===past[2].values[0].text,
          "Sync could not confirm the new keys and the saved note.");
        return {
          title:"Two new copies and the same note",
          text:"The laptop made a new account key. It protected one copy for itself and one for the phone. The tablet got neither copy. Studio also got a new key for later changes.\n\nThe phone can still open the note that the tablet sent. The server kept the same file. Removing the tablet cannot take back the words it already read.",
          picture:{kind:"rows",columns:["Device","New account key"],rows:[...state.devices.slice(0,2).map(d=>[d.label,copies.find(c=>c.device===d.id)!.wrapped_bytes+" bytes"]),["Tablet","No copy"]]},
          facts:[delta("Generation of key "+brief(grant.key_id,6),grant.generation,next.generation,table("chain",rotation.key)),
            delta("Studio key number",Number(epoch.fields.epoch),Number(current.fields.epoch),table("keyring",current.key))],
          links:[["See the saved file",object(id)],["Follow the keys",keys(state.home)]],
          status:["Replaced the key","Kept the note","Removed"]
        };
      }
    }
  ],
  takeaway:"A public key lets you send a secret to a new device. Once devices share a key, they can send much smaller copies. A separate pair of keys tells the reader who signed each change."
};
