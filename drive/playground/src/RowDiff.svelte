<script lang="ts">
  import {ArrowRight, ArrowUpRight, KeyRound} from "@lucide/svelte";
  import {compare,bytes} from "./model";
  import {displayKey,fields,text,type Pair} from "./records";
  import type {Lab} from "./lab.svelte";
  import KeyParts from "./KeyParts.svelte";
  let {lab,pair,attempted=false,tx}:{lab:Lab;pair:Pair;attempted?:boolean;tx?:number}=$props();
  let before=$derived(fields(pair.before));
  let after=$derived(fields(pair.after));
  let result=$derived(compare(pair.after,pair.before));
  let names=$derived([...new Set([...Object.keys(before),...Object.keys(after)])]);
  let full=$state(false);
  let different=$derived(names.filter(k=>JSON.stringify(before[k])!==JSON.stringify(after[k])));
  let digestOnly=$derived(!!result&&different.length===0);
  function openRow(){
    if(tx!==undefined)lab.seekTransaction(tx);
    lab.inspect(pair.table,pair.key);
  }
</script>
<div class="diff">
  <div class="row">
    <button class="text-btn" onclick={openRow}>{pair.table}<ArrowUpRight size={13}/></button>
    <span class={["tag",result]}>{result||"unchanged"}</span>
    <span class="bytes">{bytes(pair.before?.bytes)} → {bytes(pair.after?.bytes)}</span>
  </div>
  <details class="identity">
    <summary><KeyRound size={12}/>{displayKey(pair.key,10)}</summary>
    <KeyParts {lab} table={pair.table} binary={pair.key}/>
  </details>
  <div class="field labels"><span>Field</span><span>Before</span><span></span><span>{attempted?"Attempted":"After"}</span></div>
  {#each (full||!result||digestOnly?names:different) as name}
    <div class={["field",{edit:different.includes(name)}]}>
      <span>{name}</span><code>{text(before[name])}</code>
      {#if different.includes(name)}<ArrowRight size={12}/>{:else}<span></span>{/if}
      <code>{text(after[name])}</code>
    </div>
  {/each}
  {#if digestOnly}
    <div class="field edit">
      <span>digest</span><code>{pair.before?.digest}</code><ArrowRight size={12}/><code>{pair.after?.digest}</code>
    </div>
    <p>Only the encoded value changed. Its public fields stayed the same.</p>
  {:else if result&&different.length<names.length}
    <button class="text-btn extra" onclick={()=>full=!full}>{full?"Hide":"Show"} {names.length-different.length} unchanged fields</button>
  {/if}
</div>
<style>
  .diff{font-size:12px}
  .row{gap:8px}
  .row button{font:600 13px var(--mono);overflow-wrap:anywhere;max-width:100%}
  .tag{font-size:11px;font-weight:550;border-radius:4px;padding:3px 6px;color:#66708a;background:#ecedf4}
  .updated{background:#e7eefe;color:#305aab}
  .inserted{background:#e0f8ef;color:#0c775e}
  .deleted{background:#ffebe6;color:#ac4931}
  .bytes{color:var(--secondary);margin-left:auto;font-size:11px}
  summary{display:flex;align-items:center;gap:6px;color:var(--secondary);cursor:pointer;list-style:none;padding:10px 0;font:11px var(--mono);overflow-wrap:anywhere}
  summary::-webkit-details-marker{display:none}
  .field{display:grid;grid-template-columns:minmax(0,.78fr) minmax(0,1fr) 12px minmax(0,1fr);align-items:baseline;gap:7px;font:11px/1.48 var(--mono);padding:6px 0;border-bottom:1px solid #e8eaf3;color:var(--secondary);overflow-wrap:anywhere}
  .labels{font:560 11px/1.6 var(--font);color:#515974;background:#eeeff7;padding:5px 7px;margin:0 -7px;border-radius:5px}
  .edit code:last-child{color:#08755d}.edit code:first-of-type{color:#8d5552}
  .field :global(svg){align-self:center}
  code{white-space:pre-wrap;color:var(--ink)}
  .extra,p{margin-top:9px;font-size:11px}
  p{line-height:1.6;color:var(--secondary)}
</style>
