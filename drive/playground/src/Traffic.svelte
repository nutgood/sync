
<script lang="ts">
  import Source from "./Source.svelte";
  import { ArrowRight, ArrowLeft, Database, Box, HardDrive, Radio, ArrowDownToLine, ArrowUpFromLine, Search, CornerDownRight, CircleX, ChevronRight, Download } from "@lucide/svelte";
  import { tick } from "svelte";
  import { match,type Lab } from "./lab.svelte";
  import { label, bytes, route, writes, type Entry } from "./model";
  import Transaction from "./Transaction.svelte";
  import { save } from "./save";
  let {lab}:{lab:Lab}=$props();
  let q=$state("");
  let kind=$state("all");
  let events=$derived(lab.activeRun.events);
  const req=(e:Entry)=>e.request??e.id;
  let groups=$derived.by(()=>{
    const buckets=new Map<number,Entry[]>();
    for(const e of events){
      const group=buckets.get(req(e))??[];
      group.push(e);
      buckets.set(req(e),group);
    }
    return [...buckets.values()].map(entries=>{
      const start=entries[0], reply=entries.find(e=>e.kind==="response");
      const end=entries.at(-1)!;
      const tx=entries.filter(e=>e.kind==="tx");
      const nw=tx.flatMap(t=>t.ops??[]).filter(c=>writes.has(c.op)).length;
      const error=Boolean(reply?.error||reply?.lost||(reply?.status??0)>=400||tx.some(e=>!e.ok)||start.kind==="error");
      return {id:req(start),start,entries,reply,end,tx,nw,error};
    });
  });
  let needle=$derived(q.trim().toLowerCase());
  let filtered=$derived(groups.filter(g=>{
    if(kind==="failed"?!g.error:kind==="sql"?!g.tx.length:kind!=="all"&&g.start.kind!==kind)return false;
    if(!needle)return true;
    return [g.start.device,g.start.path,label(g.start),g.reply?.code,g.reply?.status,...g.entries.flatMap(e=>e.ops?.map(c=>c.table)??[])].join(" ").toLowerCase().includes(needle);
  }));
  let current=$derived(events.find(e=>e.id===(lab.selectedRequest??lab.frame?.end)));
  let group=$derived(filtered.find(g=>g.id===(current?req(current):0))
    ??filtered.findLast(g=>g.nw>0)??filtered[0]);
  let list:HTMLDivElement;
  let detail:HTMLElement;
  let start=$derived(group?.start);
  let response=$derived(group?.reply);
  let actions=$derived(group?.entries.filter(e=>["tx","object","local"].includes(e.kind))??[]);
  let expanded=$derived(actions.find(e=>e.id===lab.selectedRequest)
    ??actions.find(e=>e.ops?.some(c=>writes.has(c.op)))??actions[0]);
  $effect(()=>{
    const id=group?.id;
    void tick().then(()=>{
      const row=list?.querySelector<HTMLElement>('[data-event="'+id+'"]');
      if(row&&(row.offsetTop<list.scrollTop||row.offsetTop+row.offsetHeight>list.scrollTop+list.clientHeight)){
        list.scrollTop=Math.max(0,row.offsetTop-list.clientHeight/2+row.offsetHeight/2);
      }
      if(detail)detail.scrollTop=0;
    });
  });
  function exportTrace(){
    save("sync-trace-"+events[0]?.id+".json",new Blob([JSON.stringify({action:lab.activeRun.title,events},null,2)],{type:"application/json"}));
  }
</script>

