import {brief, type Snapshot} from "../model";
import {accountChain, signedBatches, type HashNode} from "../security";
import {transferMetrics} from "../storage";
import {expect, fact, keys, request, sync, table, tx, type Lesson} from "./lesson";

const path="/route.txt";
function latest(s:Snapshot){
  const b=signedBatches(s,s.home).at(-1);
  expect(b,"Sync could not find the signed change.");
  return b;
}

export const signatures:Lesson={
  id:"signatures",short:"Who signed a change?",title:"Who changed the plan?",
  lead:"Your laptop and phone can both read the trip plan. If they share a key, how can you tell which one changed the plan?",
  scene:"files",
  intro:()=>({
    title:"Each device can sign its own work",
    text:"The laptop keeps a private key for signing. The phone has a copy of the public key that goes with it. The phone uses that public key to check the signature on a change.",
    more:["Why does the laptop need a second pair of keys?","Its other pair lets the laptop receive secrets. Each pair has one job. Sync calls the pair for signing DSig and the pair for receiving secrets DKem."],
    status:["Signs","Keeps the record","Checks"]
  }),
  steps:[
    {
      label:"Send",title:"Save two files together",prompt:"Choose a bus time. The laptop will send a note about the bus and a list of food in one group. Sync calls the group a batch.",
      choices:["10","11"],button:"Send the plan",
      commands:({input})=>[{op:"batch",files:[{path,text:"Bus at "+input+"."},{path:"/lunch.txt",text:"Three sandwiches."}]},...sync(0)],
      explain:({state,run})=>{
        const {seq,fields:b}=latest(state);
        const commit=transferMetrics(run).commits[0];
        expect(b.device_id===state.devices[0].id&&b.op_count===4&&commit,"The laptop could not save the two files in one batch.");
        const files=Array.from(new Set(b.ops.map(o=>o.tag)));
        return {
          title:"One signature covers four actions",
          text:"For each file, the laptop tells the phone where to put it and which version to use. Sync calls each action an operation. On the server, operations for the same file have the same label.",
          picture:{kind:"rows",columns:["File","Action","Start of label"],rows:b.ops.map(o=>[files.indexOf(o.tag)+1,o.kind==="Tree"?"Place the file":"Save a version",brief(o.tag)])},
          more:["Which parts can the server read?","The server can see the label and the kind of action. Tree means a change to the folder structure. Version means a change to a file. The folder names, file names and text stay private in this space."],
          links:[["See all four operations",keys(state.home,"signature",seq)],["See the one transaction",tx(commit)]],
          status:["Two files","One batch","Waiting"]
        };
      }
    },
    {
      label:"Check",title:"Check the saved batch",prompt:"Ask Sync to read the four actions again. It will use them to check what the laptop signed.",
      button:"Check the batch",
      commands:()=>({op:"admin-verify"}),
      explain:({state,values})=>{
        const proof=values[0];
        const tree=proof.tree as HashNode;
        const {fields:b,row}=latest(state);
        expect(proof.verified&&tree.hash===b.root&&proof.root===b.root,"The saved actions did not match the signature.");
        return {
          title:"All four actions match the signature",
          text:"Sync turns each action into a short value called a hash. It combines pairs of hashes until it has one value for the whole group. That value is the root. The laptop signed the root along with the details of the batch.",
          picture:{kind:"hashes",tree,ops:b.ops},
          more:["How does the tree work?","Sync writes each action in a standard format called CBOR. It uses a function called BLAKE3 to get a 32-byte hash of each action. It combines the hashes in order. This gives the group a structure called a Merkle tree.\n\nSync includes a different label in each calculation to tell a single action apart from a pair of hashes. The label for this calculation has a different job from the file label in the last step."],
          links:[["See the stored root",table("log",row.key)]],
          status:["Signed","Signature matches","Waiting"]
        };
      }
    },
    {
      label:"Read",title:"Read the plan on the phone",prompt:"The guide just checked the saved signature. Now let the phone decide whether to accept the change.",
      button:"Get the plan",
      commands:()=>[...sync(1),{op:"read",device:1,path}],
      explain:({past,values,state,requests})=>{
        const {seq,fields:b}=latest(state);
        const device=accountChain(state,b.account_id).find(r=>r.fields?.device_id===b.device_id);
        expect(device&&values[1].text==="Bus at "+past[0].input+".","The phone could not read the plan that the laptop signed.");
        return {
          title:"The phone accepted the laptop’s change",
          text:"The phone used the laptop’s public key to check the signature. It also made sure that the account could write to this space. A signature can still match long after a person loses access.",
          samples:[{label:"The note on the phone",value:String(values[1].text)}],
          facts:[fact("Signed by","Laptop",table("chain",device.key)),fact("Access records the laptop saw",b.keyring_len,keys(state.home)),fact("Signature size",b.signature_bytes+" bytes",keys(state.home,"signature",seq))],
          more:["What does the signature cover?","It covers the root, the space, the account, the device and the device’s own count of batches. It also covers the last change and the number of access records that the device saw.\n\nSync uses two ways to sign the same message. It calls them ML-DSA-65 and ECDSA P-384. Both parts must pass. Anyone with the public key can check them without the key that opens the file."],
          links:[["See what the phone asked for",request(requests.find(r=>r.path?.endsWith("/log")))]],
          status:["Signed","One batch","Plan open"]
        };
      }
    },
    {
      label:"Reply",title:"Change the time on the phone",prompt:"The bus now leaves at 12. Save that change on the phone. Find out which copy of the plan the phone saw before it wrote.",
      button:"Move the trip to 12",
      commands:()=>[{op:"put",device:1,path,text:"Bus at 12."},...sync(1,0),{op:"admin-verify"}],
      explain:({state,run,values})=>{
        const previous=latest(run.start);
        const {seq,fields:b}=latest(state);
        const proof=values.at(-1)!;
        expect(proof.linked===true&&b.device_id===state.devices[1].id&&b.seen_head===previous.fields.head&&proof.previous===b.seen_head,"The phone’s change did not follow the laptop’s change.");
        return {
          title:"The phone signed a link to the earlier plan",
          text:"The list of changes has a hash too. It covers the list up to one point. Sync calls this hash the head. The phone included the last head it saw in its signature. Compare the first two values below.",
          facts:[fact("Head after change "+previous.seq,brief(previous.fields.head,12),table("log",previous.row.key)),fact("Head the phone saw",brief(b.seen_head,12),keys(state.home,"signature",seq)),fact("Head after change "+seq,brief(b.head,12),table("space_head",state.home))],
          more:["Can the server hide a change?","Yes, the server can delay a new change. Each device remembers the last head it saw so that it can make sure that the list continues from there. To get the next head, the device combines the last head with the ID of the next signed batch and takes a hash.\n\nTwo devices can see different lists for a time. When they compare heads at the same position, a difference tells them the lists disagree. A device can also sign an older head if it missed someone else’s recent change."],
          status:["New plan","Links match","Signed"]
        };
      }
    }
  ],
  takeaway:"Encryption hides the text. A signature identifies the device key that signed a change. The list of hashes lets devices check the order in which the server saved changes."
};
