<script lang="ts">
  import {ArrowUpRight} from "@lucide/svelte";
  import {decodeKey,displayKey,keyTarget} from "./records";
  import type {Lab} from "./lab.svelte";
  let {lab,table,binary}:{lab:Lab;table:string;binary:string}=$props();
  let t=$derived(lab.shown!.tables);
  let parts=$derived(decodeKey(t[table],binary));
</script>

{#each Object.entries(parts) as [name,value]}
  {const jump=$derived(keyTarget(name,value,t))}
  <div class="part">
    <span>{name}</span>
    <code title={value}>{displayKey(value,6)}</code>
    {#if jump&&jump.table!==table}
      <button class="text-btn" onclick={()=>jump&&lab.inspect(jump.table,jump.key)} title={"Open "+jump.table+" row"}>{jump.table}<ArrowUpRight size={11}/></button>
    {/if}
  </div>
{/each}
<code class="raw">{binary}</code>

<style>
  .part{display:flex;align-items:center;gap:6px;font:11px/1.5 var(--mono);padding:4px 0;overflow-wrap:anywhere;color:#5d6582}
  .part span{margin-right:auto}
  .part code{color:#343c56}
  .part button{font:500 11px var(--mono)}
  .raw{display:block;font-size:11px;overflow-wrap:anywhere;margin:6px 0 9px;color:var(--secondary)}
</style>
