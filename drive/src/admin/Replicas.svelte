<script lang="ts">
  import { Activity, ChevronDown, RadioTower, RefreshCw, Server, Workflow } from "@lucide/svelte";
  import { count, type AdminApi, type ReplicaActivity, type ReplicasSample, type Summary } from "./api";
  import { binarySize } from "../common";
  import Button from "../ui/Button.svelte";

  let {api,summary}:{api:AdminApi;summary:Summary}=$props();
  let sample=$state.raw<ReplicasSample>();
  let revision=$state(0);
  let pending=$state(false);
  let failed=$state(false);
  const cluster=$derived(summary.host.cluster);
  const workers=$derived(summary.host.workers);
  const rows=$derived(sample?.nodes ?? []);
  const leaders=$derived(rows.filter(r=>r.leader));
  const waiting=$derived(rows.some(r=>!fresh(r)));
  const connected=$derived(rows.reduce((n,r)=>n+(r.sample?.connections??0),0));
  const fresh=(r:ReplicasSample["nodes"][number])=>r.sample && r.ageMs!==null && r.ageMs<=10_000;
  const mean=(us:number,n:number)=>!n?"—":us/n<1000?count(Math.round(us/n))+" μs":(us/n/1000).toFixed(2)+" ms";
  function duration(s:number){
    if (s<60) return s+"s";
    if (s<3600) return Math.floor(s/60)+"m "+(s%60)+"s";
    if (s<86400) return Math.floor(s/3600)+"h "+Math.floor(s/60%60)+"m";
    return Math.floor(s/86400)+"d "+Math.floor(s/3600%24)+"h";
  }

  // A manual check must not keep an unattended operator session alive.
  $effect(()=>{
    void revision;
    void summary.at;
    const gate=new AbortController();
    let active=true;
    pending=true;
    failed=false;
    const deadline=setTimeout(()=>gate.abort(),7000);
    void api.request<ReplicasSample>("/replicas","GET",undefined,undefined,gate.signal)
      .then(data=>{ if(active)sample=data; })
      .catch(()=>{ if(active){sample=undefined;failed=true;} })
      .finally(()=>{clearTimeout(deadline);if(active)pending=false;});
    return ()=>{active=false;clearTimeout(deadline);gate.abort();};
  });
</script>

