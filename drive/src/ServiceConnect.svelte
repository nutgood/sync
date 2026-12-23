<script lang="ts">
  import { syncOrigin } from "./endpoint";
  import { Check, Clipboard, FileKey2, ShieldCheck, Terminal, Upload } from "@lucide/svelte";
  import type { SheetProps } from "./content";
  import type { Id, ServiceRequest } from "./types";
  import type { DialogTask } from "./dialogTask.svelte";
  import Button from "./ui/Button.svelte";
  import IconButton from "./ui/IconButton.svelte";

  let {bridge, owner, back, connected, task}: Pick<SheetProps, "bridge"> & {
    owner: Id; back: () => void; connected: (id:Id) => Promise<void>; task: DialogTask;
  } = $props();
  const command = $derived("fsync-service --data ./service-data init --url " + syncOrigin + " --owner " + owner);
  let copied = $state(false);
  let file = $state<HTMLInputElement>();
  let request = "";
  let verified = $state.raw<ServiceRequest>();
  let label = $state("");
  let matched = $state(false);

  async function inspect(input:File) {
    if (input.size > 65536) throw new Error("Choose a service request smaller than 64 KB.");
    request = await input.text();
    verified = await bridge.call("inspectService", {request});
    label = verified.label;
    matched = false;
  }
  async function approve() {
    if (!verified || !matched || !label.trim()) return;
    const id = await bridge.call("registerService", {request, account:verified.id, label:label.trim()});
    await connected(id);
  }
</script>

{#if !verified}
  <div class="step"><span>1</span><h3>Generate keys on the service host</h3></div>
  <p>Run this with the <strong>fsync-service</strong> client. Keep the private <code>service-data</code> directory on that host.</p>
  <div class="command">
    <div class="bar"><Terminal size={15}/>Terminal
      <IconButton label="Copy setup command" disabled={task.busy} onclick={() => task.run(async () => {
        await navigator.clipboard.writeText(command); copied = true;
      })}>{#if copied}<Check size={16}/>{:else}<Clipboard size={16}/>{/if}</IconButton>
    </div>
    <code data-owner={owner}>{command}</code>
  </div>
  <div class="step"><span>2</span><h3>Bring back the public request</h3></div>
  <button class="upload" type="button" disabled={task.busy} onclick={() => file?.click()}>
    <Upload size={21}/><strong>Choose request file</strong><span>service-request.json · up to 64 KB</span>
  </button>
  <input hidden type="file" accept=".json,application/json" aria-label="Public service request" bind:this={file}
    onchange={event => {
      const input = event.currentTarget.files?.[0];
      event.currentTarget.value = "";
      if (input) void task.run(() => inspect(input));
    }}/>
  <p>Drive checks the signature and account details locally. You’ll choose which folders to share after connecting.</p>
  <div class="modal-actions"><Button disabled={task.busy} onclick={back}>Back</Button></div>
{:else}
  <div class="checked"><ShieldCheck size={21}/><strong>Signed request verified</strong></div>
  <form class="vertical" onsubmit={e => { e.preventDefault(); void task.run(approve); }}>
    <label>Service name<input bind:value={label} disabled={task.busy} maxlength="64" required autocomplete="off"/></label>
    <div class="step"><FileKey2 size={17}/><strong>Service account ID</strong></div>
    <code class="fingerprint">{verified.id.match(/.{1,8}/g)?.join(" ")}</code>
    <p>Compare the complete ID with the <strong>account</strong> value printed on the service host. A signed request alone can’t tell you who sent it.</p>
    <label><input type="checkbox" disabled={task.busy} bind:checked={matched}/>I verified the account ID on the service host</label>
    <div class="modal-actions">
      <Button disabled={task.busy} onclick={() => { verified = undefined; task.error = ""; }}>Back</Button>
      <Button type="submit" class="primary" disabled={task.busy || !matched || !label.trim()}>Approve service</Button>
    </div>
  </form>
{/if}

<style>
  .step, .bar, .checked { display:flex; gap:10px; align-items:center }
  .step span { display:grid; place-items:center; width:25px; height:25px; border-radius:50%; color:var(--blue); background:#e9efff; font-size:13px; font-weight:650 }
  .step + p { margin-top:-9px }
  .command { border-radius:12px; background:#172743; color:#edf4ff; padding:10px 15px 16px; font-size:12px }
  .bar { color:#bccce6; font-size:12px; margin-bottom:6px }
  .bar :global(button) { margin-left:auto; background:#ffffff15; color:white }
  .command code { white-space:pre-wrap; overflow-wrap:anywhere; line-height:1.65; user-select:all }
  .upload { display:grid; justify-items:center; gap:6px; padding:20px; border:1px dashed #95b2f0; border-radius:12px; background:#f5f8ff; color:var(--blue); font-size:14px }
  .upload:hover { background:#ebf1ff }
  .upload span { color:var(--muted); font-size:12px }
  .checked { padding:12px 14px; border-radius:11px; background:#e9f8f3; color:#067653; font-size:14px }
  .fingerprint { padding:14px; font-size:14px; word-spacing:5px; line-height:1.75; border-radius:12px; background:#f2f5fa; font-weight:600; text-align:center; user-select:all }
</style>
