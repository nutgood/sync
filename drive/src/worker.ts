import { directRequest, identityURL, syncOrigin as origin } from "./endpoint";
import { prepare, claim, discard, type Handoff } from "./reload";
import { localKeyStorage, type Saved } from "./key-tasks";
import { TransferMeter, transferTime } from "./transfers";
import { safeName, smallFileLimit, upload, zipReadWindow } from "./model";
import { drafts } from "./office/drafts";
import { extension, isPdf, maxFile } from "./office/formats";
import { Scans } from "./scan";
import { Verifiers, type VerifyInput } from "./verify";
import init, { Drive } from "./wasm/sync";
import { credential, passwordKey, Replica } from "./store";
import { Connections, type Client } from "./ports";
import type { DriveEvent, Entry, Login, OpenDrive, Packet, RequestData, StagedFile } from "./types";

const scope = self as unknown as DedicatedWorkerGlobalScope;
const connections = new Connections();
const scans = new Scans(() => connections.scanner());
const meter = new TransferMeter(transfers => connections.notify({ transfers }));
const event = (data: DriveEvent) => {
  if (data.type==="fatal") closing=true;
  connections.notify({ event:data });
};
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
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
  if (!unlock || !identity || !profile || !running || closing || removed || paused) return;
  const raw = await unlock();
  const saved:Saved={...identity,...profile,unlock:Array.from(raw),token:loginToken};
  raw.fill(0);
  try {
    const expires=Date.now()+30*24*60*60*1000;
    const ticket = await localKeyStorage ? await prepare(reloadScope,saved,expires) :
      await client.keyJob("prepare",{scope:reloadScope,saved,expires});
    if (!closing && !paused) return ticket;
    discard(ticket);
  } finally { saved.unlock.fill(0); }
}

let paused = false;
type Download = { verifiers?:Verifiers; remaining?:number; progress?: (n: number) => void; chunks: BlobPart[]; writer?: WritableStreamDefaultWriter; signal?: AbortSignal };
let closing = false;
let removed = false;