{#snippet metrics(a:ReplicaActivity)}
  <div class={["metrics",{cluster}]}>
    {#if a.database}
      {const pg=$derived(a.database)}
      <div><h3>Database writes</h3>
      <dl>
        <div><dt>Committed</dt><dd>{count(pg.commits)}</dd></div>
        <div><dt>Attempts</dt><dd>{count(pg.attempts)}</dd></div>
        <div><dt>Mean attempt</dt><dd>{mean(pg.writeUs,pg.attempts)}</dd></div>
        <div><dt>Storage errors</dt><dd>{count(pg.failures)}</dd></div>
      </dl></div>
      <div><h3>Contention</h3>
      <dl>
        <div><dt>Conflicts</dt><dd>{count(pg.conflicts)}</dd></div>
        {#if pg.capacity}
        <div><dt>Queued retries</dt><dd>{count(pg.retries)}</dd></div>
        <div><dt>Mean retry wait</dt><dd>{mean(pg.waitUs,pg.retries)}</dd></div>
        <div><dt>Table locks</dt><dd>{count(pg.tableWrites)}</dd></div>
        {:else}
        <div><dt>Interrupted</dt><dd>{count(pg.timeouts)}</dd></div>
        {/if}
      </dl></div>
      {#if pg.capacity}
      <div><h3>Connection pool</h3>
      <dl>
        <div><dt>Open / limit</dt><dd>{pg.open} / {pg.capacity}</dd></div>
        <div><dt>Idle</dt><dd>{pg.idle}</dd></div>
        <div><dt>Mean checkout</dt><dd>{mean(pg.poolUs,pg.checkouts)}</dd></div>
        <div><dt>Timeouts</dt><dd>{count(pg.timeouts)}</dd></div>
      </dl></div>
      {/if}
    {/if}
    {#if cluster}
      <div><h3>Realtime</h3>
      <dl>
        <div><dt>Relay records</dt><dd>{count(a.relayRecords)}</dd></div>
        <div><dt>Last poll interval</dt><dd>{a.relayPolls?count(a.relayGapMs)+" ms":"—"}</dd></div>
        <div><dt>LIVE drops</dt><dd>{count(a.liveDropped)}</dd></div>
        <div><dt>Reconnects</dt><dd>{count(a.reconnects)}</dd></div>
      </dl></div>
    {/if}
    {#if a.uploads}
      {const u=$derived(a.uploads)}
      <div class="uploads">
        <h3>Upload capacity</h3>
        <dl>
          <div><dt>Active / limit</dt><dd>{count(u.active)} / {count(u.limit)}</dd></div>
          <div><dt>Scratch space</dt><dd>{binarySize(u.bytes)} / {binarySize(u.capacity)}</dd></div>
          <div><dt>Waiting</dt><dd>{count(u.waiting)}</dd></div>
          <div><dt>Draining</dt><dd>{count(u.draining)}</dd></div>
          <div><dt>Declined</dt><dd>{count(u.declined)}</dd></div>
        </dl>
      </div>
    {/if}
    {#if a.database && Object.keys(a.database.conflictsByTable).length}
      <div class="hot">
        <span>Conflicts by table</span>
        {#each Object.entries(a.database.conflictsByTable).sort((a,b)=>b[1]-a[1]) as [name,n]}
          <code>{name} · {count(n)}</code>
        {/each}
      </div>
    {/if}
    <p>Totals and averages cover this process’s uptime. {#if a.database?.capacity}Mean retry wait includes queued attempts only. {/if}Scratch space shows bytes reserved by uploads.</p>
  </div>
{/snippet}

<section class="op-panel processes" aria-label={cluster?"API replicas":"Server activity"}>
  <div class="op-panel-head">
    <h2>{#if cluster}<Workflow size={19}/>API replicas{:else}<Activity size={19}/>Server activity{/if}</h2>
    <div class="tools">
      {#if sample}<span>As of {new Date(sample.at).toLocaleTimeString()}</span>{/if}
      <Button icon={RefreshCw} class="small" disabled={pending} onclick={()=>revision++}>{pending?"Checking…":"Check now"}</Button>
    </div>
  </div>
  {#if failed || (sample&&!rows.length)}
    <p class="message" role="status">Process details unavailable. Check again to retry.</p>
  {:else if !sample}
    <p class="message" role="status">Checking API processes…</p>
  {:else}
    {#if cluster}
      <div class="summary">
        <strong><Server size={16}/>{rows.length} connected</strong>
        <span><RadioTower size={16}/>{waiting?"Connections pending":count(connected)+" live connection"+(connected===1?"":"s")}</span>
        <span class={["op-status",{good:workers&&leaders.length===1,warn:workers&&leaders.length!==1}]}>
          {workers?leaders.length===1?"Maintenance assigned":"Check maintenance":"Maintenance disabled"}
        </span>
      </div>
    {/if}
    {#each rows as node (node.id)}
      {const a=$derived(node.sample)}
      {const label=$derived(a?.name??(cluster?"API "+node.id:"This server"))}
      <details>
        <summary>
          <span class="glyph"><Server size={17}/></span>
          <span class="node">
            <strong><bdi>{label}</bdi></strong>
            {#if cluster}<small>Session {node.id}{node.local?" · Served this check":""}</small>
            {:else}<small>{summary.host.backend}</small>{/if}
          </span>
          <span class="role">{node.leader?"API + workers":"API"}</span>
          <span class="stat"><small>Uptime</small>{a?duration(a.uptimeSecs):"—"}</span>
          <span class="stat"><small>Live sockets</small>{a?count(a.connections):"—"}</span>
          <span class="stat pool">{#if a?.database?.capacity}<small>Pool in use</small>{count(a.database.open-a.database.idle)} / {a.database.capacity}{:else}<small>Uploads</small>{a?.uploads?count(a.uploads.active):"—"}{/if}</span>
          {#if cluster}
            <span class={["op-status",{good:!!fresh(node),warn:!fresh(node)}]}>
              {node.ageMs===null||!a?"Awaiting data":!fresh(node)?"Delayed":node.ageMs<1000?"Current":duration(Math.floor(node.ageMs/1000))+" ago"}
            </span>
          {/if}
          <span class="chevron"><ChevronDown size={17}/></span>
        </summary>
        {#if a}{@render metrics(a)}{:else}<p class="message">Waiting for this replica’s first sample. Check again in a few seconds.</p>{/if}
      </details>
    {/each}
  {/if}
</section>

<style>
  .processes{font-variant-numeric:tabular-nums;overflow:hidden}
  .tools,.summary,.summary strong,.summary span,.hot{display:flex;align-items:center;flex-wrap:wrap;gap:9px}
  .tools,.message,.metrics p,.hot,small{font-size:12px;color:var(--muted)}
  .message{padding:22px}
  .summary{padding:13px 22px;gap:10px 24px;background:#f8fafe;font-size:13px;color:#425570}
  .summary :global(svg){color:#5974ac}
  .summary .op-status{margin-left:auto}
  details{border-top:1px solid #edf0f5}
  summary{display:flex;gap:16px;align-items:center;list-style:none;cursor:pointer;padding:16px 22px;font-size:13px}
  summary::-webkit-details-marker{display:none}
  summary:hover,summary:focus-visible{background:#f9fbff}
  summary:focus-visible{outline:2px solid var(--blue);outline-offset:-3px}
  .glyph,.chevron{display:grid;place-items:center;flex:none;color:#617596}
  .glyph{width:34px;height:34px;background:#eff4ff;border-radius:10px;color:var(--blue)}
  .node,.stat{display:grid;gap:4px}
  .node{flex:1.8;min-width:0;overflow-wrap:anywhere}
  .stat{flex:1;min-width:0}
  .role{flex:1.2;color:#475a76;font-size:12px;font-weight:550}
  details[open] .chevron{transform:rotate(180deg)}
  .metrics{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:16px 28px;padding:4px 22px 18px}
  .metrics.cluster{grid-template-columns:repeat(4,minmax(0,1fr))}
  dl{font-size:12px;margin:0;display:grid;gap:9px}
  h3{font-size:12px;margin:0 0 9px;padding:9px 0;font-weight:630;border-bottom:1px solid var(--line)}
  dl div{display:flex;gap:9px;justify-content:space-between;flex-wrap:wrap}
  div>dt{color:var(--muted)}
  dd{margin:0;font-weight:570}
  .metrics p,.hot,.uploads{grid-column:1/-1}
  .uploads dl{grid-template-columns:repeat(auto-fit,minmax(120px,1fr));gap:15px}
  .uploads dl div{flex-direction:column;gap:4px}
  .uploads dd{overflow-wrap:anywhere}
  .metrics p{line-height:1.5}
  code{overflow-wrap:anywhere;color:var(--ink);padding:3px 6px;border-radius:4px;background:#f0f4fb}
  @media(max-width:1120px){.glyph{display:none}.metrics,.metrics.cluster{grid-template-columns:repeat(2,minmax(0,1fr))}}
  @media(max-width:760px){
    .summary,summary,.metrics{padding-inline:15px}
    summary{display:grid;grid-template-columns:repeat(3,minmax(0,1fr)) 17px;gap:13px 8px}
    .node{grid-column:1/3}
    .role{text-align:right}
    .chevron{grid-area:1/4}
    .pool{grid-column:3/-1}
    .summary{gap:12px}
    .summary .op-status{margin-left:0}
    summary .op-status{grid-column:1/-1;justify-self:start}
    .tools>span{display:none}
    small{font-size:11px}
  }
  @media(max-width:480px){.metrics,.metrics.cluster{grid-template-columns:1fr}}
</style>
