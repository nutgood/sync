<script lang="ts">
  import { HardDrive, RefreshCw } from "@lucide/svelte";
  import { readable } from "../common";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { reason,type LibraryClient } from "./client";
  import type { Usage } from "./types";

  let {client}:{client:LibraryClient}=$props();
  let usage=$state.raw<Usage>();
  let error=$state("");
  let loading=$state(false);
  let revision=$state(0);
  $effect(()=>{
    void revision;
    let active=true;
    loading=true;
    error="";
    void client.request({op:"usage"},"usage").then(result=>{
      if(active)usage=result.usage;
    }).catch(e=>{if(active)error=reason(e);}).finally(()=>{if(active)loading=false;});
    return ()=>{active=false;};
  });
</script>

<section aria-label="Storage" aria-busy={loading}>
  <div class="heading">
    <HardDrive size={17}/><strong>Storage</strong>
    {#if loading}<Spinner size={15}/>{/if}
    <IconButton label="Refresh storage" disabled={loading} onclick={()=>revision++}><RefreshCw size={15}/></IconButton>
  </div>
  {#if error}<div class="notice error" role="alert">{error}</div>
  {:else if usage}
    {const u=$derived(usage)}
    <dl>
      <div><dt>{u.files.toLocaleString()} {u.files===1?"file":"files"}</dt><dd>{readable(u.bytes)}</dd></div>
      <div><dt>Version history</dt><dd>{readable(u.historyBytes)}{#if u.maxHistoryBytes!==null} of {readable(u.maxHistoryBytes)}{/if}</dd></div>
      <div><dt>Trash · {u.trashItems.toLocaleString()} {u.trashItems===1?"item":"items"}</dt><dd>{readable(u.trashBytes)}</dd></div>
      <div><dt>Reserved for uploads</dt><dd>{readable(u.stagedBytes)} of {readable(u.maxStagedBytes)}</dd></div>
    </dl>
    <small>Files and copies are counted at their original size. The disk has {readable(u.availableBytes)} free{#if u.minFreeBytes}, including {readable(u.minFreeBytes)} reserved for other uses{/if}.</small>
    {#if u.pendingFiles || u.deferred || u.availableBytes<=u.minFreeBytes}
      <div class="attention" role="status">
        {#if u.availableBytes<=u.minFreeBytes}Free up disk space to continue uploads. {/if}
        {#if u.pendingFiles}{u.pendingFiles.toLocaleString()} {u.pendingFiles===1?"file still needs":"files still need"} a history copy. {/if}
        {#if u.deferred}Sync will retry {u.deferred} pending cleanup or recovery {u.deferred===1?"task":"tasks"}.{/if}
      </div>
    {/if}
  {/if}
</section>
<style>
  section {background:#f6f9fd; border:1px solid var(--line); border-radius:14px; padding:12px 16px 16px; min-width:0}
  .heading,dl div {display:flex; align-items:center; gap:9px}
  .heading {color:var(--ink);font-size:14px}
  .heading strong {flex:1}
  dl {display:grid; gap:8px; margin:9px 0 12px}
  dl div {justify-content:space-between; font-size:13px}
  dt,small {color:var(--muted)}
  dd {font-variant-numeric:tabular-nums; font-weight:550; text-align:right; margin:0}
  small {display:block; font-size:12px; line-height:1.5; border-top:1px solid var(--line); padding-top:10px}
  .attention {color:#874d06; font-size:13px; margin-top:10px}
</style>
