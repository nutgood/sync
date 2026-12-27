<script lang="ts">
  import {ArrowUpRight, Laptop, Server} from "@lucide/svelte";
  import {operations, type CallReport} from "./calls";
  import type {Primitive} from "./model";

  let {rows, selected, choose, labels=["Command","HTTP server"]}:{
    rows:CallReport[]; selected?:Primitive; choose:(kind:Primitive)=>void; labels?:[string,string]
  }=$props();
  let largest=$derived(Math.max(1,...rows.flatMap(r=>[r.http,r.command])));
</script>

<div class="call-bars" role="group" aria-label="Calls to encryption and signature functions">
  <div class="head"><span>Calls</span><span><Laptop size={14}/>{labels[0]}</span><span><Server size={14}/>{labels[1]}</span></div>
  {#each rows as row (row.op)}
    <button aria-pressed={selected!==undefined?selected===row.op:undefined} onclick={()=>choose(row.op)}>
      <span>{operations[row.op].title} {#if !selected}<ArrowUpRight size={11}/>{/if}</span>
      {#each [row.command,row.http] as number}
        <span class={{zero:number===0}}><i style:width={100*number/largest+"%"}></i><b>{number}</b></span>
      {/each}
    </button>
  {/each}
</div>

<style>
  .call-bars{display:grid;gap:3px;container-type:inline-size}
  button,.head{display:grid;grid-template-columns:minmax(0,1.25fr) repeat(2,minmax(0,1fr));gap:9px;align-items:center;padding:5px 9px;border-radius:8px;text-align:left}
  .head{font-size:11.5px;color:var(--secondary);font-weight:570}
  .head span{display:flex;align-items:center;gap:5px}
  .head span:nth-child(2){color:#6346cb}
  .head span:last-child{color:#0a776b}
  button{background:#f8f9fc;color:#343957;border:1px solid #eef0f6;font-size:12px;line-height:1.3;min-height:39px}
  button:hover{background:#f3f2ff}
  button[aria-pressed=true]{border-color:#a28ce9;background:#f5f2ff}
  button span:first-child{font-weight:540;overflow-wrap:anywhere}
  button span:not(:first-child){border-radius:5px;background:#e9e7f6;position:relative;display:grid;justify-content:end;align-items:center;min-height:23px;padding-inline:6px;isolation:isolate}
  button span:last-child{background:#e2edef}
  i{height:100%;position:absolute;inset:0;border-radius:5px;background:#c0afff;z-index:-1;min-width:3px}
  button span:last-child i{background:#8bdbce}
  button :global(svg){display:inline;vertical-align:-1px}
  .zero i{display:none}
  b{font-size:12px;font-variant-numeric:tabular-nums;font-weight:610;color:#32285a}
  button span:last-child b{color:#12423d}
  .zero b,button span.zero b{font-weight:480;color:#5a6075}
  @container (max-width:370px){
    .head,button{padding-inline:6px;gap:5px}
    .head span{gap:3px}
    .head :global(svg){display:none}
    button{font-size:11.5px}
  }
</style>
