import { binarySize } from "../common";

export type Section = "overview" | "users" | "services" | "namespaces" | "invitations" | "audit" | "instance";
export interface User {
  id:string; name:string; email:string; kind:"person" | "machine"; source:string; owner:string | null;
  status:"active" | "suspended" | "reset"; revoked:boolean; ownerSuspended:boolean; created:number;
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
  user:User; namespaces:Access[]; owner:User|null; services:User[]; devices:Device[]; sessions:Session[]; grants:ServiceGrant[]; at:number;
}
export interface Invitation { id:string; label:string; created:number; expires:number; bootstrap:boolean }
export interface Audit { id:string; at:number; actor:string; action:string; account:string|null; detail:string }
export interface Host {
  login:import("../oidc").LoginOptions;
  origin:string; backend:string; pool:number|null; version:string; connections:number; started:number;
  workers:boolean; plans:{name:string; quota:number}[]; defaultQuota:number; sessionSeconds:number; proxy:boolean;
}
export interface StorageSample {
  at:number;
  volume:{total:number; available:number}|null;
  database:
    | {kind:"sqlite"; version:string; bytes:number}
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

// This session is intentionally scoped to the current tab and document.
// No cookies or web storage, including for the operator's long-term key.
export class AdminApi {
  #session="";
  #idle=0;
  #expires=0;
  #timer?:ReturnType<typeof setTimeout>;
  constructor(private expired:()=>void) {}

  private touch() {
    clearTimeout(this.#timer);
    const ms=Math.min(this.#idle,this.#expires-Date.now());
    this.#timer=setTimeout(() => { this.clear(); this.expired(); },Math.max(0,ms));
  }
  private clear() {
    this.#session="";
    clearTimeout(this.#timer);
  }
  async login(key:string) {
    const data=await this.request<{session:string;idle:number;expires:number}>("/login","POST",undefined,key);
    this.#session=data.session;
    this.#idle=data.idle;
    this.#expires=data.expires;
    this.touch();
  }
  signOut() {
    const token=this.#session;
    this.clear();
    if (token) void fetch("/admin/api/session",{
      method:"DELETE",headers:{Authorization:"Bearer "+token},redirect:"error",credentials:"omit",keepalive:true,
    }).catch(()=>{});
  }
  async request<T>(path:string,method="GET",body?:unknown,loginKey?:string,signal?:AbortSignal):Promise<T> {
    const token=loginKey ?? this.#session;
    if (!token) throw new Error("Sign in to Sync admin.");
    const res=await fetch("/admin/api"+path,{
      method,signal,redirect:"error",cache:"no-store",credentials:"omit",
      headers:{Authorization:"Bearer "+token,...(body===undefined?{}:{"Content-Type":"application/json"})},
      body:body===undefined ? undefined : JSON.stringify(body),
    });
    if (!loginKey && token!==this.#session) throw new Error("The administrator session ended.");
    if (res.status===401 && !loginKey) { this.clear(); this.expired(); }
    if (loginKey && res.status===404) throw new Error("Administration is disabled on this server. Configure FSYNC_ADMIN_TOKEN_FILE and restart Drive.");
    if (!res.ok) {
      const data=await res.json().catch(()=>({}));
      throw new Error(data.error || "Request failed ("+res.status+"). Try again.");
    }
    if (!loginKey) this.touch();
    return res.status===204 ? (undefined as T) : await res.json() as T;
  }
}

export type Controls = {api:AdminApi; summary:Summary; refresh:()=>Promise<void>; inform:(message:string)=>void};
