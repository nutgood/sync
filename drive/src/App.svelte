<script lang="ts">
  import "./drive.css";
  import { announceOpen, observeOpen, openSessions, sessionLeases, waitForTabs } from "./tabs";
  import { onMount, untrack } from "svelte";
  import { arriving, discard, leave, reloadWindow, type Arrival, type Handoff } from "./reload";
  import { ShieldAlert } from "@lucide/svelte";
  import Auth from "./Auth.svelte";
  import { AccountRefused, connectInWindow, pendingAccountChoice } from "./oidc";
  import AuthFrame from "./ui/AuthFrame.svelte";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import Modal from "./ui/Modal.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import Files from "./Files.svelte";
  import LinkUnavailable from "./LinkUnavailable.svelte";
  import ReloadDrive from "./ReloadDrive.svelte";
  import { Bridge, WorkerStartError, message } from "./bridge";
  import { saveBlob } from "./common";
  import { load, OutdatedError, reload, warnBeforeLeaving } from "./release";
  import { provideDraft, type Draft, type ReadDraft } from "./draft";
  import type { Phase } from "./types";
  import type { Session } from "./session";

  const secure = isSecureContext && !!globalThis.crypto?.subtle && !!navigator.locks && !!globalThis.WebAssembly;
  const url = new URL(location.href);
  // Do not retain setup tokens or link secrets in the URL or history.
  if (url.hash || url.pathname !== "/" || url.search) history.replaceState(null,"","/");
  let handoff = url.pathname==="/drive/oidc/callback" || url.pathname==="/drive/oidc/connect" ? new URL(url.href) : null;
  function takeHandoff() { const value=handoff; handoff=null; return value; }
  let invite = $state(url.pathname === "/" ? new URLSearchParams(url.hash.slice(1)).get("setup") ?? "" : "");
  let link = url.pathname.startsWith("/link/") ? url.href : null;
  const viewing = !!link;
  let separate = $state(url.searchParams.has("signin") ||
    (url.pathname==="/drive/oidc/callback" && pendingAccountChoice(url.searchParams)));
  let choices = $state.raw<Awaited<ReturnType<typeof Bridge.describe>>[]>([]);
  let join = $state(url.pathname.startsWith("/join/") ? url.href : null);
  url.hash = url.search = "";
  let resumePass:Handoff|undefined;
  let unclaimed:Arrival|undefined;
  let waiting = $state.raw<AbortController>();
  let unreachable = $state.raw<{retry:()=>void; cancel:()=>void}>();
  let hidden = false;
  let restoring = $state(untrack(()=>secure && !separate && !viewing && !invite && !handoff));
  let bridge: Bridge | null = null;
  let session = $state.raw<Session | null>(null);
  let notice = $state("");
  let rejoin = $state<string>();
  let retryAttach = $state<string>();
  let viewerError = $state("");
  let retryLink = $state("");
  let locking = $state(false);
  let refresh = $state(false);
  let password = $state("");
  let renewing = $state(false);
  let popup:AbortController | undefined;
  let otherAccount = false;
  let failure = $state("");
  let rescued = $state.raw<Draft | null>(null);
  let discarding = $state(false);
  let draft: ReadDraft | undefined;
  provideDraft(read => {
    draft = read;
    return () => { if (draft === read) draft = undefined; };
  });

  function reset(text = "", previous?:string) {
    rejoin = previous;
    retryAttach = undefined;
    discard(resumePass);
    resumePass=undefined;
    leave("drive");
    popup?.abort();
    popup = undefined;
    renewing = false;
    bridge?.stop();
    bridge = null;
    // Keep an invitation that no session has taken. Its secret is no longer
    // in the address bar.
    notice = text;
    choices = [];
    session = null;
    if (viewing && text) viewerError = text;
    locking = false;
    refresh = false;
    password = "";
    failure = "";
  }

  async function signOut() {
    if (!session || locking) return;
    locking = true;
    discard(resumePass);
    resumePass=undefined;
    leave("drive");
    const account = session.account;
    try { await session.bridge.signOut(); reset("", account); }
    catch { reset("This browser is locked. The host could not confirm sign-out, so its session may remain until expiry."); }
  }

  async function ready(client: Bridge, username: string, phase: Extract<Phase,{phase:"ready"}>, provider?:string, emailUnverified?:boolean) {
    const home = await client.call("home");
    resumePass=await client.handoff();
    await client.publish();
    bridge = client;
    session = {bridge:client,home,username,provider,emailUnverified,account:phase.account,viewer:false,link:null,join};
    join = null;
  }

  async function signedIn(...args:Parameters<typeof ready>) {
    await ready(...args);
    // The account choice applies only until this sign-in succeeds.
    separate = false;
    announceOpen();
  }

  async function waitForUpdate(client:Bridge, pass:Arrival) {
    if (!pass.session) return;
    const leases=await sessionLeases(pass.session);
    if (!leases.length || hidden) return;
    // A release can change the worker URL. If this worker already owns
    // the open session, resume normally. Otherwise the old worker still
    // owns the database. Do not consume this tab's one-use handoff yet.
    try { await client.call("describe"); return; }
    catch (err) { if (err instanceof WorkerStartError || hidden) throw err; }
    const controller=new AbortController();
    waiting=controller;
    const until=pass.leftAt+reloadWindow;
    const timer=setTimeout(()=>controller.abort(),Math.max(0,until-Date.now()));
    try {
      await waitForTabs(leases,controller.signal);
      controller.signal.throwIfAborted();
    } finally {
      clearTimeout(timer);
      waiting=undefined;
    }
  }

  // The server or the worker script is unavailable, perhaps for a moment.
  // Keep the pass for the rest of its 90 seconds and let the user try again.
  async function retryLater(pass:Arrival) {
    let stop:(()=>void)|undefined;
    let timer:ReturnType<typeof setTimeout>|undefined;
    try {
      await new Promise<void>((retry,cancel)=>{
        const end=()=>cancel(new Error("Reload expired."));
        unreachable={retry,cancel:end};
        timer=setTimeout(end,Math.max(0,pass.leftAt+reloadWindow-Date.now()));
        // Another tab of the same session got through.
        stop=observeOpen(resumed=>{ if (resumed && resumed===pass.session) retry(); });
      });
    } finally {
      clearTimeout(timer);
      stop?.();
      unreachable=undefined;
    }
  }

  async function reopen(pass:Arrival) {
    for (;;) {
      const client=new Bridge({session:pass.session});
      // Join the worker before leaving it. It may still hold this device open.
      const previous=bridge;
      bridge=client;
      unclaimed=pass;
      const off=client.on(e=>{ if (e.type==="claimed") unclaimed=undefined; });
      try {
        await waitForUpdate(client,pass);
        await client.connected;
        if (hidden) return;
        if (Date.now()>=pass.leftAt+reloadWindow) throw new Error("Reload expired.");
        const result=await client.call("resume",{handoff:pass});
        if (!("retry" in result)) return {client,active:result};
        pass=unclaimed={...pass,...result.retry};
      } catch (err) {
        if (hidden || !unclaimed || !(err instanceof WorkerStartError)) throw err;
      } finally { off(); previous?.stop(); }
      await retryLater(pass);
    }
  }

  async function openBrowser(pass?:Arrival, selected?:string) {
    restoring=true;
    choices=[];
    let attaching:string|undefined;
    try {
      const available = pass || selected ? [] : await openSessions();
      if (available.length>1) {
        const profiles=await Promise.allSettled(available.map(id=>Bridge.describe(id)));
        choices=profiles.flatMap(result=>result.status==="fulfilled"?[result.value]:[]);
        if (choices.length) return;
      }
      // A reload must only resume the account this particular tab had open.
      // A public link, setup invitation or provider callback always stays isolated.
      const id=selected ?? pass?.session ?? (!pass && available.length===1 ? available[0] : undefined);
      if (!id && !pass) return;
      let opened;
      if (pass) opened=await reopen(pass);
      else {
        const client=new Bridge({session:id});
        bridge=client;
        attaching=id;
        opened={client,active:await client.call("attach")};
        attaching=undefined;
      }
      if (!opened) return;
      const {client,active}=opened;
      await ready(client,active.display,active.phase,active.provider,active.emailUnverified);
      if (pass?.session) announceOpen(pass.session);
    } catch {
      if (hidden) return;
      discard(unclaimed);
      unclaimed=undefined;
      reset(pass ? "Sign in to reopen this drive. Your saved changes are still in this browser." :
        "Couldn’t connect to the open drive. Reload the other tab to check for an update.");
      retryAttach=attaching;
    } finally { restoring=false; }
  }

  async function view(secret: string) {
    const client = new Bridge({viewer:true});
    link = null;
    viewerError = retryLink = "";
    bridge = client;
    try {
      await client.call("link",{url:secret});
      const home = await client.call("home");
      session = {bridge:client,home,username:"",account:"",viewer:true,link:secret,join:null};
    } catch (e) {
      client.stop();
      retryLink = secret;
      if (!(e instanceof WorkerStartError)) viewerError = message(e);
    }
  }
  onMount(() => {
    const pass=arriving("drive");
    if (restoring) void openBrowser(pass);
    else discard(pass);
    if (link && secure) void view(link);
    function hide() {
      hidden=true;
      waiting?.abort();
      // A second refresh while waiting keeps the original deadline.
      if (unclaimed) leave("drive",unclaimed,unclaimed.leftAt);
      else if (session && !session.viewer && !refresh && !locking) leave("drive",resumePass);
      else discard(resumePass);
      resumePass=undefined;
      bridge?.stop();
    }
    function restore(e: PageTransitionEvent) { if (e.persisted) reload(session?.link); }
    function capture() {
      const token = new URLSearchParams(location.hash.slice(1)).get("setup");
      if (!token) return;
      history.replaceState(null,"","/");
      if (!bridge && !rescued) invite = token;
    }
    addEventListener("hashchange",capture);
    addEventListener("pagehide",hide);
    addEventListener("pageshow",restore);
    return () => {
      removeEventListener("hashchange",capture);
      removeEventListener("pagehide",hide);
      removeEventListener("pageshow",restore);
      hide();
    };
  });
  $effect(() => session?.bridge.on(e => {
    if (e.type === "fatal" || e.type === "signedOut") {
      // Lock immediately on revocation, even when a draft needs saving.
      try {rescued = draft?.() ?? null;}
      catch {rescued = null;}
      exportError = "";
      discarding = false;
      // The URL was cleared on entry. Keep the link in this page only so a
      // viewer can start another worker without sharing the secret again.
      if (e.type === "fatal" && session?.viewer && session.link) retryLink = session.link;
      reset(e.message, e.type === "signedOut" ? session?.account : undefined);
    }
    if (e.type === "resumed" && session) {
      const current=session;
      if (e.username) session={...current,username:e.username,emailUnverified:e.emailUnverified};
      refresh = false;
      failure = password = "";
      popup?.abort();
      popup=undefined;
      renewing=false;
      void current.bridge.handoff().then(pass=>{
        if (session?.bridge===current.bridge) resumePass=pass;
        else discard(pass);
      }).catch(()=>{});
    }
    if (e.type === "reauth") {
      discard(resumePass);
      // The worker can reseal after successful interactive reauthentication.
      resumePass=undefined;
      refresh = true;
    }
  }));

  async function renew() {
    if (renewing || !session) return;
    renewing = true;
    const current=session;
    const controller=new AbortController();
    popup=controller;
    let received=false;
    try {
      const oidc=current.provider ? await connectInWindow(controller.signal,otherAccount) : undefined;
      if (popup!==controller) return;
      received=!!oidc;
      await current.bridge.call("renew",{password,oidc});
      otherAccount=false;
      // The worker notifies all tabs, including this one, on success.
    } catch (err) {
      // Ask the provider for another account after it returned the wrong one.
      otherAccount||=received || err instanceof AccountRefused;
      if(popup===controller) failure = message(err);
    }
    finally { if(popup===controller){popup=undefined;renewing = false; password = "";} }
  }
  function defer() {
    popup?.abort();
    popup=undefined;
    renewing=false;
    password = ""; failure = ""; refresh = false;
    void bridge?.call("defer").catch(() => {});
  }

  let exporting = $state(false);
  let exportError = $state("");
  async function downloadDraft() {
    if (!rescued || exporting) return;
    if ("blob" in rescued) {
      const copy=rescued;
      exporting=true;
      exportError="";
      try {
        const file=copy.changes ? await (await load(()=>import("./office/recovery"))).assemble(copy,copy.blob,copy.changes) : copy.blob;
        if(copy===rescued) saveBlob(file,copy.name);
      } catch(err) {
        // This tab has the only copy, so never suggest reloading it.
        exportError=err instanceof OutdatedError ? "Couldn’t prepare this copy. Keep this tab open and try again." : message(err);
      }
      finally { exporting=false; }
      return;
    }
    const name = rescued.name || "Draft.txt";
    saveBlob(new Blob([rescued.contents],{type:"text/plain"}),/\.txt$/i.test(name) ? name : name + ".txt");
  }
