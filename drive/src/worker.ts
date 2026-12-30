import { directRequest, identityURL, syncOrigin as origin } from "./endpoint";
import { prepare, claim, discard, reloadWindow, type Handoff } from "./reload";
import { localKeyStorage, type Saved } from "./key-tasks";
import { installHost, type Download } from "../../crates/fsync-web/browser/host";
import { sleep } from "../../crates/fsync-web/browser/network";
import { safeName, smallFileLimit, smallReadBudget, upload, zipReadWindow } from "./model";
import { drafts } from "./office/drafts";
import { extension, isPdf, maxFile, maxPdf } from "./office/formats";
import { Verifiers } from "../../crates/fsync-web/browser/verify";
import init, { Drive } from "./wasm/sync";
import { credential, passwordKey, Replica } from "./store";
import { Connections, type Client } from "./ports";
import { ROOT, type DriveEvent, type Entry, type Login, type OpenDrive, type Packet, type RequestData, type Resumed, type StagedFile } from "./types";

const scope = self as unknown as DedicatedWorkerGlobalScope;
const connections = new Connections();
const event = (data: DriveEvent) => {
  if (data.type==="fatal") closing=true;
  connections.notify({ event:data });
};
const ready = init().then(() => true, () => false);
type Bytes = Uint8Array<ArrayBuffer>;

let db: Replica | undefined;
let engine: Drive | undefined;
let running: Promise<void> | undefined;
let loginToken: { value: string; expires: number } | undefined;
let identity: { username: string; salt: string } | undefined;
const reloadScope="drive:"+origin;
let active:OpenDrive|undefined;
let profile:Pick<Saved,"display"|"provider"|"label"|"emailUnverified">|undefined;
let unlock:undefined|(()=>Promise<Bytes>);
// A separate one-use reload handoff is minted for each tab. Between
// requests, keep only a sealed copy of the unlock bytes in this worker.
async function prepareReload(saved:Saved) {
  const {display,provider,label,emailUnverified} = saved;
  profile = {display,provider,label,emailUnverified};
  const raw = new Uint8Array(saved.unlock);
  saved.unlock.fill(0);
  try {
    const key = await crypto.subtle.generateKey({name:"AES-GCM",length:256},false,["encrypt","decrypt"]);
    const opts = { name:"AES-GCM", iv:crypto.getRandomValues(new Uint8Array(12)) };
    const sealed = await crypto.subtle.encrypt(opts,key,raw);
    unlock = async () => new Uint8Array(await crypto.subtle.decrypt(opts,key,sealed));
  } finally {raw.fill(0);}
}

async function reloadTicket(client:Client) {
  if (!running || removed) return;
  return mint(client,Date.now()+30*24*60*60*1000);
}

async function mint(client:Client,expires:number) {
  if (!unlock || !identity || !profile || closing || paused) return;
  const raw = await unlock();
  const saved:Saved={...identity,...profile,unlock:Array.from(raw),token:loginToken};
  raw.fill(0);
  try {
    const ticket = await localKeyStorage ? await prepare(reloadScope,saved,expires) :
      await client.keyJob("prepare",{scope:reloadScope,saved,expires});
    if (!closing && !paused) return ticket;
    discard(ticket);
  } finally { saved.unlock.fill(0); }
}

let paused = false;
let closing = false;
let removed = false;

// The server can't answer right now. This says nothing about the account.
class ServerBusy extends Error {}

async function auth(path: string, data?: object, patience = 30_000) {
  const registering = path === "login" && data && "invite" in data && data.invite;
  function interrupted(): never {
    // A setup invite may already have been consumed. Never resend it on
    // an unknown outcome, even if the browser missed the login response.
    if (registering) {
      event({type:"setupInterrupted"});
      throw new Error("Setup was interrupted. Try signing in with the details you just entered. If that fails, return to setup.");
    }
    throw new ServerBusy("Could not reach the drive. Check your connection.");
  }
  const response = await fetch(identityURL + path, {
    ...directRequest, method: data ? "POST" : "GET",
    headers: data ? { "content-type": "application/json" } : {},
    body: data && JSON.stringify(data), signal: AbortSignal.timeout(patience),
  }).catch(interrupted);
  if (!response.ok) {
    if (registering && response.status >= 500) interrupted();
    if (!data && (response.status >= 500 || response.status === 429)) throw new ServerBusy("Could not reach the drive. Try again later.");
    if ([400, 401, 403, 409, 429].includes(response.status)) throw new Error((await response.text()).slice(0, 160));
    throw new Error("Could not sign in. Check the drive server.");
  }
  return response.status === 204 ? null : response.json().catch(interrupted);
}

