import { arriving, claim, discard, leave, prepare, type Handoff } from "../reload";
import { binarySize } from "../common";
import type { Library } from "../filesystem/types";

export type Section = "overview" | "users" | "services" | "namespaces" | "invitations" | "audit" | "instance";
export interface User {
  id:string; name:string; email:string; emailUnverified:boolean; kind:"person" | "machine"; source:string; owner:string | null;
  status:"active" | "suspended" | "reset"; resetAt?:number; revoked:boolean; ownerSuspended:boolean; created:number;
  plan:string; quota:number; planQuota:number; customQuota:boolean; used:number; stored:number; reserved:number;
  sessions:number; lastSeen:number|null; spaces:number; namespaces:number;
}
export interface Namespace {
  spaces:number; people:number; services:number; used:number; reserved:number; metered:boolean; verified:boolean;
  trusted:boolean; fetched:number|null; cap:number|null;
}
export interface Access {
  name:string; owned:number; shared:number; used:number; reserved:number;
  metered:boolean; verified:boolean; limit:number|null;
}
export interface Device {
  id:string; label:string; primary:boolean; blocked:boolean; client:string|null; signin:number|null;
}
export interface Session { id:string; device:string; created:number; expires:number }
export interface ServiceGrant {
  space:string; namespace:string; role:string; limit:number|null; checkpoint:boolean; inherited:boolean; expires:number|null;
}
export interface Detail {
  user:User; libraries?:Library[]; namespaces:Access[]; owner:User|null; services:User[]; devices:Device[]; sessions:Session[]; grants:ServiceGrant[]; at:number;
}
export interface Invitation { id:string; label:string; created:number; expires:number; bootstrap:boolean }
export interface Audit { id:string; at:number; actor:string; action:string; account:string|null; detail:string }
export interface AdminOptions {
  key:boolean;
  oidc:{name:string}|null;
}
export interface Operator {
  method:"key"|"oidc";
  operator:string;
  expires:number;
}
type Ticket=Operator & {session:string;idle:number};
export interface Host {
  adminLogin:{key:boolean;oidc:{name:string;issuer:string;subjects:number;groups:number}|null};
  login:import("../oidc").LoginOptions;
  apps:{origin:string;clientId:string;callback:string}[];
  requireNfs:boolean;
  objects:{bucket:string;prefix:string;region:string;auth:"files"|"web-identity"|"instance";maxRequests:number}|null;
  origin:string; backend:string; pool:number|null; version:string; connections:number; started:number;
  cluster:boolean; workerLeader:boolean; workers:boolean; plans:{name:string; quota:number}[]; defaultQuota:number; sessionSeconds:number; proxy:boolean;
}
export interface ReplicaActivity {
  name:string|null; uptimeSecs:number; connections:number; reconnects:number;
  relayPolls:number; relayRecords:number; relayGapMs:number; liveDropped:number;
  uploads?:{
    bytes:number; capacity:number; active:number; limit:number;
    waiting:number; draining:number; declined:number;
  }|null;
  database:{
    open:number; idle:number; capacity:number; attempts:number; commits:number; conflicts:number;
    failures:number; retries:number; waitUs:number; writeUs:number; checkouts:number;
    poolUs:number; timeouts:number; tableWrites:number; conflictsByTable:Record<string,number>;
  }|null;
}
export interface ReplicasSample {
  at:number;
  nodes:{id:number; local:boolean; leader:boolean; ageMs:number|null; sample:ReplicaActivity|null}[];
}
export interface StorageSample {
  at:number;
  volume:{total:number; available:number}|null;
  cleanup:{next:number|null}|null;
  database:
    | {kind:"sqlite"; version:string; bytes:number}
    | {kind:"foundationdb"; apiVersion:number; readVersion:number}
    | {kind:"postgres"; version:string; bytes:number|null; writable:boolean; tls:string|null;
        poolOpen:number; poolIdle:number}
    | null;
}
export interface Summary {
  at:number; namespaces:Record<string,Namespace>; largest:User[]; audit:Audit[]; host:Host;
  totals:{people:number; services:number; suspended:number; sessions:number; spaces:number; used:number; reserved:number; stored:number; namespaces:number};
}
export interface UserPage {users:User[]; total:number; offset:number; limit:number; at:number}

