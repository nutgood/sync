<script lang="ts">
  import { numberedGroups, recoveryFile, restoreText } from "./recovery";
  import { onDestroy } from "svelte";
  import { ArrowLeft, ArrowRight, Download, Eye, EyeOff, KeyRound, MonitorSmartphone, ShieldCheck } from "@lucide/svelte";
  import AuthFrame from "./ui/AuthFrame.svelte";
  import RemovedDevice from "./RemovedDevice.svelte";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import IconButton from "./ui/IconButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { saveBlob } from "./common";
  import ReloadDrive from "./ReloadDrive.svelte";
  import { Bridge, WorkerStartError, message } from "./bridge";
  import type { Phase } from "./types";

  let {invite = $bindable(),join,notice,onReady}: {
    invite:string; join:string | null; notice:string;
    onReady:(client:Bridge,user:string,phase:Extract<Phase,{phase:"ready"}>) => Promise<void>;
  } = $props();
  const setup = $derived(!!invite);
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
  onDestroy(() => { if (!handingOff) client?.stop(); });

  function back() {
    attempt++;
    client?.stop();
    client = null;
    phase = undefined;
    key = password = error = "";
    recovering = busy = check = handingOff = false;
  }

  async function finish(b: Bridge, result: Phase, id: number) {
    if (b !== client || id !== attempt) return;
    phase = result;
    password = key = "";
    if (result.phase === "ready") {
      handingOff = true;
      try { await onReady(b,username.trim().toLowerCase(),result); }
      catch (err) { handingOff = false; back(); error = message(err); }
    } else if (result.phase === "pairing") {
      await finish(b,await b.call("wait"),id);
    }
  }

  async function action(op: "login" | "pair" | "recover" | "confirm" | "cancelPair", answers?: [number,string][]) {
    if (busy && op !== "cancelPair") return;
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
          username:username.trim().toLowerCase(),password,invite:submitted || undefined,
          label:label.trim() || browser + (mobile ? " on mobile" : " on desktop"),
        }).finally(off);
        retryInvite = "";
      } else if (op === "confirm") result = await b.call("confirm",{answers:answers!});
      else if (op === "recover") result = await b.call("recover",{key:restoreText(key)});
      else if (op === "cancelPair") { result = await b.call("cancelPair"); recovering = true; }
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

<AuthFrame>
  {#if stale}
    <ReloadDrive path={join ?? (invite ? "/#setup=" + encodeURIComponent(invite) : "/")}/>
  {:else if phase?.phase === "removed" && client}
    <RemovedDevice bridge={client} {back}/>
  {:else if backup}
    <div class="symbol"><KeyRound/></div>
    <h1>{check ? "Check your recovery key" : "Save your recovery key"}</h1>
    {#if check}
      <p>Enter the two groups from your saved key. Group 1 is FSMK1.</p>
      <form onsubmit={e => {
        e.preventDefault();
        const data = new FormData(e.currentTarget);
        void action("confirm",backup!.groups.map(i => [i,String(data.get("group" + (i + 1)))]));
      }}>
        <div class="answer-row">
          {#each [...backup.groups].sort((a,b)=>a-b) as i (i)}
            <label>Group {i + 1}<input type="text" name={"group" + (i + 1)} autocomplete="off" spellcheck="false" required minlength={4}
              maxlength={4} autocapitalize="characters" placeholder="XXXX"/></label>
          {/each}
        </div>
        {@render feedback()}
        <Button type="submit" class="primary wide" disabled={busy}>
          {#if busy}<Spinner/>{:else}Open my drive <ArrowRight size={17}/>{/if}
        </Button>
        <button type="button" class="text-button" onclick={() => check = false} disabled={busy}>Show key again</button>
      </form>
    {:else}
      <p>Keep this key somewhere private, outside Drive. You’ll need it if you lose access to every signed-in device. Your password alone can’t decrypt your files.</p>
      <div class="recovery" role="group" aria-label="Recovery key">
        <div class="key-grid">
          {#each numberedGroups(backup.text) as group (group.number)}
            <span><small>Group {group.number}</small><code data-private>{group.value}</code></span>
          {/each}
        </div>
      </div>
      <div class="button-group">
        <Button icon={Download} onclick={() => saveBlob(new Blob([recoveryFile(backup!.text)],{type:"text/plain;charset=utf-8"}),"Drive recovery key.txt")}>Save key</Button>
        <CopyButton text={backup.text} label="Copy key"/>
      </div>
      {@render feedback()}
      <Button class="primary wide" onclick={() => { check = true; error = ""; }}>I saved my key <ArrowRight size={17}/></Button>
    {/if}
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
      <p>You’re signed in as <strong>{username}</strong>. To decrypt your files, approve this browser on a device you trust or use your recovery key.</p>
      {@render feedback()}
      <Button icon={MonitorSmartphone} class="primary wide" disabled={busy} onclick={() => void action("pair")}>Pair with another device</Button>
      <Button icon={KeyRound} class="wide" disabled={busy} onclick={() => recovering = true}>Use recovery key</Button>
      {@render goBack()}
    {/if}
  {:else if phase?.phase === "ready"}
    <p class="inline"><Spinner/>Verifying your drive…</p>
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
      "Choose a username and password for this server." : "Use your account on this server to access your files."}</p>
    {#if notice && !error}<div class="notice">{notice}</div>{/if}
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
      <button type="button" class="text-button login-switch" disabled={busy} onclick={() => {
        if (setup) invite = "";
        else if (retryInvite) { invite = retryInvite; retryInvite = ""; }
        else settingUp = true;
        password = error = "";
      }}>{setup ? "Sign in to an existing account" : retryInvite ? "Return to setup" : "Use a setup link"}</button>
    </form>
  {/if}
</AuthFrame>
