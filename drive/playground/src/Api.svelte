
<script lang="ts">
  import Source from "./Source.svelte";
  import { ArrowRight, ArrowUpRight, Check, Circle, Code2, Search, Play, ChevronRight, Database } from "@lucide/svelte";
  import { calls as core,extensions,appCalls,callSets,match,type Lab,type ApiSet } from "./lab.svelte";
  import { scenes } from "./scenes";
  import { destination, groups } from "./tour";
  import { type Entry, type Run } from "./model";
  let {lab,onTour,explore}:{lab:Lab;onTour:(set:ApiSet)=>void;explore:(id:string)=>void}=$props();
  let filter=$state("all");
  let search=$state("");
  let active=$state("");
  let calls=$derived(callSets[lab.apiSet]);
  let covered=$derived(calls.filter(c=>lab.counts[c.call]).length);
  function switchSet(set:ApiSet){
    lab.apiSet=set;
    search="";filter="all";active="";
  }
  let items=$derived(calls.map((c,i)=>({...c,group:lab.apiSet==="apps"?(i<5?"Home and sign-in":"File history"):lab.apiSet==="extensions"?(i<2?"Small file transfers":"Shared object references"):groups.find(g=>g.last>=i)!.name,n:lab.counts[c.call]??0})));
  let filtered=$derived(items.filter(c=>(filter==="all"||(filter==="done"?c.n>0:!c.n))&&(c.call+" "+c.sdk+" "+c.group).toLowerCase().includes(search.trim().toLowerCase())));
  let item=$derived(filtered.find(c=>c.call===active)??filtered.find(c=>c.path.endsWith("/lease"))??filtered[0]);
  let scene=$derived(scenes.find(s=>s.id===destination(item?.path??"")));
  let evidence=$derived.by(()=>{
    if(!item)return [];
    const hits:{run:Run;entry:Entry;reply?:Entry;index:number;ops:number}[]=[];
    for(const [index,run] of lab.history.entries()){
      for(const e of run.events){
        if(match(e)!==item.call)continue;
        const parts=e.kind==="request"?run.events.filter(a=>a.request===e.id):[];
        const reply=parts.find(a=>a.kind==="response");
        hits.push({run,index,entry:e,reply,ops:parts.filter(a=>a.kind==="tx").length});
      }
    }
    return hits;
  });
  function locate(run:Run,id:number){
    const index=lab.history.indexOf(run);if(index<0)return;
    lab.show(index);
    lab.locate(id);
  }
</script>

<div class="api-select row">
  <div class="segments">
    <button aria-pressed={lab.apiSet==="core"} onclick={()=>switchSet("core")}>Core API · {core.length}</button>
    <button aria-pressed={lab.apiSet==="extensions"} onclick={()=>switchSet("extensions")}>Extensions · {extensions.length}</button>
    <button aria-pressed={lab.apiSet==="apps"} onclick={()=>switchSet("apps")}>Apps · {appCalls.length}</button>
  </div>
  <span class="hint">{lab.apiSet==="apps"?"Extra calls for sign-in, home folders, previews and trash.":lab.apiSet==="extensions"?"Optional grouped transfers and sharing across audiences.":"The 40 HTTP and realtime calls in the protocol reference."}</span>