export type Change =
  | {action:"quota"; bytes:number|null}
  | {action:"plan"; name:string}
  | {action:"suspend"|"restore"|"endSessions"}
  | {action:"endSession"; session:string}
  | {action:"blockDevice"|"allowDevice"; device:string};

export function status(user:User) {
  return user.revoked ? "Revoked" : user.ownerSuspended ? "Owner suspended" : user.status==="suspended" ? "Suspended" :
    user.status==="reset" ? "Reset" : "Active";
}
export function errorText(e:unknown) {
  return e instanceof Error ? e.message : "Couldn’t contact Sync. Check the connection and try again.";
}
export const count = (n:number) => Intl.NumberFormat().format(n);
export const timestamp = (value:number|null) => value ? new Date(value).toLocaleString(undefined,{dateStyle:"medium",timeStyle:"short"}) : "—";
export const percent = (n:number,limit:number) => limit>0 ? Math.min(100,Math.round(n/limit*1000)/10) : 0;
export const palette = ["#315ddf","#10a28a","#835cd8","#d98a28","#508fbf","#cc6083"];
export function describe(event:Audit) {
  const quota=event.action==="Changed quota" && /^(\d+) bytes$/.exec(event.detail);
  return quota ? binarySize(Number(quota[1]))+" storage limit" : event.detail;
}
export function initials(value:string) {
  const parts=value.split("@",1)[0].split(/[\s_.-]+/u).filter(Boolean);
  return ((parts[0]?.[0]??"") + (parts[1]?.[0]??parts[0]?.[1]??"")).toUpperCase();
}

const pending="sync.admin.oidc.pending";

async function signInRequest<T>(path:string,body?:object):Promise<T> {
  const res=await fetch("/admin/api/"+path,{
    mode:"same-origin",credentials:"omit",redirect:"error",cache:"no-store",referrerPolicy:"same-origin",
    method:body?"POST":"GET",headers:body?{"Content-Type":"application/json"}:{},
    body:body?JSON.stringify(body):undefined,signal:AbortSignal.timeout(35000),
  }).catch(()=>{throw new Error("Couldn’t contact Sync admin. Check the connection and try again.");});
  if (path==="config"&&res.status===404) return {key:false,oidc:null} as T;
  if (!res.ok) {
    const failure=await res.json().catch(()=>({}));
    throw new Error(failure.error||"Administrator sign-in is unavailable. Try again.");
  }
  return await res.json() as T;
}

export function loginOptions(){return signInRequest<AdminOptions>("config");}

export async function startProvider() {
  const {url,state,browser}=await signInRequest<{url:string;state:string;browser:string}>("oidc/start",{});
  const target=new URL(url);
  if (!["https:","http:"].includes(target.protocol)||!state||target.searchParams.get("state")!==state) {
    throw new Error("Invalid administrator sign-in configuration.");
  }
  // Never carry an operator credential or arbitrary return URL through the provider.
  const route=location.hash;
  sessionStorage.setItem(pending,JSON.stringify({state,browser,route}));
  window.location.replace(target.href);
}

function returnProof(params:URLSearchParams) {
  const value=sessionStorage.getItem(pending);
  sessionStorage.removeItem(pending);
  if (!value) throw new Error("Administrator sign-in expired. Start again in the same tab.");
  const {state,browser,route}=JSON.parse(value);
  if (!state || params.getAll("state").length!==1 || params.get("state")!==state || params.getAll("iss").length>1) {
    throw new Error("This response doesn’t match your administrator sign-in. Start again.");
  }
  if (params.has("error") || params.getAll("code").length!==1 || !params.get("code")) {
    throw new Error("Administrator sign-in was cancelled or declined by the provider.");
  }
  if (typeof route==="string" && route.startsWith("#") && route.length<1024) {
    history.replaceState(null,"","/admin/"+route);
  }
  return {state,browser,code:params.get("code"),iss:params.get("iss")};
}

