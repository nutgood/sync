<script lang="ts">
  import { ArrowDownToLine, CloudUpload, LockKeyhole, ChevronRight } from "@lucide/svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { readable } from "./common";
  import type { Transfers } from "./transfers";
  import type { SyncStatus } from "./types";
  import type { OfflineSave } from "./offline-saves.svelte";

  type Progress = {done:number; total:number};
  let { job, saves, cancelSave, file, uploadEncrypted, privateTransfers, queued, progress, download, saving, status, traffic, paused, details }: {
    job:string; saves:OfflineSave[]; cancelSave:(save:OfflineSave)=>void; file:string; uploadEncrypted:boolean; privateTransfers:boolean; queued:number; progress:Progress; download:Progress; saving:boolean;
    status:SyncStatus | null; traffic:Transfers; paused:boolean; details?:()=>void;
  } = $props();
  const uploading = $derived(Boolean(status?.online && status.pending && status.bytes &&
    !status.blocked && ((!status.updateRequired.length && !status.waitingForMemory?.length && !status.documentErrors?.length && !status.storageFull) || traffic.uploading) && !paused && details));
  // Avoid flashing a second panel for tiny transfers.
  let showNetwork = $state(false);
  $effect(() => {
    if (!uploading) { showNetwork = false; return; }
    const timeout=setTimeout(()=>showNetwork=true,600);
    return ()=>clearTimeout(timeout);
  });
</script>

{#snippet amount(p:Progress, label:string, note:string)}
  <div class="info">
    <span>{label}</span>
    {#if p.total > 0}
      <span>{readable(Math.min(p.done,p.total))} / {readable(p.total)}</span>
    {:else if note}<span>{note}</span>{/if}
  </div>
  {#if p.total > 0}
    <progress aria-label={label} value={p.done} max={p.total}></progress>
  {/if}
{/snippet}

{#if job || queued || saves.length || (showNetwork && uploading)}
  <aside class={["tray",{transfer:!!job || !!queued}]} aria-label="File transfers">
    {#if queued}
      <div class="task">
        <div class="line" role="status">
          {#if uploadEncrypted}<LockKeyhole size={16}/>{:else}<CloudUpload size={16}/>{/if}<strong class="single-line">{file || "Reading selection…"}</strong>
          {#if queued>1}<small>+{queued-1} queued</small>{/if}
        </div>
        {@render amount(progress,progress.total && progress.done>=progress.total ? "Saving locally" : uploadEncrypted ? "Encrypting on device" : "Preparing on device","")}
        {#if traffic.uploading && !(showNetwork && uploading)}
          <div class="info">
            <span>{privateTransfers ? "Uploading encrypted data" : "Uploading data"}</span>
            <span>{traffic.upRate ? readable(traffic.upRate)+"/s" : "Measuring…"}</span>
          </div>
        {/if}
      </div>
    {/if}
    {#if job}
      <div class="task">
        <div class="line" role="status">
          {#if saving}<ArrowDownToLine size={17}/>{:else}<Spinner/>{/if}
          <strong class="single-line">{job}</strong>
        </div>
        {#if saving}
          {@render amount(download, traffic.downRate ? readable(traffic.downRate)+"/s" : "Saving to device", download.done ? readable(download.done) : "Preparing…")}
        {/if}
      </div>
    {/if}
    {#each saves as save (save.space + "/" + save.node)}
      <div class="task">
        <div class="line">
          <Spinner/>
          <span class="single-line grow" role="status">{save.cancelled ? "Cancelling" : "Saving offline"} · <bdi>{save.name}</bdi></span>
          {#if save.first}
            <button type="button" class="cancel" disabled={save.cancelled} aria-label={"Cancel offline copy of " + save.name}
              onclick={() => cancelSave(save)}>Cancel</button>
          {/if}
        </div>
      </div>
    {/each}
    {#if showNetwork && uploading && status && details}
      <button type="button" class="task network" onclick={details} aria-label="Show upload progress">
        <span class="line"><CloudUpload size={17}/><strong>{traffic.uploading?"Uploading":traffic.delay||"Sync queued"}</strong><ChevronRight size={16}/></span>
        <span class="info">
          <span>{readable(status.bytes)} remaining</span>
          {#if traffic.upRate}<span>{readable(traffic.upRate)}/s</span>
          {:else if traffic.uploading}<span>Measuring…</span>{/if}
        </span>
      </button>
    {/if}
  </aside>
{/if}

<style>
  .tray {
    position:fixed; z-index:22; bottom:24px; right:24px; width:min(354px,calc(100vw - 36px));
    background:#1b2946; color:#fff; box-shadow:0 6px 30px #14244a26; border-radius:14px;
    overflow:hidden; font-size:13px; font-variant-numeric:tabular-nums;
  }
  .task { padding:15px 18px; display:block; width:100%; text-align:left; color:inherit }
  .task+.task { border-top:1px solid #ffffff25 }
  .cancel { color:#a9ccff; font-weight:600; padding:4px 6px; margin:-4px -6px; border-radius:6px }
  .cancel:hover:enabled,.cancel:focus-visible { background:#263959 }
  .cancel:disabled { opacity:.6 }
  .network { border-radius:0 }
  .network:hover,.network:focus-visible { background:#263959 }
  .line,.info { display:flex; align-items:center; gap:10px; min-width:0 }
  .line strong { flex:1; font-weight:550 }
  small { font-size:12px; white-space:nowrap; color:#dae4ff }
  .line :global(svg) { flex:none; color:#a9ccff }
  .info { color:#d1def8; font-size:12px; justify-content:space-between; margin-top:8px }
  progress { width:100%; display:block; margin:9px 0 0; height:5px; accent-color:#8bbaff }
  progress::-webkit-progress-value { background:#8bbaff }
  @media(max-width:650px) { .tray { right:18px; bottom:calc(15px + env(safe-area-inset-bottom)) } }
</style>
