
<script lang="ts">
  import { Laptop, Smartphone, Users, Folder, File, FolderOpen, Pin, TriangleAlert, ArrowUpRight, Layers, Clock, CloudOff } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { fullPath, bytes, brief, type Space } from "./model";

  let {lab}:{lab:Lab}=$props();
  let devices=$derived(lab.shown!.devices);
  let visible=$derived(devices.filter(d=>d.id));
  let pane=$state("tree");
  let keys=$derived([...new Set(visible.flatMap(d=>Object.keys(d.store)))].sort());
  let max=$derived(Math.max(1,...visible.flatMap(d=>Object.values(d.store))));
  function files(s:Space){
    return s.nodes.filter(n=>n.parent).map(n=>({...n,path:fullPath(n,s.nodes)})).sort((a,b)=>a.path.localeCompare(b.path));
  }
</script>
<div class="clients">
  <div class="row">
    <div class="switcher">
      <button aria-pressed={pane==="tree"} onclick={()=>pane="tree"}>Files</button>
      <button aria-pressed={pane==="store"} onclick={()=>pane="store"}>Local databases</button>
    </div>
    <p>Each device has its own keys, outbox and cache. Snapshots update after each SDK command.</p>
  </div>
  <div class="tiles" style:--clients={Math.max(1,visible.length)}>
    {#each visible as d,i}
      <section>
        <div class="row title">
          {#if i===0}<Laptop size={17}/>{:else if i===1}<Smartphone size={17}/>{:else}<Users size={17}/>{/if}
          <h3>{d.label}</h3>
          {#if d.online}<span class="badge">{d.realtime?"Realtime":"Online"}</span>{:else}<span class="badge gray"><CloudOff size={12}/>Offline</span>{/if}
          {#if !lab.guided}<button class="icon" title="Browse current files" aria-label={"Browse "+d.label} onclick={()=>{lab.device=devices.indexOf(d);lab.modal="files"}}><FolderOpen size={15}/></button>{/if}
        </div>
        <div class="metrics">
          <span>Account<code title={d.account}>{brief(d.account!,9)}</code></span>
          <span>Device<code title={d.id}>{brief(d.id!,9)}</code></span>
          <span>Pending<strong>{d.pending} · {bytes(d.bytes)}</strong></span>
        </div>
        {#if d.blocked||d.faults}<div class="warn"><TriangleAlert size={13}/>{d.blocked} blocked · {d.faults} faults</div>{/if}
        {#if pane==="tree"}
          {#each d.spaces as s}
            <button class="space" onclick={()=>lab.inspect("space_head",s.id)} title={"See the head for "+s.id}>
              <Layers size={14}/><strong>{s.name??brief(s.id)}</strong><span>{s.role} · #{s.seq}</span><ArrowUpRight size={14}/>
            </button>
            {#each files(s) as n}
              <div class={["node",{removed:n.deleted,conflict:n.conflict}]} title={n.path}>
                {#if n.kind==="Folder"}<Folder size={14}/>{:else}<File size={14}/>{/if}
                <span>{n.path}</span>
                {#if n.pinned}<Pin size={12}/>{/if}
                {#if n.conflict}<TriangleAlert size={13}/>{/if}
                {#if n.version}
                  {const version=$derived(lab.shown!.tables.version.rows.find(v=>v.fields?.version_id===n.version))}
                  {#if version}
                    <button class="text-btn" title={"Version "+n.version} onclick={()=>lab.inspect("version",version!.key)}><code>{brief(n.version,7)}</code><ArrowUpRight size={12}/></button>
                  {:else}<Clock size={12}/>{/if}
                {/if}
                <small>{bytes(n.size)}</small>
              </div>
            {:else}<p>Empty space</p>{/each}
          {:else}<p>No spaces followed yet.</p>{/each}
        {:else}
          {#each keys as k}
            {const count=$derived(d.store[k]??0)}
            {const old=$derived(lab.activeRun.start.devices.find(v=>v.id===d.id)?.store[k]??0)}
            <div class="stat">
              <span>{k}</span><div class="bar"><i style:width={count/max*100+"%"}></i></div>
              <em>{old!==count?(count>old?"+":"")+(count-old):""}</em><strong>{count}</strong>
            </div>
          {/each}
        {/if}
      </section>
    {:else}<p>Pairing devices…</p>{/each}
  </div>
</div>

<style>
  .clients{padding:15px 17px 18px;font-size:12px}
  .clients>.row{margin-bottom:12px;column-gap:15px}
  .switcher{display:flex;align-items:center;background:var(--dim);border:1px solid var(--border);border-radius:8px;padding:2px}
  .switcher button{padding:5px 9px;color:var(--secondary);font-weight:520}
  .switcher button[aria-pressed="true"]{background:white;color:var(--primary);border-radius:6px;box-shadow:0 1px 3px #1d254315}
  p{color:var(--secondary)}
  .tiles{display:grid;grid-template-columns:repeat(var(--clients),minmax(0,1fr));gap:14px;max-height:455px;overflow:auto}
  section{min-width:0;border-radius:10px;border:1px solid var(--border);padding:8px 14px 14px}
  .title{color:var(--primary);gap:7px}
  .title .icon,.space span{margin-left:auto}
  .metrics{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));background:var(--dim);border-radius:7px;padding:10px 9px;margin:6px 0 12px;gap:5px}
  .metrics span{color:var(--secondary);font-size:11px}
  .metrics code,.metrics strong{color:#434d69;display:block;padding-top:3px;overflow:hidden;text-overflow:ellipsis;font-size:11px}
  .warn,.node,.space{display:flex;align-items:center;gap:7px;line-height:1.5}
  .warn,.conflict{color:#b55d17}
  .space{width:100%;color:#5c6580;margin:12px 0 5px;border-bottom:1px solid var(--border);padding:6px 0}
  .space:hover{color:var(--primary)}
  .space strong,.node span{min-width:0;overflow:hidden;white-space:nowrap;text-overflow:ellipsis}
  .space span{flex-shrink:0;font-size:11px}
  .node{padding:7px 2px;color:#3f4965}
  .node span{flex:1}
  .node.removed span{text-decoration:line-through;color:var(--muted)}
  .node :global(svg){color:#858cb2}
  .node small{font-weight:500;color:var(--secondary);font-size:11px}
  .node code{font-size:11px}
  .stat{display:grid;grid-template-columns:minmax(106px,1fr) minmax(33px,.9fr) 24px 24px;gap:4px;color:#535c73;font-size:11px;align-items:center;border-bottom:1px solid #f2f2f6;padding:6px}
  .stat span{overflow-wrap:anywhere}
  .stat em,.stat strong{text-align:right;font-variant-numeric:tabular-nums}
  .stat em{color:var(--green);font-style:normal}
  .stat .bar{height:4px;background:#f0f0f6}
  .stat i{display:block;height:100%;border-radius:6px;background:#9074ee}
  @container workspace (max-width:865px){.tiles{grid-template-columns:repeat(auto-fit,minmax(min(285px,100%),1fr))}}
  @container workspace (max-width:600px){.clients{padding:12px}.tiles{max-height:640px}section{padding:9px}}
</style>