async function signIn(client:Client,input: Login) {
  if (engine || db) throw new Error("Sign out before changing accounts.");
  const { label, invite, oidc } = input;
  const username = oidc?.replica ?? input.username;
  const { salt } = await auth("config");
  if (typeof salt !== "string" || !/^[0-9a-f]{64}$/.test(salt)) throw new Error("Invalid host configuration.");
  const delegate=oidc && !await localKeyStorage;
  const password = !delegate && (!oidc || input.password) ? await passwordKey(input.password) : undefined;
  if (!delegate) input.password = "";
  if (oidc && (oidc.expires<=Date.now() || !/^oidc:[a-f0-9]{64}$/.test(username))) {
    throw new Error("Your sign-in has expired. Sign in again with your provider.");
  }
  const { token, lifetime } = oidc ?? await auth("login", {
    username, credential: await credential(password!,salt,username), invite,
  });
  identity = { username, salt };
  loginToken = { value: token, expires: oidc?.expires ?? (Date.now() + lifetime - 5000) };
  if (invite) event({ type: "registered" });
  const mode=input.protection ?? "automatic";
  const source = delegate ? () => client.keyJob("unlock",{
    instance:salt,user:username,mode,password:input.password,
  }).finally(()=>{input.password="";}) : oidc ? {mode,password} : password!;
  db = await Replica.open(source,salt,username,raw=>prepareReload({
    username,salt,label,display:oidc?.username??username,provider:oidc?.provider,emailUnverified:oidc?.emailUnverified,
    unlock:Array.from(raw), token:loginToken,
  }));
  engine = await Drive.open(origin, label, scope.location.origin);
  const phase = await command({ op: "begin" });
  removed = phase.phase === "removed";
  return phase;
}

// Only an outage, an overload or a server fault. A refusal of this session
// or device is final.
function temporary(err:unknown) {
  return err instanceof Error && (err.name==="DriveOffline" ||
    /^Sync server returned (unavailable|internal|rate_limited)\b/.test(err.message));
}

// The last check ended without an answer from the server. This device stays
// open here but locked, so that a later pass for it can repeat the check.
let unchecked = false;

async function resume(client:Client,pass:Handoff):Promise<Resumed> {
  // A pass works once. Don't spend it on a server that can't answer.
  let instance:string|undefined;
  if (!active) {
    try { instance=(await auth("config",undefined,10_000)).salt; }
    catch (err) {
      if (err instanceof ServerBusy) return {retry:pass};
      throw err;
    }
  }
  if (client.closed) throw new Error("This tab was closed.");
  client.send({event:{type:"claimed"}});
  const saved=await localKeyStorage ? await claim<Saved>(reloadScope,pass) :
    await client.keyJob("claim",{scope:reloadScope,pass});
  const {salt,username,token,display,provider,label,emailUnverified}=saved;
  try {
    const same=identity?.username===username && identity.salt===salt;
    if (active && !closing && same) return active;
    if ((engine || db) && !(unchecked && same)) throw new Error("This browser already has a session.");
    // A new installation at the same address must not inherit a session.
    if (instance!==salt) throw new Error("This server has changed.");
    loginToken=token && token.expires>Date.now()?token:undefined;
    identity={username,salt};
    unchecked=true;
    if (db) await prepareReload(saved);
    else db=await Replica.open(new Uint8Array(saved.unlock),salt,username,()=>prepareReload(saved));
    engine??=await Drive.open(origin,label,scope.location.origin);
    const phase=await command({op:"resume"});
    if (phase.phase!=="ready") throw new Error("Sign in again.");
    unchecked=false;
    active={phase,display,provider,emailUnverified};
    return active;
  } catch (err) {
    if (unchecked && !client.closed && temporary(err)) {
      // The claimed pass is gone. Seal a new one for this tab, good only
      // for the rest of its reload.
      const retry=await mint(client,Date.now()+reloadWindow);
      if (retry) return {retry};
    }
    if (unchecked) loginToken=unlock=profile=undefined;
    throw err;
  } finally { saved.unlock.fill(0); }
}

