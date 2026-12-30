import type { DatabasePin } from "../../crates/fsync-web/browser/sqlite-types";
export type { DatabasePin } from "../../crates/fsync-web/browser/sqlite-types";
import type { CursorUpdate, Participant } from "./liveCursor";
export const ROOT = "0".repeat(32);
export type Id = string;
export type PinState = "ready" | "refreshing" | "storageFull" | "tooLarge" | "unavailable";
export interface PinInfo {
  space: Id; node: Id; files: number; documents: number; bytes: number; skipped: number; state: PinState;
}
export interface OfflineDatabase extends DatabasePin {
  space: Id; name: string; version: number;
}
export interface Offline {
  used: number; limit: number; items: (PinInfo & { entry: Entry | null })[];
  databases: OfflineDatabase[];
}
export type Role = "reader" | "writer" | "admin" | "owner";
export type Confidentiality = "e2ee" | "plaintext";
export type ImportPlan = import("../../crates/fsync-web/browser/index").ImportPlan;
export type ImportReview = import("../../crates/fsync-web/browser/index").ImportReview;
export type ReviewCommand = import("../../crates/fsync-web/browser/index").ReviewCommand;
export type ServerAccess = import("../../crates/fsync-web/browser/index").ServerAccess;
export type ServerSharing = import("../../crates/fsync-web/browser/index").ServerSharing;
export type StorageStatus = import("../../crates/fsync-web/browser/index").StorageStatus;
export interface SpacePolicy {
  home: Confidentiality;
  allow_e2ee: boolean;
  allow_plaintext: boolean;
  plaintext_login: boolean;
}
export type Phase =
  | { phase: "storage"; registered:boolean; encrypted:boolean; plaintextLogin:boolean }
  | { phase: "removed" }
  | { phase: "newDevice" }
  | { phase: "pairing"; code: string; fingerprint: string }
  | { phase: "backup"; text: string; groups: number[] }
  | { phase: "ready"; account: Id; device: Id };
export interface Entry {
  id: Id;
  parent: Id | null;
  name: string;
  kind: "file" | "folder" | "document" | "mount" | "other";
  deleted: boolean;
  discarded?: boolean;
  moved: boolean;
  mount: Id | null;
  size: number | null;
  modified: number | null;
  media: string | null;
  conflict: boolean;
  version: Id | null;
  documentRevision?: Id | null;
  starred: boolean;
  pin?: { direct: boolean; state: PinState };
}
export interface Space {
  confidentiality?: Confidentiality | null;
  id: Id;
  root: Entry | null;
  unavailable?: string | null;
  role: Role;
  owned: boolean;
  viaServer?: boolean;
  shared?: boolean;
  parent: Id | null;
  fault: boolean;
  seq: number;
  keyring: number;
}
export interface Item extends Entry { space: Id; hiddenByParent?: boolean; homeRoot?: boolean }
export interface Folder { space: Id; node: Id; name: string }
export type SyncStatus = import("../../crates/fsync-web/browser/wire").Status;
export interface Snapshot {
  spaces: Space[];
  status: SyncStatus | null;
  policy?: SpacePolicy;
  plaintextOnly?: boolean;
  upgradePending?: boolean;
}
export interface Usage { used: number; reserved: number; quota: number }
export type PairKey = "own" | "primary";
export interface PairRequest {
  enrollmentId: string; deviceLabel: string | null; fingerprint: string; code: string;
  namespace: string; clientId: string; requestedKey: PairKey; preselect: PairKey;
}
export interface Devices {
  canRemove?: boolean;
  canApprove?: boolean;
  enrollmentService?: boolean;
  revoking: boolean;
  known: { id: Id; label: string; clientId: string; current: boolean; recoveryUnavailable?: boolean }[];
  pending: PairRequest[];
}
export interface Version {
  id: Id; name: string; size: number; media: string; modified: number; seq: number | null;
  current: boolean; head: boolean; checkpoint: boolean;
  author: Id; service: string | null;
}
export interface Member {
  id: Id; role: Role; link: boolean; me: boolean; inherited: boolean; saved: string | null; safety: string | null;
  machine: boolean;
  server?: boolean;
}
export interface ServiceAccount {
  id: Id; label: string | null; local: boolean;
}
export interface ServiceGrant {
  role: "reader" | "writer"; minutes: number; checkpoint: boolean; limit: number | null; history: boolean;
}
// What a parent folder's grant gives once the folder's own grant expires.
export interface LaterAccess { history: boolean | null; above: {role: "reader" | "writer"; expires: number} | null }
export interface ServiceScope extends LaterAccess {
  space: Id; name: string | null; role: "reader" | "writer"; expires: number;
  checkpoint: boolean; inherited: boolean; limit: number | null;
}
// Where a Drive rule applies. A kept grant has its own earlier end, and an
// ended one was removed or changed after the rule.
export interface RuleRoot {
  space: Id; name: string | null; state: "current" | "kept" | "ended" | "pending" | "unavailable"; expires: number | null;
}
export interface DriveRule extends Omit<ServiceGrant,"minutes"> { expires: number; roots: RuleRoot[] }
export interface RegisteredService extends ServiceAccount {
  grants: ServiceScope[];
  policy: DriveRule | null;
}
export interface ServiceDirectory {
  owner: Id; accounts: RegisteredService[]; unavailable: number;
}
export interface ServiceRequest {id: Id; device: Id; label: string}
export interface ServiceAccess extends ServiceAccount, LaterAccess {
  role: "reader" | "writer"; expires: number; checkpoint: boolean; inherited: boolean; limit: number | null;
}
export interface Inventory {
  count: number; names: string[]; truncated: boolean; report: string | null;
}
export type Style = "bold" | "italic" | "underline" | "code" | "highlight";
export type Edit =
  | { op: "splice"; at: number; delete: number; insert: string }
  | { op: "format"; start: number; end: number; style: Style; enabled: boolean }
  | { op: "field"; key: string; value: string | null }
  | { op: "insertItem"; at: number; value: string }
  | { op: "deleteItem"; at: number };
