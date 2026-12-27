// The public projection only includes the suite and actual byte lengths. Split
// known Suite 1 encodings by their fixed format (crypto.md C-4 and C-12).
// Never infer a layout for another suite or silently pad a short record.
import type {Row} from "./model";
import type {AccessRow, Wrap} from "./security";

export type Format = "receive" | "signing" | "signature" | "account" | "space" | "label";
export type Encoding = {name:string; kind:Format; size:number; suite:number};
type Color = "suite" | "first" | "second" | "secret" | "tag";
type Part = {name:string; size:number; color:Color; explanation:string; term:string};
function part(name:string, size:number, color:Color, explanation:string, term:string):Part {
  return {name,size,color,explanation,term};
}

export function publicKeys(row:Row):Encoding[] {
  const r = row.fields;
  return [
    {name:"Receiving key",kind:"receive",size:Number(r?.kem_public_bytes),suite:Number(r?.suite)},
    {name:"Signing key",kind:"signing",size:Number(r?.signing_public_bytes),suite:Number(r?.suite)}
  ];
}

export function deviceCopy(row:Row):Encoding {
  const grant = (row.fields?.grants as Wrap[]|undefined)?.[0];
  return {name:"Account key",kind:"account",size:Number(grant?.wrapped_bytes),suite:Number(row.fields?.suite)};
}

export function spaceCopies(epoch:AccessRow, copy:Wrap):Encoding[] {
  const suite = Number(epoch.fields.suite);
  return [
    {name:"Space key",kind:"space",size:copy.wrapped_bytes,suite},
    {name:"File label key",kind:"label",size:Number(epoch.fields.protected_bytes?.space_tag_key),suite}
  ];
}

export function signature(size:number, suite:number):Encoding {
  return {name:"Signature",kind:"signature",size,suite};
}

const method = part("Suite",1,"suite",
  "The first byte is 1. It tells the reader which set of rules to use for the rest of the bytes. Sync calls this set a suite.","Suite");
const point = part("P-384",97,"second",
  "This is the public part of the second key. The device uses it for P-384. One byte gives the format and two numbers take 48 bytes each.","Public and private keys");

const secret = {
  account:"This part hides the 32 bytes that a device needs to make the private account key. Sync calls those bytes a seed.",
  space:"This part hides the 32 bytes of a space key. Each copy protects the same space key for a particular reader.",
  label:"This part hides the 32 bytes of the key for file labels. This key lets devices give the same file the same label across edits."
};
const check = {
  account:"The check also covers the account, the key ID and generation, and the device that gets this copy.",
  space:"The check also covers the space, the key number, the member, and the ID and generation of the account key.",
  label:"The check also covers the space, the key number and the purpose of this copy."
};

function pieces(item:Encoding):Part[] {
  const k=item.kind;
  if (item.suite !== 1) return [];
  if (k === "receive") return [
    method,
    part("ML-KEM-768",1184,"first",
      "A sender uses this public key to make a secret and a message. The device uses its private key and the message to get the same secret.","Key agreement"),
    point
  ];
  if (k === "signing") return [
    method,
    part("ML-DSA-65",1952,"first",
      "The reader uses this public key to check the first part of a signature. The device keeps the private key that makes that part.","Device signing key"),
    point
  ];
  if (k === "signature") {
    // The last component is an ECDSA signature in DER. Its size varies.
    const tail = item.size - 1 - 3309;
    if (tail < 8 || tail > 104) return [];
    return [
      method,
      part("ML-DSA-65",3309,"first",
        "This part always takes 3,309 bytes. It signs the same message as the second part. A reader has to check both parts.","Signature"),
      part("ECDSA P-384",tail,"second",
        "The second signature holds two numbers. Its format, called DER, uses fewer bytes for some numbers. That is why two signatures can differ in size.","Signature")
    ];
  }
  const agreement = k === "label"
    ? [part("Nonce",24,"second",
        "The sender makes a fresh random number for this copy. Both sides already have the key they need. The reader also needs this number to open the copy.","Nonce")]
    : [
        part("ML-KEM-768",1088,"first",
          "The sender uses the public key of the reader to make this message and a secret. The reader uses its private key to get that secret.","Key agreement"),
        part("P-384",97,"second",
          "The sender makes a key pair for this copy. It sends the public part here. The two sides use P-384 to agree on a second secret.","Key agreement")
      ];
  return [method,...agreement,
    part("Hidden key",32,"secret",secret[k],"Key wrap"),
    part("Tag",16,"tag","The reader checks this tag before it uses the key. "+check[k],"Associated data")
  ];
}

export function split(item:Encoding) {
  let offset = 0;
  const result = pieces(item).map(p => {
    const start = offset;
    offset += p.size;
    return {...p,start,end:offset};
  });
  return offset === item.size ? result : [];
}