// A refresh never supplies a password or grants a new login lifetime.
async function renew(input: Pick<Login,"password"|"oidc">) {
  if (closing || !identity || !running) throw new Error("Sign in again to reconnect.");
  const {username,salt} = identity;
  if (input.oidc) {
    const {replica,token,expires}=input.oidc;
    if (replica!==username || expires<=Date.now()) {
      await auth("logout",{token}).catch(()=>{});
      throw new Error("Choose the same account that opened this drive.");
    }
    loginToken = {value:token,expires};
  } else {
    if (username.startsWith("oidc:")) throw new Error("Reconnect with your sign-in provider.");
    const password = await passwordKey(input.password);
    input.password = "";
    const proof = await credential(password, salt, username);
    const {token,lifetime} = await auth("login",{username,credential:proof});
    loginToken = { value:token, expires:Date.now() + lifetime - 5000 };
  }
  if (input.oidc && profile && active) {
    profile.display=active.display=input.oidc.username;
    profile.emailUnverified=active.emailUnverified=input.oidc.emailUnverified;
  }
  paused = false;
  event({type:"resumed",username:profile?.display,emailUnverified:profile?.emailUnverified});
}

async function signOut() {
  closing = true;
  unlock=undefined;
  active=undefined;
  profile=undefined;
  try {
    engine?.shutdown();
    if (running) await Promise.race([running, sleep(1500)]);
    if (engine && db) await command({ op: "signOut" });
  } finally {
    const token = loginToken?.value;
    identity = undefined;
    loginToken = undefined;
    if (token) await auth("logout", { token });
  }
}

function store() {
  if (!db) throw new Error("Device storage is locked.");
  return db;
}

const uploadProgress=new WeakMap<Blob,(transferred:number)=>void>();
const { meter, stage: prepareFiles, releaseSlots } = installHost({
  origin, store,
  closing: () => closing,
  initializing: () => !!identity && !running,
  scanner: () => connections.scanner(),
  stopScanners: () => connections.stopScanners(),
  activity: transfers => connections.notify({ transfers }),
  progress: reportProgress,
  acknowledged: (blob,position) => uploadProgress.get(blob)?.(position),
  sessionIdToken() {
    // Sync can renew an established device using a new signed challenge.
    // Only an explicit signin_required challenge should interrupt an upload.
    if (loginToken && Date.now() < loginToken.expires) return loginToken.value;
    loginToken = undefined;
    return null;
  },
  token(fresh: boolean) {
    if (!loginToken || fresh || Date.now() >= loginToken.expires) {
      // Return control to Sync immediately, releasing its session lock so
      // offline work and sign-out don't wait for the password dialog.
      if (loginToken) loginToken.expires = 0;
      if (running && !closing && !paused) {
        paused = true;
        // A fresh challenge came from a reachable server. Loopback and LAN
        // hosts can still be online when the OS has no internet connection.
        event({ type: fresh || navigator.onLine ? "reauth" : "paused" });
      }
      return null;
    }
    return loginToken.value;
  },
});

Object.assign(globalThis, { driveNotify: (raw: string) => event(JSON.parse(raw)) });

async function command(request: object, transfer?: Blob | File[] | Download, cancelled?: Promise<void>) {
  if (!engine) throw new Error("Drive is locked.");
  return JSON.parse(await engine.command(JSON.stringify(request), transfer, cancelled));
}

async function stage(request: object, source: Blob | File[]) {
  return prepareFiles(source, () => command(request, source));
}