</div>
<div class="explorer">
  <section class="endpoints">
    <div class="row filters">
      <label><Search size={14}/><input type="search" aria-label="Search reference calls" placeholder="Find a call or SDK method" bind:value={search}/></label>
      <select aria-label="Filter coverage" bind:value={filter}><option value="all">All calls</option><option value="todo">Remaining</option><option value="done">Exercised</option></select>
    </div>
    <div class="scroll">
      {#each filtered as c,i}
        {#if c.group!==filtered[i-1]?.group}<h4>{c.group}</h4>{/if}
        <button class={["endpoint",{active:c===item}]} aria-pressed={c===item} onclick={()=>active=c.call}>
          {#if c.n}<span class="ok"><Check size={12} strokeWidth={2.4}/></span>{:else}<Circle size={14}/>{/if}
          <span class={["method",c.method]}>{c.method}</span>
          <code>{c.path}</code><span class="hits">{c.n||"—"}</span>
        </button>
      {:else}<p class="hint">{filter==="todo"&&covered===calls.length?"All reference calls succeeded.":"No matching endpoints."}</p>{/each}
    </div>
  </section>
  <section class="selected stack">
    <div class="row"><Code2 size={16}/><h3>{covered} of {calls.length} exercised</h3>
      {#if !lab.guided}<button class="btn primary compact" onclick={()=>onTour(lab.apiSet)} disabled={!!lab.busy}><Play size={13} fill="currentColor"/>Run all {calls.length}</button>{/if}
    </div>
    <div class="bars" title="Successful reference calls grouped by area">
      {#each items as c}<button title={c.call} aria-label={"Inspect "+c.call} class={{hit:!!c.n}} onclick={()=>{search="";filter="all";active=c.call}}></button>{/each}
    </div>
    <p class="hint">{#if !lab.guided}Run all calls on a fresh, isolated instance. Your workspace stays here. {/if}Only HTTP 2xx replies received by the client and realtime WELCOME frames count.</p>
    {#if item}
      <hr class="rule"/>
      <div class="focus stack">
        <code>{item.call}</code>
        {#if item.purpose}<p class="hint">{item.purpose}</p>{/if}
        <div class="row"><span class="muted">{item.path.startsWith("/v1/references/")?"FS-CBOR":"SDK"}</span><code>{item.sdk}</code></div>
        {#key item.call}<Source topic={item.call}/>{/key}
        {#if scene}
          <button class="text-btn" onclick={()=>explore(scene!.id)}>{lab.guided?"Return to":"Open"} {scene.title}<ArrowRight size={13}/></button>
        {/if}
      </div>
      <h3>Recorded calls</h3>
      <div class="proof">
        {#each evidence as {run,entry,reply,ops}}
          <button class="row" onclick={()=>locate(run,entry.id)}>
            <span class={["badge",{warn:reply?.lost||(reply?.status??200)>=400||!!reply?.error}]}>{entry.frame??(reply?.lost?"Lost":reply?.status??"Error")}</span>
            <span>{entry.device} · {run.title}</span>
            {#if ops}<span class="row small"><Database size={12}/>{ops}</span>{/if}
            <ArrowUpRight size={14}/>
          </button>
        {:else}
          <p class="hint">{item.n?"This call is older than the 32 most recent traces.":"No calls captured yet. Run the tour or try the experiment."}</p>
        {/each}
      </div>
    {/if}
  </section>
</div>

<style>
  .api-select{padding:11px 17px;border-bottom:1px solid var(--border)}
  .explorer{display:grid;grid-template-columns:minmax(0,1.32fr) minmax(305px,1fr);min-width:0}
  .endpoints,.selected{min-width:0;height:470px;padding:16px 17px;overflow:auto}
  .endpoints{display:flex;flex-direction:column;gap:12px}
  .selected{border-left:1px solid var(--border);background:#fbfbfe;gap:10px}
  .selected>.row{justify-content:flex-start;gap:7px}
  .selected>.row .btn{margin-left:auto}
  .bars{display:flex;gap:3px;height:19px;flex-shrink:0}
  .bars button{height:100%;background:#e3e5ef;flex:1;border-radius:2px}
  .bars button.hit{background:#44c2a1}
  .bars button:hover{background:var(--primary)}
  .filters{gap:9px}
  label,select{display:flex;align-items:center;border:1px solid var(--border);border-radius:8px;padding:7px 9px;color:#54617c;font-size:12px;gap:7px;min-height:33px}
  label{flex:1;min-width:100px}
  input{border:0;min-width:0;width:100%;font-size:12px}
  select{height:33px}
  .scroll,.proof{overflow:auto;scrollbar-width:thin;flex:1;min-height:124px}
  h4{font-size:11px;font-weight:600;color:var(--secondary);padding:13px 7px 6px;border-bottom:1px solid var(--border);margin-bottom:4px}
  h4:first-child{padding-top:0}
  .endpoint{display:grid;align-items:center;gap:9px;padding:9px 7px;border-radius:7px;grid-template-columns:16px 48px minmax(0,1fr) 18px;color:#58627c;width:100%;font-size:11px}
  code{overflow-wrap:anywhere}
  .method{font-size:10px;font-weight:630;text-align:center;padding:2px 4px;border-radius:4px;background:#ebe6ff;color:#6546cf}
  .method.GET{background:#e6f1ff;color:#2c6da8}.method.DELETE{background:#ffebe9;color:#b33938}.method.PUT{background:#fff3dc;color:#a4621e}
  .hits{justify-self:end}
  .endpoint:hover,.proof button:hover{background:#f2f3fb}
  .endpoint.active{background:var(--tint);color:#4c39b0}
  .ok{background:#d7f8ee;width:15px;height:15px;border-radius:50%;color:#068564;display:grid;place-items:center}
  .focus{align-items:flex-start;gap:7px}
  .focus>code{font-size:13px;color:#332f66;font-weight:600}
  .proof button{font-size:12px;color:#505a74;width:100%;flex-wrap:nowrap;border-bottom:1px solid var(--border);padding:9px 3px}
  .proof button>span:nth-child(2){flex:1;min-width:0;overflow-wrap:anywhere}
  .proof button .row{flex-wrap:nowrap;font-size:11px}
  @container workspace (max-width:780px){.explorer{display:flex;flex-direction:column-reverse}.endpoints{height:360px}.selected{height:auto;border-left:0;border-bottom:1px solid var(--border)}.proof{max-height:134px;min-height:auto;flex:auto}}
  @container workspace (max-width:470px){.endpoints,.selected{padding:12px}.endpoint{gap:5px}.endpoint code{font-size:11px}.bars{gap:2px}}
</style>
