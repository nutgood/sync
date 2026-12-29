<script lang="ts">
  import { onMount } from "svelte";
  import type { Phase } from "./types";
  import type { SheetProps } from "./content";
  import { message } from "./bridge";
  import Button from "./ui/Button.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import Modal from "./ui/Modal.svelte";
  import RecoverySetup from "./RecoverySetup.svelte";

  let {bridge,close,success,changed}:SheetProps = $props();
  let phase=$state.raw<Phase>();
  let busy=$state(false);
  let error=$state("");
  let check=$state(false);
  let active=true;
  let request=0;
  // Whether the latest attempt to cancel ended the request. After a failed
  // attempt the same request can still be approved.
  let cancelled:Promise<boolean>|undefined;

  onMount(()=>{
    void start();
    return ()=>{active=false;};
  });
  function done() {
    changed();
    if (!active) return;
    close();
    success("Encrypted spaces unlocked on this device.");
  }
  async function start() {
    const ticket=++request;
    busy=true;
    try {
      phase=await bridge.call("vaultSetup");
      if (phase.phase==="ready") {done(); return;}
      if (phase.phase==="pairing") {
        changed();
        busy=false;
        const result=await bridge.call("wait");
        if (await cancelled) return;
        if (result.phase==="ready" && request===ticket) done();
      }
    } catch (err) {
      if (await cancelled) return;
      if (ticket===request) {error=message(err); phase=undefined;changed();}
    } finally { if (ticket===request) busy=false; }
  }
  async function confirm(answers:[number,string][]) {
    busy=true;
    try {
      await bridge.call("confirm",{answers});
      done();
    } catch(err) {
      check=false;
      error=message(err);
      await start();
    } finally {busy=false;}
  }
  async function cancel() {
    busy=true;
    error="";
    const attempt=bridge.call("cancelPair");
    cancelled=attempt.then(()=>true,()=>false);
    try { await attempt; changed(); close(); }
    catch (err) { error=message(err); }
    finally {busy=false;}
  }
  const title=$derived(phase?.phase==="backup" ? check?"Check your recovery key":"Save your recovery key" : "Unlock encrypted spaces");
</script>

<Modal {title} onClose={close} {busy}>
  {#if phase?.phase==="backup"}
    <RecoverySetup backup={phase} bind:check bind:error {busy} submit={confirm} submitLabel="Finish setup"/>
  {:else if phase?.phase==="pairing"}
    <p>On a device with access to your encrypted spaces, open <strong>Devices</strong>. Approve this browser only if both values match.</p>
    <div class="pair-values">
      <div>Pairing code<strong>{phase.code}</strong></div>
      <div>Fingerprint<strong>{phase.fingerprint}</strong></div>
    </div>
    <p class="inline"><Spinner size={16}/>Waiting for approval…</p>
    <p>You can keep working in server-readable spaces while you wait.</p>
    {#if error}<div class="notice error" role="alert">{error}</div>{/if}
    <div class="button-group">
      <Button disabled={busy} onclick={()=>void cancel()}>Cancel request</Button>
      <Button disabled={busy} class="primary" onclick={close}>Keep working</Button>
    </div>
  {:else if error}
    <div class="notice error" role="alert">{error}</div>
    <Button class="primary" disabled={busy} onclick={()=>{error="";void start();}}>Try again</Button>
  {:else}
    <p class="inline"><Spinner/>Checking this device…</p>
  {/if}
</Modal>
