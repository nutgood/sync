import { directRequest, identityURL, syncOrigin as origin } from "./endpoint";
import { prepare, claim, discard, type Handoff } from "./reload";
import { TransferMeter } from "./transfers";
import { Scans } from "./scan";
import init, { Drive } from "./wasm/sync";
import { credential, passwordKey, Replica } from "./store";
import type { DriveEvent, Entry, Login, Packet, Reply, WorkerMessage } from "./types";

const scope = self as unknown as DedicatedWorkerGlobalScope;
const send = (reply: Reply) => scope.postMessage(reply);
const scans = new Scans();
const meter = new TransferMeter(transfers => send({ transfers }));
const event = (data: DriveEvent) => send({ event: data });
const sleep = (ms: number) => new Promise(resolve => setTimeout(resolve, ms));
const ready = init().then(
  () => { send({boot:true}); return true; },
  () => { send({boot:false}); return false; },
);
type Bytes = Uint8Array<ArrayBuffer>;

let db: Replica | undefined;
let engine: Drive | undefined;
let running: Promise<void> | undefined;
let loginToken: { value: string; expires: number } | undefined;
let identity: { username: string; salt: string } | undefined;
const reloadScope="drive:"+origin;
let handoff:Handoff|undefined;
type Saved = {
  username:string; salt:string; label:string; display:string; provider?:string; emailUnverified?:boolean;
  unlock:number[]; token?:{value:string;expires:number};
};
async function prepareReload(saved:Saved) {
  try {
    handoff=await prepare(reloadScope,saved,Date.now()+30*24*60*60*1000);
  } finally { saved.unlock.fill(0); }
}
let paused = false;
type Download = { progress?: (n: number) => void; chunks: BlobPart[]; writer?: WritableStreamDefaultWriter; signal?: AbortSignal };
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

async function signIn(input: Login) {
  if (engine || db) throw new Error("Sign out before changing accounts.");
  const { label, invite, oidc } = input;
  const username = oidc?.replica ?? input.username;
  const { salt } = await auth("config");
  if (typeof salt !== "string" || !/^[0-9a-f]{64}$/.test(salt)) throw new Error("Invalid host configuration.");
  const password = !oidc || input.password ? await passwordKey(input.password) : undefined;
  input.password = "";
  if (oidc && (oidc.expires<=Date.now() || !/^oidc:[a-f0-9]{64}$/.test(username))) {
    throw new Error("Your sign-in has expired. Sign in again with your provider.");
  }
  const { token, lifetime } = oidc ?? await auth("login", {
    username, credential: await credential(password!,salt,username), invite,
  });
  identity = { username, salt };
  loginToken = { value: token, expires: oidc?.expires ?? (Date.now() + lifetime - 5000) };
  if (invite) event({ type: "registered" });
  const unlock = oidc ? { mode:input.protection ?? "automatic", password } : password!;
  db = await Replica.open(unlock,salt,username,raw=>prepareReload({
    username,salt,label,display:oidc?.username??username,provider:oidc?.provider,emailUnverified:oidc?.emailUnverified,
    unlock:Array.from(raw), token:loginToken,
  }));
  engine = await Drive.open(origin, label, scope.location.origin);
  const phase = await command({ op: "begin" });
  removed = phase.phase === "removed";
  return phase;
}