// Only the short-lived session participates in a one-use refresh handoff.
// The operator key never leaves the initial sign-in request.
export class AdminApi {
  #session="";
  #handoff?:Handoff;
  #idle=0;
  #expires=0;
  #timer?:ReturnType<typeof setTimeout>;
  #lastAction=0;
  constructor(private expired:()=>void) {}

  private touch(started=performance.now()) {
    // Refresh can fan out into several requests. Count a successful one
    // from when it began. A late reply must neither add idle time nor
    // replace a newer action's timer.
    if (started<this.#lastAction) return;
    this.#lastAction=started;
    clearTimeout(this.#timer);
    const elapsed=performance.now()-started;
    const ms=Math.min(this.#idle-elapsed,this.#expires-Date.now());
    this.#timer=setTimeout(() => { this.clear(); this.expired(); },Math.max(0,ms));
  }
  private clear() {
    discard(this.#handoff);
    this.#handoff=undefined;
    this.#session="";
    this.#lastAction=0;
    clearTimeout(this.#timer);
  }
  async login(key:string) {
    return this.accept(await this.request<Ticket>("/login","POST",undefined,key));
  }
  async finishProvider(params:URLSearchParams) {
    return this.accept(await signInRequest<Ticket>("oidc/finish",returnProof(params)));
  }
  private async accept(data:Ticket):Promise<Operator> {
    this.#handoff=await prepare("admin",data,data.expires);
    this.#session=data.session;
    this.#idle=data.idle;
    this.#expires=data.expires;
    this.touch();
    return {method:data.method,operator:data.operator,expires:data.expires};
  }
  // Claim the ticket left by a reload. It only grants access once the server
  // accepts it. Any other failure keeps it, so the console can try again.
  async restore():Promise<Operator|undefined> {
    const handoff=arriving("admin");
    if (!handoff) return;
    const data=await claim<Ticket>("admin",handoff).catch(()=>undefined);
    if (data && Date.now()<data.expires) return this.accept(data);
  }
  suspend() {
    if (!this.#handoff || Date.now() >= this.#expires) {
      this.signOut();
      return;
    }
    leave("admin",this.#handoff);
    this.#handoff=undefined;
    this.clear();
  }
  signOut() {
    leave("admin");
    const token=this.#session;
    this.clear();
    if (token) void fetch("/admin/api/session",{
      method:"DELETE",headers:{Authorization:"Bearer "+token},redirect:"error",credentials:"omit",mode:"same-origin",referrerPolicy:"same-origin",keepalive:true,
    }).catch(()=>{});
  }
  // Automatic updates authenticate without counting as activity, here or on
  // the server. Only use this with the server's progress routes.
  observe<T>(path:string):Promise<T> { return this.send<T>(path,"GET"); }
  async request<T>(path:string,method="GET",body?:unknown,loginKey?:string,signal?:AbortSignal):Promise<T> {
    return this.send<T>(path,method,body,loginKey,signal,!loginKey);
  }
  private async send<T>(path:string,method:string,body?:unknown,loginKey?:string,signal?:AbortSignal,active=false):Promise<T> {
    const started=performance.now();
    const token=loginKey ?? this.#session;
    if (!token) throw new Error("Sign in to Sync admin.");
    const res=await fetch("/admin/api"+path,{
      method,signal,redirect:"error",cache:"no-store",credentials:"omit",mode:"same-origin",referrerPolicy:"same-origin",
      headers:{Authorization:"Bearer "+token,...(body===undefined?{}:{"Content-Type":"application/json"})},
      body:body===undefined ? undefined : JSON.stringify(body),
    });
    if (!loginKey && token!==this.#session) throw new Error("The administrator session ended.");
    if (res.status===401 && !loginKey) { this.clear(); this.expired(); }
    if (loginKey && res.status===404) throw new Error("Key sign-in is disabled on this server.");
    if (!res.ok) {
      const data=await res.json().catch(()=>({}));
      throw new Error(data.error || "Request failed ("+res.status+"). Try again.");
    }
    if (active) this.touch(started);
    return res.status===204 ? (undefined as T) : await res.json() as T;
  }
}

export type Controls = {api:AdminApi; summary:Summary; refresh:()=>Promise<void>; inform:(message:string)=>void};
