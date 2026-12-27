// The map explains prerequisites. It does not generate keys or grant anyone
// access. A lesson link next to each step runs the code on a fresh example.
export type KeyStep = {
  title: string;
  detail: string;
  term: string;
  lesson: string;
  source: string;
  purpose?: string[];
};

export const steps = {
  phone: {
    title: "Use the phone’s private key",
    detail: "The phone made two pairs of keys when it joined the account. It needs the private key for receiving secrets here. Its other private key signs changes.",
    term: "Device receiving key", lesson: "inside-a-key", source: "key-agreement",
    purpose: ["kem keygen mlkem768", "kem keygen p384"],
  },
  account: {
    title: "Open the account key",
    detail: "The laptop made a protected copy of the main account key for this phone. The phone gets the copy from the account history. It uses its private key to open the copy.",
    term: "Account key", lesson: "pairing", source: "wrapping", purpose: ["kem wrap key"],
  },
  recover: {
    title: "Use the recovery key",
    detail: "The new phone needs the secret you saved and a recovery record from the server. It uses that secret to make one key pair to read the record and another to sign its request to join.",
    term: "Recovery key", lesson: "recovery", source: "recovery",
    purpose: ["master kem seed", "master sig seed"],
  },
  restore: {
    title: "Get the main account key back",
    detail: "The new phone can now open the saved copy of your main account key. It can get back the spaces that gave this key access. A separate key that you chose to keep apart stays separate.",
    term: "Recovery record", lesson: "recovery", source: "recovery",
  },
  parent: {
    title: "Start in the parent space",
    detail: "Suppose the Trips folder has its own space inside Studio. Your phone can already open Studio. It uses the Studio space key to make a key for Studio’s other secrets.",
    term: "Key for space secrets", lesson: "old-drafts", source: "keys", purpose: ["meta key"],
  },
  mount: {
    title: "Use the key for child spaces",
    detail: "One of Studio’s secrets is a private key for opening child spaces. If Trips gave Studio a protected copy of its space key, the phone can open that copy now.",
    term: "Mount key", lesson: "old-drafts", source: "wrapping", purpose: ["kem wrap key"],
  },
  link: {
    title: "Read the secret in the link",
    detail: "A share link has a secret after the # sign. The visitor’s app uses the secret to make a token for the server. The browser keeps the part after the # on the visitor’s device.",
    term: "Share link", lesson: "links", source: "links", purpose: ["link bearer"],
  },
  visitor: {
    title: "Make a key for the visitor",
    detail: "The same secret gives the app a receiving key pair. The server can send the visitor a protected copy of the space key. The token alone cannot open that copy.",
    term: "Share link", lesson: "links", source: "links", purpose: ["link kem seed"],
  },
  signIn: {
    title: "Sign in on a new phone",
    detail: "A sign-in service tells Sync which account you use. That lets a new phone start asking to join. You still need a device with the right key to approve it, or your recovery key.",
    term: "Sign-in", lesson: "pairing", source: "authentication",
  },
  server: {
    title: "Read the server’s records",
    detail: "The server knows which devices can ask for changes. It can check a request with a temporary session key. That key only helps with requests.",
    term: "Session key", lesson: "sessions", source: "authentication", purpose: ["session key"],
  },
  noKey: {
    title: "The space key is missing",
    detail: "The server keeps protected copies of the space key. To open one you need the right private key. An account name, a sign-in token or a session key can’t open a copy.",
    term: "Key wrap", lesson: "server-view", source: "wrapping",
  },
  space: {
    title: "Open the space key",
    detail: "A space keeps a signed list of access decisions called the keyring. If the owner gave this reader access, the reader can find and open a protected copy of the space key here.",
    term: "Space key", lesson: "file-keys", source: "wrapping", purpose: ["kem wrap key"],
  },
  change: {
    title: "Read a change",
    detail: "The reader makes a key for changes from the space key. With it, the reader can open the private part of each change in this period. A change to the folder tree can tell it the name of a file and which folder holds it.",
    term: "Change key", lesson: "envelope", source: "encrypted-changes", purpose: ["op key"],
  },
  wrap: {
    title: "Make a key for this file",
    detail: "A saved version has a file key of its own. The reader finds a protected copy in the change that saved the version. It uses the space key and the file’s ID to make the key that opens this copy.",
    term: "Wrapping key for a file", lesson: "key-jobs", source: "keys", purpose: ["file key wrap"],
  },
  file: {
    title: "Open the key for one version",
    detail: "The reader now has the file key for the version it wants. The writer chose this key at random. A new version gets another key even when the file keeps the same name.",
    term: "File key", lesson: "file-keys", source: "wrapping",
  },
  manifest: {
    title: "Open the list of parts",
    detail: "The file key lets the reader make a key for the list. A small note can fit inside that record. For a large file, the list tells the reader which parts to fetch and how to open them.",
    term: "Manifest key", lesson: "file-keys", source: "manifest", purpose: ["manifest key", "manifest sub key"],
  },
  part: {
    title: "Read a part of a large file",
    detail: "The list gives the reader a key for each part. The reader can check and open one segment of a part at a time. This lets a phone start playing a video before it gets the rest.",
    term: "Chunk key", lesson: "padding", source: "framing",
  },
  meta: {
    title: "Open the space’s other secrets",
    detail: "The reader makes a key to open three secrets. One lets a device label a file. Another lets it find repeated data. The third helps it open spaces inside this one.",
    term: "Key for space secrets", lesson: "key-jobs", source: "keys", purpose: ["meta key"],
  },
  reuse: {
    title: "Find parts to use again",
    detail: "The writer uses the reuse key to decide where to cut a file into parts. For each part it makes a check value from that key and the original bytes. Equal parts give the same value under the same key.",
    term: "Reuse key", lesson: "large-files", source: "chunking", purpose: ["chunker hash a", "chunker hash b", "chunker aes"],
  },
  chunk: {
    title: "Make the key for a part",
    detail: "The writer uses the reuse key and the check value to make the key for this part. Equal parts can share the same stored bytes while the reuse key stays the same. A separate space has its own reuse key.",
    term: "Chunk key", lesson: "key-jobs", source: "reuse", purpose: ["chunk key"],
  },
  label: {
    title: "Make the file label",
    detail: "The device uses the file ID and the space tag key to make a label. The server sees the label. It can match changes to the same file, even after a move inside the space.",
    term: "Space tag key", lesson: "server-view", source: "labels",
  },
  past: {
    title: "Go back one period",
    detail: "A new space key starts a period called an epoch. In the usual case the reader can make a history key from the new space key. It opens a protected copy of the previous space key.",
    term: "History key", lesson: "old-drafts", source: "keys", purpose: ["history key"],
  },
  bridge: {
    title: "Check where history stops",
    detail: "An owner can also choose to share only the latest drafts. In that case, a separate key protects the way back. The original members get this key. A new reader can get the latest file keys without getting the key for older drafts.",
    term: "History break", lesson: "old-drafts", source: "wrapping",
  },
  live: {
    title: "Make keys for live messages",
    detail: "A cursor position can travel between devices without becoming a saved change. The app makes a secret for these messages from the space key.",
    term: "Keys for live messages", lesson: "cursors", source: "keys", purpose: ["live key"],
  },
  cursor: {
    title: "Check and open the message",
    detail: "One key checks the message and another opens it. A member with the same space key can make both. A live message alone cannot prove which person sent it.",
    term: "Live message", lesson: "cursors", source: "live", purpose: ["live mac key", "live enc key"],
  },
  view: {
    title: "Read a published list",
    detail: "The reader uses the name and version of a list along with the space key. It can open the pages of the list with the result. A list of places with five stars is one example.",
    term: "Key for a view", lesson: "views", source: "keys", purpose: ["view key"],
  },
  saved: {
    title: "Read a saved state",
    detail: "A device can save the state of a whole space at a given point. The reader makes a key for that snapshot from the space key. It can then start from the snapshot and read later changes.",
    term: "Key for a checkpoint", lesson: "checkpoints", source: "checkpoint", purpose: ["checkpoint key"],
  },
} satisfies Record<string, KeyStep>;