async function resume(pass:Handoff) {
  if (engine || db) throw new Error("This browser already has a session.");
  const saved=await claim<Saved>(reloadScope,pass);
  const {salt,username,token,display,provider,label}=saved;
  try {
    // A new installation at the same address must not inherit a session.
    if ((await auth("config")).salt!==salt) throw new Error("This server has changed.");
    loginToken=token && token.expires>Date.now()?token:undefined;
    identity={username,salt};
    db=await Replica.open(new Uint8Array(saved.unlock),salt,username,()=>prepareReload(saved));
    engine=await Drive.open(origin,label,scope.location.origin);
    const phase=await command({op:"resume"});
    if (phase.phase!=="ready") throw new Error("Sign in again.");
    return {phase,display,provider,emailUnverified:saved.emailUnverified};
  } catch (err) {
    discard(handoff);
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
  const previous=handoff;
  handoff=undefined;
  if (previous) {
    try {
      const saved=await claim<Saved>(reloadScope,previous);
      if (input.oidc) {
        saved.display=input.oidc.username;
        saved.emailUnverified=input.oidc.emailUnverified;
      }
      await prepareReload({...saved,token:loginToken});
    } catch { /* Continue the running session without a reload handoff. */ }
  }
  paused = false;
  event({ type:"resumed" });
}

async function signOut() {
  closing = true;
  discard(handoff);
  handoff=undefined;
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
    // A network switch can interrupt setup between consuming the invite
    // and opening the home folder. Only replay a safe or keyed request,
    // once, with the same bytes and deadline. Running sync has its own retry.
    const res = await sendRequest().catch(async err => {
      const canReplay = method === "GET" || (method === "POST" &&
        headers.some(([name]) => name === "idempotency-key"));
      if (!identity || running || closing || !canReplay || controller.signal.aborted) throw err;
      await sleep(350);
      if (closing) throw err;
      controller.signal.throwIfAborted();
      return sendRequest();
    });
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
    if (res.ok) meter.contacted();
    completed = res;
    return [res.status, Array.from(res.headers), bytes];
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
  blobGet: (kind: number, id: string) => store().getBlob(kind, id),
  blobDeleteMany: (kind: number, ids: string[]) => store().deleteBlobs(kind,ids),
  blobDelete: (kind: number, id: string) => store().deleteBlob(kind, id),
  blobList: (kind: number) => store().listBlobs(kind),
  async scanBlock(...args: Parameters<Scans["read"]>) {
    const block=await scans.read(...args);
    event({type:"progress",done:args[1]+block[0].length,total:args[0].size});
    return block;
  },
  async slice(file: Blob, start: number, size: number) {
    const chunk = new Uint8Array(await file.slice(start, start + size).arrayBuffer());
    event({ type: "progress", done: start + chunk.length, total: file.size });
    return chunk;
  },
  async receive(download: Download, bytes: Bytes) {
    download.signal?.throwIfAborted();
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

async function command(request: object, transfer?: Blob | Download, cancelled?: Promise<void>) {
  if (!engine) throw new Error("Drive is locked.");
  return JSON.parse(await engine.command(JSON.stringify(request), transfer, cancelled));
}

async function handle({ request, blob, stream }: Packet, signal?: AbortSignal) {
  if (!await ready) throw new Error("Drive could not start.");
  signal?.throwIfAborted();
  if (removed && !["pending","exportPending","forgetRemoved","signOut"].includes(request.op)) {
    throw new Error("This browser was removed. Only local recovery is available.");
  }
  switch (request.op) {
    case "login": return signIn(request);
    case "resume": return resume(request.handoff);
    case "handoff": return running && !closing && !removed && !paused ? handoff : undefined;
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
    case "upload": case "putBlob": {
      if (!blob) throw new Error("Choose a file to upload.");
      // WebKit may expose IndexedDB without StorageManager in workers.
      // Quota preflight is advisory. The durable write still checks errors.
      const { usage, quota } = await navigator.storage?.estimate?.().catch(() => undefined) ?? {};
      if (quota && usage != null && blob.size > quota - usage) {
        throw new Error("There is not enough browser storage to stage this file.");
      }
      meter.preparing(true);
      try { return await command(request, blob); }
      finally { scans.close(); meter.preparing(false); }
    }
    case "read": case "getBlob": case "exportPending": {
      const writer = stream?.getWriter();
      const download: Download = { chunks: [], writer, signal };
      if (request.op === "read" && request.downloadSize) {
        const total = request.downloadSize;
        let done = 0, last = 0;
        download.progress = n => {
          done += n;
          const now = performance.now();
          if (done >= total || now-last >= 80) {
            last = now;
            event({type:"downloadProgress",done,total});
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
      }
    }
    case "signOut": return signOut();
    default: return command(request, blob);
  }
}

// Each read has its own sink. Bound memory to one active job per class
// while keeping local recovery, downloads and previews independent. Only
// commands that share a cursor or mutate data need a common queue.
const lanes = {
  downloads:Promise.resolve(), exports:Promise.resolve(), previews:Promise.resolve(),
  thumbnails:Promise.resolve(), pages:Promise.resolve(), writes:Promise.resolve(),
  presence:Promise.resolve(),
};
function lane({request, preview}: Packet) {
  switch (request.op) {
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
let syncing: Promise<unknown> | undefined;
const previews = new Map<number,AbortController>();
scope.onmessage = ({ data }: MessageEvent<WorkerMessage>) => {
  if ("cancelPreview" in data) {
    // Abort this preview's fetch. Local writes finish before the next sink check.
    previews.get(data.cancelPreview)?.abort();
    return;
  }
  const controller = data.preview ? new AbortController() : undefined;
  if (controller) previews.set(data.id,controller);
  const run = async () => {
    try {
      if (closing) throw new Error("Drive is locked.");
      const value = data.request.op === "sync"
        ? await (syncing ??= meter.check(() => handle(data)).finally(() => { syncing = undefined; }))
        : await handle(data,controller?.signal);
      send({id:data.id,value});
    }
    catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      send({ id: data.id, error: message || "Drive operation failed.",
        offline: err instanceof Error && err.name === "DriveOffline" });
    } finally {
      if (controller) {
        previews.delete(data.id);
        controller.abort(); // Settle the cancellation promise on success too.
      }
    }
  };
  const key = lane(data);
  if (key) lanes[key] = lanes[key].then(run,run);
  else void run();
};
