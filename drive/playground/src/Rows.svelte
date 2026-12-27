<script lang="ts">
  import {Search, ChevronLeft, ChevronRight, ArrowUpRight, Table2} from "@lucide/svelte";
  import {bytes,compare,writes} from "./model";
  import {decodeKey,displayKey,fields,involves,pairs,text,type Pair} from "./records";
  import {meaning} from "./schema";
  import type {Lab} from "./lab.svelte";
  import RowDiff from "./RowDiff.svelte";

  let {lab}:{lab:Lab}=$props();
  const perPage=40;
  let t=$derived(lab.shown!.tables);
  let before=$derived(lab.activeRun.start.tables);
  let name=$derived(lab.selectedTable);
  let all=$state(false);
  let changed=$state(false);
  let search=$state("");
  let page=$state(0);
  let sort=$state("key");
  let entries=$derived((all?Object.keys(t):[name]).flatMap(k=>pairs(k,before[k],t[k])));
  let records=$derived.by(()=>{
    const q=search.trim().toLowerCase();
    const matching=entries.filter(r=>
      (!changed||compare(r.after,r.before))&&(!q||JSON.stringify([r,decodeKey(t[r.table],r.key)]).toLowerCase().includes(q)));
    if(sort==="size")matching.sort((a,b)=>weight(b)-weight(a));
    if(sort==="change")matching.sort((a,b)=>Number(!!compare(b.after,b.before))-Number(!!compare(a.after,a.before)));
    if(sort==="reverse")matching.reverse();
    return matching;
  });
  let last=$derived(Math.max(0,Math.ceil(records.length/perPage)-1));
  let index=$derived(Math.min(page,last));
  let list=$derived(records.slice(index*perPage,(index+1)*perPage));
  let pick=$derived(list.find(r=>r.table===name&&r.key===lab.focusKey)??list[0]);
  let history=$derived(lab.activeRun.events.filter(e=>e.id<=(lab.frame?.end??0)&&e.kind==="tx"
    &&e.ops?.some(c=>c.table===pick?.table&&involves(c,pick.key))));
  function weight(r:Pair){return (r.after??r.before)!.bytes}
  function description(r:Pair){
    const values=fields(r.after??r.before);
    const k=["name","status","record","seq","n","role","kind","size","namespace","version_id","device_id"].find(n=>n in values)??Object.keys(values)[0];
    return k+" = "+text(values[k]);
  }
  function identity(r:Pair){
    const parts=Object.entries(decodeKey(t[r.table],r.key));
    return parts.length?parts.map(([k,v])=>k+" = "+displayKey(v,4)).join(" · "):displayKey(r.key);
  }
  function select(r:Pair){
    lab.pause();
    lab.selectedTable=r.table;
    lab.focusKey=r.key;
  }
</script>

