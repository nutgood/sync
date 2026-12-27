<script lang="ts">
  import { ArrowLeft,ArrowUpRight,BookOpen,FileKey,KeyRound,LockKeyhole } from "@lucide/svelte";
  import {brief} from "./model";
  import type {AccessRow,Wrap,ParentCopy} from "./security";
  import {useDictionary} from "./guide/dictionary";
  import Source from "./Source.svelte";
  let {rules,epochs,name,open}:{
    rules:AccessRow[]; epochs:AccessRow[]; name:(id:string)=>string; open:(row:AccessRow)=>void
  }=$props();
  const define=useDictionary();
  let chosen=$state<number>();
  let selected=$derived(epochs.find(r=>r.fields.epoch===chosen)??epochs[epochs.length-1]);
  let period=$derived(selected.fields);
  let bridge=$derived(period.history==="bridge");
  let extra=$derived(rules.flatMap(r=>(r.fields.granted??[]).filter(c=>c.epoch===period.epoch).map(c=>({row:r,...c}))));
</script>

{#snippet copies(wraps:Wrap[],parent:ParentCopy|undefined,count=0)}
  <div class="row">
    {#each wraps as w}
      <span class="recipient">
        <KeyRound size={14}/>{name(w.member)} · For key <code title={w.key_id}>{brief(w.key_id,8)}</code> · Generation {w.generation} · {w.wrapped_bytes} bytes
      </span>
    {/each}
    {#if parent}
      <span class="recipient">
        <KeyRound size={14}/>Via the parent folder · For key <code title={parent.key_id}>{brief(parent.key_id,8)}</code> · {parent.wrapped_bytes} bytes
      </span>
    {/if}
    {#if count>wraps.length}<span class="hint">Showing {wraps.length} of {count} direct copies.</span>{/if}
    {#if !parent&&!count}<span class="hint">No copies in this record.</span>{/if}
  </div>
{/snippet}

<section class="periods">
  <div class="row between">
    <h3>Who got the key for epoch {period.epoch}?</h3>
    <button class="text-btn" onclick={()=>open(selected)}>Open the record <ArrowUpRight size={13}/></button>
  </div>
  <p>Each new space key starts a period called an epoch. Select an epoch to see who got a protected copy of its key. Sync calls each copy a wrap.</p>
  <div class="timeline" role="group" aria-label="Space keys by epoch">
    {#each epochs as record}
      {#if record.fields.history!=="first"}
        <span class="join">
          {#if record.fields.history==="bridge"}<LockKeyhole size={14}/>Needs a bridge key
          {:else}<ArrowLeft size={16}/>Opens earlier key{/if}
        </span>
      {/if}
      <button aria-pressed={selected===record} onclick={()=>chosen=record.fields.epoch}>
        <FileKey size={16}/>Epoch {record.fields.epoch}
      </button>
    {/each}
  </div>
  <div class="copies">
    <h4>Copies at the start of this epoch</h4>
    {@render copies(period.wraps??[],period.parent_copy,period.wrap_count)}
    {#if bridge}
      <h4>Who got the bridge key?</h4>
      <p>Only earlier members got the extra key that opens the previous space key. New members can read the current files without that extra key.</p>
      {@render copies(period.bridge_wraps??[],period.bridge_parent,period.bridge_count)}
    {:else}
      <p>{period.history==="wrap"?"This key also opens a protected copy of the previous space key. The previous key cannot open this one.":"This was the first space key."}</p>
    {/if}
    {#if extra.length}
      <h4>Copies for new members</h4>
      <div class="row">
        {#each extra as copy}
          <button class="recipient" onclick={()=>open(copy.row)}>
            {name(copy.row.fields.member!)} · {copy.type==="epoch"?"Space key":"Bridge key"} · {copy.wrapped_bytes} bytes <ArrowUpRight size={13}/>
          </button>
        {/each}
      </div>
    {/if}
  </div>
  {#if period.protected_bytes}
    <div class="secrets">
      <p>From this space key a device can make a key to open three more secrets. The sizes below count the bytes in the protected copies.</p>
      <div class="row">
        {#each [["Space tag key",period.protected_bytes.space_tag_key],["Reuse key",period.protected_bytes.reuse_key],["Mount key",period.protected_bytes.mount_key]] as part}
          <button class="text-btn" onclick={()=>define(String(part[0]))}><BookOpen size={12}/>{part[0]} · {part[1]} bytes</button>
        {/each}
      </div>
    </div>
  {/if}
  <div class="row">
    <button class="text-btn" onclick={()=>define(bridge?"History break":"History key")}>How does access to the past work?</button>
    <Source topic="wrapping" title="How a device protects a copy of a key"/>
  </div>
</section>

<style>
  .periods{display:grid;gap:12px;border:1px solid var(--border);border-radius:12px;padding:16px}
  p{font-size:12.5px;line-height:1.55;color:var(--secondary);margin:0;max-width:100ch}
  h4{margin:0;font-size:13px}
  .timeline,.timeline button,.join,.recipient{display:flex;align-items:center;gap:7px;font-size:12px}
  .timeline{overflow:auto;padding:3px 1px 6px}
  .timeline button{padding:10px 14px;color:var(--primary);border:1px solid #d9d6f5;border-radius:8px;font-weight:580;white-space:nowrap}
  .timeline button[aria-pressed=true]{background:#6650df;color:#fff;border-color:#6650df}
  .join{text-align:center;justify-content:center;flex-direction:column;padding:0 7px;color:#5e647e;gap:2px;white-space:nowrap;font-size:11px}
  .copies,.secrets{display:grid;gap:10px}
  .secrets{border-top:1px solid var(--border);padding-top:13px}
  .recipient{flex-wrap:wrap;background:#f0eeff;color:#524894;padding:8px;border-radius:7px;line-height:1.45;overflow-wrap:anywhere}
</style>