async function handle(client:Client, { id, request, blob, stream, preview }: Packet, signal?: AbortSignal) {
  if (!await ready) throw new Error("Drive could not start.");
  signal?.throwIfAborted();
  if (removed && !["pending","exportPending","drafts","latestDraft","forgetRemoved","signOut"].includes(request.op)) {
    throw new Error("This browser was removed. Only local recovery is available.");
  }
  switch (request.op) {
    case "login":
      if (engine || db) throw new Error("This device is already in use.");
      connections.join(client);
      return signIn(client,request);
    case "resume": {
      const result=await resume(client,request.handoff);
      if (!("retry" in result)) connections.join(client);
      return result;
    }
    case "describe":
      if (!active || !running || closing || removed) throw new Error("Drive is locked.");
      return {display:active.display,provider:active.provider,emailUnverified:active.emailUnverified,account:active.phase.account};
    case "attach":
      if (!active || !running || closing || removed) throw new Error("This open drive is no longer available.");
      connections.join(client);
      return active;
    case "handoff": return reloadTicket(client);
    case "renew": return renew(request);
    case "defer":
      paused = true;
      event({ type:"paused" });
      return;
    case "forgetRemoved": {
      if (!removed || running || !db) throw new Error("This device is still active.");
      engine?.free();
      engine = undefined;
      await db.ordered(() => store().forgetRemoved());
      db = undefined;
      await signOut().catch(() => {});
      return;
    }
    case "link":
      connections.join(client);
      if (engine || db) throw new Error("Link viewers require an isolated session.");
      // A shared link belongs to the UI. The Rust client maps only its
      // validated /link/ path to the API before opening the view.
      if (!request.url.startsWith(scope.location.origin + "/link/")) {
        throw new Error("Open this link on the Drive site that created it.");
      }
      engine = await Drive.link(origin, request.url, scope.location.origin);
      return;
    case "home": {
      const id = await command(request);
      if (db && !running) {
        running = engine!.run().catch(err => {
          if (!closing) event({ type: "fatal", message: err.message || "The sync engine stopped." });
        });
      }
      return id;
    }
    case "list":
    case "scan": {
      const entries: Entry[] = [];
      let after: string | [string, string] | undefined;
      do {
        const page: { entries: Entry[]; more: boolean } = await command({ ...request, after });
        entries.push(...page.entries);
        if (!page.more) return entries;
        const last = entries.at(-1)!;
        after = request.op === "scan" ? last.id : [last.name, last.id];
      } while (entries.length < 100_000);
      throw new Error("This view is too large for the browser. Browse an individual folder instead.");
    }
    case "sql": {
      if (request.action.kind === "export" || request.action.kind === "recover") {
        const download: Download = {chunks: []};
        await command(request, download);
        return new Blob(download.chunks, {type:request.action.kind === "export" ? "application/vnd.sqlite3" : "application/cbor"});
      }
      if (request.action.kind === "inspect" && !request.action.schema ||
          request.action.kind === "open" && request.action.import) {
        if (!blob || blob.size > 32*1024*1024) throw new Error("Choose a SQLite file no larger than 32 MiB.");
        return command(request,blob);
      }
      return command(request);
    }
    case "latestDraft": case "stageDraft": case "discardDraft": case "drafts":
      return drafts(store(),request,blob);
    case "publishPreview":
      if(!blob?.size || blob.size>(request.part==="cover" ? 192*1024 : 32*1024*1024)) throw Error("The preview is too large.");
      return command(request,blob);
    case "uploadBatch": {
      const {files,destination,replace}=request;
      const office:{space:string;node:string}[]=[];
      const errors=await upload(async(op,fields,file)=>{
        if (closing) throw new Error("Drive is locked.");
        if(op==="upload" && file && !replace && "name" in fields){
          adding={space:fields.space,parent:fields.parent,name:fields.name,size:file.size,media:file.type||null};
          staging();
        }
        const run=()=>handle(client,{id:0,request:{op,...fields} as RequestData,blob:file});
        // Nested folder uploads use the same paginated directory snapshot
        // as the visible folder. Do not let either replace the other's cursor.
        // New folders queue with the other short writes for the same reason.
        const result=op==="list" ? await enqueue("pages",run) : op==="mkdir" ? await enqueue("writes",run) : await run();
        if (op==="upload" && file && "name" in fields &&
            (extension(fields) ? file.size<=maxFile : isPdf(fields) && file.size<=maxPdf)) {
          office.push({space:fields.space,node:result});
        }
        if (op!=="list") event({type:"changed"});
        return result;
      },destination,files,(file,index)=>{
        adding=undefined;
        currentFile = files.length>1 ? (index+1)+" of "+files.length+" · "+file.name : file.name;
        beginProgress([file]);
        staging();
      },async(space,parent,group,first)=>{
        if (closing || removed) throw new Error("Drive is locked.");
        const items=group.map(f=>({
          name:safeName(f.name), media:f.type||undefined, modified:Math.max(0,f.lastModified),
        }));
        currentFile=group.length===files.length ? group.length+" files"
          : "Files "+(first+1)+"–"+(first+group.length)+" of "+files.length;
        beginProgress(group);
        adding={space,parent,name:group[0].name+" + "+(group.length-1)+" more",size:sourceBytes,media:null};
        staging();
        const nodes:string[]=await stage({op:"uploadFiles",space,parent,items},group);
        for (const [i,item] of items.entries()) {
          if (extension(item)||isPdf(item)) office.push({space,node:nodes[i]});
        }
        event({type:"changed"});
      },replace);
      if (client.closed && errors.length) event({type:"alert",message:errors.join("\n")});
      return {errors,office};
    }
    case "saveOffice": case "upload": case "putBlob": {
      if (request.op==="saveOffice" && (!blob?.size || blob.size>maxFile)) throw Error("Office files must fit within 64 MiB.");
      if (!blob) throw new Error("Choose a file to upload.");
      return stage(request,blob);
    }
    case "readZip": {
      // A single download lane owns a bounded window of small sinks.
      // Finish all of them before releasing the lane, even on error.
      if (!request.items.length || request.items.length>zipReadWindow ||
          request.items.some(f=>!Number.isSafeInteger(f.size) || f.size<0 || f.size>smallFileLimit) ||
          request.items.reduce((total, f) => total + f.size, 0) > smallReadBudget)
        throw new Error("Invalid ZIP selection.");
      const cancelled=signal && new Promise<void>(done=>
        signal.addEventListener("abort",()=>done(),{once:true}));
      const results=await Promise.allSettled(request.items.map(async ({space,node,size})=>{
        const sink:Download={chunks:[],signal,remaining:size};
        await command({op:"read",space,node},sink,cancelled);
        signal?.throwIfAborted();
        if (sink.remaining!==0) throw new Error("File changed while preparing ZIP. Refresh and try again.");
        // The WASM sink hands us fresh bytes. Transfer the common one-chunk
        // file as-is. Never hand a tab a wider buffer than the verified view.
        const [first]=sink.chunks;
        if (sink.chunks.length===1 && first.byteLength===first.buffer.byteLength) return first.buffer;
        const bytes=new Uint8Array(size);
        let offset=0;
        for (const part of sink.chunks) {
          bytes.set(part,offset);
          offset+=part.byteLength;
        }
        return bytes.buffer;
      }));
      return results.map(result=>{
        if (result.status==="rejected") throw result.reason;
        return result.value;
      });
    }
    case "filesystemPart": {
      if (!blob) throw new Error("Missing file data.");
      const cancelled=signal && new Promise<void>(done =>
        signal.addEventListener("abort",()=>done(),{once:true}));
      uploadProgress.set(blob,transferred=>client.send({id,transferred}));
      try { return await command(request,blob,cancelled); }
      finally { uploadProgress.delete(blob); }
    }
    case "filesystemRead": case "read": case "readPreview": case "getBlob": case "exportPending": {
      const writer = stream?.getWriter();
      const download: Download = { chunks: [], writer, signal };
      if (request.op === "filesystemRead") {
        download.remaining=request.read.length;
        let received=0;
        download.progress=n=>client.send({id,transferred:received+=n});
      }
      if (request.op === "read" && request.downloadSize) {
        download.verifiers = new Verifiers(client,signal);
        const total = request.downloadSize;
        let done = 0, last = 0;
        download.progress = n => {
          done += n;
          const now = performance.now();
          if (done >= total || now-last >= 80) {
            last = now;
            client.send({event:{type:"downloadProgress",done,total}});
          }
        };
      }
      try {
        if(request.op==="filesystemRead"){
          const {length}=request.read;
          if(!Number.isSafeInteger(length) || length<0 || (!writer && length>16*1024*1024))
            throw new Error("Invalid library download length.");
        }
        const cancelled = signal && new Promise<void>(done =>
          signal.addEventListener("abort",() => done(),{once:true}));
        // The save dialog's estimate belongs to the UI. Pass only the
        // authenticated read target to the strict Rust command decoder.
        const target = request.op === "read" ?
          { op:"read", space:request.space, node:request.node, version:request.version, range:request.range,
            interactive:preview==="previews" } : request;
        const result = await command(target, download, cancelled);
        signal?.throwIfAborted();
        if (request.op==="filesystemRead" && (download.remaining!==0 || result!==request.read.length))
          throw new Error("This download was interrupted.");
        await writer?.close();
        if (request.op==="readPreview" && !result) return null;
        const body = new Blob(download.chunks);
        if (request.op !== "exportPending") return body;
        let offset = 0;
        const files = (result as [string,number][]).map(([name,size]) => {
          const data = body.slice(offset,offset + size);
          offset += size;
          return {name,data};
        });
        if (offset !== body.size) throw new Error("The local file export was incomplete.");
        return files;
      } catch (err) {
        await writer?.abort(err instanceof Error ? err : new Error("Download interrupted.")).catch(() => {});
        throw err;
      } finally {
        download.verifiers?.close();
      }
    }
    case "trashPlan": {
      if (queued || adding) throw new Error("An upload is in progress. Try again when it finishes.");
      const cancelled=signal && new Promise<void>(done =>
        signal.addEventListener("abort",()=>done(),{once:true}));
      return command(request, undefined, cancelled);
    }
    case "signOut":
      connections.lockOthers(client);
      return signOut();
    default: return command(request, blob);
  }
}

