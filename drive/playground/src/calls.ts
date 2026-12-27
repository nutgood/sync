import type {Entry, Primitive} from "./model";

export const operations = {
  seal: {
    title:"Encrypt", code:"seal", term:"Authenticated encryption", algorithm:"XChaCha20-Poly1305", source:"encryption",
    text:"The sender uses a key to hide some bytes. It adds a short value called a tag. The reader uses the tag to find out if the bytes changed.",
    note:"One call can protect a change, a copy of a key or one part of a file. A large file takes many calls."
  },
  open: {
    title:"Open", code:"open", term:"Authentication tag", algorithm:"XChaCha20-Poly1305", source:"encryption",
    text:"The reader uses a key to open a protected copy. The reader gets the contents only if the tag matches the data and the public fields that go with it.",
    note:"A device can open its own changes too. The count includes attempts to open data."
  },
  sign: {
    title:"Sign", code:"sign", term:"Signature", algorithm:"ML-DSA-65 + ECDSA P-384", source:"signatures",
    text:"A device uses two private signing keys to sign the same message. It sends the two signatures together as one.",
    note:"A device can put several changes in one group and sign the group once."
  },
  verify: {
    title:"Check signature", code:"verify", term:"Signature", algorithm:"ML-DSA-65 + ECDSA P-384", source:"signatures",
    text:"The reader uses the public signing keys to make sure that both signatures match. The server can do this with the encrypted data.",
    note:"Each call checks one pair. Both checks must pass. The count includes attempts that failed."
  },
  encapsulate: {
    title:"Start key agreement", code:"encapsulate", term:"Key agreement", algorithm:"ML-KEM-768 + ECDH P-384", source:"key-agreement",
    text:"The sender uses the recipient’s public key to make a shared secret. It sends the bytes that the recipient needs to make the same secret.",
    note:"Sync combines the results of two methods. The secret itself stays off the wire."
  },
  decapsulate: {
    title:"Finish key agreement", code:"decapsulate", term:"Key agreement", algorithm:"ML-KEM-768 + ECDH P-384", source:"key-agreement",
    text:"The recipient uses both parts of the private key and the bytes from the sender to make the shared secret.",
    note:"The recipient can use the secret to make a key that opens a copy of another key."
  },
  derive: {
    title:"Make a key", code:"kdf", term:"Key derivation", algorithm:"BLAKE3 · derive_key", source:"primitives",
    text:"A device can use one secret to make several keys. It gives each job a name. The name helps the phone make the same key as the laptop.",
    note:"The same key can be made more than once. The count tells you how many times the code ran."
  },
  mac: {
    title:"Use a keyed hash", code:"mac", term:"Message check with a key", algorithm:"BLAKE3 · keyed hash", source:"primitives",
    text:"A sender can use a secret and a message to make a short value. A reader with the secret can repeat the work and compare the results.",
    note:"Sync also uses this method to give a file a label. Anyone with the same key can make the same label."
  },
  hash: {
    title:"Make a hash", code:"hash", term:"Hash", algorithm:"BLAKE3 · hash", source:"primitives",
    text:"Two devices can compare a short value for a large file part. They both get the same value if they use the same bytes. This value is a hash.",
    note:"This step needs no secret. A reader needs a separate reason to trust the value it compares against."
  }
} satisfies Record<Primitive,{title:string;code:string;term:string;algorithm:string;source:string;text:string;note:string}>;

export const primitives = Object.keys(operations) as Primitive[];
export type CallReport = {
  op:Primitive;
  command:number;
  http:number;
  calls:{event:Entry;context:string;count:number}[];
};

// Counters become visible once the command or request finished. Time spent
// awaiting a nested HTTP handler is never part of the command's count.
export function countCalls(events:Entry[], through=Infinity) {
  const result = {} as Record<Primitive,CallReport>;
  for(const op of primitives)result[op]={op,command:0,http:0,calls:[]};
  for(const event of events) {
    if(!event.crypto || event.crypto.through>through) continue;
    for(const [op,context,count] of event.crypto.counts) {
      const row = result[op];
      row[event.kind==="request"?"http":"command"] += count;
      row.calls.push({event,context,count});
    }
  }
  return result;
}
export function byPurpose(report:CallReport) {
  const counts:Record<string,number>={};
  for(const call of report.calls)counts[call.context]=(counts[call.context]??0)+call.count;
  return counts;
}
export function contextLabel(context:string){
  return context==="other"?"Other purpose":context.replace(/^fsync (.+) v[0-9]+$/,"$1");
}
export function totalFor(report:CallReport,context:string,side:"http"|"command"){
  return report.calls.filter(c=>c.context===context&&(c.event.kind==="request")===(side==="http")).reduce((n,c)=>n+c.count,0);
}
