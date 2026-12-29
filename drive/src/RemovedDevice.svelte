<script lang="ts">
  import { onMount } from "svelte";
  import { ArrowLeft, MonitorSmartphone } from "@lucide/svelte";
  import type { Bridge } from "./bridge";
  import { date, saveBlob } from "./common";
  import { DialogTask } from "./dialogTask.svelte";
  import type { Draft, Pending } from "./types";
  import { load as loadModule } from "./release";
  import PendingExport from "./PendingExport.svelte";
  import Button from "./ui/Button.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let {bridge,back}: {bridge:Bridge; back:()=>void} = $props();
  const task = new DialogTask();
  let pending = $state.raw<Pending[]>();
  let drafts = $state.raw<Draft[]>();
  let confirming = $state(false);
  const load = () => task.run(async () => {
    [pending,drafts] = await Promise.all([bridge.call("pending"),bridge.call("drafts")]);
  });
  function download(draft:Draft) {
    return task.run(async () => {
      const {readDraft}=await loadModule(()=>import("./office/recovery"));
      const local=await readDraft(bridge,draft);
      if(!local || local.meta.revision!==draft.revision) throw Error("This draft changed. Reopen local recovery.");
      saveBlob(local.blob,draft.name);
    });
  }
  onMount(() => { void load(); });

  async function clear() {
    if (!pending || !drafts) return;
    if ((pending.length || drafts.length) && !confirming) { confirming = true; return; }
    await task.run(async () => {
      await bridge.call("forgetRemoved");
      back();
    });
  }
</script>

<div class="symbol"><MonitorSmartphone/></div>
<h1>This browser was removed</h1>
<p>To pair again, clear the old copy and sign in. You’ll need a trusted device or your recovery key.</p>
{#if !pending || !drafts}
  {#if task.busy}<p class="inline"><Spinner size={16}/>Checking local changes…</p>
  {:else}<Button onclick={load}>Retry local recovery</Button>{/if}
{:else if confirming}
  <p class="notice error">Clearing this browser permanently discards its unsynced changes and local drafts. Check your exported files before continuing.</p>
  <div class="button-group">
    <Button disabled={task.busy} onclick={() => confirming = false}>Keep local data</Button>
    <Button class="danger" disabled={task.busy} onclick={clear}>Discard and clear</Button>
  </div>
{:else}
  {#if pending.length}
    <p class="notice">There are unsynced changes on this browser. Export any files you want to keep before clearing local data.</p>
    <section aria-label="Unsynced changes">
      {#each pending as p (p.space + p.intent)}
        <div class="activity-row">
          <bdi>{p.label}</bdi>
          <PendingExport {bridge} {task} {p}/>
        </div>
      {/each}
    </section>
  {/if}
  {#if drafts.length}
    <p class="notice">These Office drafts are stored only in this browser. Download any you want to keep.</p>
    <section aria-label="Office drafts">
      {#each drafts as draft (draft.revision)}
        <div class="activity-row">
          <bdi>{draft.name}<br/><small>{date(draft.time,true)}</small></bdi>
          <Button class="small" disabled={task.busy} onclick={()=>download(draft)}>Download draft</Button>
        </div>
      {/each}
    </section>
  {:else if !pending.length}
    <p class="notice">No pending changes. Clearing this browser’s local data leaves synced files on the server.</p>
  {/if}
  <Button class="wide danger" disabled={task.busy} onclick={clear}>Clear removed device data</Button>
{/if}
{#if task.error}<div class="notice error" role="alert">{task.error}</div>{/if}
{#if !task.busy}
  <button type="button" class="text-button" onclick={back}><ArrowLeft size={15}/> Back to sign in</button>
{/if}

<style>
  section { max-height:28dvh; overflow:auto }
  bdi { font-size:14px; min-width:0; overflow-wrap:anywhere }
</style>