async function auth(path: string, data?: object) {
  const registering = path === "login" && data && "invite" in data && data.invite;
  function interrupted(): never {
    // A setup invite may already have been consumed. Never resend it on
    // an unknown outcome, even if the browser missed the login response.
    if (registering) {
      event({type:"setupInterrupted"});
      throw new Error("Setup was interrupted. Try signing in with the details you just entered. If that fails, return to setup.");
    }
    throw new Error("Could not reach the drive. Check your connection.");
  }
  const response = await fetch(identityURL + path, {
    ...directRequest, method: data ? "POST" : "GET",
    headers: data ? { "content-type": "application/json" } : {},
    body: data && JSON.stringify(data), signal: AbortSignal.timeout(30_000),
  }).catch(interrupted);
  if (!response.ok) {
    if (registering && response.status >= 500) interrupted();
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

async function resume(client:Client,pass:Handoff) {
  const saved=await localKeyStorage ? await claim<Saved>(reloadScope,pass) :
    await client.keyJob("claim",{scope:reloadScope,pass});
  const {salt,username,token,display,provider,label}=saved;
  try {
    if (active && !closing && identity?.username===username && identity.salt===salt) return active;
    if (engine || db) throw new Error("This browser already has a session.");
    // A new installation at the same address must not inherit a session.
    if ((await auth("config")).salt!==salt) throw new Error("This server has changed.");
    loginToken=token && token.expires>Date.now()?token:undefined;
    identity={username,salt};
    db=await Replica.open(new Uint8Array(saved.unlock),salt,username,()=>prepareReload(saved));
    engine=await Drive.open(origin,label,scope.location.origin);
    const phase=await command({op:"resume"});
    if (phase.phase!=="ready") throw new Error("Sign in again.");
    active={phase,display,provider,emailUnverified:saved.emailUnverified};
    return active;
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

function validate(url: string, socket = false) {
  const expected = socket ? origin.replace(/^http/, "ws") : origin;
  const parsed = new URL(url);
  if (parsed.origin !== expected || parsed.username || parsed.password) {
    throw new Error("Drive can only connect to its configured Sync server.");
  }
  return parsed;
}

async function responseBytes(res: Response, activity: ReturnType<TransferMeter["request"]>) {
  // Reject unbounded responses before copying them into 32-bit WASM memory.
  const limit = 64 * 1024 * 1024;
  const hint = Number(res.headers.get("content-length"));
  // A read response normally has a known length. Avoid holding a second
  // copy of a whole group. Encoded bodies and proxies can report a different
  // length, so the cap is always enforced on the actual bytes read.
  let direct = Number.isSafeInteger(hint) && hint > 0 && hint <= 10*1024*1024 ?
    new Uint8Array(hint) : undefined;
  const chunks: Bytes[] = [];
  let size = 0;
  const reader = res.body?.getReader();
  if (reader) {
    for (;;) {
      const chunk = await reader.read();
      if (chunk.done) break;
      size += chunk.value.byteLength;
      if (size > limit) {
        await reader.cancel();
        throw new Error("Response exceeded the browser limit.");
      }
      if (res.ok) activity?.received(chunk.value.byteLength);
      const offset = size - chunk.value.byteLength;
      if (direct && size <= direct.length) direct.set(chunk.value,offset);
      else {
        if (direct) {
          chunks.push(direct.subarray(0,offset));
          direct = undefined;
        }
        chunks.push(chunk.value);
      }
    }
  }
  const bytes = direct ? direct.subarray(0,size) : new Uint8Array(size);
  let at = 0;
  for (const chunk of chunks) { bytes.set(chunk, at); at += chunk.length; }
  return bytes;
}

async function http(method: string, url: string, headers: [string, string][], body: Bytes,
  timeout: number, controller: AbortController) {
  const timer = setTimeout(() => controller.abort(), timeout);
  let activity: ReturnType<TransferMeter["request"]>;
  let completed: Response | undefined;
  try {
    const target = validate(url);
    activity = meter.request(target, method, body.length);
    // Blob-backed PUTs let the browser stream from its own backing store.
    // Reuse the same body if a safe setup request needs a replay.
    const payload = method === "PUT" && body.length >= 256*1024 ? new Blob([body]) : body;
    const sendRequest = () => fetch(target, {
      method, headers, body: body.length ? payload : undefined,
      ...directRequest, signal: controller.signal, cache: "no-store",
    });
    const reading = method === "POST" && target.pathname.endsWith("/chunks/read");
    for (let attempt = 0; ; attempt++) {
      let res: Response | undefined;
      try {
        const started = transferTime();
        res = await sendRequest();
        const bytes = await responseBytes(res, activity);
        if (res.ok) meter.contacted(started);
        completed = res;
        return [res.status, Array.from(res.headers), bytes];
      } catch (err) {
        if (attempt || closing || controller.signal.aborted) throw err;
        // A broken response stream can arrive after the headers. Only repeat
        // this immutable chunk group, from byte zero, inside its original
        // deadline. No bytes from a partial response reach the Rust reader.
        if (reading) {
          if ((res && !res.ok) || !(err instanceof TypeError ||
              (err instanceof DOMException && err.name === "NetworkError"))) throw err;
        } else {
          // A network switch can interrupt setup after consuming the invite.
          // Only replay a safe or keyed request before receiving headers.
          const safe = method === "GET" || (method === "POST" &&
            headers.some(([name]) => name === "idempotency-key"));
          if (res || !identity || running || !safe) throw err;
        }
        await sleep(reading ? 150 : 350);
        if (closing) throw err;
        controller.signal.throwIfAborted();
      }
    }
  } catch (err) {
    if (controller.signal.aborted) throw "timeout";
    throw err;
  } finally {
    clearTimeout(timer);
    activity?.finish(completed, controller.signal.aborted);
  }
}

class Connection {
  private frames: Bytes[] = [];
  private queued = 0;
  private ended = false;
  private receiver?: (data: Bytes | null) => void;

  constructor(private ws: WebSocket) {
    ws.binaryType = "arraybuffer";
    ws.onmessage = ({ data }) => {
      if (!(data instanceof ArrayBuffer) || this.queued + data.byteLength > 32 * 1024 * 1024 || this.frames.length >= 512) {
        this.close();
        return;
      }
      const bytes = new Uint8Array(data);
      if (this.receiver) {
        const receive = this.receiver;
        this.receiver = undefined;
        receive(bytes);
      } else {
        this.frames.push(bytes);
        this.queued += bytes.length;
      }
    };
    ws.onclose = () => this.end();
  }

  static async open(url: string) {
    if (typeof WebSocket === "undefined") return null;
    const ws = new WebSocket(validate(url, true), "fsync.v1");
    const connection = new Connection(ws);
    return new Promise<Connection>((resolve, reject) => {
      const timer = setTimeout(() => { ws.close(); reject(new Error("WebSocket timed out.")); }, 15_000);
      ws.onopen = () => {
        clearTimeout(timer);
        if (ws.protocol === "fsync.v1") resolve(connection);
        else { ws.close(); reject(new Error("Unexpected sync protocol.")); }
      };
      ws.onerror = () => { clearTimeout(timer); reject(new Error("WebSocket disconnected.")); };
    });
  }

  send(frame: Bytes) {
    if (this.ws.readyState !== WebSocket.OPEN) throw new Error("WebSocket is closed.");
    this.ws.send(frame);
  }

  recv() {
    const frame = this.frames.shift();
    if (frame) { this.queued -= frame.length; return frame; }
    if (this.ended) return null;
    if (this.receiver) throw new Error("Concurrent WebSocket reads.");
    return new Promise<Bytes | null>(resolve => { this.receiver = resolve; });
  }

  private end() { this.ended = true; this.receiver?.(null); this.receiver = undefined; }
  close() { this.end(); this.ws.close(); }
}

function store() {
  if (!db) throw new Error("Device storage is locked.");
  return db;
}

// wasm-bindgen's JS imports. These are worker globals only. Never dispatch
// arbitrary property names from UI messages or from network responses.
const host = {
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
  sleep, http,
  connect: Connection.open,
  send: (conn: Connection, frame: Bytes) => conn.send(frame),
  recv: (conn: Connection) => conn.recv(),
  close: (conn: Connection) => conn.close(),
  get: (key: string) => store().ordered(() => store().get(key)),
  scan: (start: string, end: string | undefined, limit: number) => store().ordered(() => store().scan(start, end, limit)),
  commit: (ops: Parameters<Replica["commit"]>[0]) => store().ordered(() => store().commit(ops)),
  blobPut: (kind: number, id: string, data: Bytes) => store().putBlob(kind, id, data),
  commitBlobs(kind: number, group: [string, Bytes][], ops: Parameters<Replica["commit"]>[0]) {
    const replica = store();
    const write = () => replica.commitBlobs(kind, group, ops);
    return ops.length ? replica.ordered(write) : write();
  },
  blobGet: (kind: number, id: string) => store().getBlob(kind, id),
  blobDeleteMany: (kind: number, ids: string[]) => store().deleteBlobs(kind,ids),
  blobDelete: (kind: number, id: string) => store().deleteBlob(kind, id),
  blobList: (kind: number) => store().listBlobs(kind),
  verifyChunk(pool:Verifiers,...input:VerifyInput) {
    return pool.verify(...input);
  },
  sealChunk(key:Bytes,nonce:Bytes,chunk:Bytes) {
    return scans.seal(key,nonce,chunk);
  },
  async scanBlock(...args: Parameters<Scans["read"]>) {
    const block=await scans.read(...args);
    reportProgress(args[0],args[1]+block[0].length);
    return block;
  },
  async slice(file: Blob, start: number, size: number) {
    const chunk = new Uint8Array(await file.slice(start, start + size).arrayBuffer());
    reportProgress(file,start+chunk.length);
    return chunk;
  },
  async receive(download: Download, bytes: Bytes) {
    download.signal?.throwIfAborted();
    if (download.remaining!==undefined) {
      if (bytes.byteLength>download.remaining) throw new Error("File changed while preparing ZIP.");
      download.remaining-=bytes.byteLength;
    }
    if (download.writer) await download.writer.write(bytes);
    else download.chunks.push(bytes);
    download.progress?.(bytes.byteLength);
  },
};

Object.assign(globalThis, {
  driveNotify: (raw: string) => event(JSON.parse(raw)),
  driveHost: async (op: keyof typeof host, args: unknown[]) => {
    if (!Object.hasOwn(host, op)) throw new Error("Unknown host operation.");
    return Reflect.apply(host[op], undefined, args);
  },
});

async function command(request: object, transfer?: Blob | File[] | Download, cancelled?: Promise<void>) {
  if (!engine) throw new Error("Drive is locked.");
  return JSON.parse(await engine.command(JSON.stringify(request), transfer, cancelled));
}

async function stage(request: object, source: Blob | File[]) {
  // WebKit may expose IndexedDB without StorageManager in workers.
  // Quota preflight is advisory. The durable write still checks errors.
  const size = Array.isArray(source) ? source.reduce((n,file)=>n+file.size,0) : source.size;
  const { usage, quota } = await navigator.storage?.estimate?.().catch(() => undefined) ?? {};
  if (quota && usage != null && size > quota - usage)
    throw new Error("There is not enough browser storage to stage this file.");
  meter.preparing(true);
  try { return await command(request, source); }
  finally { scans.close(); connections.stopScanners(); meter.preparing(false); }
}

async function handle(client:Client, { request, blob, stream }: Packet, signal?: AbortSignal) {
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
      connections.join(client);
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
        const result=op==="list" ? await enqueue("pages",run) : await run();
        if (op==="upload" && file && file.size<=maxFile && "name" in fields && (extension(fields)||isPdf(fields))) {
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
          request.items.some(f=>!Number.isSafeInteger(f.size) || f.size<0 || f.size>smallFileLimit))
        throw new Error("Invalid ZIP selection.");
      const cancelled=signal && new Promise<void>(done=>
        signal.addEventListener("abort",()=>done(),{once:true}));
      const results=await Promise.allSettled(request.items.map(async ({space,node,size})=>{
        const sink:Download={chunks:[],signal,remaining:size};
        await command({op:"read",space,node},sink,cancelled);
        signal?.throwIfAborted();
        if (sink.remaining!==0) throw new Error("File changed while preparing ZIP. Refresh and try again.");
        return new Blob(sink.chunks);
      }));
      return results.map(result=>{
        if (result.status==="rejected") throw result.reason;
        return result.value;
      });
    }
    case "read": case "readPreview": case "getBlob": case "exportPending": {
      const writer = stream?.getWriter();
      const download: Download = { chunks: [], writer, signal };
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
        const cancelled = signal && new Promise<void>(done =>
          signal.addEventListener("abort",() => done(),{once:true}));
        // The save dialog's estimate belongs to the UI. Pass only the
        // authenticated read target to the strict Rust command decoder.
        const target = request.op === "read" ?
          { op:"read", space:request.space, node:request.node, version:request.version } : request;
        const result = await command(target, download, cancelled);
        signal?.throwIfAborted();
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
  downloads:Promise.resolve(), exports:Promise.resolve(), previews:Promise.resolve(),
  thumbnails:Promise.resolve(), pages:Promise.resolve(), writes:Promise.resolve(),
  presence:Promise.resolve(), drafts:Promise.resolve(),
};
function enqueue<T>(lane:keyof typeof lanes,run:()=>Promise<T>){
  const job=lanes[lane].then(run,run);
  lanes[lane]=job.then(()=>{},()=>{});
  return job;
}
function lane({request, preview}: Packet) {
  switch (request.op) {
    case "latestDraft": case "stageDraft": case "discardDraft": case "drafts": return "drafts";
    case "readPreview": return preview ?? "previews";
    case "readZip": return "downloads";
    case "read": case "getBlob": return preview ?? "downloads";
    case "exportPending": return "exports";
    // Serialize leaves after shows, separately from uploads and durable writes.
    case "docPresence": return "presence";
    case "scan": case "list": case "viewIndex": case "logPage": case "blobList": return "pages";
    case "wait": case "cancelPair": case "signOut": case "renew": case "defer":
    case "usage": case "pending": case "cancel": case "spaces": case "entry": case "offline":
    case "approve": case "decline": case "devices": case "invitations":
    case "versions": case "checkpoints": case "access": case "sync":
      return;
    default: return "writes";
  }
}
// Local outbox changes must reach other tabs even while the server is
// unreachable. A later network acknowledgement may update the same row.
const changes = new Set<RequestData["op"]>([
  "saveOffice","publishPreview","mkdir","upload","relocate","star","trash","pin","restore","cancel","retry","accept",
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
  const reading = data.preview || data.request.op==="readPreview" || data.request.op==="read" || data.request.op==="readZip" || data.request.op==="getBlob";
  const controller = reading ? new AbortController() : undefined;
  if (controller) previews.set(data.id,controller);
  const run = async () => {
    try {
      if (closing) throw new Error("Drive is locked.");
      const {op}=data.request;
      if (!client.joined && !["login","link","resume","attach","describe"].includes(op)) throw new Error("Sign in to open this drive.");
      const value = op === "sync"
        ? await (syncing ??= meter.check(() => handle(client,data)).finally(() => { syncing = undefined; }))
        : await handle(client,data,controller?.signal);
      if (profile && ["login","confirm","begin","wait","recover"].includes(op) && value?.phase==="ready") {
        const {display,provider,emailUnverified}=profile;
        active = {phase:value,display,provider,emailUnverified};
      }
      if (changes.has(op)) connections.notify({event:{type:"changed"}},client);
      client.send({id:data.id,value});
    }
    catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (batch && client.closed) event({type:"alert",message});
      client.send({ id: data.id, error: message || "Drive operation failed.",
        offline: err instanceof Error && err.name === "DriveOffline" });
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
  const key = lane(data);
  if (key) void enqueue(key,run);
  else void run();
},()=>scans.releaseSlots());
