import type { Change, Entry, Table, Tables, Bound } from "./model";
import {writes} from "./model";

export const groups=[
  {title:"Identity",tone:"#9671eb",names:["account","chain","device_signin","session","member","identity","keyring","enrollment","invite","link_token"]},
  {title:"Replication",tone:"#458ce2",names:["space","space_head","log","version","log_head","position","devseq","checkpoint","lease","reference"]},
  {title:"Storage",tone:"#18a98b",names:["blob","mstate","chunk_ref","owner_chunk","reservation","space_chunk","manifest_space","ns_used","ns_reserved","blob_delete"]}
];
export const meaning:Record<string,string>={
  account:"An account’s plan, limits and public account state.",
  identity:"Associates a verified issuer and subject with their Sync account.",
  chain:"Signed account operations such as adding or removing a device.",
  chain_state:"Materialized account history, used to validate device proofs.",
  device_signin:"The last sign-in for each account and device.",
  enrollment:"A pairing request and its approval status.",
  member:"Current membership and role within a space.",
  keyring:"Signed changes to access and encryption epochs.",
  pending_session:"A challenge awaiting a signed device proof.",
  session:"Authenticated devices and session lifetimes. Secrets stay in the worker.",
  invite:"Invitations and their current acceptance state.",
  link_token:"Access records for share links. Credentials are hidden.",
  space:"A namespace, owner and confidentiality policy for each space.",
  space_head:"The latest committed sequence, log hash and keyring position for a space.",
  log:"Committed batches, in order. In an encrypted space their operations are opaque to the server.",
  position:"A device’s reported place in the log. Used when deciding what can be truncated.",
  devseq:"The most recent sequence submitted by each writing device.",
  devbatch:"Maps a device sequence to a batch for safe retries.",
  checkpoint:"A signed snapshot from which a new client can catch up.",
  version:"A file revision, its writer and its content references.",
  reference:"Object references, collections and lookup indexes. The application decides what an album means.",
  lease:"A short exclusive window to commit a change that requires a stable head.",
  log_head:"The rolling log hash at each sequence.",
  blob:"Size and ownership of a stored object. The bytes live in the object store.",
  mstate:"A manifest and the current state of its edge list.",
  medge:"An edge between a manifest and the content it references.",
  manifest_space:"Reverse index from a manifest to the spaces using it.",
  mroot:"How many live roots still reference this manifest.",
  chunk_ref:"Atomic reference counts used to avoid freeing a shared chunk too soon.",
  owner_chunk:"Ownership and accounting information per stored chunk.",
  space_chunk:"An index of chunks readable through a space.",
  reservation:"A temporary storage allowance used for staging an upload.",
  ns_used:"Space used per account and application namespace, in bytes.",
  ns_reserved:"Bytes held for uploads in this namespace.",
  blob_delete:"Objects queued for deletion after their last reference goes away.",
  idem:"Remembered request outcomes so a retry can return the same result.",
  due:"Deadlines for server maintenance jobs and index backfill cursors.",
  identity_reset:"The most recent effective reset of each verified identity.",
  email_index:"A case-insensitive index from email to account ID.",
  enrollment_by_account:"Pairing requests indexed by account.",
  session_by_device:"Active session handles grouped by account and device.",
  keyring_state:"A serialized snapshot of a space’s keyring.",
  account_space:"The spaces associated with an account.",
  space_child:"Relationships between a parent space and its mounted child spaces.",
  space_by_owner:"The spaces owned by an account.",
  link_token_by_space:"Anonymous link handles indexed by space.",
  objection:"Objections to log truncation at a checkpoint.",
  version_id:"Find an exact version by node tag and revision ID.",
  retention_cursor:"The position and policy of an unfinished version retention pass.",
  overquota_day:"Bytes accepted under the daily over-quota allowance.",
  invite_by_space:"Invitations indexed by their destination space.",
  invite_by_email:"Invitations indexed by recipient email.",
  chunk_owner:"The owners of a stored chunk.",
  owner_chunk_staged:"Staged uploads sorted by their creation time.",
  owner_chunk_del:"Unreferenced owner allocations sorted by deletion time.",
  chunk_space:"Reverse lookup from chunk ID to the spaces that can reach it.",
  mstate_pending:"Incomplete manifests sorted by creation time for cleanup.",
  medge_set:"The number of times a chunk occurs in a manifest’s edge list.",
  medge_rev:"The manifests that reference a chunk, with occurrence counts.",
  space_manifest:"References retained by a space for each manifest.",
  manifest_drop:"Unreferenced manifests awaiting garbage collection.",
  object_reap:"Scheduled removal of immutable physical object generations.",
  reservation_by_space:"Storage reservations indexed by space.",
  reservation_expiry:"Reservations sorted by their expiration deadlines.",
  acct_reserved:"Bytes reserved by this account across application namespaces.",
  writer_used:"Bytes attributed to each writer within a space.",
  writer_reserved:"Pending bytes held against each writer’s limit.",
  ns_spaces:"The number of active spaces for each application namespace.",
  ns_manifest:"The application’s registered namespace policy.",
  idem_expiry:"Replayable request outcomes indexed by expiration time.",
  transient:"Short-lived coordination data shared by API processes.",
  host:"Application-defined data stored by an embedding host.",
};
export const priority=["space_head","log","blob","version","mstate","keyring","account","reference","session","ns_used"];
export function groupsFor(t:Tables,all:boolean,q:string,include=new Set<string>()){
  const seen=new Set<string>();
  const list=groups.map(g=>({...g,names:g.names.filter(n=>n in t)}));
  for(const g of list)for(const n of g.names)seen.add(n);
  for(const [name,table] of Object.entries(t)){
    if(seen.has(name))continue;
    const id=table.id;
    list[id<=12||(id>=33&&id<=35)||id===71?0:(id>=36&&id<=61)||id===64||id===67||id===70?2:1].names.push(name);
  }
  return list.map(g=>({...g,names:g.names.filter(n=>q?n.includes(q.trim().toLowerCase()):all||include.has(n)||t[n].rows.length>0||g.names.indexOf(n)<6)}));
}
export function summarize(entries:Entry[]){
  const marks:Record<string,{reads:number;writes:number;aborted:number}>={};
  for(const e of entries){
    if(e.kind!=="tx")continue;
    for(const op of e.ops??[]){
      const t=marks[op.table]??={reads:0,writes:0,aborted:0};
      if(!writes.has(op.op))t.reads++;
      else if(e.ok)t.writes++;
      else t.aborted++;
    }
  }
  return marks;
}
export function statement(c:Change,t:Table){
  const table='"'+c.table+'"';
  const column=t.counter?"n":"v";
  function condition(b:Bound|undefined,i:number,from:boolean){
    return b?"k "+(from?">":"<")+(b.inclusive?"=":"")+" ?"+i:"";
  }
  const where=[condition(c.from,1,true),condition(c.to,c.from?2:1,false)].filter(Boolean).join(" AND ");
  switch(c.op){
    case "get":case "counter":return "SELECT "+column+" FROM "+table+" WHERE k = ?1";
    case "put":return "INSERT INTO "+table+" (k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v";
    case "scan":return "SELECT k, "+column+" FROM "+table+(where?" WHERE "+where:"")+" ORDER BY k "+(c.direction??"asc").toUpperCase()+" LIMIT ?"+(1+Number(!!c.from)+Number(!!c.to));
    case "delete":return "DELETE FROM "+table+" WHERE k = ?1";
    case "range":return "DELETE FROM "+table+(where?" WHERE "+where:"");
    case "add":return "INSERT INTO "+table+" (k, n) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET n = n + excluded.n;\nDELETE FROM "+table+" WHERE k = ?1 AND n = 0";
  }
}
