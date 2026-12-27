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

export async function guide(lab:Lab){
  lab.pane="api";lab.guided=true;
  for(const stage of chapters.slice(1)){
    lab.scene=stage.table==="member"?"sharing":"files";
    lab.selectedTable=stage.table;
    if(!await lab.run(stage.title,stage.commands,false))break;
  }
  lab.finished=true;
  if(!lab.error&&Object.keys(lab.counts).length!==calls.length){
    lab.error="Some calls did not complete. Filter by remaining calls to investigate.";
  }
}

export function destination(path:string){
  if(path.includes("/invites")||path.endsWith("/lease"))return "sharing";
  if(path.includes("/sessions")||path.includes("/enrollments")||path.includes("/accounts")||path.includes("reset")||path.endsWith("/me")||path.includes("master-blob"))return "devices";
  if(path.includes("/checkpoints"))return "maintenance";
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