type Branch = { id: string; name: string; path: (keyof typeof steps)[] };

export const origins: Branch[] = [
  { id: "phone", name: "A phone you paired", path: ["phone", "account"] },
  { id: "recover", name: "The recovery key", path: ["recover", "restore"] },
  { id: "parent", name: "A parent space key", path: ["parent", "mount"] },
  { id: "link", name: "A share link", path: ["link", "visitor"] },
  { id: "identity", name: "Sign-in alone", path: ["signIn", "noKey"] },
  { id: "server", name: "The server’s records", path: ["server", "noKey"] },
];

export const destinations: Branch[] = [
  { id: "file", name: "Open a file", path: ["change", "wrap", "file", "manifest", "part"] },
  { id: "name", name: "Read names and folders", path: ["change"] },
  { id: "label", name: "Make a file label", path: ["meta", "label"] },
  { id: "reuse", name: "Find repeated data", path: ["meta", "reuse", "chunk"] },
  { id: "history", name: "Look for earlier drafts", path: ["past", "bridge"] },
  { id: "live", name: "See a live cursor", path: ["live", "cursor"] },
  { id: "list", name: "Open a published list", path: ["view"] },
  { id: "snapshot", name: "Read a saved state", path: ["saved"] },
];

export function keyPath(origin: Branch, destination: Branch) {
  const blocked = origin.path.includes("noKey");
  const path = blocked ? origin.path : [...origin.path, "space" as const, ...destination.path];
  return { path, blocked };
}
