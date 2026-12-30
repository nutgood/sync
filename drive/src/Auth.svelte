<script lang="ts">
  import { restoreText } from "./recovery";
  import { onDestroy, onMount } from "svelte";
  import { AccountRefused, abandonSignIn, announceCallbackWindow, configuration, connectInWindow, connectWindow, discardGrant, finishSignIn, inSignInWindow, nativeReturn, redirectToProvider, type ServerConfig } from "./oidc";
  import { observeOpen, openSessions } from "./tabs";
  import { browserLock, type BrowserLock } from "./store";
  import { ArrowLeft, ArrowRight, Server, Eye, EyeOff, KeyRound, MonitorSmartphone, ShieldCheck } from "@lucide/svelte";
  import AuthFrame from "./ui/AuthFrame.svelte";
  import RemovedDevice from "./RemovedDevice.svelte";
  import Button from "./ui/Button.svelte";
  import RecoverySetup from "./RecoverySetup.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import ReloadDrive from "./ReloadDrive.svelte";
  import { Bridge, WorkerStartError, message } from "./bridge";
  import type { Phase, OidcGrant } from "./types";

  let {invite = $bindable(),chooseAccount,join,notice,rejoin,retryAttach,onReady,onOpen,takeHandoff}: {
    invite:string; chooseAccount:boolean; join:string | null; notice:string;
    takeHandoff:()=>URL|null;
    rejoin?:string;
    retryAttach?:string;
    onOpen?:(id?:string)=>void;
    onReady:(client:Bridge,user:string,phase:Extract<Phase,{phase:"ready"}>,provider?:string,emailUnverified?:boolean) => Promise<void>;
  } = $props();
  let options=$state.raw<ServerConfig>();
  let provider=$derived(options?.oidc);
  let oidc=$state.raw<OidcGrant>();
  let protection=$state<BrowserLock>("new");
  let extra=$state(false);
  const known=$derived(protection==="password" || protection==="legacy");
  const prompt=$derived(known || extra);
  let repeat=$state("");
  let loading=$state(true);
  let returned=$state(false);
  let appCallback=$state.raw<ReturnType<typeof nativeReturn>>();
  let popup=$state.raw<AbortController>();
  const setup = $derived(!!invite);
  const showSetup=$derived(options?.local || provider?.registration==="invite");
  let phase = $state.raw<Phase>();
  const backup = $derived(phase?.phase === "backup" ? phase : undefined);
  let username = $state("");
  let password = $state("");
  let visible = $state(false);
  let label = $state("");
  let recovering = $state(false);
  let key = $state("");
  let settingUp = $state(false);
  // Keep a possibly unused invitation only in this component until the
  // user signs in, returns to setup, or leaves the page.
  let retryInvite = $state("");
  let url = $state("");
  let busy = $state(false);
  let stale = $state(false);
  let error = $state("");
  let check = $state(false);
  let client = $state.raw<Bridge | null>(null);
  let handingOff = false;
  let attempt = 0;
  onDestroy(() => {
    popup?.abort();
    if (!handingOff) {
      client?.stop();
      if (oidc) discardGrant(oidc);
    }
  });
  async function prepare(grant:OidcGrant) {
    try { protection=await browserLock(options!.salt,grant.replica); }
    catch(e) { discardGrant(grant); throw e; }
    extra=protection==="password" || grant.requestPassword===true;
    invite=retryInvite=repeat=password="";
    username=grant.username;
    oidc=grant;
    if (!prompt) {
      busy=false;
      await action("login");
    }
  }
  // The provider's response, until this page starts to redeem it. Its code
  // works once, so a failure before that point must not lose it.
  let callback=$state.raw<URL|null>(null);
  let askAgain=false;
  async function load(first=false) {
    error="";
    loading=true;
    const url=callback;
    let redirecting=false;
    try {
      if (url?.pathname==="/drive/oidc/connect") {
        callback=null;
        await connectWindow(url.hash.slice(1));
        // location.replace returns before the browser starts navigating.
        // No configuration is loaded in this window until the callback.
        redirecting=true;
        return;
      }
      if (first && url) await announceCallbackWindow();
      options=await configuration();
      callback=null;
      if (url) {
        if (options.oidc && (appCallback=nativeReturn(url.searchParams,options.oidc.issuer))) return;
        const result=await finishSignIn(url.searchParams);
        if (result) {
          // Back to sign in should still offer a choice after a full redirect.
          askAgain=result.fresh;
          await prepare(result.grant);
        } else returned=true;
      }
    } catch(e){ error=message(e); askAgain||=e instanceof AccountRefused; }
    finally { loading=redirecting; }
  }
  onMount(()=>{
    callback=takeHandoff();
    const returning=!!callback;
    void load(true);
    if (returning || !onOpen) return;
    // Don't replace an invitation, password, or in-progress sign-in. After a
    // deliberate sign-out, only rejoin the same account on a fresh sign-in.
    let listening=true;
    const idle=()=>listening && !busy && !client && !oidc && !invite &&
      !error && !settingUp && !username && !password && !extra && !handingOff;
    const stop=observeOpen(async resumed=>{
      if (!idle()) return;
      // Only a fresh tab that failed to attach to this specific worker
      // can retry on a reload. An expired or cancelled handoff stays locked.
      if (resumed) {
        if (retryAttach===resumed) onOpen?.(resumed);
        return;
      }
      // The invitation may be for another account than the one just opened.
      if (join) return;
      if (!rejoin) {
        if (!notice) onOpen?.();
        return;
      }
      const profiles=await Promise.allSettled((await openSessions()).map(id=>Bridge.describe(id)));
      for (const profile of profiles) {
        if (profile.status==="fulfilled" && profile.value.account===rejoin && idle()) {
          onOpen?.(profile.value.id);
          return;
        }
      }
    });
    return ()=>{ listening=false; stop?.(); };
  });
  async function startProvider() {
    error=password="";
    busy=true;
    // A new setup link can admit the account that was refused without one.
    const prompt=chooseAccount ? "choose" : askAgain && !invite ? "retry" : undefined;
    try {
      if (join) {
        popup=new AbortController();
        await prepare({...await connectInWindow(popup.signal,!!prompt),requestPassword:extra});
        askAgain=!!prompt;
      } else {
        await redirectToProvider(invite,undefined,extra,prompt);
      }
    } catch(e) {error=message(e);askAgain||=e instanceof AccountRefused;}
    finally {popup=undefined;busy=false;}
  }

  function back() {
    attempt++;
    client?.stop();
    client = null;
    phase = undefined;
    if (oidc) {discardGrant(oidc);oidc=undefined;username="";}
    key = repeat = password = error = "";
    protection="new";
    extra=false;
    recovering = busy = check = handingOff = false;
  }

  async function finish(b: Bridge, result: Phase, id: number) {
    if (b !== client || id !== attempt) return;
    phase = result;
    password = repeat = key = "";
    if (result.phase === "ready") {
      handingOff = true;
      try { await onReady(b,oidc?.username ?? username.trim().toLowerCase(),result,oidc?.provider,oidc?.emailUnverified); }
      catch (err) { handingOff = false; back(); error = message(err); }
    } else if (result.phase === "pairing") {
      await finish(b,await b.call("wait"),id);
    }
  }

  async function action(op: "login" | "beginPlaintext" | "beginPrimary" | "pair" | "recover" | "confirm" | "cancelPair", answers?: [number,string][]) {
    if (busy && op !== "cancelPair") return;
    if (op==="login" && oidc && !known && password!==repeat) {
      error="The browser passwords don’t match."; return;
    }
    const id = ++attempt;
    error = ""; busy = true;
    if (op === "login") {
      client?.stop();
      client = new Bridge();
      void navigator.storage?.persist?.().catch(() => {});
    }
    const b = client!;
    try {
      let result: Phase;
      if (op === "login") {
        const mobile = /Mobile|Android/.test(navigator.userAgent);
        const browser = /Firefox/.test(navigator.userAgent) ? "Firefox" :
          /Edg\//.test(navigator.userAgent) ? "Edge" : /Chrome/.test(navigator.userAgent) ? "Chrome" : "Browser";
        const submitted = invite;
        if (submitted) retryInvite = "";
        // The bridge outlives the form. Detach this listener as soon as
        // login settles so a live session never retains the setup link.
        const off = submitted ? b.on(e => {
          if (invite !== submitted) return;
          if (e.type === "registered") invite = "";
          if (e.type === "setupInterrupted") {
            retryInvite = submitted;
            invite = "";
          }
        }) : undefined;
        result = await b.call("login",{
          username:username.trim().toLowerCase(),password,oidc,invite:submitted || undefined,
          protection:oidc ? (extra ? "password":"automatic") : undefined,
          label:label.trim() || browser + (mobile ? " on mobile" : " on desktop"),
        }).finally(off);
        retryInvite = "";
      } else if (op === "confirm") result = await b.call("confirm",{answers:answers!});
      else if (op === "recover") result = await b.call("recover",{key:restoreText(key)});
      else if (op === "cancelPair") { result = await b.call("cancelPair"); recovering = true; }
      else if (op==="beginPlaintext" || op==="beginPrimary") result=await b.call(op);
      else result = await b.call("pair");
      await finish(b,result,id);
    } catch (err) {
      if (b !== client || id !== attempt) return;
      if (err instanceof WorkerStartError) { back(); stale = true; return; }
      if (op === "confirm") {
        try {
          const next = await b.call("begin");
          if (next.phase === "backup") { phase = next; check = false; }
          else back();
        } catch { back(); }
      } else if (op==="login" && oidc) {
        client?.stop(); client=null;
        password=repeat="";
        protection=await browserLock(options!.salt,oidc.replica).catch(()=>protection);
      } else if (op !== "recover") back();
      error = message(err);
    } finally {
      if (id === attempt) busy = false;
    }
  }

  function parseSetupLink() {
    try {
      const parsed = new URL(url.trim());
      if (parsed.origin !== location.origin || parsed.pathname !== "/" || !/^#setup=[0-9a-f]{64}$/.test(parsed.hash)) throw new Error();
      invite = parsed.hash.slice(7); url = ""; settingUp = false; error = "";
    } catch { error = "Enter a complete setup link for this host."; }
  }
</script>

{#snippet feedback()}
  {#if error}<div role="alert" class="notice error">{error}</div>{/if}
{/snippet}

{#snippet goBack()}
  <button type="button" class="text-button" onclick={back}><ArrowLeft size={15}/> Back to sign in</button>
{/snippet}

<svelte:window onpagehide={()=>{if (callback) abandonSignIn();}}/>
<AuthFrame>
  {#if loading}
    <p class="inline"><Spinner/>Connecting to Drive…</p>
  {:else if appCallback && !appCallback.href}
    <div class="symbol"><MonitorSmartphone/></div>
    <h1>Sign-in wasn’t completed</h1>
    <p>It was cancelled or declined by your provider. Close this window and try again in Drive for {appCallback.platform}.</p>
    <button type="button" class="text-button" onclick={()=>{appCallback=undefined;}}>Sign in here instead</button>
  {:else if appCallback}
    <div class="symbol"><MonitorSmartphone/></div>
    <h1>{appCallback.platform==="Mac" ? "Continue on your Mac" : "Return to Drive"}</h1>
    <p>Only open the app if you started signing in from Drive for {appCallback.platform} on this device.</p>
    <a class="button primary wide" href={appCallback.href} rel="noreferrer">Open Drive for {appCallback.platform}</a>
    <button type="button" class="text-button" onclick={()=>{appCallback=undefined;}}>Sign in here instead</button>
  {:else if returned}
    <h1>Return to Drive</h1><p>Go back to the original window to continue.</p>
  {:else if !options}
    <h1>Drive is unavailable</h1>
    {@render feedback()}
    <Button class="primary wide" onclick={()=>void load()}>Try again</Button>
    {#if callback && inSignInWindow()}<Button class="wide" onclick={()=>{callback=null;abandonSignIn();}}>Cancel sign-in</Button>{/if}
  {:else if stale}
    <ReloadDrive path={join ?? (invite ? "/#setup=" + encodeURIComponent(invite) : "/")}/>
  {:else if phase?.phase === "removed" && client}
    <RemovedDevice bridge={client} {back}/>
  {:else if phase?.phase==="storage"}
    <div class="symbol"><Server/></div>
    <h1>{phase.registered ? "Open your drive" : "Set up your drive"}</h1>
    <p>Your host stores My drive in a <strong>server-readable space</strong>. The operator and anyone
      with storage access can read its files, names and history.</p>
    {#if phase.plaintextLogin}
      <p>Continue as <strong><bdi>{username}</bdi></strong>. Encrypted spaces stay locked until you approve this browser.</p>
    {/if}
    {@render feedback()}
    <Button class="primary wide" disabled={busy} onclick={()=>void action(phase?.phase==="storage" && phase.plaintextLogin?"beginPlaintext":"beginPrimary")}>
      {#if busy}<Spinner/>{:else}Open server-readable drive <ArrowRight size={17}/>{/if}
    </Button>
    {#if phase.plaintextLogin && (phase.registered || phase.encrypted)}
      <Button class="wide" icon={KeyRound} disabled={busy} onclick={()=>void action("beginPrimary")}>
        {phase.registered ? "Also unlock encrypted spaces" : "Create an encrypted drive instead"}
      </Button>
    {/if}
    {@render goBack()}
  {:else if backup}
    <div class="symbol"><KeyRound/></div>
    <h1>{check ? "Check your recovery key" : "Save your recovery key"}</h1>
    <RecoverySetup {backup} bind:check bind:error {busy} submit={answers=>void action("confirm",answers)}
      protection={oidc?"Signing in with your provider":"Your password"}/>
  {:else if phase?.phase === "pairing"}
    <div class="symbol"><MonitorSmartphone/></div><h1>Approve this browser</h1>
    <p>On a trusted device, open Drive and choose <strong>Devices</strong>. Only approve if both values match.</p>
    <div class="pair-values">
      <div>Pairing code<strong>{phase.code}</strong></div>
      <div>Fingerprint<strong>{phase.fingerprint}</strong></div>
    </div>
    <p class="inline"><Spinner size={16}/>Waiting for approval…</p>
    {@render feedback()}
    <Button onclick={() => void action("cancelPair")}>Use recovery key instead</Button>
    <p>Switching to recovery cancels pairing here. Decline the old request on your other device or let it expire.</p>
    {@render goBack()}
  {:else if phase?.phase === "newDevice"}
    <div class="symbol">{#if recovering}<KeyRound/>{:else}<ShieldCheck/>{/if}</div>
    <h1>{recovering ? "Use your recovery key" : "Unlock this browser"}</h1>
    {#if recovering}
      <form onsubmit={e => {e.preventDefault(); void action("recover");}}>
        <p>Use the key you saved when you created your drive. Other devices will stay signed in. Review them under Devices once you’re in.</p>
        <label>Recovery key<textarea spellcheck="false" autocomplete="off" rows={3} bind:value={key} required placeholder="Paste your key or the entire saved file"></textarea></label>
        {@render feedback()}
        <Button type="submit" class="primary wide" disabled={busy}>{#if busy}<Spinner/>{:else}Recover access{/if}</Button>
        <button type="button" class="text-button" onclick={() => {recovering = false; key = error = "";}} disabled={busy}>Use another device instead</button>
      </form>
    {:else}
      <p>You’re signed in as <strong><bdi>{username}</bdi></strong>{oidc?.emailUnverified?" (unverified email)":""}. To decrypt your files, approve this browser on a device you trust or use your recovery key.</p>
      {@render feedback()}
      <Button icon={MonitorSmartphone} class="primary wide" disabled={busy} onclick={() => void action("pair")}>Pair with another device</Button>
      <Button icon={KeyRound} class="wide" disabled={busy} onclick={() => recovering = true}>Use recovery key</Button>
      {@render goBack()}
    {/if}
  {:else if phase?.phase === "ready"}
    <p class="inline"><Spinner/>Verifying your drive…</p>
  {:else if oidc && !prompt}
    <div class="symbol"><ShieldCheck/></div>
    <h1>Opening Drive</h1>
    <p>Signed in as <strong><bdi>{oidc.username}</bdi></strong> through <bdi>{oidc.provider}</bdi>.</p>
    {#if busy}
      <p class="inline"><Spinner/>Unlocking this browser…</p>
    {:else}
      {@render feedback()}
      <Button class="primary wide" onclick={()=>void action("login")}>Try again</Button>
      {#if protection==="new"}
        <button class="text-button" type="button" onclick={()=>{extra=true;error="";}}>Use a browser password</button>
      {/if}
      {@render goBack()}
    {/if}
  {:else if oidc}
    <div class="symbol"><ShieldCheck/></div>
    <h1>{known?"Unlock this browser":"Protect this browser"}</h1>
    <p>Signed in as <strong><bdi>{oidc.username}</bdi></strong>{oidc.emailUnverified?" (unverified email)":""} through <bdi>{oidc.provider}</bdi>.</p>
    <p>{known ? "Enter the password for the encrypted copy on this browser." : "Choose a separate password for this browser. You’ll need it after signing in with your provider."} It stays on this device.</p>
    <form onsubmit={e=>{e.preventDefault();void action("login");}}>
      <label>Browser password
        <input type="password" required minlength={known?1:12} maxlength={256} id="browser-password"
          autocomplete={known?"current-password":"new-password"} bind:value={password}
          placeholder={known?"Browser password":"At least 12 characters"}/>
      </label>
      {#if known}
        <label class="protection">
          <input type="checkbox" disabled={busy} bind:checked={extra}/>
          <span>Keep requiring a browser password
            <small>{extra ? "You’ll enter it each time you sign in here." : "After this unlock, provider sign-in alone will unlock Drive on this browser. Only use this on a trusted device."}</small>
          </span>
        </label>
      {:else}
        <label>Confirm browser password
          <input type="password" required minlength={12} maxlength={256} autocomplete="new-password" bind:value={repeat}/>
        </label>
        <details class="device-name">
          <summary>Name this browser <span>Optional</span></summary>
          <input aria-label="Device name" autocomplete="off" maxlength={32} placeholder="Example: Home laptop" bind:value={label}/>
        </details>
      {/if}
      {@render feedback()}
      <Button class="primary wide" type="submit" disabled={busy}>
        {#if busy}<Spinner/>{:else}{known?"Unlock Drive":"Continue"}<ArrowRight size={17}/>{/if}
      </Button>
    </form>
    {@render goBack()}
  {:else if popup}
    <h1>Continue signing in</h1>
    <p class="inline"><Spinner/>Finish signing in with {provider?.name} in the other window.</p>
    <Button onclick={()=>popup?.abort()}>Cancel</Button>
  {:else if settingUp}
    <h1>Set up an account</h1><p>Registration is by invitation. Paste the one-time setup link from your host.</p>
    <form onsubmit={e => {e.preventDefault(); parseSetupLink();}}>
      <label>Setup link<input type="password" autocomplete="off" bind:value={url} required/></label>
      {@render feedback()}
      <Button type="submit" class="primary wide">Continue</Button>
      <button class="text-button" type="button" onclick={() => {url = ""; settingUp = false; error = "";}}>Back to sign in</button>
    </form>
  {:else}
    <h1>{setup ? "Create your drive" : "Sign in to Drive"}</h1>
    <p>{join ? "Sign in to the account invited to this shared item." : setup ?
      provider?"Use your sign-in provider"+(options.local?" or choose a local username and password.":".") :
      "Choose a username and password for this server." : provider && !options.local ? "Use your "+provider.name+" account to access your files." : "Use your account on this server to access your files."}</p>
    {#if notice && !error}<div class="notice">{notice}</div>{/if}
    {#if provider}
      <Button class={options.local?"wide":"primary wide"} icon={ShieldCheck} disabled={busy} onclick={startProvider}>
        Continue with {provider.name}
      </Button>
      <label class="protection">
        <input type="checkbox" disabled={busy} bind:checked={extra}/>
        <span>Require a browser password
          <small>{extra?"Adds a separate password on this device.":"Drive remembers a key here. Add a password if you share this browser."}</small>
        </span>
      </label>
      {#if options.local}<div class="login-divider">or use a local account</div>{:else}{@render feedback()}{/if}
    {/if}
    {#if options.local}
    <form onsubmit={e => { e.preventDefault(); void action("login"); }}>
      <label>Username<input type="text" autocomplete="username" autocapitalize="none" autocorrect="off" bind:value={username} placeholder="Username"
        required minlength={3} maxlength={40} spellcheck="false" pattern={"[a-zA-Z0-9][a-zA-Z0-9_\\-]{2,39}"}
        title="Use 3–40 letters, numbers, underscores or hyphens. Start with a letter or number."/></label>
      <label for="password">Password</label>
      <span class="input-icon"><input id="password" type={visible ? "text" : "password"} required maxlength={256}
        autocomplete={setup ? "new-password" : "current-password"} bind:value={password}
        placeholder={setup ? "At least 12 characters" : "Password"} minlength={setup ? 12 : 1}/>
        <IconButton label={visible ? "Hide password" : "Show password"} onclick={() => visible = !visible}>
          {#if visible}<EyeOff size={18}/>{:else}<Eye size={18}/>{/if}
        </IconButton>
      </span>
      <details class="device-name">
        <summary>Name this browser <span>Optional</span></summary>
        <input aria-label="Device name" autocomplete="off" maxlength={32} placeholder="Example: Home laptop" bind:value={label}/>
      </details>
      {@render feedback()}
      <Button class="primary wide" type="submit" disabled={busy}>
        {#if busy}<Spinner/>{:else}{setup ? "Create account" : "Sign in"} <ArrowRight size={17}/>{/if}
      </Button>
    </form>
    {/if}
    {#if showSetup}
      <button type="button" class="text-button login-switch" disabled={busy} onclick={() => {
        if (setup) invite = "";
        else if (retryInvite) { invite = retryInvite; retryInvite = ""; }
        else settingUp = true;
        password = error = "";
      }}>{setup ? "Sign in to an existing account" : retryInvite ? "Return to setup" : "Use a setup link"}</button>
    {/if}
  {/if}
</AuthFrame>

<style>
  .protection { display:flex; flex-direction:row; gap:10px; align-items:start; line-height:1.4; cursor:pointer; font-size:14px; font-weight:550 }
  .protection input { width:16px; height:16px; margin:2px 0; flex:none; accent-color:var(--blue) }
  .protection small { display:block; font-weight:400; font-size:12px; line-height:1.5; color:var(--muted); margin-top:3px }
  .login-divider { display:flex; gap:12px; align-items:center; color:var(--muted); font-size:12px }
  .login-divider::before,.login-divider::after { content:""; flex:1; height:1px; background:var(--line) }
</style>
