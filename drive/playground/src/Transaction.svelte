
<script lang="ts">
  import { ArrowUpRight, Box, CircleX, CheckCircle2, Database, HardDrive, PcCase, ChevronRight } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { brief, bytes, quantity, writes, type Change, type Entry } from "./model";
  import { statement } from "./schema";

  let {lab,event,expanded=false}:{lab:Lab;event:Entry;expanded?:boolean}=$props();
  let selected=$state<number>();
  let local=$derived(event.kind==="local");
  let changes=$derived(event.ops??[]);
  let nw=$derived(changes.filter(c=>writes.has(c.op)).length);
  function bindings(c:Change){
    const result=[];
    if(c.key!==undefined)result.push(c.key||"(empty key)");
    if(c.from)result.push(c.from.key);
    if(c.to)result.push(c.to.key);
    if(c.limit!==undefined)result.push(c.limit);
    if(c.value)result.push(bytes(c.value.bytes)+" · "+c.value.digest);
    if(c.delta!==undefined)result.push(c.delta);
    return result;
  }
  function inspect(c:Change){
    lab.seekTransaction(event.id);
    lab.inspect(c.table,c.key??c.keys?.[0]);
  }
  function result(c:Change){
    if(c.rows!=null)return c.rows+" "+(c.rows===1?"row":"rows");
    if(c.delta!=null)return (c.delta>0?"+":"")+c.delta;
    return bytes(c.value?.bytes??c.bytes);
  }
</script>

{#if event.kind==="object"}
  <button class="object" onclick={()=>{lab.objectKey=event.key!;lab.pane="objects"}}>
    <Box size={15}/>Object {event.op} <code>{brief(event.key!,12)}</code> {bytes(event.bytes)}
    {#if event.existing}· reused{/if}
    {#if event.offset!=null}· from byte {event.offset}{/if}
    <ArrowUpRight size={14}/>
  </button>
{:else}
  <details open={expanded} class={{rollback:!event.ok}}>
    <summary>
      <ChevronRight size={14}/>
      {#if local}<PcCase size={15}/>{:else}<Database size={14}/>{/if}
      <strong>{local?"Local store":event.write?"Write":"Read"} #{event.id}</strong>
      <span class="stats">{#if !local}{quantity(changes.length-nw,"read")} · {/if}{quantity(nw,"write")}</span>
      {#if !event.ok}<span class="error"><CircleX size={13}/>Rollback</span>
      {:else if event.write||local}<span class="ok"><CheckCircle2 size={13}/>Commit</span>{/if}
    </summary>
    <div class="ops">
      {#if !local&&!lab.activeRun.dropped}
        <button class="text-btn" onclick={()=>lab.changes(event.id)}>Compare transaction rows<ArrowUpRight size={13}/></button>
      {/if}
      {#each changes as c,i}
        <div class="operation">
          <span class="order">{i+1}</span>
          <span class={["verb",{write:writes.has(c.op)}]}>{c.op}</span>
          {#if local}<span class="field">{c.table}</span>
          {:else}
            <button class="jump" title="Inspect table at this step" onclick={()=>inspect(c)}>{c.table}<ArrowUpRight size={12}/></button>
          {/if}
          <span class="result">{result(c)}</span>
          {#if !local}
            <button class="sql" aria-expanded={selected===i} title="Statement and parameters" onclick={()=>selected=selected===i?undefined:i}>SQL</button>
            {#if selected===i}
              <div class="query">
                <p>SQLite equivalent · projected parameters</p>
                <code>{statement(c,lab.activeRun.state.tables[c.table])}</code>
                {#each bindings(c) as value,i}
                  <div class="bind"><strong>?{i+1}</strong><code>{value}</code></div>
                {/each}
                {#if c.count!==undefined}<div class="bind">Result <code>{c.count}</code></div>{/if}
                {#if c.keys?.length}
                  <div class="matches">{#each c.keys as key}
                    <button class="text-btn" onclick={()=>inspect({...c,key})} title={key}>{brief(key,10)}<ArrowUpRight size={12}/></button>
                  {/each}</div>
                {/if}
              </div>
            {/if}
          {/if}
        </div>
      {:else}<p>No data operations.</p>{/each}
    </div>
  </details>
{/if}

<style>
  details,.object{border:1px solid var(--border);background:white;border-radius:8px;font-size:12px}
  details.rollback{border-color:#f2b2a3;background:#fff6f2}
  summary,.object,.ok,.error,.jump,.matches,.bind{display:flex;align-items:center;gap:6px}
  summary,.object{cursor:pointer;flex-wrap:wrap;list-style:none;padding:10px;color:#484f69}
  summary::-webkit-details-marker{display:none}
  details[open]>summary :global(svg:first-child){transform:rotate(90deg)}
  summary:hover,.object:hover{background:#f5f5fc;border-radius:7px}
  .ok,.error,.stats,.object :global(svg:last-child){margin-left:auto}
  .ok,.error,.stats{font-size:11px}
  .stats,.order,.result,p{color:var(--secondary)}
  .ok{color:#088361}.error{color:#c24a2e}
  .ops{padding:1px 11px 5px}
  .operation{display:grid;grid-template-columns:21px 53px minmax(0,1fr) auto auto;align-items:center;gap:6px;min-height:32px;font-size:11px;border-top:1px solid #eeeff4}
  .order{font-variant-numeric:tabular-nums;text-align:center;font-size:10px}
  .field,.jump{min-width:0;overflow-wrap:anywhere;justify-self:start}
  .jump{color:var(--primary);font-size:12px;font-weight:490}
  .jump:hover{text-decoration:underline}
  .result{font-variant-numeric:tabular-nums}
  .verb{color:#3165a6;background:#eaf3ff;font-weight:570;text-transform:uppercase;padding:2px 5px;border-radius:4px;justify-self:start;font-size:10px}
  .write{background:#e3f8f1;color:#078567}
  .sql{font:11px var(--mono);padding:5px 6px;background:var(--dim);border-radius:4px}
  .sql[aria-expanded="true"]{background:var(--tint);color:var(--primary)}
  .query{grid-column:1/-1;padding:10px;background:#f7f8fc;border-radius:6px;color:#303a58;margin-bottom:7px;overflow-wrap:anywhere}
  .bind{align-items:baseline;margin-top:5px;color:var(--secondary)}
  code{font-size:11px}
  .matches{flex-wrap:wrap;margin-top:6px}
  .matches button{font-size:11px}
  p{padding:5px}
</style>
