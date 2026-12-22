<script lang="ts">
  import { KeyRound } from "@lucide/svelte";
  import { display, type Cell, type Column } from "./api";
  import { kinds, type Field } from "./cells";

  let {column, value=$bindable(), original, disabled, defaults=false}:{
    column:Column; value:Field; original?:Cell; disabled:boolean; defaults?:boolean;
  }=$props();
  const locked=$derived(value.locked || disabled);
</script>

<div class="entry">
  <div><div class="inline title">{#if column.key}<KeyRound size={13}/>{/if}<bdi>{column.name}</bdi></div><small>{column.datatype || "ANY"}{column.required?" · required":""}</small></div>
  <select aria-label={"Type of "+column.name} bind:value={value.kind} disabled={locked}>
    {#each kinds as kind}
      {#if kind!=="DEFAULT" || defaults}<option value={kind}>{kind}</option>{/if}
    {/each}
  </select>
  {#if value.locked && original!==undefined}
    <span class="note">{display(original)} · Read only in this editor</span>
  {:else if value.kind==="DEFAULT" || value.kind==="NULL"}
    <span class="note">{value.kind==="DEFAULT"?"Use the column default":"Set to NULL"}</span>
  {:else}
    <textarea aria-label={"Value of "+column.name} rows={value.raw.includes("\n")?3:1} disabled={locked}
      spellcheck="false" placeholder={value.kind==="BLOB"?"Hexadecimal bytes":""} bind:value={value.raw}></textarea>
  {/if}
</div>
<style>
  .entry{display:grid;grid-template-columns:minmax(100px,1fr) 114px minmax(0,2.4fr);gap:12px;align-items:center;border-top:1px solid var(--line);padding:9px 0}
  .entry select,.entry textarea{font:13px/1.45 ui-monospace,monospace;padding:8px 10px;min-height:38px;min-width:0}
  .title{font-weight:580;font-size:13px;overflow-wrap:anywhere}
  .title :global(svg){color:#946b24}
  small,.note{color:var(--muted);font-size:12px;overflow-wrap:anywhere}
  @media(max-width:590px){
    .entry{grid-template-columns:minmax(0,1fr) 118px;gap:5px}
    .entry>:last-child{grid-column:1/-1}
  }
</style>
