<script lang="ts">
  import { Search, Table2, ChevronLeft, ChevronRight, Database, Minimize2, Maximize2, ListTree, ArrowUpRight, KeyRound, LayoutGrid, Check, Braces, ChartNoAxesColumn, Rows3, SquareTerminal } from "@lucide/svelte";
  import KeyParts from "./KeyParts.svelte";
  import Changes from "./Changes.svelte";
  import Rows from "./Rows.svelte";
  import {fields,text as format,involves} from "./records";
  import Query from "./Query.svelte";
  import type { Lab } from "./lab.svelte";
  import {brief,bytes,compare,total,writes,type Entry} from "./model";
  import {groupsFor,meaning,summarize} from "./schema";
  let {lab}:{lab:Lab}=$props();
  let t=$derived(lab.shown!.tables);
  let old=$derived(lab.activeRun.start.tables);
  let selected=$derived(lab.selectedTable);
  let table=$derived(t[selected]);
  let search=$state("");
  let all=$state(false);
  let expanded=$state(false);
  let showJson=$state(false);
  const modes=[["map","Table map",LayoutGrid],["changes","Transactions",ChartNoAxesColumn],["rows","Rows",Rows3],["sql","SQL",SquareTerminal]] as const;
  let touched=$state(false);
  let affected=$derived(summarize(lab.activeRun.events));
  let groups=$derived(groupsFor(t,all,search,new Set([selected,...Object.keys(affected)]))
    .map(g=>({...g,names:g.names.filter(n=>!touched||affected[n])})));
  let through=$derived(lab.frame?.end??0);
  let marks=$derived(summarize(lab.playing||!lab.end?lab.frame?.entries??[]:lab.activeRun.events));
  let start=$derived(!lab.playing&&lab.end&&lab.index===lab.history.length-1&&lab.activeRun.title==="Start and pair devices");
  let index=$derived(lab.focusKey?table.rows.findIndex(r=>r.key===lab.focusKey):0);
  let row=$derived(table.rows[index]);
  let prior=$derived(old[selected]?.rows.find(r=>r.key===(lab.focusKey||row?.key)));
  let change=$derived(start?"":compare(row,prior));
  let active=$derived(Object.values(t).filter(v=>v.rows.length).length);
  let key=$derived(lab.focusKey||row?.key);
  let seen=$derived(lab.activeRun.events.filter(e=>e.kind==="tx"&&e.id<=through&&e.ops?.some(o=>o.table===selected&&(!key||involves(o,key)))));
  let last=$derived(seen.findLast(e=>e.ops?.some(o=>o.table===selected&&writes.has(o.op)&&(!key||involves(o,key))))??seen.at(-1));
  function locate(event:Entry){
    lab.locate(event.id);
  }
</script>