export type Frontier = Record<string,number>;
export type { Participant } from "./liveCursor";
export interface DocumentState {
  runs: { text: string; styles: Style[] }[];
  fields: Record<string,string>;
  items: string[];
  frontier: Frontier;
  tags: string[];
  presence: Participant[];
}
export interface InvitePolicy { username: string; role: Role; withHistory: boolean }
export interface Invite extends InvitePolicy {
  id: Id; status: string; canComplete: boolean;
}
export interface Incoming { id: Id; from: string; role: Role; status: string; space?: Id }
export interface Access { members: Member[]; invites: Invite[] }
export interface Pending { space: Id; intent: number; label: string; state: string; blocked: string | null; bytes: number; staged: number; recoveryOnly: boolean }
export interface Checkpoint { seq: number; signed: number; objections: number }
export type StagedFile={space:Id;parent:Id;name:string;size:number;media:string|null};
export type DriveEvent =
  | { type: "live"; space: Id }
  | { type: "status"; status: SyncStatus }
  | { type: "usage"; space: Id; seq: string; account: Usage }
  | { type: "changed"; space?: Id; seq?: string }
  | { type: "enrollment" | "invitations" | "reauth" | "paused" | "writeBlocked" }
  | { type:"resumed"; username?:string; emailUnverified?:boolean }
  | { type: "alert" | "fatal" | "signedOut"; message: string }
  | { type:"staging"; count:number; file:string; adding?:StagedFile }
  | { type: "progress"; done: number; total: number }
  | { type: "downloadProgress"; done: number; total: number }
  | { type: "registered" | "setupInterrupted" | "claimed" };

export type IndexMode = "type" | "size";
export interface IndexRow extends Pick<Entry,"id"|"name"|"size"|"media"|"version"> { group: string }
export interface FileIndexPage {
  rows: IndexRow[]; total: number; matching: number; next: string | null;
  source: "local" | "published" | "verified" | "outdated" | "incompatible" | "rebuilt";
  pages: number; seq: number; publishedSeq: number | null;
}
export interface FilePublication { entries: number; pages: number; bytes: number; seq: number }
export interface LogEntry {
  seq: number; head: Id; account: Id; device: Id; deviceSeq: number; bytes: number; kinds: string[];
}
export interface LogPage { base: number; through: number; next: number; entries: LogEntry[] }
export interface PixelEdit { x: number; y: number; color: string }
export interface Mosaic { pixels: string[]; pending: number; changes: number; authors: Id[] }
export interface RawBlob { name: string; id: Id; bytes: number; media: string }

