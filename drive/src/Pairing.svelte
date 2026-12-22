<script lang="ts">
  import { MonitorSmartphone, ShieldCheck } from "@lucide/svelte";
  import Button from "./ui/Button.svelte";
  import type { PairKey, PairRequest } from "./types";

  let { req, disabled, act }: {
    req: PairRequest; disabled: boolean; act: (r: PairRequest, key?: PairKey) => void;
  } = $props();
  const drive = $derived(req.clientId === "drive-web" && req.namespace === "org.fsync.drive"
    && req.requestedKey === "primary");
  let confirmed = $state(false);
  let selected = $state<PairKey>();
  let full = $state(false);
  const key = $derived(drive ? "primary" : selected ?? req.preselect);
  const extraConsent = $derived(!drive && key === "primary");
</script>

<section class="vertical pairing" aria-label="Pairing request">
  <div class="inline"><MonitorSmartphone size={17}/><b><bdi>{req.deviceLabel || req.clientId}</bdi></b></div>
  {#if drive}
    <p>Pairing this browser gives it your primary key, including access to your files and device settings.</p>
  {:else}
    <dl>
      <dt>Client ID</dt><dd><bdi>{req.clientId}</bdi></dd>
      <dt>Namespace</dt><dd><bdi>{req.namespace}</bdi></dd>
    </dl>
    {#if req.requestedKey === "primary"}
      <label>App access
        <select {disabled} value={key} onchange={e => {
          selected = e.currentTarget.value as PairKey;
          full = false;
          confirmed = false;
        }}>
          <option value="own">App’s own data</option>
          <option value="primary">Full account access</option>
        </select>
      </label>
    {/if}
    {#if extraConsent}
      <p class="notice">The primary key lets this app read your Drive, manage devices and access other apps’ data. A namespace does not limit this permission.</p>
      <label><input type="checkbox" bind:checked={full} {disabled}/>Give this app my primary key</label>
    {:else}
      <p>This app gets a separate key for its own data. It can’t open your existing Drive files with that key.</p>
    {/if}
  {/if}
  <div class="pair-values">
    <div>Pairing code<strong>{req.code}</strong></div>
    <div>Fingerprint<strong>{req.fingerprint}</strong></div>
  </div>
  <label><input type="checkbox" bind:checked={confirmed} {disabled}/>Both values match my other device</label>
  <div class="button-group">
    <Button icon={ShieldCheck} class="primary" disabled={disabled || !confirmed || (extraConsent && !full)} onclick={() => act(req,key)}>Approve device</Button>
    <Button {disabled} onclick={() => act(req)}>Decline</Button>
  </div>
</section>

<style>
  .pairing { overflow-wrap: anywhere; }
  :global(.pairing) + .pairing { border-top: 1px solid var(--line); padding-top: 16px; }
  dl { display: grid; grid-template-columns: auto 1fr; gap: 5px 14px; margin: 0; font-size: 14px; }
  dt { color: var(--muted); }
  dd { margin: 0; min-width: 0; font-family: ui-monospace, monospace; }
</style>
