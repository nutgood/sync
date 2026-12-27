<script lang="ts">
  import {BookOpen,ArrowDown,KeyRound} from "@lucide/svelte";
  import {purposes} from "./purposes";
  import {useDictionary} from "./guide/dictionary";
  import Source from "./Source.svelte";
  import {quantity} from "./model";

  let {counts,focus}:{counts:Record<string,number>;focus?:string}=$props();
  const define=useDictionary();
  const sources=[...new Set(purposes.map(p=>p.from))];
  let selected=$state("");
  let current=$derived(purposes.find(p=>p.context===(selected||focus))??purposes.find(p=>counts[p.context])??purposes[0]);
  let uses=$derived(purposes.filter(p=>p.from===current.from));
  const total=(from:string)=>purposes.filter(p=>p.from===from).reduce((n,p)=>n+(counts[p.context]??0),0);
</script>

<div class="derive">
  <label class="from">
    <span><KeyRound size={14}/>Start with a secret</span>
    <select aria-label="Starting secret" value={current.from} onchange={e=>{
      const name=e.currentTarget.value;
      const jobs=purposes.filter(p=>p.from===name);
      selected=(jobs.find(j=>counts[j.context])??jobs[0]).context;
    }}>
      {#each sources as name}
        <option value={name}>{name} · {quantity(total(name),"call")}</option>
      {/each}
    </select>
  </label>
  <div class="caption">Choose a job. The numbers count calls in this selection.</div>
  <div class="jobs" role="group" aria-label="Jobs for this secret">
    {#each uses as job}
      <button aria-pressed={current===job} onclick={()=>selected=job.context}>
        {job.job}<b>{counts[job.context]??0}</b>
      </button>
    {/each}
  </div>
  <div class="recipe">
    <div class="parts">
      <span><small>Secret</small>{current.from}</span>
      <span><small>Purpose label</small><code>{current.context}</code></span>
      {#if current.input}<span><small>Extra data</small>{current.input}</span>{/if}
    </div>
    <div class="function"><ArrowDown size={13}/>BLAKE3 · Key derivation<ArrowDown size={13}/></div>
    <div class="output"><KeyRound size={15}/>{current.output}<span>{current.bytes} bytes</span></div>
  </div>
  <div class="explanation">{current.explanation}</div>
  <div class="row">
    <button class="text-btn" onclick={()=>define(current.term)}><BookOpen size={14}/>{current.term}</button>
    <Source topic={current.source} title={current.job} caption="See this calculation"/>
  </div>
</div>

<style>
  .derive{display:grid;grid-template-columns:minmax(0,1fr);gap:10px;line-height:1.45;text-align:left;color:#373d58;font-size:12px;container-type:inline-size}
  .from{display:flex;gap:5px 12px;align-items:center;flex-wrap:wrap;justify-content:space-between;}
  .from span,.function,.output{display:flex;gap:6px;align-items:center;justify-content:center;font-weight:600}
  select{font-size:12px;font-weight:520;max-width:100%;min-width:0;flex:1 1 218px}
  .caption{color:var(--secondary);margin-bottom:-3px}
  .jobs{display:flex;gap:5px;flex-wrap:wrap}
  .jobs button{display:flex;align-items:center;justify-content:space-between;gap:8px;padding:5px 7px;min-height:30px;border-radius:6px;background:white;color:#474c66;border:1px solid var(--border);font-weight:540}
  .jobs b{font-size:11px;background:#eff0f7;padding:0 4px;min-width:18px;border-radius:4px;font-variant-numeric:tabular-nums;font-weight:600}
  .jobs button:hover,.jobs button[aria-pressed=true]{border-color:#9580eb;background:#f4f1ff;color:#4e33b8}
  .jobs button[aria-pressed=true] b{background:#684add;color:white}
  .recipe{display:grid;justify-items:center;gap:5px;padding:10px 12px 12px;border-radius:10px;background:#f5f6fb}
  .parts{width:100%;display:flex;flex-wrap:wrap;gap:6px}
  .parts span{flex:1 1 auto;display:flex;flex-direction:column;justify-content:center;align-items:center;background:white;color:#252943;padding:6px 8px;gap:3px;border:1px solid var(--border);border-radius:7px;min-width:0;font-weight:560;text-align:center;overflow-wrap:anywhere}
  small{font-size:11px;font-weight:460;color:#606682}
  code{font-size:12px;letter-spacing:-.01em;color:#5738ba;word-break:normal;white-space:normal}
  .function{font-size:11px;color:#606682;font-weight:530}
  .output{background:#ddf6ed;color:#08684e;padding:7px 12px;border-radius:7px;flex-wrap:wrap}
  .output span{font-weight:500;font-size:11px}
  .explanation{font-size:13px;line-height:1.6}
  .row button{font-size:12px}
  @container(max-width:320px){.jobs button{flex-grow:1}.parts span{flex-basis:100%}}
</style>
