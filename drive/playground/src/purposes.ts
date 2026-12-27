// Only public names, input types and format lengths belong here. The meter
// supplies a count for each label. It never sees the keys or the extra bytes.
export type Purpose={
  context:string;from:string;input:string;job:string;output:string;
  bytes:number;explanation:string;term:string;source:string;
};
function key(label:string,from:string,job:string,output:string,explanation:string,
  term:string,source:string,input="",bytes=32):Purpose{
  return {context:"fsync "+label+" v1",from,job,output,explanation,term,source,input,bytes};
}
const space="Space key";
const file="File key";
const reuse="Reuse key";
const tags="Space tag key";
const live="Root for live messages";
const liveTerm="Keys for live messages";
const shared="Secret from key agreement";
const link="Secret in a share link";
const receive="Seed for a receiving key";
const signing="Seed for a signing key";
const recovery="Recovery key";
export const purposes=[
  key("op key",space,"A change","K_op",
    "The client hides the contents of a change before it sends the change to the log.","Change key","keys"),
  key("file key wrap",space,"A file","K_fk",
    "The client protects the key of each version. The file ID gives each file its own wrapping key. Renaming a file keeps its ID.","Wrapping key for a file","keys","File ID"),
  key("meta key",space,"Space secrets","K_meta",
    "This key protects three other secrets. They let the client label files, find repeated parts and let a parent folder open a child space.","Key for space secrets","keys"),
  key("history key",space,"Earlier changes","K_hist",
    "With ordinary history access, the new space key lets the client open the previous key. If someone joins without that access, a separate bridge limits who can go back.","History key","keys"),
  key("view key",space,"A shared list","K_view",
    "An app can save a list in a chosen order. The client gives each name and version its own key.","Key for a view","keys","List version and name"),
  key("checkpoint key",space,"Saved state","K_ckpt",
    "A checkpoint lets a new device start from a saved copy of the state of a space. This key protects that copy.","Key for a checkpoint","keys"),
  key("live key",space,"Live messages","K_live",
    "The client uses this result to make two kinds of keys for live messages. One hides the message. The other checks it.",liveTerm,"keys"),
  key("live enc key",live,"Hide a message","K_live_enc",
    "Everyone with this key can open a live message, such as a cursor position.",liveTerm,"live"),
  key("live mac key",live,"Check a message","K_live_mac",
    "The check depends on the device ID. Other members with the space key can make this key too. A live message does not carry a device signature.",liveTerm,"live","Device ID"),
  key("manifest key",file,"List of parts","RK",
    "Each file version gets a fresh file key. The client uses it to make a key for the list of parts in that version.","Manifest key","file-parts"),
  key("manifest sub key",file,"Part of a long list","SK",
    "A long list of parts can have smaller lists inside it. Each smaller list gets a key that depends on what it holds.","Manifest key","file-parts","Keyed hash of the smaller list"),
  key("chunk key",reuse,"A file part","CK",
    "The client first makes a keyed hash of the part. Two copies of the same bytes with the same reuse key give the same hash and the same chunk key.","Chunk key","reuse","Keyed hash of the file part"),
  key("chunker hash a",reuse,"Find a cut · A","TK_a",
    "Sync looks at a moving window of bytes to decide where one part ends. This result gives the first of two sets of numbers for that calculation.","Chunk boundary","reuse","",72),
  key("chunker hash b",reuse,"Find a cut · B","TK_b",
    "The second set comes from the same secret with a different label. Both sets help the client find places to split a file.","Chunk boundary","reuse","",72),
  key("chunker aes",reuse,"Choose a cut","Chunker AES key",
    "The client uses AES as part of the rule for choosing where a file part ends. A separate chunk key protects the data.","Chunk boundary","reuse"),
  key("tree state key",tags,"Compare trees","K_state",
    "Clients can use a keyed hash to compare the state of a tree. They need this key to make that hash.","State hash","labels"),
  key("tree boundary key",tags,"Divide a tree","K_bound",
    "When clients build a tree for a checkpoint, they need to split the same data at the same places. This key helps them pick those places.","Prolly tree","labels"),
  key("session key",shared,"Requests","K_sess",
    "The device and server can both make this temporary key. They use it to check requests. It gives the server no file key.","Session key","authentication","Account ID, device ID and both nonces"),
  key("kem wrap key",shared,"Protect a key","Key and nonce",
    "The first 32 bytes give the sender and reader the key for a protected copy. The last 24 give them a nonce for that copy.","Key wrap","wrapping","",56),
  key("invite mac key","Invitation secret","Check a reply","K_inv",
    "Sam’s client adds a check to a reply. A person with a protected copy of this key can check the reply before sharing the folder.","Invitation secret","invite-secret"),
  key("master sig seed",recovery,"Sign a recovery","Signing seed",
    "A seed is a secret number that a device can use to make a key pair. This one lets the device sign a recovery request.","Recovery key","recovery"),
  key("master kem seed",recovery,"Open a recovery","Receiving seed",
    "The device uses this seed to make a key pair that can open the saved copy of the main account key.","Recovery record","recovery"),
  key("link bearer",link,"Request a file","Link token",
    "A visitor gives this token to the server to ask for access. The rest of the link secret stays with the visitor.","Share link","links"),
  key("link kem seed",link,"Open a file","Receiving seed",
    "A visitor uses this seed to make a key pair that can open the copy of the space key for this link.","Share link","links"),
  key("link sig seed",link,"Sign for a link","Signing seed",
    "The library can make a signing pair for a link. The links in this guide give visitors permission to read only.","Share link","links"),
  key("kem keygen mlkem768",receive,"ML-KEM-768","ML-KEM seed",
    "The device uses these bytes to make the first part of a receiving key pair. The P-384 part has its own label.","Device receiving key","generation","",64),
  key("kem keygen p384",receive,"Receiving · P-384","P-384 private key",
    "The same starting seed gives the device the second part of the pair. It uses this part for ECDH P-384.","Device receiving key","generation","",48),
  key("kem encaps p384","Fresh random bytes","One exchange","P-384 private key",
    "The sender makes a new pair for one exchange. The receiving device gets the public part of that pair.","Key agreement","generation","",48),
  key("sig keygen mldsa65",signing,"ML-DSA-65","ML-DSA seed",
    "This seed gives the device the first part of its signing pair. The private part stays on the device.","Device signing key","generation"),
  key("sig keygen p384",signing,"Signing · P-384","P-384 private key",
    "The device uses this second part of the pair for the ECDSA signature. A reader checks both parts.","Device signing key","generation","",48)
];