</script>

<svelte:window onbeforeunload={e => {if (rescued) warnBeforeLeaving(e);}}/>
{#if !secure}
  <AuthFrame><ShieldAlert size={28}/><h1>Use a secure connection</h1>
    <p>Open Drive in a current browser over HTTPS or on localhost. It needs Web Crypto, Web Locks and WebAssembly.</p>
  </AuthFrame>
{:else if rescued}
  <AuthFrame>
    <ShieldAlert size={28}/><h1>Save your draft</h1>
    <p class="notice" role="alert">{notice}</p>
    {#if "contents" in rescued}
      <p>Drive is locked. This draft is available only in this tab. Save a copy before leaving.</p>
      <label>Unsaved text<textarea readonly rows="7" value={rescued.contents}></textarea></label>
    {:else}
      <p>Drive is locked. Download a local copy of <bdi>{rescued.name}</bdi> before leaving.</p>
      {#if rescued.incomplete}<p>This copy includes the last completed draft. Edits in progress may be missing.</p>{/if}
    {/if}
    <div class="button-group">
      <Button class="primary" disabled={exporting} onclick={downloadDraft}>Download draft</Button>
      {#if "contents" in rescued}<CopyButton text={rescued.contents} label="Copy text"/>{/if}
    </div>
    {#if exportError}<p role="alert" class="notice error">{exportError}</p>{/if}
    {#if discarding}
      <p>Clear this copy and return to sign in?</p>
      <div class="button-group">
        <Button onclick={() => discarding = false}>Keep draft</Button>
        <Button class="danger" disabled={exporting} onclick={() => rescued = null}>Clear draft</Button>
      </div>
    {:else}
      <button class="text-button" onclick={() => discarding = true}>Return to sign in</button>
    {/if}
  </AuthFrame>
{:else if viewerError}
  <LinkUnavailable problem={viewerError} retry={retryLink ? () => view(retryLink) : undefined}/>
{:else if retryLink}
  <AuthFrame><ReloadDrive path={retryLink}/></AuthFrame>
{:else if waiting}
  <AuthFrame>
    <h1>Finish updating Drive</h1>
    <p>Save your work in the other Drive tabs for this account, then reload or close them. This tab will reopen automatically.</p>
    <div class="inline" role="status"><Spinner/>Waiting for the other tabs…</div>
    <p>After {reloadWindow/1000} seconds, you’ll need to sign in again.</p>
    <Button class="wide" onclick={()=>waiting?.abort()}>Return to sign in</Button>
  </AuthFrame>
{:else if unreachable}
  <AuthFrame>
    <h1>Can’t reach Drive</h1>
    <p>The server may be restarting. Your saved changes are still in this browser.</p>
    <Button class="primary wide" onclick={unreachable.retry}>Try again</Button>
    <p>After {reloadWindow/1000} seconds, you’ll need to sign in again.</p>
    <Button class="wide" onclick={unreachable.cancel}>Return to sign in</Button>
  </AuthFrame>
{:else if restoring}
  <AuthFrame><div class="inline"><Spinner/>Reopening Drive…</div></AuthFrame>
{:else if choices.length}
  <AuthFrame>
    <h1>Choose a drive</h1>
    <p>These accounts are open in other tabs.</p>
    {#each choices as choice (choice.id)}
      <button type="button" class="account-choice" onclick={()=>void openBrowser(undefined,choice.id)}>
        <strong><bdi>{choice.display}</bdi></strong>
        <small>{choice.provider ?? "Local account"}{choice.emailUnverified?" · Unverified email":""} · {choice.account.slice(0,10)}</small>
      </button>
    {/each}
    <button class="text-button" onclick={()=>{choices=[]; separate=true;}}>Use another account</button>
  </AuthFrame>
{:else if locking || (!session && viewing)}
  <AuthFrame><div class="inline"><Spinner/>{locking ? "Signing out…" : "Opening shared files…"}</div></AuthFrame>
{:else if session}
  <Files {session} onLock={signOut} onRenew={() => refresh = true}/>
  {#if refresh}
    <Modal title="Reconnect to Drive" onClose={defer} busy={renewing}>
      {#if session.provider}
        <p>Sign in to <strong>{session.provider}</strong> as <bdi>{session.username}</bdi> to continue syncing. Your work will stay open here.</p>
        {#if failure}<div role="alert" class="notice error">{failure}</div>{/if}
        {#if renewing}<p class="inline"><Spinner/>Waiting for sign-in in another window…</p>{/if}
        <div class="modal-actions">
          <Button onclick={defer}>{renewing?"Cancel":"Later"}</Button>
          <Button disabled={renewing} class="primary" onclick={renew}>Continue with {session.provider}</Button>
        </div>
      {:else}
      <p>Enter the password for <strong>{session.username}</strong> to continue syncing. This window will keep your work open.</p>
      <form onsubmit={e => {e.preventDefault(); void renew();}}>
        <label>Password<input type="password" autocomplete="current-password" required bind:value={password} data-focus/></label>
        {#if failure}<div role="alert" class="notice error">{failure}</div>{/if}
        <div class="modal-actions">
          <Button disabled={renewing} onclick={defer}>Later</Button>
          <Button disabled={renewing} type="submit" class="primary">Reconnect</Button>
        </div>
      </form>
      {/if}
    </Modal>
  {/if}
{:else}
  <Auth chooseAccount={separate} {takeHandoff} bind:invite {join} {notice} {rejoin} {retryAttach} onReady={signedIn}
    onOpen={separate ? undefined : id=>void openBrowser(undefined,id)}/>
{/if}

<style>
  .account-choice { display:grid; gap:4px; padding:14px 16px; text-align:left; border:1px solid var(--line);
    background:var(--surface,white); border-radius:12px; overflow-wrap:anywhere }
  .account-choice:hover { border-color:var(--blue); color:var(--blue) }
  .account-choice small { color:var(--muted) }
</style>
