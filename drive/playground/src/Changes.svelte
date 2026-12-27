<script lang="ts">
  import {tick} from "svelte";
  import {ArrowUpRight, CheckCircle2, CircleX, ChevronLeft, ChevronRight, ArrowRight, Database} from "@lucide/svelte";
  import type {Lab} from "./lab.svelte";
  import {match} from "./lab.svelte";
  import {label,compare,quantity,writes as writeOps,type Entry} from "./model";
  import {transactionRows,displayKey} from "./records";
  import {summarize,priority} from "./schema";
  import RowDiff from "./RowDiff.svelte";
  let {lab}:{lab:Lab}=$props();
  let scope=$state("all");
  let matrix=$state<HTMLDivElement>();
  let run=$derived(lab.activeRun);
  let through=$derived(lab.frame?.end??0);
  let txs=$derived(run.events.filter(e=>e.kind==="tx"));
  let filtered=$derived(txs.filter(e=>scope==="all"||(scope==="writes"?e.write:scope==="failed"?!e.ok:!e.write)));
  let seen=$derived(filtered.filter(e=>e.id<=through));
  let focus=$derived.by(()=>{
    if(!lab.end||lab.playing||lab.fine&&lab.frame?.entries[0].kind==="tx")return seen.at(-1);
    return seen.findLast(e=>!e.ok)??seen.findLast(e=>e.ops?.some(c=>c.op==="put"&&c.table==="log"))
      ??seen.findLast(e=>e.write&&e.ops?.some(c=>c.op==="put"||c.op==="delete"||c.op==="add"))??seen.at(-1);
  });
  let index=$derived(filtered.findIndex(e=>e===focus));
  // Long SDK compaction runs can include hundreds of transactions.
  // Keep the interactive matrix bounded as playback moves through them.
  const perPage=48;
  let begin=$derived(Math.floor(Math.max(index,0)/perPage)*perPage);
  let visible=$derived(filtered.slice(begin,begin+perPage));
  let columns=$derived(visible.map(tx=>({tx,marks:summarize([tx])})));
  let tables=$derived.by(()=>{
    const summary=summarize(visible);
    const rank=(k:string)=>priority.indexOf(k)<0?priority.length:priority.indexOf(k);
    return Object.keys(summary).sort((a,b)=>Number(!!summary[b].aborted)-Number(!!summary[a].aborted)
      ||Number(!!summary[b].writes)-Number(!!summary[a].writes)||rank(a)-rank(b)||a.localeCompare(b));
  });
  let req=$derived(run.events.find(e=>e.id===focus?.request));
  let changes=$derived(focus&&!run.dropped?transactionRows(run,focus):[]);
  let choice=$state("");
  let pick=$derived(changes.find(r=>r.table+":"+r.key===choice)??changes.find(r=>r.table===lab.selectedTable)??changes[0]);
  let ops=$derived(focus?.ops??[]);
  let writes=$derived(ops.filter(c=>writeOps.has(c.op)).length);
  function position(tx:Entry){
    lab.seekTransaction(tx.id);choice="";
  }
  function columnTitle(tx:Entry,table?:string,m?:ReturnType<typeof summarize>[string]){
    return "#"+tx.id+" · "+label(tx)+(m?" · "+table+" · "+quantity(m.reads,"read")+" · "+quantity(m.aborted+m.writes,"write"):"");
  }
  function showTx(tx:Entry){
    lab.locate(tx.id);
  }
  $effect(()=>{
    const current=focus?.id;
    void tick().then(()=>{
      const cell=matrix?.querySelector<HTMLElement>('[data-column="'+current+'"]');
      if(!cell||!matrix)return;
      const left=cell.getBoundingClientRect().left-matrix.getBoundingClientRect().left;
      if(left<134||left+cell.offsetWidth>=matrix.clientWidth){
        const width=cell.offsetWidth;
        matrix.scrollLeft=Math.max(0,Math.round((matrix.scrollLeft+left-matrix.clientWidth*.68)/width)*width);
      }
    })
  })
</script>

