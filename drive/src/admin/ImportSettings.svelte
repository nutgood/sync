<script module lang="ts">
  import type { ImportReview, ServerAccess, ServerSharing } from "../types";

  export type Source = {id:string; name:string; pool:string};
  export type Selected = {
    name:string; limit:ServerAccess; withdraw:string|null;
    review?:{state:ImportReview["state"]; items:number; reason:string|null}|null;
  };
  export type ImportChange =
    | {action:"attach"; source:string; limit:ServerAccess}
    | {action:"withdraw"; source:string}
    | {action:"sharing"; previous:ServerAccess; next:ServerAccess; access:ServerAccess};
</script>

<script lang="ts">
  import { FolderInput, UsersRound } from "@lucide/svelte";
  import { accessLabel, audienceLabel, limitLabel, paused } from "../serverAccess";
  import Button from "../ui/Button.svelte";

  let {sources,selected,sharing,busy,workers,submit}:{
    sources:Source[]; selected?:Selected|null; sharing?:ServerSharing;
    busy:boolean; workers:boolean; submit:(change:ImportChange)=>void;
  }=$props();
  let source=$state("");
  let limit=$state<ServerAccess>();
  const next=$derived(limit ?? sharing?.limit ?? "off");
  const resuming=$derived(sharing && paused(sharing) && !paused({access:sharing.access,limit:next}));
  const pausing=$derived(sharing && !paused(sharing) && paused({access:sharing.access,limit:next}));
  let confirmed=$state(false);

  function reviewLabel({state,items,reason}:NonNullable<Selected["review"]>) {
    if (state==="running") return "The owner’s check is running · "+items.toLocaleString()+" items so far"+(reason ? " · "+reason : "");
    if (state==="ready") return "The owner’s check found "+items.toLocaleString()+" items. They can approve the import.";
    if (state==="failed") return "The owner’s check failed. "+(reason ?? "");
    return "The owner’s check stopped before it finished.";
  }
</script>

{#snippet chooseLimit()}
  <label>Server sharing limit
    <select value={next} disabled={busy} onchange={e=>{limit=e.currentTarget.value as ServerAccess; confirmed=false;}}>
      {#each ["off","reader","writer"] as value}
        <option value={value}>{limitLabel[value as ServerAccess]}</option>
      {/each}
    </select>
  </label>
{/snippet}

{#if selected}
  <section aria-label="Imported folder">
    <div><FolderInput size={17}/><strong><bdi>{selected.name}</bdi></strong></div>
    {#if sharing}
      <div><UsersRound size={17}/>Everyone on this server <strong class="role">{audienceLabel(sharing)}</strong></div>
      {@render chooseLimit()}
      {#if resuming}
        <label class="confirm">
          <input type="checkbox" bind:checked={confirmed} disabled={busy}/>
          Restore the owner’s grant to all current and future users immediately ({accessLabel[sharing.access]}).
        </label>
      {:else if pausing}
        <small>This pauses the entire grant. The owner can choose a lower permission in Drive. Individual permissions stay in effect.</small>
      {:else if paused(sharing)}
        <small>The owner’s grant ({accessLabel[sharing.access]}) is paused. Raising the limit can restore it.</small>
      {:else}
        <small>The owner chooses who can view or edit in Drive. Raising this limit alone gives nobody new access.</small>
      {/if}
      {#if next!==sharing.limit}
        <Button disabled={busy || (resuming && !confirmed)} onclick={()=>submit({action:"sharing",previous:sharing!.limit,next,access:sharing!.access})}>Save sharing limit</Button>
      {/if}
    {:else}
      <small>{limitLabel[selected.limit]} · The owner approves the import in Drive under External files. Sharing stays off until the owner turns it on.</small>
      {#if selected.review}
        <small>{reviewLabel(selected.review)}</small>
      {/if}
      {#if selected.withdraw}
        <Button disabled={busy} onclick={()=>submit({action:"withdraw",source:selected!.withdraw!})}>Withdraw offer</Button>
      {/if}
    {/if}
  </section>
{:else if sources.length}
  <section aria-label="Import a folder">
    <div><FolderInput size={17}/><strong>Import a folder</strong></div>
    <label>Folder or bucket
      <select bind:value={source} disabled={busy}>
        <option value="">Choose a source</option>
        {#each sources as item (item.id)}
          <option value={item.id}>{item.name} · {item.id}</option>
        {/each}
      </select>
    </label>
    {#if source}
      {@render chooseLimit()}
      <small>Use a new, empty space. After the owner approves the import in Drive, edits and deletions sync both ways. Only the owner can grant access to everyone on this server.</small>
      <Button class="primary" disabled={busy || !workers || !sources.some(s=>s.id===source)} onclick={()=>submit({action:"attach",source,limit:next})}>Offer import to owner</Button>
      {#if !workers}<small>Enable background workers to import files.</small>{/if}
    {/if}
  </section>
{/if}

<style>
  section { display:grid; min-width:0; gap:12px; padding:15px; border:1px solid var(--line); border-radius:13px }
  div,.confirm { display:flex; align-items:center; gap:8px }
  .role { margin-left:auto }
  div :global(svg) { flex-shrink:0; color:var(--blue) }
  label { display:grid; min-width:0; gap:6px; font-size:13px }
  select { width:100%; min-width:0 }
  small { font-size:13px; color:var(--muted); line-height:1.5 }
  .confirm { align-items:flex-start; color:#87510f; line-height:1.5 }
  input { flex:none; margin:2px 0; width:16px; height:16px }
  section :global(.button) { justify-self:start }
</style>
