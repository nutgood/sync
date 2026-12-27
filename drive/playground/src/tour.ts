import { calls, type Lab } from "./lab.svelte";
import type {Command} from "./model";

interface Chapter { title:string; summary:string; commands:Command[]; table:string; }
const cmd=(...actions:string[]):Command[]=>actions.map(op=>({op}));
export const chapters:Chapter[]=[
  {title:"Start and pair devices",summary:"Create a fresh identity and space, then enroll the phone using the laptop.",commands:[],table:"chain"},
  {title:"Sessions & trust",summary:"Reopen a proven session. Compare a new tablet’s fingerprint and decline the enrollment.",
    commands:cmd("id-session","id-request","id-decline"),table:"enrollment"},
  {title:"Recover an account",summary:"Start and cancel a reset on a separate account. Restore its keys on a replacement device.",
    commands:cmd("id-backup","id-start-reset","id-cancel-reset","id-recover"),table:"account"},
  {title:"Offline batch",summary:"Stage two files in one transaction, reconnect and read a range from the phone.",
    commands:[{op:"online",on:false},{op:"batch",files:[{path:"/map.bin",sample:1048576},{path:"/notes.txt",text:"Meet on the platform."}]},
    {op:"online",on:true},{op:"sync"},{op:"sync",device:1},{op:"read",device:1,path:"/map.bin",start:0,end:128}],table:"blob"},
  {title:"Promotion & lease",summary:"Let phone writes race with a folder promotion. After three real head conflicts, the SDK requests a short lease.",
    commands:[{op:"share-invite",race:true}],table:"keyring"},
  {title:"Share a folder",summary:"Accept the invitation, approve the recipient and verify that the guest can reply in the child space.",
    commands:cmd("share-inspect","share-accept","share-complete","share-reply"),table:"member"},
  {title:"Policy & checkpoints",summary:"Read usage and retention, sign a checkpoint and delete a temporary space.",
    commands:cmd("namespace","usage","space-usage","checkpoint","checkpoints","admin-scratch"),table:"checkpoint"},
  {title:"WebSocket handshake",summary:"Connect over an in-memory duplex stream and wait for the server’s authenticated WELCOME.",
    commands:[{op:"live",on:true},{op:"wait-live"},{op:"live",on:false}],table:"session"}
];

export const captionCommands=(index:number):Command[]=>[
  ...Array.from({length:8},()=>({op:"ref-feed-captions",index})),{op:"ref-feed-sync"}
];

export const extensionChapters:Chapter[]=[
  chapters[0],
  {title:"Grouped transfers",summary:"Upload five short files in one atomic batch. Let overlapping phone reads share requests.",table:"medge",commands:[
    {op:"put-many",files:Array.from({length:5},(_,i)=>({path:"/Field "+i+".bin",sample:64000,variant:i}))},
    {op:"sync"},{op:"sync",device:1},{op:"read-many",device:1,paths:Array.from({length:5},(_,i)=>"/Field "+i+".bin"),overlap:true}
  ]},
  {title:"One file, two albums",summary:"Enroll a library, publish one file to two audiences and let Sam read a range through Family.",table:"reference",commands:[
    {op:"ref-open",title:"Morning light",sample:19531},{op:"ref-read",index:0,start:128,end:256},{op:"ref-feed-sync"}]},
  {title:"Compact a subscription",summary:"Apply 64 caption changes and let the SDK replace its page journal with a new snapshot.",table:"reference",commands:captionCommands(0)},
  {title:"Import & withdraw",summary:"Import three notes with one batch of link deliveries, acknowledge the guest page and cancel a separate staged grant.",table:"reference",commands:cmd("ref-feed-import","ref-feed-sync","ref-feed-ack","ref-feed-cancel")},
  {title:"Attest a checkpoint",summary:"Update one title for both albums, publish the owner’s checkpoint and let Sam verify the catalog.",table:"reference",
    commands:[{op:"ref-title",text:"Alpenglow"},...cmd("ref-checkpoint","ref-feed-sync")]},
  {title:"Recover a library",summary:"Retire a temporary audience. Rebuild the publisher’s history on the phone from enrollment and archived membership evidence.",table:"reference",commands:cmd("ref-feed-archive")},
  {title:"Revoke a reader",summary:"Remove Sam from Family, inspect key delivery and rebuild the guest catalog for Vacation.",table:"member",commands:cmd("ref-remove-member","ref-feed-sync")}
];
export const appChapters:Chapter[]=[
  chapters[0],
  {title:"Use an existing folder",summary:"Make Studio the home for this app. Check that the phone opens the same folder.",table:"space",
    commands:[{op:"home",text:"Studio"},{op:"home",text:"Studio",device:1}]},
  {title:"A separate account",summary:"Use a separate account to create a Library that the server can read. Add a private vault to the same account.",table:"account",
    commands:cmd("id-homes")},
  {title:"Sign in on another device",summary:"A new device can open the Library with just a sign-in. It gets no key to the private vault.",table:"keyring",
    commands:cmd("id-home-open")},
  {title:"Replace a preview",summary:"Save two previews of the same file in turn. The phone reads the latest one. The file keeps the same version.",table:"version",
    commands:[{op:"preview-write",text:"First preview"},{op:"sync"},{op:"preview-write",text:"Updated preview"},{op:"sync"},{op:"sync",device:1},{op:"preview-read",device:1}]},
  {title:"Empty the trash",summary:"Move the note to the trash. Ask the server to remove it for good. Check that the phone gets the change.",table:"log",
    commands:[{op:"trash"},{op:"sync"},{op:"empty-trash"},{op:"sync"},{op:"sync",device:1}]}
];
export const tours={core:chapters,extensions:extensionChapters,apps:appChapters};
export async function guide(lab:Lab){
  lab.pane="api";lab.guided=true;
  for(const stage of tours[lab.tourSet].slice(1)){
    lab.scene=stage.table==="member"?"sharing":stage.table==="reference"?"references":"files";
    lab.selectedTable=stage.table;
    if(!await lab.run(stage.title,stage.commands,false))break;
  }
  lab.finished=true;
  if(!lab.error&&lab.covered!==lab.referenceSet.length){
    lab.error="Some calls did not complete. Filter by remaining calls to investigate.";
  }
}

export function destination(path:string){
  if(path.startsWith("/v1/references/"))return "references";
  if(path.includes("/invites")||path.endsWith("/lease"))return "sharing";
  if(path.includes("/sessions")||path.includes("/enrollments")||path.includes("/accounts")||path.includes("reset")||path.endsWith("/me")||path.includes("master-blob"))return "devices";
  if(path.includes("/checkpoints"))return "maintenance";
  if(path.includes("/homes")||path.includes("/plaintext")||path.includes("/sign-in"))return "spaces";
  if(path.includes("/usage")||path.includes("/namespaces")||path==="/v1/spaces")return "spaces";
  if(path.endsWith("/realtime"))return "documents";
  return "files";
}
export const groups=[
  ["Discovery","GET /.well-known/fsync.json"],["Sessions","DELETE /v1/sessions/current"],
  ["Accounts & recovery","DELETE /v1/me/reset"],["Namespaces & usage","GET /v1/spaces/{space_id}/usage"],
  ["Spaces, keyrings & logs","DELETE /v1/spaces/{space_id}"],["Invitations","GET /v1/me/invites"],
  ["Storage","POST /v1/spaces/{space_id}/chunks/read"],["Realtime","GET /v1/realtime"]
].map(([name,end])=>({name,last:calls.findIndex(c=>c.call===end)}));