<div class="db-header">
  <div class="caption"><Database size={16} strokeWidth={1.9}/><h3>SQLite</h3><span>{active} active tables</span><i></i><span>{total(t)} rows</span></div>
  <div class="modes" role="group" aria-label="Database views">
    {#each modes as [view,caption,Icon]}
      <button aria-pressed={lab.dbView===view} onclick={()=>lab.dbView=view}><Icon size={14}/>{caption}</button>
    {/each}
  </div>
</div>
{#if lab.dbView==="changes"}
  <Changes {lab}/>
{:else if lab.dbView==="rows"}
  <Rows {lab}/>
{:else if lab.dbView==="sql"}
  <Query {lab}/>
{:else}
<div class={["database",{expanded:expanded}]}>
  <section class="map">
    <div class="heading">
      <label class="touched"><input type="checkbox" bind:checked={touched}/> Accessed in this action</label>
      <div class="tools">

        <label class="search"><Search size={14}/><input type="search" aria-label="Find a table" placeholder="Find table" bind:value={search}/></label>
        <button class="icon" title={all?"Show active tables":"Show all tables"} aria-label="All tables" aria-pressed={all} onclick={()=>{all=!all;touched=false;search=""}}><ListTree size={16}/></button>
        <button class="icon expand" title={expanded?"Restore":"Expand map"} aria-label="Expand map" aria-pressed={expanded} onclick={()=>expanded=!expanded}>{#if expanded}<Minimize2 size={15}/>{:else}<Maximize2 size={15}/>{/if}</button>
      </div>
    </div>
    <div class="groups">
      {#each groups as g}
        <section class="group" style:--tone={g.tone}>
          <h4><span class="dot"></span>{g.title}<span class="number">{g.names.length}</span></h4>
          <div class="tiles">
            {#each g.names as key}
              {const rows=$derived(t[key].rows.length)}
              {const mark=$derived(marks[key])}
              {const delta=$derived(rows-(old[key]?.rows.length??0))}
              <button class={["tile",{active:selected===key,empty:!rows,touch:!!mark&&!start,written:!!mark?.writes&&!start,aborted:!!mark?.aborted&&!start}]}
                onclick={()=>lab.inspect(key)} aria-pressed={selected===key} title={key+" · "+rows+" rows · "+(mark?.reads??0)+" reads · "+(mark?.writes??0)+" writes"}>
                <Table2 size={14} strokeWidth={1.8}/>
                <span class="name">{key}</span>
                {#if delta&&!start}<span class={["delta",{neg:delta<0}]}>{delta>0?"+":""}{delta}</span>{/if}
                <span class="count">{rows}</span>
              </button>
            {/each}
          </div>
        </section>
      {/each}
      {#if groups.every(g=>!g.names.length)}
        <div class="not-found">No matching tables. <button class="text-btn" onclick={()=>{search="";touched=false}}>Clear filters</button></div>
      {/if}
    </div>
    <div class="legend"><span><b></b>Read</span><span><b class="write"></b>Write</span><span><b class="undo"></b>Rollback</span><span>Δ Rows</span>
      <button class="text-btn" onclick={()=>{all=!all;touched=false;search=""}}>{all?"Show active":"All "+Object.keys(t).length+" tables"}<ChevronRight size={13}/></button>
    </div>
  </section>

  <section class="detail">
    <div class="top">
      <div class="title"><Table2 size={17}/><h3>{selected}</h3></div>
      <button class="icon" aria-pressed={showJson} onclick={()=>showJson=!showJson} aria-label="Toggle JSON" title="Toggle JSON"><Braces size={17}/></button>
    </div>
    <p>{meaning[selected]??(table.counter?"Signed atomic counters keyed by binary identifiers. Zero values are removed.":"Ordered binary keys and CBOR values in the server metadata store.")}</p>
    <div class="row-nav">
      <div class="nav">
        <button disabled={index<=0} aria-label="Previous row" onclick={()=>lab.focusKey=table.rows[index-1].key}><ChevronLeft size={14}/></button>
        <span>{row?"Row "+(index+1)+" of "+table.rows.length:index<0?"Key absent":"No rows"}</span>
        <button disabled={index+1>=table.rows.length} aria-label="Next row" onclick={()=>lab.focusKey=table.rows[index+1].key}><ChevronRight size={14}/></button>
      </div>
      {#if change}<span class={["badge",{gray:change==="deleted"}]}>{#if row}<Check size={12}/>{/if}{change}</span>{:else if row}<span class="mono">{bytes(row.bytes)}</span>{/if}
    </div>
    {#if row}
      {#if showJson}
        <pre>{JSON.stringify(row,null,2)}</pre>
      {:else}
        <div class="fields">
          <details class="field key"><summary><KeyRound size={12}/>key <code>{brief(row.key,14)}</code></summary><KeyParts {lab} table={selected} binary={row.key}/></details>
          {#each Object.entries(fields(row)) as [name,value]}
            {const was=$derived(prior&&fields(prior)[name])}
            {const different=$derived(!start && was!==undefined && format(was)!==format(value))}
            <details class={["field",{different:different}]}>
              <summary>{name}<code class={{digit:typeof value==="number"}}>{#if different}<del>{brief(format(was),6)}</del> → {/if}{brief(format(value),different?8:17)}</code></summary>
              <code>{format(value)}</code>
              {#if different}<small>Previously {format(was)}</small>{/if}
            </details>
          {/each}
        </div>
      {/if}
    {:else if lab.focusKey}
      <div class="empty-row">This key {prior?"was deleted during this action":"is absent at this step"}.
        <KeyParts {lab} table={selected} binary={lab.focusKey}/>
        {#if table.rows.length}<button class="text-btn" onclick={()=>lab.focusKey=""}>Browse remaining rows</button>{/if}
      </div>
    {:else}
      <div class="empty-row">No records at this step.</div>
    {/if}
    <div class="row bottom-links">
      <button class="text-btn" onclick={()=>lab.dbView="rows"}>Browse rows<ChevronRight size={13}/></button>
      {#if last}
        <button class="text-btn" onclick={()=>last&&locate(last)}>Inspect transaction #{last.id}<ArrowUpRight size={14}/></button>
      {/if}
    </div>
  </section>
</div>

{/if}
<style>
  .db-header,.modes,.modes button,.touched{display:flex;align-items:center;gap:6px}
  .db-header{justify-content:space-between;flex-wrap:wrap;padding:10px 18px;border-bottom:1px solid #eeeff6}
  .modes{gap:2px;border-radius:8px;background:#f1f2f8;padding:3px}
  .modes button{padding:6px 10px;border-radius:6px;font-size:12px;color:#59617c;font-weight:540}
  .modes button:hover{color:var(--primary)}
  .modes button[aria-pressed=true]{box-shadow:0 1px 4px #15183920;background:white;color:var(--primary)}
  .touched{color:var(--secondary);font-size:12px;cursor:pointer}
  .bottom-links{gap:9px;justify-content:space-between;margin-top:auto}
  .legend b.undo{background:#ffede5;border-color:#d98062}
  .database{display:grid;grid-template-columns:minmax(0,1.9fr) minmax(300px,1fr);align-items:stretch}
  .map,.detail{padding:16px 19px;min-width:0;display:flex;flex-direction:column}
  .map{border-right:1px solid var(--border)}
  .detail{background:#fcfcfe;padding:16px 21px;overflow:hidden}
  .heading,.tools,.caption,.top,.title,.row-nav,.nav,.legend,.legend span,.group h4,.search,.tile,summary{display:flex;align-items:center}
  .heading,.top,.row-nav{justify-content:space-between;gap:8px;flex-wrap:wrap}
  .caption{gap:7px;font-size:12px;color:var(--secondary);white-space:nowrap}
  .caption h3{margin-right:3px}.caption i{width:3px;height:3px;background:#bbc0cf;border-radius:50%}
  h3{color:var(--ink);font-size:14px;font-weight:650;letter-spacing:-.025em}
  .tools{gap:4px}
  .tools .icon{width:28px;height:28px}
  .tools .icon[aria-pressed=true]{background:#eee9ff;color:var(--primary)}
  .search{border:1px solid var(--border);border-radius:7px;padding:0 8px;height:29px;gap:5px;color:#9398ab}
  .search input{min-width:0;width:87px;font-size:12px;border:none;padding:0;box-shadow:none;height:auto}
  .search input:focus{outline:none}
  .search:focus-within{outline:2px solid #aa9df8}
  .groups{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:13px;overflow:auto;max-height:310px;position:relative;padding-bottom:4px;scrollbar-width:thin;scrollbar-color:#d7d9e5 transparent}
  .expanded .groups{max-height:none}
  .group{min-width:0}
  .group h4{gap:7px;background:white;position:sticky;top:0;z-index:1;padding:17px 0 10px;color:#626883;font-size:11px;font-weight:650;letter-spacing:.04em;text-transform:uppercase}
  .number{font-size:10px;color:#9196ab;font-weight:550}
  .dot{height:8px;width:8px;border-radius:3px;background:var(--tone)}
  .tiles{display:grid;gap:6px}
  .tile{background:#fff;border:1px solid #e0e3ee;padding:8px 9px;border-radius:7px;gap:7px;box-shadow:0 1px 2px #14173908;text-align:left;min-width:0;position:relative;transition:background .15s,border-color .15s;color:var(--tone)}
  .name,.count,.delta,.mono{font:500 11.6px var(--mono);color:#353b54}
  .name{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  .count{margin-left:auto;color:#646b83;font-variant-numeric:tabular-nums}
  .tile:hover{background:#f8f8fd;border-color:#c7c7df}
  .empty:not(.active){opacity:.64}
  .tile.touch{border-color:#8fb7ef;background:#f3f9ff}
  .tile.written{border-color:#83d8c0;background:#eefaf7}
  .tile.active{border-color:#9277ff;background:#f1edff;box-shadow:inset 0 0 0 .4px #9277ff}
  .active .name,.active .count,.active :global(svg){color:#5a3ed1;font-weight:600}
  .delta{color:var(--green);margin-left:auto;font-size:10px}
  .delta.neg{color:#bb5360}
  .delta+.count{margin-left:1px}
  .legend{gap:16px;color:var(--secondary);font-size:11px;padding-top:14px;border-top:1px solid #efeff6;margin-top:auto}
  .legend span{gap:5px}
  .legend b{width:10px;height:10px;border-radius:3px;background:#daebff;border:1px solid #87afe5}
  .legend b.write{background:#ceefe6;border-color:#77d2b8}
  .legend .text-btn{margin-left:auto}
  .title{gap:8px;color:var(--primary);min-width:0}
  .title h3{font:600 14px var(--mono);overflow-wrap:anywhere}
  .detail p{color:var(--secondary);font-size:12px;line-height:1.6;margin:6px 0 13px;max-width:58ch}
  .row-nav{border-block:1px solid var(--border);padding:6px 0;font-size:12px}
  .nav{gap:5px;margin-left:-4px;color:var(--secondary);font-size:11px;font-weight:500}
  .nav button{display:grid;place-items:center;height:22px;width:20px;border-radius:5px}
  .nav button:hover:enabled{background:#eceaf8}
  .fields{max-height:223px;overflow:auto;scrollbar-width:thin;font-size:12px;margin-bottom:12px}
  .field{border-bottom:1px solid #ebecf3;padding:0;color:var(--secondary);overflow-wrap:anywhere}
  summary{gap:5px;list-style:none;cursor:pointer;min-height:32px;font-family:var(--mono);font-size:11.8px}
  summary::-webkit-details-marker{display:none}
  summary code{margin-left:auto;color:#33394e}
  .field>code,.field small{display:block;margin:4px 0 8px}
  .field.different{background:#e8fbf2;color:#037c57}
  .digit{color:#6744cb}del{color:#888ea2}
  .detail .text-btn{margin-top:auto;padding-top:8px;align-self:flex-start}
  .empty-row,.not-found{font-size:13px;color:var(--secondary);padding:16px 0;grid-column:1/-1}
  @container workspace (max-width:1000px){
    .database{grid-template-columns:minmax(0,1.85fr) minmax(265px,1fr)}
    .map,.detail{padding:13px}
    .groups{gap:8px}.tile{gap:4px;padding:8px 6px}.name,.count{font-size:11px}
    .tile :global(svg){display:none}
    .caption span,.caption i{display:none}
  }
  @container workspace (max-width:800px){
    .database{grid-template-columns:minmax(0,1fr)}
    .map{border-right:none;border-bottom:1px solid var(--border)}
    .caption span,.caption i{display:initial}
    .groups{max-height:228px}.groups .tile :global(svg){display:initial}
  }
  @container workspace (max-width:540px){
    .groups .tile :global(svg),.caption span,.caption i,.number{display:none}
    .tile{padding:8px 5px}.name,.count{font-size:10px}.group h4{font-size:9px;gap:4px}
    .map{padding:10px}.groups{gap:5px}
    .db-header{padding:9px 10px}
    .modes{width:100%;justify-content:space-between}.modes button{font-size:11px;padding:6px 8px;flex:1;justify-content:center;white-space:nowrap}
    .modes :global(svg){display:none}
    .touched{font-size:11px}
    .legend{font-size:10px;gap:8px}.legend .text-btn{font-size:10px}
    .delta{display:none}.delta+.count{margin-left:auto}
  }
.tile.aborted{border-color:#dc7a66;background:#fff1eb;color:#993b24}
</style>
