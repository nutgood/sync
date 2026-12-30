import { directRequest, identityURL } from "./endpoint";
import type { OidcGrant } from "./types";

export interface LoginOptions {
  local:boolean;
  oidc:{name:string; issuer:string; syncClients:number; registration:"invite"|"open"}|null;
}
export interface ServerConfig extends LoginOptions {salt:string}
type Pending = {state:string; browser:string; channel?:string; requestPassword?:boolean; fresh?:boolean; chooseAccount?:boolean};
type Result = {grant:OidcGrant} | {error:string; refused?:boolean};
// Drive did not accept the provider's account. Ask for another one until a
// sign-in succeeds, even if the next attempt is cancelled.
export class AccountRefused extends Error {}
class UnknownField extends Error {}
const storageKey="drive.oidc.pending";
const apps=[
  {platform:"Mac", marker:"drive-mac-v1.", scheme:"org.fsync.drive.mac"},
  {platform:"iOS", marker:"drive-ios-v1.", scheme:"org.fsync.drive.ios"},
] as const;

async function request<T>(path:string,data?:unknown) {
  const res=await fetch(identityURL+path,{
    ...directRequest,method:data?"POST":"GET",signal:AbortSignal.timeout(35_000),
    headers:data?{"Content-Type":"application/json"}:{},body:data?JSON.stringify(data):undefined,
  }).catch(()=>{ throw new Error("Couldn’t contact Drive. Check your connection and try again."); });
  if (!res.ok) {
    const Failure=path==="oidc/finish" && res.status===403 ? AccountRefused : res.status===422 ? UnknownField : Error;
    const unavailable="Sign-in is unavailable. Try again later.";
    if (!res.headers.get("Content-Type")?.startsWith("text/plain")) throw new Error(unavailable);
    throw new Failure((await res.text()).slice(0,200).trim() || unavailable);
  }
  return await res.json() as T;
}

export function configuration() { return request<ServerConfig>("config"); }

// The native process retains the per-request browser binding. Only a known
// marker can offer a fixed callback. Never pass the binding or a Drive
// grant to an application URL handler.
// Without a code there is nothing to hand over. Send the user back instead.
export function nativeReturn(params:URLSearchParams, issuer:string):{platform:string;href?:string}|undefined {
  const declined=params.has("error");
  if (sessionStorage.getItem(storageKey)!==null || params.getAll("state").length!==1 ||
      params.getAll("code").length!==(declined?0:1) || params.getAll("error").length>1 ||
      params.getAll("iss").length>1 || (params.has("iss") && params.get("iss")!==issuer)) return;
  const state=params.get("state")!;
  const app=apps.find(a=>state.startsWith(a.marker));
  if (!app || state.length===app.marker.length || state.length>1024+app.marker.length) return;
  if (declined) return {platform:app.platform};
  const code=params.get("code");
  if (!code || code.length>8192) return;
  const url=new URL(app.scheme+"://login/callback");
  url.searchParams.set("state",state);
  url.searchParams.set("code",code);
  if (params.has("iss")) url.searchParams.set("iss",issuer);
  return {href:url.href,platform:app.platform};
}

// A fresh sign-in lets the user pick another account. Otherwise a provider
// with an open session can silently return the one Drive just refused.
export async function redirectToProvider(invite?:string,channel?:string,requestPassword=false,
  prompt?:"choose"|"retry") {
  const fresh=!!prompt;
  const start=(fresh?:true)=>request<Pending & {url:string}>("oidc/start",{invite:invite||undefined,fresh});
  const {url,state,browser}=await start(fresh||undefined).catch(e=>{
    // A split deployment can serve this page before its API is updated.
    if (fresh && e instanceof UnknownField) return start();
    throw e;
  });
  const target=new URL(url);
  if (fresh && !target.searchParams.has("prompt")) target.searchParams.set("prompt","login");
  if (!["http:","https:"].includes(target.protocol) || !state || target.searchParams.get("state")!==state) {
    throw new Error("Invalid sign-in provider configuration.");
  }
  // The binding lives only across this one navigation. Do not store an
  // invitation, join URL, provider token, password or Drive login grant.
  sessionStorage.setItem(storageKey,JSON.stringify({state,browser,channel,requestPassword,fresh,chooseAccount:prompt==="choose"}));
  location.replace(target.href);
}

function deliver(channel:string,result:Result) {
  const sender=new BroadcastChannel("drive.oidc."+channel);
  sender.postMessage(result);
  sender.close();
  window.close();
}

export async function connectWindow(target:string) {
  const [,channel,fresh]=/^([a-f0-9]{64})(:fresh)?$/.exec(target) ?? [];
  if (!channel) throw new Error("Start sign-in from Drive.");
  window.opener=null;
  try { await redirectToProvider(undefined,channel,false,fresh?"retry":undefined); }
  catch (e) { deliver(channel,{error:e instanceof Error?e.message:"Couldn’t reach the provider."}); throw e; }
}

// Only an explicit switch survives pasting a new setup link. Keep this
// choice with the short-lived redirect state, out of the callback URL.
export function pendingAccountChoice(params:URLSearchParams) {
  try {
    const pending:Pending|null=JSON.parse(sessionStorage.getItem(storageKey)??"null");
    return pending?.chooseAccount===true && pending.state===params.get("state");
  } catch { return false; }
}