<div class="transactions">
  <section class="left">
    <div class="row filter">
      <h4>SQLite activity</h4>
      <span>{seen.length} of {quantity(filtered.length,"transaction")}</span>
      <select aria-label="Filter transactions" bind:value={scope}>
        <option value="all">All transactions</option><option value="writes">Write transactions</option>
        <option value="reads">Read transactions</option><option value="failed">Rollbacks</option>
      </select>
    </div>
    {#if run.dropped}
      <p>Part of this trace was dropped. The table map and rows show the final snapshot.</p>
    {:else if !filtered.length}
      <p>No matching transactions. Local edits can stay on the client until a sync.</p>
    {:else}
      {#if filtered.length>perPage}
        <div class="row pagination">
          <button class="text-btn" aria-label="Earlier transactions" disabled={!begin} onclick={()=>position(filtered[begin-1])}><ChevronLeft size={13}/>Earlier</button>
          <span>{begin+1}–{begin+visible.length} of {filtered.length}</span>
          <button class="text-btn" aria-label="Later transactions" disabled={begin+visible.length>=filtered.length} onclick={()=>position(filtered[begin+visible.length])}>Later<ChevronRight size={13}/></button>
        </div>
      {/if}
      <div class="matrix" bind:this={matrix}>
        <table>
          <thead>
            <tr><th scope="col">Table <ArrowRight size={13}/> Tx</th>
              {#each visible as tx}
                <th scope="col" class={{focus:focus===tx,future:tx.id>through}}>
                  <button data-column={tx.id} aria-pressed={focus===tx} aria-label={"Inspect transaction "+tx.id} title={columnTitle(tx)} onclick={()=>position(tx)}>{tx.id}</button>
                </th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each tables as table}
              <tr>
                <th scope="row"><button title={"Browse "+table} onclick={()=>lab.inspect(table)}>{table}</button></th>
                {#each columns as c}
                  {const mark=$derived(c.marks[table])}
                  <td class={{focus:focus===c.tx,future:c.tx.id>through}}>
                    {#if mark}
                      <button class={["block",{write:mark.writes>0,fail:!c.tx.ok,read:mark.reads>0}]} aria-label={"Transaction "+c.tx.id+" on "+table}
                        title={columnTitle(c.tx,table,mark)} onclick={()=>{position(c.tx);lab.selectedTable=table;lab.focusKey=""}}>
                        {mark.writes+mark.reads+mark.aborted}
                      </button>
                    {:else}<span></span>{/if}
                  </td>
                {/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      <div class="row key">
        <span><i class="read"></i>Read</span><span><i class="write"></i>Write</span><span><i class="fail"></i>Rollback</span>
        <span>Counts are operations per table</span>
      </div>
    {/if}
  </section>
  <section class="right">
    {#if focus&&!run.dropped}
      <div class="row top">
        <h4>Transaction #{focus.id}</h4>
        <span class={["status",{fail:!focus.ok}]}>
          {#if focus.ok}<CheckCircle2 size={13}/>{focus.write?"Committed":"Read only"}{:else}<CircleX size={13}/>Rolled back{/if}
        </span>
        <button class="icon" aria-label="Earlier transaction" disabled={index<=0} onclick={()=>position(filtered[index-1])}><ChevronLeft size={15}/></button>
        <button class="icon" aria-label="Later transaction" disabled={index+1>=filtered.length} onclick={()=>position(filtered[index+1])}><ChevronRight size={15}/></button>
      </div>
      <div class="row source">
        <code>{req?match(req)??label(req):"Server activity"}</code>
        <button class="text-btn" onclick={()=>focus&&showTx(focus)}>View SQL<ArrowUpRight size={12}/></button>
      </div>
      <div class="row counts">
        <span>{quantity(ops.length-writes,"read")}</span><span>{quantity(writes,"write")}</span>
        <span>{changes.length} {focus.ok?"changed":"attempted"} {changes.length===1?"row":"rows"}</span>
      </div>
      {#if !focus.ok}<p class="warning">SQLite discarded this transaction. The previous values remain in the database.</p>{/if}
      {#if pick}
        {#if changes.length>1}
          <select aria-label="Changed row in transaction" value={pick.table+":"+pick.key} onchange={e=>{lab.pause();choice=e.currentTarget.value}}>
            {#each changes as row,i}
              <option value={row.table+":"+row.key}>{i+1} · {row.table} · {compare(row.after,row.before)} · {displayKey(row.key,5)}</option>
            {/each}
          </select>
        {/if}
        {#key focus.id+":"+pick.table+pick.key}
          <RowDiff {lab} pair={pick} attempted={!focus.ok} tx={focus.id}/>
        {/key}
      {:else}
        <p>{writes?"These operations left the projected values unchanged.":"No row was written."}</p>
        <div class="ops">
          {#each ops as c}
            <button onclick={()=>{if(focus)position(focus);lab.inspect(c.table,c.key??c.keys?.[0])}}>
              <span>{c.op}</span><code>{c.table}</code><span>{c.rows!=null?quantity(c.rows,"row"):""}</span><ArrowUpRight size={12}/>
            </button>
          {/each}
        </div>
      {/if}
    {:else}
      <p><Database size={16}/> Choose a transaction to see its reads, writes and row changes.</p>
    {/if}
  </section>
</div>
<style>
  .transactions{display:grid;grid-template-columns:minmax(0,1.5fr) minmax(350px,1fr);font-size:12px}
  .left,.right{padding:16px 18px;min-width:0}
  .left{display:flex;flex-direction:column}
  .right{background:#fbfbfe;max-height:512px;overflow:auto;border-left:1px solid var(--border)}
  h4{font-size:13px;font-weight:625}
  .filter{margin-bottom:13px;gap:7px}
  .filter span{color:var(--secondary)}
  select{border:1px solid var(--border);height:31px;min-width:0;color:#424b65;font-size:12px;padding:0 7px;border-radius:7px;background:white}
  .filter select{margin-left:auto}
  .pagination{font-size:11px;color:var(--secondary);justify-content:space-between;margin-bottom:9px}
  .matrix{overflow:auto;max-height:385px;position:relative;scrollbar-width:thin}
  table{font:11px var(--mono);border-collapse:separate;border-spacing:0}
  th,td{min-width:28px;height:26px;padding:0;vertical-align:middle;text-align:center;color:#666e8a}
  th{font-weight:500}
  th:first-child{position:sticky;left:0;z-index:1;background:white;text-align:left;box-shadow:2px 0 #fff}
  thead th{position:sticky;top:0;z-index:2;background:white}
  thead th:first-child{white-space:nowrap;min-width:92px;z-index:3;font:540 11px var(--font)}
  thead :global(svg){display:inline-block;vertical-align:middle;margin-left:4px}
  th button{padding:0 3px;min-width:28px;height:26px;text-align:center;border-radius:5px}
  th:first-child button{padding:0 8px 0 0;text-align:left;max-width:136px;text-overflow:ellipsis;overflow:hidden;white-space:nowrap}
  th button:hover{color:var(--primary);text-decoration:underline}
  .block,td span,.key i{display:inline-grid;place-items:center;vertical-align:middle;min-width:24px;width:calc(100% - 4px);height:22px;border-radius:5px;background:#f4f5fa;font:550 10px var(--mono)}
  .future{opacity:.42}
  thead .future{opacity:1;color:#a6abbb}
  td.focus{background:#ebe7ff}
  th.focus button{background:#7153e5;color:white}
  .key i{width:12px;height:12px;min-width:0;border-radius:3px}
  .block.read,.key i.read{background:#dceaff;color:#2d5c9a}
  .block.write,.key i.write{background:#b9f0de;color:#0d6551}
  .block.fail,.key i.fail{background:#ffcfc3;color:#a2361c}
  .block:hover,.focus .block{box-shadow:inset 0 0 0 1.5px #886cea}
  .key{font-size:11px;color:var(--secondary);margin-top:auto;padding-top:14px}
  .key span,.status{display:inline-flex;align-items:center;gap:5px}
  .key span:last-child,.source button,.status{margin-left:auto}
  .top{gap:4px}.icon{width:24px;height:24px;background:#f1f2f8}
  .status{font-size:11px;color:#057356;background:#dbf6ec;border-radius:5px;padding:3px 6px;margin-right:3px}
  .status.fail,.warning{color:#a74028;background:#fff0e9}
  .source{gap:5px;padding:12px 0 9px}
  .source code{overflow-wrap:anywhere;font-size:11.5px;color:#434e6e}
  .counts{font:500 11px var(--font);color:var(--secondary);padding-bottom:13px;border-bottom:1px solid var(--border);margin-bottom:14px;gap:9px}
  .counts span+span{padding-left:9px;border-left:1px solid var(--border)}
  .right select{width:100%;margin:0 0 11px;font:11.5px var(--mono)}
  p{margin:8px 0;line-height:1.6;color:var(--secondary)}
  .warning{padding:8px 10px;border-radius:7px}
  .ops button{padding:7px 2px;width:100%;color:var(--primary);display:flex;align-items:center;gap:7px;border-bottom:1px solid var(--border)}
  .ops button:hover{text-decoration:underline}
  .ops span{font-size:11px;color:var(--secondary)}
  .ops span:first-child{width:46px}.ops span:last-of-type{margin-left:auto}
  @container workspace (max-width:850px){.transactions{grid-template-columns:100%}.right{border-left:0;border-top:1px solid var(--border)}.matrix{max-height:260px}}
  @container workspace (max-width:540px){.left,.right{padding:12px}.filter span{order:3;flex-basis:100%}.key span:last-child{margin-left:0}th:first-child button{max-width:102px}.counts{gap:5px}.counts span+span{padding-left:5px}}
</style>
