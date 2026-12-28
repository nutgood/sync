<script lang="ts">
  import { UsersRound } from "@lucide/svelte";
  import { audienceLabel, paused } from "./serverAccess";
  import type { ServerAccess, ServerSharing } from "./types";
  import Button from "./ui/Button.svelte";

  let {sharing,owner,disabled,save,editing=$bindable(false)}:{
    sharing:ServerSharing; owner:boolean; disabled:boolean; editing?:boolean;
    save:(value:ServerAccess)=>void;
  }=$props();

  let draft=$state<ServerAccess>();
  let consent=$state(false);
  const next=$derived(draft ?? sharing.access);
  const changed=$derived(next!==sharing.access);
  $effect(()=>{
    editing=changed;
    return ()=>{ editing=false; };
  });
</script>

<section aria-label="Server sharing">
  <div class="heading">
    <UsersRound size={18}/>
    <strong>Everyone on this server</strong>
    <span class={{paused:paused(sharing)}}>{changed ? "Now · " : ""}{audienceLabel(sharing)}</span>
  </div>
  {#if paused(sharing)}
    <p>Sync Admin has paused this grant. It can take effect again if the sharing limit changes.</p>
  {/if}
  {#if sharing.can_manage && (sharing.limit!=="off" || sharing.access!=="off")}
    <select aria-label="Everyone on this server" {disabled} value={next}
      onchange={e=>{ draft=e.currentTarget.value as ServerAccess; consent=false; }}>
      <option value="off">Off · Individual access only</option>
      {#if sharing.limit!=="off" || sharing.access==="reader"}
        <option value="reader" disabled={sharing.limit==="off"}>Can view and download</option>
      {/if}
      {#if sharing.limit==="writer" || sharing.access==="writer"}
        <option value="writer" disabled={sharing.limit!=="writer"}>Can edit and delete</option>
      {/if}
    </select>
    {#if changed && next==="off"}
      <p>Individual grants and links will keep working. People keep copies they already downloaded. The original folder stays connected.</p>
    {:else}
      <p>This covers the whole space and its history. Individual permissions take priority. Folders shared as separate spaces keep their own rules.</p>
      {#if next==="writer"}
        <p class="warning">Edits and deletions also change the original files on disk or in the bucket.</p>
      {/if}
      {#if changed}
        <label><input type="checkbox" bind:checked={consent} {disabled}/>Include all current and future users of this server.</label>
      {/if}
    {/if}
    {#if changed}
      <div class="actions">
        <Button {disabled} onclick={()=>{ draft=undefined; consent=false; }}>Cancel</Button>
        <Button class={next==="off"?"red":"primary"} disabled={disabled || (next!=="off" && !consent)}
          onclick={()=>save(next)}>{next==="off" ? "Stop sharing with everyone" : "Share with everyone"}</Button>
      </div>
    {/if}
  {:else if owner && sharing.limit==="off" && sharing.access==="off"}
    <p>To share this import with everyone, allow server sharing in Sync Admin under the owner’s storage settings.</p>
  {:else if owner}
    <p>Use a device with your primary key to change sharing for this space.</p>
  {:else if sharing.access!=="off"}
    <p>Includes current and future users. If you have an individual permission, it takes priority.</p>
  {/if}
</section>

<style>
  section { display:grid; gap:10px; padding-top:16px; border-top:1px solid var(--line); font-size:14px }
  .heading,.actions,label { display:flex; align-items:center; gap:8px }
  .heading span { margin-left:auto; color:var(--muted); font-size:13px }
  .actions { justify-content:flex-end; flex-wrap:wrap }
  select { width:100%; min-width:0 }
  input { flex:none; width:16px; height:16px; margin:0 }
  p { margin:0; color:var(--muted); font-size:13px }
  .warning,.heading .paused { color:#995115 }
</style>