<div class="browser">
  <section class="collection">
    <div class="tools row">
      <select aria-label="Table to browse" value={all?"*":name} onchange={e=>{
        page=0;lab.pause();
        all=e.currentTarget.value==="*";lab.focusKey="";
        if(!all)lab.selectedTable=e.currentTarget.value;
      }}>
        <option value="*">All tables</option>
        {#each Object.keys(t) as key}<option value={key}>{key} ({t[key].rows.length})</option>{/each}
      </select>
      <label class="search"><Search size={14}/><input aria-label="Search rows" type="search" placeholder="Find a key or value" bind:value={search} oninput={()=>page=0}/></label>
      <select aria-label="Sort rows" bind:value={sort} onchange={()=>page=0}>
        <option value="key">Key ↑</option><option value="reverse">Key ↓</option><option value="size">Largest first</option><option value="change">Changed first</option>
      </select>
    </div>
    <div class="row options">
      <label><input type="checkbox" bind:checked={changed} onchange={()=>page=0}/> Changes only</label>
      <span>{records.length} {records.length===1?"record":"records"} · includes deletions</span>
    </div>
    <div class="grid headings"><span>Table</span><span>Key &amp; value</span><span>Bytes</span><span>Change</span></div>
    {#key index+":"+search+":"+sort}
      <div class="scroll">
        {#each list as r}
          {const diff=$derived(compare(r.after,r.before))}
          <button class="grid record" aria-pressed={pick===r} title={r.key} onclick={()=>select(r)}>
            <code>{r.table}</code>
            <span class="body"><code>{identity(r)}</code><small>{description(r)}</small></span>
            <span>{bytes(weight(r))}</span>
            <span class={["status",diff]}>{diff||"—"}</span>
          </button>
        {:else}
          <p>No matching records at this step.</p>
        {/each}
      </div>
    {/key}
    {#if last}
      <div class="row foot">
        <button class="icon" disabled={!index} aria-label="Previous page of records" onclick={()=>page=index-1}><ChevronLeft size={15}/></button>
        <span>Page {index+1} of {last+1}</span>
        <button class="icon" disabled={index===last} aria-label="Next page of records" onclick={()=>page=index+1}><ChevronRight size={15}/></button>
      </div>
    {/if}
  </section>
  <section class="detail">
    {#if pick}
      <h4><Table2 size={14}/> From action start to this step</h4>
      <p>{meaning[pick.table]}</p>
      {#key pick.table+pick.key}
        <RowDiff {lab} pair={pick}/>
      {/key}
      <h4>Transactions touching this key</h4>
      <div class="row links">
        {#each history as tx}
          <button class={["text-btn",{change:tx.ops?.some(c=>writes.has(c.op)&&c.table===pick.table&&involves(c,pick.key)),fail:!tx.ok}]} onclick={()=>lab.changes(tx.id)}>#{tx.id}<ArrowUpRight size={11}/></button>
        {:else}
          <p>No matching keys recorded in this trace yet.</p>
        {/each}
      </div>
    {:else}
      <p>Choose a row to inspect its fields and decoded key.</p>
    {/if}
  </section>
</div>
<style>
  .browser{display:grid;grid-template-columns:minmax(0,1.48fr) minmax(335px,1fr);font-size:12px}
  .collection,.detail{min-width:0}
  .collection{display:flex;flex-direction:column}
  .detail{background:#fbfbfe;padding:17px 20px;border-left:1px solid var(--border);max-height:508px;overflow:auto}
  .tools,.options,.foot{gap:7px;padding:15px 16px 0}
  select,.search{display:flex;align-items:center;gap:6px;background:white;border:1px solid var(--border);font-size:12px;height:31px;border-radius:7px;padding:0 7px;min-width:0;color:#444f6c}
  .search{flex:1;min-width:120px}
  input[type=search]{min-width:0;flex:1;border:0}
  select{max-width:44%}
  .options{padding-block:10px;justify-content:space-between;color:var(--secondary);font-size:11px}
  .options label,h4{display:flex;gap:6px;align-items:center}
  .scroll{overflow:auto;max-height:338px}
  .grid{display:grid;grid-template-columns:24% minmax(0,1fr) 65px 56px;align-items:center;gap:9px;padding:9px 16px;color:var(--secondary);font-variant-numeric:tabular-nums;font-size:11px}
  .headings{border-block:1px solid #e2e6ef;font-weight:580;padding-block:7px;background:#fafafd}
  .record{width:100%;border-bottom:1px solid #eeeff6}
  .record:hover{background:#f8f7fc}
  .record[aria-pressed=true]{background:#f1eeff;box-shadow:inset 3px 0 var(--primary)}
  .record code,.record small,.body{display:block;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  .record code{color:#383e59;font-size:11.5px}
  .record small{font-size:11px;margin-top:3px}
  .updated{color:#245baa}.inserted{color:#087457}.deleted{color:#b34a33}
  .foot{margin-top:auto;justify-content:flex-end;padding-top:2px}
  p{padding:9px 0 15px;line-height:1.6;color:var(--secondary)}
  .scroll p{padding:20px}
  h4{font-weight:610;font-size:12px}
  h4:not(:first-child){margin-top:16px}
  .links{gap:6px;margin-top:6px}
  .links button{font:11.5px var(--mono);color:#355fa1;border-radius:5px;padding:4px 6px;background:#e7f0ff}
  .links button.change{background:#ddf6ed;color:#057455}.links button.fail{color:#a94125;background:#fff0ea}
  @container workspace (max-width:800px){.browser{grid-template-columns:100%}.detail{border-left:0;border-top:1px solid var(--border)}.scroll{max-height:240px}}
  @container workspace (max-width:545px){.tools,.options{padding-inline:11px}.grid{padding-inline:10px;grid-template-columns:25% minmax(0,1fr) 53px;gap:4px}.grid>span:nth-child(3){display:none}.tools select:last-child{max-width:92px}.record code{font-size:10.8px}.detail{padding:14px}}
</style>
