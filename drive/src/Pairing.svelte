<script lang="ts">
  import { MonitorSmartphone, ShieldCheck } from "@lucide/svelte";
  import Button from "./ui/Button.svelte";
  import type { PairRequest } from "./types";

  let { req, disabled, act }: {
    req: PairRequest; disabled: boolean; act: (r: PairRequest, yes: boolean) => void;
  } = $props();
  let confirmed = $state(false);
</script>

<div class="vertical">
  <div class="inline"><MonitorSmartphone size={17}/><b><bdi>{req.label}</bdi></b></div>
  <div class="pair-values">
    <div>Pairing code<strong>{req.code}</strong></div>
    <div>Fingerprint<strong>{req.fingerprint}</strong></div>
  </div>
  <label><input type="checkbox" bind:checked={confirmed} {disabled}/>Both values match my other device</label>
  <div class="button-group">
    <Button icon={ShieldCheck} class="primary" disabled={disabled || !confirmed} onclick={() => act(req,true)}>Approve device</Button>
    <Button {disabled} onclick={() => act(req,false)}>Decline</Button>
  </div>
</div>
