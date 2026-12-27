
<script lang="ts">
  import {onMount} from "svelte";
  import { Terminal, Play, Table2, Database, Search } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import type { Grid as Rows, Run } from "./model";
  import Grid from "./Grid.svelte";
  let {lab}:{lab:Lab}=$props();
  let presets=[
    ["Table sizes","SELECT tbl, count(*) AS rows, sum(bytes) AS value_bytes\nFROM records GROUP BY tbl ORDER BY value_bytes DESC LIMIT 12"],
    ["Log heads","SELECT key AS space_id, fields->>'seq' AS seq,\n  fields->>'epoch' AS epoch, fields->>'head' AS head FROM space_head"],
    ["Who wrote what","SELECT events.device, events.method, events.path, ops.tbl, count(*) AS writes\nFROM ops JOIN events AS tx ON ops.event_id=tx.id\nJOIN events ON tx.request=events.id\nWHERE tx.ok AND ops.op IN ('put','add','delete','range')\nGROUP BY events.id, ops.tbl ORDER BY writes DESC"],
    ["Object lifetimes","SELECT substr(blob.key,1,14) AS object, blob.fields->>'size' AS bytes,\n  blob.fields->>'owners' AS owners, sum(mroot.n) AS roots\nFROM blob LEFT JOIN mroot ON substr(mroot.key,65)=blob.key\nGROUP BY blob.key ORDER BY bytes DESC"],
    ["Rollbacks","SELECT events.id, events.request, count(ops.op) AS operations\nFROM events LEFT JOIN ops ON ops.event_id=events.id\nWHERE events.kind='tx' AND events.ok=0 GROUP BY events.id"],
  ];
  let result=$state.raw<Rows>();
  let problem=$state("");
  let running=$state(false);
  let search=$state("");
  let frame=$state<number>();
  let run=$state.raw<Run>();
  let submitted=$state("");
  let ticket=0;
  let changed=$derived(run!==lab.activeRun||frame!==(lab.frame?.end??0));
  let edited=$derived(submitted!==lab.queryText);
  async function execute(sql=lab.queryText){
    const request=++ticket;
    running=true;
    result=undefined;
    problem="";
    run=lab.activeRun;
    submitted=sql;
    lab.queryText=sql;
    frame=lab.frame?.end??0;
    const response=await lab.query(sql);
    if(request!==ticket)return;
    result=response.result;
    problem=response.error??"";
    running=false;
  }
  onMount(()=>{void execute(lab.queryText||presets[0][1])});
</script>

<div class="query-panel">
  <section class="catalogue">
    <h3><Database size={15}/>Snapshot</h3>
    <label><Search size={13}/><input type="search" aria-label="Search SQL views" placeholder="Find a view" bind:value={search}/></label>
    <div class="views">
      {#each ["tables","records","events","ops",...Object.keys(lab.shown!.tables)].filter(n=>n.includes(search.toLowerCase())) as name}
        <button onclick={()=>execute('SELECT * FROM "' + name + '" LIMIT 50')}><Table2 size={13}/>{name}<span>{lab.shown!.tables[name]?.rows.length??""}</span></button>
      {/each}
    </div>
  </section>
  <section class="console">
    <div class="row"><h3><Terminal size={16}/>Query this step</h3><span class="badge gray">Read only</span>
</div>
    <p>This query reads a copy of the rows at this step. Each server table has <code>key</code>, <code>bytes</code>, <code>digest</code>, <code>n</code> and a list of public <code>fields</code> in JSON. You can also read events and operations up to this step.</p>
    <div class="presets">
      {#each presets as [title,sql]}<button aria-pressed={lab.queryText===sql} onclick={()=>execute(sql)}>{title}</button>{/each}
    </div>
    <textarea aria-label="Snapshot query" spellcheck="false" rows={Math.max(4,Math.min(9,lab.queryText.split("\n").length))} bind:value={lab.queryText}
      onkeydown={e=>{if(e.key==="Enter"&&(e.metaKey||e.ctrlKey)){e.preventDefault();void execute()}}}></textarea>
    <div class="row run">
      <button class="btn primary" disabled={running} onclick={()=>execute()}><Play size={13} fill="currentColor"/>Run query</button>
      {#if changed}<span>You moved to another step. Run the query again to see its rows.</span>
      {:else if edited}<span>You changed the query. Run it to see the new result.</span>
      {:else if running}<span role="status">Reading this step…</span>
      {:else if problem}<span class="problem" role="alert">{problem}</span>
      {:else if result}<span>{result.rows.length} rows · step {lab.cursor}</span>{/if}
    </div>
    {#if result&&!changed&&!edited}<Grid data={result} bars/>{/if}
  </section>
</div>
<style>
  .query-panel{display:grid;grid-template-columns:minmax(185px,22%) minmax(0,1fr);font-size:12px;color:#505770}
  .catalogue,.console{min-width:0;padding:17px;display:flex;flex-direction:column;gap:12px}
  .console{padding:18px 21px}
  .catalogue{border-right:1px solid var(--border);background:#fbfbfe}
  .views{overflow:auto;max-height:480px}
  .views button,h3,label,.presets{display:flex;gap:7px;align-items:center}
  h3{color:var(--ink)}
  label{border:1px solid var(--border);background:white;padding:7px 9px;border-radius:7px}
  input{min-width:0;flex:1;border:none;font-size:12px}
  .views button{width:100%;border-radius:6px;padding:7px;font:12px var(--mono);overflow-wrap:anywhere}
  .views button:hover{background:var(--tint);color:var(--primary)}
  .views button span{margin-left:auto}
  p{line-height:1.6}
  code{color:#434665}
  .presets{flex-wrap:wrap}
  .presets button{padding:5px 8px;background:#f5f5fa;border-radius:6px;font-weight:510}
  .presets button[aria-pressed=true],.presets button:hover{background:var(--tint);color:var(--primary)}
  textarea{width:100%;background:#1d2239;color:#e5e5ff;font:12.5px/1.6 var(--mono);border:0;padding:13px}
  .btn{height:33px;font-size:12px}
  .problem{overflow-wrap:anywhere;color:#b43c2b}
  @container workspace (max-width:620px){.query-panel{grid-template-columns:100%}.views{display:flex;max-height:72px}.views button{width:auto;white-space:nowrap}.catalogue{border-bottom:1px solid var(--border)}.catalogue,.console{padding:13px}}
</style>
