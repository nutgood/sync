import type { Row, Snapshot } from "./model";
import {decodeKey} from "./records";

export type HashNode = {start:number;end:number;hash:string;children?:[HashNode,HashNode]};
export type Operation = {
  layout:[string,number,number][];suite:number;version:number;ad_bytes:number;tag_bytes:number;
  kind:string;epoch:number;tag:string;version_id?:string;payload_bytes:number;nonce_bytes:number;encoded_bytes:number;leaf:string;
};
export type BatchInfo = {
  account_id:string;device_id:string;device_seq:number;head:string;root:string;
  keyring_len:number;signature_bytes:number;suite:number;seen_seq:number;seen_head:string;
  batch_id:string;ops:Operation[];op_count:number;
};
export function signedBatches(s:Snapshot,id:string){
  const log=s.tables.log;
  return log.rows.filter(r=>r.key.startsWith(id)&&r.fields?.ops).map(row=>({
    seq:Number(decodeKey(log,row.key).seq),row,fields:row.fields as BatchInfo
  }));
}
export type Wrap={member:string;key_id:string;generation:number;wrapped_bytes:number};
export type ParentCopy={key_id:string;wrapped_bytes:number};
export type AccessRow=Row&{fields:{
  n:number;kind:string;suite:number;epoch?:number;history?:string;hash:string;previous:string;wrap_count?:number;
  wraps?:Wrap[];parent_wrap?:boolean;parent_copy?:ParentCopy;
  member?:string;role?:string;member_kind?:string;action?:"add"|"remove"|"change";
  first_epoch?:number;generation?:number;key_id?:string;
  invitation?:"create"|"cancel";invite_id?:string;check_count?:number;check_copies?:Wrap[];
  parent?:string;bridge_wraps?:Wrap[];bridge_count?:number;bridge_parent?:ParentCopy;
  granted?:{type:"epoch"|"bridge";epoch:number;wrapped_bytes:number}[];granted_count?:number;
  protected_bytes?:{mount_key:number;space_tag_key:number;reuse_key:number};
  device_id:string;signature_bytes:number;log_seq:number;
}};
export function access(s:Snapshot,id:string){
  return s.tables.keyring.rows.filter(r=>r.key.startsWith(id)&&r.fields?.kind) as AccessRow[];
}
export function accountChain(s:Snapshot,account?:string){
  return s.tables.chain.rows.filter(r=>account&&r.key.startsWith(account)&&r.fields?.kind);
}
export function isReadable(r?:Row){
  return String(r?.fields?.confidentiality).toLowerCase()==="plaintext";
}
export function keyPeriod(s:Snapshot,id:string){
  return Number(s.tables.space_head.rows.find(r=>r.key===id)?.fields?.epoch);
}

export const keysInUse=[
  ["Device signing key","DSig","This device signs its changes. The other devices can use the public part of this key to tell who signed them."],
  ["Device key for receiving secrets","DKem","When a device joins, another device can send it an encrypted copy of an account key. Only the new device has the private key for that copy."],
  ["Account key","AKem","A person can use several devices. A space can give access to an account key so the devices that hold it can read the space."],
  ["Recovery key","Master","A person can save this key away from the device. It can restore the main account key. Signing in alone does not give a new device that key."],
  ["Space key","SEK","A space is a group of files and changes with the same access rules. Its members use a shared secret to make separate keys for different jobs. A new generation of that secret starts an epoch."],
  ["Changes","K_op","This key hides the contents of changes. The server still sees the type of change and its place in the list."],
  ["File versions","K_fk · FK","The client makes a wrapping key (K_fk) from the space key and the file’s ID. It uses that key to protect a new file key (FK) for each version. The file key lets the reader open the list of parts. A small file can fit inside the list."],
  ["File parts","DK · CK","A space has a secret for finding repeated data. The client uses it and the contents of a part to make a key for that part. The encrypted list of parts includes those keys."],
  ["File labels","STK","The client gives the server a label for a file. The server can group versions with the same label without learning the file name."],
  ["Folder access","Mount key","A folder that has its own members can also let members of its parent folder read it. The child space can send its key to the parent through this key pair."],
  ["Other space secrets","K_meta","This key protects the secrets for file labels, repeated data and access through the parent."],
  ["Earlier versions","K_hist","A new space key can open the previous one. When someone joins without history, Sync limits that step to the members who already had access."],
  ["Saved state","K_ckpt","A device can save the current state so that another device can start there. This key protects the saved state."],
  ["Shared lists","K_view","An app can publish a list of files in a chosen order. The client uses the name and version of the list when it makes this key."],
  ["Live messages","K_live","Clients use a separate key for messages such as a person’s cursor position. These messages do not need to go in the saved list of changes."],
  ["Session key","K_sess","A client and the server agree on a temporary secret for their connection. They use it to confirm requests. It cannot open your encrypted files."],
] as const;
