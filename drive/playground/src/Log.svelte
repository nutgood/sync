<script lang="ts">
  import {ArrowRight,ArrowUpRight,ShieldCheck} from "@lucide/svelte";
  import {brief,bytes} from "./model";
  import type {Lab} from "./lab.svelte";
  let {lab}:{lab:Lab}=$props();
  interface Batch {seq:number;seen:number;head:string;root:string;deviceSeq:number;device:string;bytes:number;keyring:number;ops:string[]}
  interface LogPage {base:number;next:number;through:number;rows:Batch[];space:string}
  let device=$state(0);
  let chosen=$state("");
  let cursor=$state(0);
  let page=$state<LogPage>();
  let devices=$derived(lab.current!.devices);
  let client=$derived(devices[device]);
  let space=$derived(client.spaces.find(s=>s.id===chosen)??client.spaces.find(s=>s.id===(client.application?.space??lab.current!.home))??client.spaces[0]);
  async function read(after:number){
    cursor=after;
    const result=await lab.one("Open signed log on "+client.label,{op:"app-log",space:space.id,device,cursor},false);
    if(result)page=result as unknown as LogPage;
  }
  function inspect(seq:number){
    lab.reveal("log",page!.space+seq.toString(16).padStart(16,"0"),true);
  }
</script>

<div class="stack">
  <div class="row bottom">
    <label class="control grow">Replica<select bind:value={device} onchange={()=>{page=undefined;cursor=0}}>
      {#each devices as d,i}{#if d.id&&d.spaces.length}<option value={i}>{d.label}</option>{/if}{/each}</select>
    </label>
    <label class="control grow">Space<select value={space?.id} onchange={e=>{chosen=e.currentTarget.value;page=undefined;cursor=0}}>
      {#each client.spaces as s}<option value={s.id}>{s.name} · {brief(s.id)}</option>{/each}</select>
    </label>
    <label class="control grow">After sequence<input type="number" min="0" max={space?.seq} bind:value={cursor}/></label>
    <button class="btn primary" disabled={!space||!Number.isInteger(cursor)||cursor<0||cursor>space.seq} onclick={()=>read(cursor)}>Read signed log</button>
  </div>
  <p class="hint">The client opens operations from its verified log. Choose a sequence number to see the corresponding server record. Pending writes only appear after commit.</p>
  {#if page}
    <div class="row between">
      <div class="row small"><ShieldCheck size={14}/> Verified through #{page.through} · retained after #{page.base}</div>
      {#if page.next<page.through}<button class="text-btn" onclick={()=>read(page!.next)}>Next page <ArrowRight size={14}/></button>{/if}
    </div>
    <div class="ledger">
      {#each page.rows as batch}
        <details>
          <summary>
            <span class="seq">#{batch.seq}</span>
            <span>{devices.find(d=>d.id===batch.device)?.label??brief(batch.device)} · {batch.deviceSeq}</span>
            <span class="ops">{batch.ops.join(" · ")}</span>
            <code>{brief(batch.head,12)}</code>
            <small>{bytes(batch.bytes)}</small>
          </summary>
          <div class="stack boxed">
            <div class="row between">
              <span>Seen #{batch.seen} · Keyring length {batch.keyring}</span>
              <button class="text-btn" onclick={()=>inspect(batch.seq)}>Inspect server batch #{batch.seq}<ArrowUpRight size={12}/></button>
            </div>
            <div>Log head <code>{batch.head}</code></div>
            <div>Merkle root <code>{batch.root}</code></div>
          </div>
        </details>
      {:else}<div class="tip">No locally retained entries after this cursor.</div>{/each}
    </div>
  {/if}
</div>
<style>
 .ledger{max-height:410px;overflow:auto}
 details{border-bottom:1px solid var(--border)}
 summary{display:grid;align-items:center;grid-template-columns:56px 105px minmax(0,1fr) minmax(100px,150px) 66px;gap:12px;cursor:pointer;font-size:12px;padding:10px}
 summary:hover,.ledger details[open] summary{background:var(--dim)}
 .seq{font:600 12px var(--mono);color:var(--primary)}
 .ops{overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
 details[open] .ops{white-space:normal;overflow-wrap:anywhere}
 code,.boxed{font-size:12px;overflow-wrap:anywhere}
 .boxed{gap:7px}
 @container workspace (max-width:640px){summary{grid-template-columns:40px 83px minmax(0,1fr);gap:5px;padding-inline:4px}summary code,summary small{display:none}}
</style>