// Each read has its own sink. Bound memory to one active job per class
// while keeping local recovery, downloads and previews independent. Only
// commands that share a cursor or mutate data need a common queue.
const lanes = {
  session:Promise.resolve(), uploads:Promise.resolve(), saves:Promise.resolve(), streams:Promise.resolve(),
  libraryUploads:Promise.resolve(),libraryEdits:Promise.resolve(),libraryStreams:Promise.resolve(),
  copies:Promise.resolve(), downloads:Promise.resolve(), exports:Promise.resolve(), previews:Promise.resolve(),
  thumbnails:Promise.resolve(), pages:Promise.resolve(), writes:Promise.resolve(),
  presence:Promise.resolve(), drafts:Promise.resolve(),
};
type Lane = keyof typeof lanes;
function enqueue<T>(lane:Lane,run:()=>Promise<T>){
  const job=lanes[lane].then(run,run);
  lanes[lane]=job.then(()=>{},()=>{});
  return job;
}
// These commands rely on every selected file being stored first. Always
// take several lanes in this order.
const settled:Lane[] = ["uploads","copies","saves","writes"];
function lane({request, blob, preview, stream, libraryEdit}: Packet):Lane|Lane[]|undefined {
  switch (request.op) {
    // Opening, joining and reloading tabs must never wait for file data.
    case "login": case "link": case "resume": case "attach": case "describe": case "handoff":
    case "home": case "forgetRemoved": return "session";
    // Preparing a selection can take minutes and commits each file in one
    // short step at the end. Edits and small saves go ahead meanwhile.
    case "uploadBatch": return "uploads";
    case "upload": case "saveOffice": case "putBlob": return blob && blob.size>maxFile ? "uploads" : "saves";
    // A copy reads and rewrites the whole file, whatever its size.
    case "copyEntry": return "copies";
    // Sharing part of a drive moves it to a new space. Finish uploads into
    // the original folder before that, and before emptying Trash.
    case "shareLink": case "invite": case "grantService": return request.node===ROOT ? "writes" : settled;
    case "discardTrash": case "enableNative": case "adoptNative": return settled;
    case "latestDraft": case "stageDraft": case "discardDraft": case "drafts": return "drafts";
    case "readPreview": return preview ?? "previews";
    case "readZip": return "downloads";
    // A streaming save can last hours. Keep short downloads and ZIP
    // exports available to other tabs, even when the destination stalls.
    case "filesystemRead": return stream ? "libraryStreams" : preview ?? "downloads";
    case "read": case "getBlob": return stream ? "streams" : preview ?? "downloads";
    case "filesystemSpaces": case "filesystem": return;
    case "filesystemPart": return libraryEdit || request.length<=4*1024*1024 ? "libraryEdits" : "libraryUploads";
    case "exportPending": return "exports";
    // Serialize leaves after shows, separately from uploads and durable writes.
    case "docPresence": return "presence";
    case "scan": case "list": case "viewIndex": case "logPage": case "blobList": return "pages";
    // Saving an offline copy can last as long as a download. The engine keeps
    // these apart from other changes, and removing one has to stop its save.
    case "pin": return;
    case "wait": case "cancelPair": case "signOut": case "renew": case "defer":
    case "reviewNative": case "importReview": case "storageStatus": case "usage": case "pending": case "cancel": case "spaces": case "entry": case "offline":
    case "approve": case "decline": case "devices": case "invitations":
    case "versions": case "checkpoints": case "access": case "sync": case "trashPlan":
      return;
    default: return "writes";
  }
}
// Local outbox changes must reach other tabs even while the server is
// unreachable. A later network acknowledgement may update the same row.
const changes = new Set<RequestData["op"]>([
  "createSpace","enableNative","adoptNative","setServerAccess","confirm","wait","saveOffice","publishPreview","mkdir","upload","copyEntry","relocate","star","trash","discardTrash","pin","restore","cancel","retry","accept",
  "editDocument","createDocument","restoreDocument","tagDocument","complete","setRole",
  "removeLink","removeMember","grantService","runService","removeService","revokeService",
]);
let queued=0;
let currentFile="";
const sourceOffsets=new Map<Blob,number>();
let sourceBytes=0;
let adding:StagedFile|undefined;
let progressAt=-Infinity;
function beginProgress(files:File[]) {
  sourceOffsets.clear();
  sourceBytes=0;
  progressAt=-Infinity;
  for (const file of files) {
    sourceOffsets.set(file,sourceBytes);
    sourceBytes+=file.size;
  }
  event({type:"progress",done:0,total:sourceBytes});
}
function reportProgress(file:Blob,position:number){
  const offset=sourceOffsets.get(file);
  if(offset===undefined) return;
  const done=position+offset;
  const now=performance.now();
  if(done<sourceBytes && now-progressAt<60) return;
  progressAt=now;
  event({type:"progress",done,total:sourceBytes});
}
const staging=()=>event({type:"staging",count:queued,file:currentFile,adding});
let syncing: Promise<unknown> | undefined;
connections.listen(ready,(client,data) => {
  const {previews}=client;
  const batch = data.request.op==="uploadBatch";
  if (batch) { queued++; staging(); }
  // A tab can disappear during a stream. Release its read lane even when
  // a picker-backed destination is no longer consuming data.
  const reading = data.preview || data.request.op==="filesystemRead" || data.request.op==="readPreview" || data.request.op==="read" || data.request.op==="readZip" || data.request.op==="getBlob" || data.request.op==="trashPlan";
  const controller = reading || data.request.op==="filesystemPart" ? new AbortController() : undefined;
  if (controller) previews.set(data.id,controller);
  const run = async () => {
    try {
      if (closing) throw new Error("Drive is locked.");
      const {op}=data.request;
      if (!client.joined && !["login","link","resume","attach","describe"].includes(op)) throw new Error("Sign in to open this drive.");
      const value = op === "sync"
        ? await (syncing ??= meter.check(() => handle(client,data)).finally(() => { syncing = undefined; }))
        : await handle(client,data,controller?.signal);
      // An approval that arrived after cancellation can finish on this
      // call, without a later wait. Refresh the other tabs in that case.
      const unlocked = op==="vaultSetup" && value?.phase==="ready";
      if (profile && value?.phase==="ready" && (unlocked || ["login","confirm","begin","beginPlaintext","beginPrimary","wait","recover"].includes(op))) {
        const {display,provider,emailUnverified}=profile;
        active = {phase:value,display,provider,emailUnverified};
      }
      if (unlocked || changes.has(op)) connections.notify({event:{type:"changed"}},client);
      client.send({id:data.id,value},op==="readZip" ? value : []);
    }
    catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (batch && client.closed) event({type:"alert",message});
      client.send({ id: data.id, error: message || "Drive operation failed.",
        offline: err instanceof Error && err.name === "DriveOffline",
        rejected: err instanceof Error && err.name === "DriveRejected",
        cancelled: err instanceof Error && err.name === "DriveCancelled",
        retryAfter: (err as {retryAfter?:number} | null)?.retryAfter });
    } finally {
      if (batch) {
        queued--;
        currentFile="";
        sourceOffsets.clear();
        adding=undefined;
        event({type:"progress",done:0,total:0});
        staging();
      }
      if (controller) {
        previews.delete(data.id);
        controller.abort(); // Settle the cancellation promise on success too.
      }
    }
  };
  const keys = lane(data) ?? [];
  const start = (Array.isArray(keys) ? keys : [keys]).reduceRight(
    (next,key) => () => enqueue(key,next),run);
  void start();
},releaseSlots);