export type Target = { space: Id; node: Id };
type InSpace = { space: Id };
type Versioned = Target & {version:Id};
type Preview = Versioned & {part:"pdf"|"cover"};
export type Draft = Versioned & {name:string; revision:string; time:number; media:string};
type WithInvite = { space: Id; invite: Id };
type None = Record<never, never>;
export type OidcGrant = {
  token:string; lifetime:number; expires:number; replica:string; provider:string; username:string; emailUnverified?:boolean;
  requestPassword?:boolean;
};
export type Login = { username: string; password: string; invite?: string; label: string; oidc?:OidcGrant; protection?:import("./store").Protection };
type ShareURL = { space: Id; url: string };
export type Shared = ShareURL & ({ member: Id } | InvitePolicy);
export type OpenDrive = {
  phase:Extract<Phase,{phase:"ready"}>; display:string; provider?:string; emailUnverified?:boolean;
};
// The server couldn't check the device. The pass is still, or again, unused.
export type Resumed = OpenDrive | {retry:import("./reload").Handoff};
import type { Library, Range as NativeRange, Action as NativeAction, Response as NativeReply } from "./filesystem/types";
export type CallMap = {
  filesystemSpaces: [{}, Library[]];
  filesystem: [{library:string;action:NativeAction;key?:string}, NativeReply];
  filesystemRead: [{library:string;read:NativeRange}, Blob];
  filesystemPart: [{library:string;upload:string;attempt:{start:number;id:string};offset:number;length:number}, number];
  sql: [InSpace & {action: import("./database/api").Action}, unknown];
  login: [Login, Phase];
  resume: [{handoff:import("./reload").Handoff}, Resumed];
  describe: [None, {display:string;provider?:string;emailUnverified?:boolean;account:string}];
  attach: [None, OpenDrive];
  handoff: [None, import("./reload").Handoff | undefined];
  renew: [{password:string; oidc?:OidcGrant}, void];
  defer: [None, void];
  link: [{url: string}, void];
  begin: [None, Phase];
  beginPlaintext: [None, Phase];
  beginPrimary: [None, Phase];
  vaultSetup: [None, Phase];
  createSpace: [{name:string; confidentiality:Confidentiality}, Id];
  storageStatus: [{space:Id}, StorageStatus];
  enableNative: [{space:Id}, StorageStatus];
  reviewNative: [{space:Id}, ImportPlan];
  importReview: [{space:Id;command?:ReviewCommand}, ImportReview];
  adoptNative: [{space:Id;plan:ImportPlan}, StorageStatus];
  setServerAccess: [{space:Id;access:ServerAccess}, StorageStatus];
  forgetRemoved: [None, void];
  confirm: [{ answers: [number, string][] }, Phase];
  pair: [None, Phase];
  cancelPair: [None, Phase];
  wait: [None, Phase];
  recover: [{ key: string }, Phase];
  devices: [None, Devices];
  cancelReset: [None, void];
  approve: [{ request: PairRequest; key: PairKey }, void];
  decline: [{ request: string }, void];
  revoke: [{ device: Id }, { unrotated: number; withoutHolder?: number; incomplete: number; unrecoverable?: number }];
  home: [None, Id];
  spaces: [None, Snapshot];
  sync: [None, {offline:true} | null];
  usage: [None, Usage];
  pending: [None, Pending[]];
  exportPending: [InSpace & { intent:number }, {name:string; data:Blob}[]];
  retry: [None, void];
  cancel: [InSpace & { intent: number }, void];
  checkpoints: [InSpace, Checkpoint[]];
  checkpoint: [InSpace, number];
  signOut: [None, void];
  serviceAccounts: [None, ServiceDirectory];
  inspectService: [{request:string}, ServiceRequest];
  registerService: [{request:string; account:Id; label:string}, Id];
  grantDriveService: [ServiceGrant & {account:Id}, {error: string | null}];
  stopDriveService: [{account:Id}, void];
  services: [InSpace, ServiceAccess[]];
  grantService: [Target & ServiceGrant & { label: string; account: Id | null }, { space: Id; account: Id }];
  runService: [InSpace & { account: Id; save: boolean }, Inventory];
  serviceCheckpoint: [InSpace & { account: Id }, number];
  removeService: [InSpace & { account: Id }, void];
  revokeService: [{ account: Id }, void];
  entry: [Target, Entry];
  list: [InSpace & { parent: Id }, Entry[]];
  scan: [InSpace, Entry[]];
  viewIndex: [InSpace & { mode: IndexMode; group?: string; verify: boolean; after?: string }, FileIndexPage];
  publishIndex: [InSpace & { mode: IndexMode }, FilePublication];
  logPage: [InSpace & { after: number }, LogPage];
  mosaic: [InSpace & { edits?: PixelEdit[] }, Mosaic];
  blobList: [InSpace, RawBlob[]];
  putBlob: [InSpace & { name: string; media: string }, Id];
  getBlob: [InSpace & { id: Id }, Blob];
  mkdir: [InSpace & { parent: Id; name: string }, Id];
  createDocument: [InSpace & { parent: Id; name: string }, Id];
  document: [Target & { tag?: string }, DocumentState];
  editDocument: [Target & { frontier: Frontier; edits: Edit[] }, Partial<DocumentState> & { editedFrontier: Frontier }];
  tagDocument: [Target & { name: string }, DocumentState];
  restoreDocument: [Target & { name: string }, DocumentState];
  docPresence: [Target & { update: CursorUpdate }, Participant[]];
  uploadBatch: [{destination:Folder;files:import("./model").UploadFile[];replace?:Item},{errors:string[];office:Target[]}];
  readPreview: [Preview, Blob|null];
  publishPreview: [Preview, boolean];
  saveOffice: [Versioned & {media:string}, Id];
  latestDraft: [Target, {meta:Draft; blob:Blob; changes?:Blob}|null];
  stageDraft: [Versioned & {name:string; media:string; previous?:string; partial?:boolean; base?:Blob}, Draft];
  discardDraft: [Target & {revision:string}, void];
  drafts: [None, Draft[]];
  upload: [InSpace & { parent: Id; name: string; media?: string; modified?: number; replace?: [Id, Id] }, Id];
  read: [Target & { version?: Id; downloadSize?: number; range?: [number, number] }, Blob];
  readZip: [{items: (Target & {size:number})[]}, ArrayBuffer[]];
  copyEntry: [Target & {revision:Id; destination:Id; parent:Id; name:string; confidentiality:Confidentiality}, Id];
  relocate: [Target & { parent?: Id; name?: string }, void];
  star: [Target & { on: boolean }, void];
  pin: [Target & { on: boolean }, PinInfo | null];
  offline: [None, Offline];
  trash: [Target & { deleted: boolean; name?: string }, boolean | null];
  trashPlan: [InSpace & { nodes: Id[] }, { waiting:true } | { confirmation:string; items:number; shortcuts:number }];
  discardTrash: [InSpace & { nodes:Id[]; confirmation:string }, void];
  versions: [Target, Version[]];
  restore: [Target & { version: Id }, void];
  shareLink: [Target, ShareURL & { member: Id }];
  access: [InSpace, Access];
  removeLink: [InSpace & { member: Id }, void];
  removeMember: [InSpace & { account: Id }, void];
  setRole: [InSpace & { account: Id; role: Role }, void];
  invite: [Target & InvitePolicy, ShareURL & InvitePolicy];
  invitations: [None, Incoming[]];
  inspect: [{ url: string }, Incoming];
  accept: [{ url: string }, Id];
  recipient: [WithInvite, { account: Id; safety: string }];
  complete: [WithInvite & { account: Id }, void];
  cancelInvite: [WithInvite, void];
  inviteLink: [WithInvite, string];
};

export type RequestData = {
  [K in keyof CallMap]: { op: K } & CallMap[K][0]
}[keyof CallMap];
export type Packet = {
  id: number; request: RequestData; blob?: Blob; stream?: WritableStream;
  preview?: "thumbnails" | "previews";
  libraryEdit?: boolean;
};
export type WorkerMessage = Packet | { cancelPreview: number } | { detach: true } | { lease:string };
export type Reply = { hello:true } | { tabs:number } | { storage:MessagePort } | { scan:MessagePort | null } | { verify:MessagePort | null } | { transfers: import("./transfers").Transfers } | { boot: boolean } | { id:number; transferred:number } | { id: number; value?: unknown; error?: string; offline?: boolean; rejected?: boolean; cancelled?: boolean; retryAfter?: number } | { event: DriveEvent };