// True in the separate window that signs in on behalf of an open tab.
export function inSignInWindow() {
  const saved=sessionStorage.getItem(storageKey);
  return !!saved && !!(JSON.parse(saved) as Pending).channel;
}

// The browser can close a popup before it delivers a pagehide message.
// Hold a Web Lock while the callback document lives. Its name is visible
// to other tabs, so it must be independent of the private grant channel.
export async function announceCallbackWindow() {
  const saved=sessionStorage.getItem(storageKey);
  const channel=saved && (JSON.parse(saved) as Pending).channel;
  if (!channel) return;
  const key="drive.oidc.window."+crypto.randomUUID();
  await new Promise<void>(ready=>{
    void navigator.locks.request(key,()=>{
      const notice=new BroadcastChannel("drive.oidc.watch."+channel);
      notice.postMessage(key);
      notice.close();
      ready();
      // Navigation, closing the window or losing the renderer releases it.
      return new Promise<void>(()=>{});
    }).catch(()=>ready());
  });
}

// Tell the original tab when this window gives up on the provider's response.
export function abandonSignIn() {
  if (!inSignInWindow()) return;
  const {channel}:Pending=JSON.parse(sessionStorage.getItem(storageKey)!);
  sessionStorage.removeItem(storageKey);
  deliver(channel!,{error:"Sign-in was cancelled. Try again."});
}

export async function finishSignIn(params:URLSearchParams):Promise<{grant:OidcGrant;fresh:boolean}|null> {
  const saved=sessionStorage.getItem(storageKey);
  sessionStorage.removeItem(storageKey);
  if (!saved) throw new Error("This sign-in has expired. Start again in the same tab.");
  const {state,browser,channel,requestPassword,fresh}:Pending=JSON.parse(saved);
  try {
    if (params.getAll("state").length!==1 || params.get("state")!==state || params.getAll("iss").length>1) {
      throw new Error("This response doesn’t match your sign-in. Please start again.");
    }
    if (params.has("error") || params.getAll("code").length!==1) {
      throw new Error("Sign-in was cancelled or declined by your provider.");
    }
    const grant=await request<OidcGrant>("oidc/finish",{code:params.get("code"),state,browser,iss:params.get("iss")});
    grant.expires=Date.now()+grant.lifetime-5000;
    grant.requestPassword=requestPassword===true;
    if (!channel) return {grant,fresh:fresh===true};
    deliver(channel,{grant});
    return null;
  } catch(e) {
    if (!channel) throw fresh && e instanceof Error?new AccountRefused(e.message):e;
    deliver(channel,{error:e instanceof Error?e.message:"Couldn’t complete sign-in.",refused:e instanceof AccountRefused});
    return null;
  }
}

// Keep the original page and worker alive when renewing a grant or opening
// an encrypted invitation. Only the receiving tab knows this random name.
// COOP on the callback deliberately severs cross-origin window references.
export function connectInWindow(signal:AbortSignal,fresh=false):Promise<OidcGrant> {
  return new Promise((resolve,reject)=>{
    const channel=Array.from(crypto.getRandomValues(new Uint8Array(32)),b=>b.toString(16).padStart(2,"0")).join("");
    const receiver=new BroadcastChannel("drive.oidc."+channel);
    // Use a separate channel so an older Drive tab never treats this
    // notice as a grant. COOP can sever window.opener at the provider.
    const notice=new BroadcastChannel("drive.oidc.watch."+channel);
    const watching=new AbortController();
    let timer=setTimeout(cancel,5*60_000);
    notice.onmessage=({data:key})=>{
      if (typeof key!=="string" || !key.startsWith("drive.oidc.window.")) return;
      notice.close();
      void navigator.locks.request(key,{signal:watching.signal},()=>{
        // A normal result sent just before closing may still be in transit.
        clearTimeout(timer);
        timer=setTimeout(cancel,1000);
      }).catch(()=>{});
    };
    function stopWatching() {
      signal.removeEventListener("abort",cancel);
      watching.abort();
      notice.close();
      clearTimeout(timer);
    }
    function close() {
      stopWatching();
      receiver.close();
    }
    function cancel() {
      stopWatching();
      // The other window can still finish. Revoke a grant nobody will use.
      receiver.onmessage=(event:MessageEvent<Result>)=>{
        receiver.close();
        if ("grant" in event.data) discardGrant(event.data.grant);
      };
      setTimeout(()=>receiver.close(),6*60_000);
      reject(new Error("Sign-in was cancelled or expired. Try again."));
    }
    signal.addEventListener("abort",cancel,{once:true});
    receiver.onmessage=(event:MessageEvent<Result>)=>{
      close();
      if ("error" in event.data) reject(new (event.data.refused?AccountRefused:Error)(event.data.error));
      else resolve(event.data.grant);
    };
    if (!window.open("/drive/oidc/connect#"+channel+(fresh?":fresh":""),"_blank","popup,width=620,height=760")) {
      close();
      reject(new Error("Allow pop-ups for this site to finish signing in."));
    }
  });
}

export function discardGrant(grant:OidcGrant) {
  void fetch(identityURL+"logout",{...directRequest,method:"POST",keepalive:true,
    headers:{"Content-Type":"application/json"},body:JSON.stringify({token:grant.token})}).catch(()=>{});
}