<div class="traffic">
  <section class="rail">
    <div class="filters">
      <label><Search size={14}/><input aria-label="Search events" type="search" placeholder="Path, table or device" bind:value={q}/></label>
      <select aria-label="Filter events" bind:value={kind}>
        <option value="all">All events</option><option value="request">HTTP</option><option value="frame">Realtime</option>
        <option value="sql">Database</option><option value="local">Local commits</option><option value="sdk">SDK events</option><option value="failed">Failures</option>
      </select>
      <button class="icon" title="Download redacted trace" aria-label="Download trace" onclick={exportTrace}><Download size={15}/></button>
    </div>
    <div class="grid headers"><span>+ms</span><span>Client</span><span>Protocol</span><span>SQLite</span><span>Result</span></div>
    <div class="trace" bind:this={list}>
      {#each filtered as g (g.id)}
        {const e=$derived(g.start)}

        <button class={["grid","event",{selected:g===group,failed:g.error}]} data-event={g.id} aria-pressed={g===group}
          title={e.path??label(e)} onclick={()=>lab.locate(g.end.id)}>
          <span class="when">{e.at-events[0].at}</span>
          <span class="client">{e.device??"Server"}</span>
          <span class="action">
            <span class={["dot",{down:e.direction==="down",store:e.kind==="local"}]}></span>
            {#if e.method}<span class={["method",{get:e.method==="GET"}]}>{e.method}</span><span class="url">{route(e.path)}</span>
            {:else if e.kind==="frame"}<Radio size={13}/>{label(e)}
            {:else if e.kind==="local"}<HardDrive size={13}/>{label(e)}
            {:else}{label(e)}{/if}
          </span>
          <span class="tx">
            {#if g.tx.length}
              <span class={["db",{committed:g.nw>0}]}><Database size={12}/>{g.tx.length}</span>
            {/if}
            {#if g.entries.some(a=>a.kind==="object")}<Box size={12}/>{/if}
          </span>
          <span class="status">{#if g.reply?.lost}Lost{:else if g.reply?.status}{g.reply.status}{:else if g.error}<CircleX size={13}/>{:else if e.kind==="frame"}{bytes(e.bytes)}{:else if e.kind==="local"}{e.ops?.length} ops{:else}—{/if}</span>
        </button>
      {:else}<p>No matching events in this trace.</p>{/each}
    </div>
    <div class="summary">
      <span>{filtered.length} steps</span><span>{events.filter(e=>e.kind==="tx").length} transactions</span>
      <span><ArrowUpFromLine size={12}/>{bytes(events.filter(e=>e.kind==="request"||e.direction==="up").reduce((n,e)=>n+(e.bytes??0),0))}</span>
      <span><ArrowDownToLine size={12}/>{bytes(events.filter(e=>e.kind==="response"||e.direction==="down").reduce((n,e)=>n+(e.bytes??0),0))}</span>
    </div>
  </section>
  <section class="detail" bind:this={detail}>
    {#if group&&start}
      {#key group.id}
        <div class="flow"><strong>{start.device??"Server"}</strong>
          {#if start.direction==="down"}<ArrowLeft size={15}/>{:else}<ArrowRight size={15}/>{/if}
          <strong>{start.kind==="local"?"Device store":start.kind==="frame"?"WebSocket":start.kind==="tx"?"SQLite":start.kind==="action"?"SDK":start.kind==="sdk"?"Application":"Sync server"}</strong>
          <span>#{group.id} · {group.end.at-start.at} ms</span></div>
        {#if start.path}
          <details class="path"><summary>{match(start)??label(start)}</summary><code>{start.path}</code></details>
          <div class="pills">
            <span>{start.auth==="Public"?"No session header":start.auth}</span>
            {#if start.signed}<span>MAC</span>{/if}
            {#if start.idempotent}<span>Idempotency key</span>{/if}
            <span>↑ {bytes(start.bytes)}</span>
            {#if response}<span>↓ {bytes(response.bytes)}</span>{/if}
          </div>
        {:else}
          <h3>{label(start)}</h3>
          {#if start.frame}<p>{bytes(start.bytes)} · Frame ID {start.seq} · {start.direction==="up"?"sent by client":"received from server"}</p>{/if}
        {/if}
        <Source topic={start.frame?"GET /v1/realtime":match(start)??""}/>
        {#if start.crypto}
          <button class="text-btn" onclick={()=>lab.calls(undefined,start)}>See encryption calls <ChevronRight size={14}/></button>
        {/if}
        {#if group.error}
          <div class="notice">{response?.lost?"The server replied but the client did not receive it.":response?.error??response?.code??start.error??"Transaction rolled back"}</div>
        {/if}
        {#each actions as entry (entry.id)}
          <Transaction {lab} event={entry} expanded={expanded?.id===entry.id}/>
        {/each}
        {#if start.kind==="sdk"}
          <p>The SDK delivered this event to the application.</p>
          {#if Object.keys(start.data??{}).length}<pre class="sdk-data">{JSON.stringify(start.data,null,2)}</pre>{/if}
          <button class="text-btn" onclick={()=>lab.pane="clients"}>View clients at this step</button>
        {:else if !actions.length}
          <p>{start.frame?"WebSocket messages are logged individually. Related server work appears in the timeline.":start.kind==="action"?"This is the application command. Follow the next steps to see its local changes and network traffic.":"No server storage operations were observed in this request."}</p>
        {/if}
      {/key}
    {:else}<p>Choose a step to inspect the request and storage operations.</p>{/if}
  </section>
</div>

<style>
  .sdk-data{font:12px/1.6 var(--mono);white-space:pre-wrap;overflow-wrap:anywhere;margin:10px 0;padding:10px;border-radius:8px;background:#f3f4fa;}
  .traffic{display:grid;grid-template-columns:minmax(0,1.25fr) minmax(335px,1fr);min-width:0}
  .rail,.detail{height:445px;min-width:0;overflow:auto;display:flex;flex-direction:column;font-size:12px}
  .rail{padding:15px 0 0}
  .filters,.filters label,.summary,.summary span,.flow,.pills,.action,.db,.tx{display:flex;align-items:center;gap:6px}
  .filters{padding:0 16px 10px;gap:9px}
  .filters label,.filters select{border:1px solid var(--border);height:31px;border-radius:7px;padding:0 8px;font-size:12px;color:#464f6b}
  label{flex:1;min-width:60px}
  input{font-size:12px;min-width:0;flex:1;background:none;border:0;padding:0;outline-offset:4px}
  .grid{display:grid;grid-template-columns:40px 59px minmax(0,1fr) 55px 42px;gap:5px;padding:0 14px;align-items:center}
  .headers,.summary{font-size:11px;font-weight:540;color:var(--secondary);border-bottom:1px solid var(--border);padding-block:7px}
  .trace{position:relative;overflow:auto;flex:1}
  .event{width:100%;border-bottom:1px solid #f1f2f7;min-height:34px;color:#4e566f}
  .event:hover{background:#f8f8fc}
  .event.selected{background:#f0edff;box-shadow:inset 3px 0 var(--primary);color:#5038c9}
  .client,.url,.action{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
  .action{position:relative;padding-left:17px;font-size:12px;min-height:34px}
  .action:before{content:"";position:absolute;inset:0 auto 0 5px;border-left:1px dashed #cfd4e4}
  .dot{position:absolute;left:2px;width:7px;height:7px;background:#9278ed;border-radius:50%;box-shadow:0 0 0 2px white}
  .dot.down{background:#19ae95}.dot.store{background:#8ba2bf}
  .url{font:11px var(--mono)}
  .when,.status{font-size:11px;color:var(--secondary);font-variant-numeric:tabular-nums}
  .status{color:#078165;text-align:right}
  .headers span:last-child{text-align:right}
  .failed .status{color:#c54524}
  .method,.db{border-radius:4px;font-weight:620;font-size:10px;color:#5d42c7;background:#e9e3ff;padding:2px 5px}
  .method.get,.db{color:#2b6aae;background:#e8f1fd}
  .db{gap:3px}.db.committed{color:#08785c;background:#dff7f0}
  .summary{padding:11px 16px;gap:12px;border-top:1px solid var(--border);border-bottom:none;flex-wrap:wrap}
  .summary span:nth-child(3),.flow span{margin-left:auto}
  .detail{background:#fbfbfe;border-left:1px solid var(--border);padding:18px;gap:9px;overflow-wrap:anywhere}
  .detail>*{flex-shrink:0}
  .flow{color:var(--primary);flex-wrap:wrap}
  .flow span{color:var(--secondary);font-size:11px}
  .pills{flex-wrap:wrap;margin-bottom:4px}
  .pills span{padding:3px 6px;border-radius:4px;font-size:11px;background:#eff1f7;color:#55607b}
  .path summary{cursor:pointer;font:600 12px/1.5 var(--mono)}
  .path code{font-size:11px;display:block;margin-top:6px}
  .notice{padding:8px 10px;border-radius:7px;background:#fff0e9;color:#ad4f2d}
  p{line-height:1.6;color:var(--secondary)}
  .trace p{padding:14px}
  @container workspace (max-width:870px){.traffic{grid-template-columns:100%}.rail{height:340px}.detail{height:auto;max-height:480px;border-left:0;border-top:1px solid var(--border)}}
  @container workspace (max-width:510px){.grid{grid-template-columns:49px minmax(0,1fr) 43px 31px;padding:0 9px;font-size:11px}.when,.headers span:first-child,.tx :global(>svg){display:none}.detail{padding:14px}.summary{gap:8px}.filters{padding-inline:10px}}
</style>
