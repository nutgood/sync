
<script lang="ts">
  import { HardDrive, Box, ArrowUpRight, ListTree, Database, ArrowRight, FileKey2, Layers, CornerDownRight, Search } from "@lucide/svelte";
  import Framing from "./Framing.svelte";
  import Source from "./Source.svelte";
  import StorageGraph from "./StorageGraph.svelte";
  import {fileLinks} from "./storage";
  import type { Lab } from "./lab.svelte";
  import { bytes,brief,type Row } from "./model";
  let {lab}:{lab:Lab}=$props();
  let snapshot=$derived(lab.shown!);
  let t=$derived(snapshot.tables);
  let filter=$state("");
  let added=$derived(new Set(lab.activeRun.events.filter(e=>e.kind==="object"&&e.op==="put"&&!e.existing).map(e=>e.key)));
  let all=$derived([...snapshot.objects].sort((a,b)=>Number(added.has(b.key))-Number(added.has(a.key))||b.bytes-a.bytes));
  let objects=$derived(all.filter(o=>o.key.includes(filter.trim().toLowerCase())));
  let object=$derived(objects.find(o=>o.key===lab.objectKey)??objects[0]);
  let serverBytes=$derived(all.reduce((n,x)=>n+x.bytes,0));
  let nodes=$derived(snapshot.devices.flatMap(d=>d.spaces.flatMap(s=>s.nodes)));
  let manifests=$derived(new Set(t.mstate.rows.map(r=>r.key.slice(64))));
  let hex=$derived(object?.hex.match(/.{1,32}/g)??[]);
  let refs=$derived(t.medge_rev.rows.flatMap(r=>r.key.slice(128)===object?.key?[{id:r.key.slice(64,128),name:"Chunk"}]:
    r.key.slice(64,128)===object?.key?[{id:r.key.slice(128),name:"Manifest"}]:[]));
  let versions=$derived(t.version.rows.filter(r=>r.fields?.manifest_id===object?.key));
  let relationships=$derived(fileLinks(snapshot).filter(f=>f.manifest===object?.key||f.parts.some(p=>p.id===object?.key)));
  let frame=$derived(relationships.find(f=>f.frame&&f.parts.length===1&&f.parts[0].id===object?.key&&f.frame.total===object.bytes));
  let selection=$state(0);
  let page=$derived(Math.min(selection,Math.max(0,Math.ceil(relationships.length/5)-1)));
  let jobs=$derived(lab.activeRun.events.filter(e=>e.kind==="object"&&e.key===object?.key));
  let related=$derived(object?["blob","owner_chunk","chunk_ref","mstate","mroot","space_chunk","space_manifest","medge_rev"].flatMap(k=>{
    const rows=t[k].rows.filter(r=>r.key.includes(object.key));
    if(!rows.length)return [];
    return [{k,rows}];
  }):[]);
  function name(row:Row){
    return nodes.find(n=>n.version===row.fields?.version_id)?.name??brief(String(row.fields?.version_id),12);
  }
  function ascii(line:string){
    return (line.match(/../g)??[]).map(s=>parseInt(s,16)).map(n=>n>=32&&n<=126?String.fromCharCode(n):"·").join("");
  }
</script>
<div class="objects">
  <section class="selector">
    <div class="row"><HardDrive size={16}/><h3>{all.length} {all.length===1?"object":"objects"}</h3><span>{bytes(serverBytes)}</span></div>
    <label class="filter"><Search size={13}/><input aria-label="Filter objects" type="search" placeholder="Filter by key" bind:value={filter}/></label>
    <div class="list">
      {#each objects as o}
        <button class={{chosen:o===object}} onclick={()=>{lab.pause();lab.objectKey=o.key;selection=0}} aria-pressed={o===object} title={o.key}>
          {#if manifests.has(o.key)}<Layers size={15}/>{:else}<Box size={15}/>{/if}
          <code>{brief(o.key,11)}</code><span>{bytes(o.bytes)}</span>
          <div class="meter"><i style:width={o.bytes/(serverBytes||1)*100+"%"}></i></div>
        </button>
      {:else}<p>No matching objects at this step.</p>{/each}
    </div>
  </section>
  {#if object}
    <section class="relationships">
      <h3><ListTree size={16}/>Storage relationships</h3>
      <div class="graph">
        {#each versions as row}
          <button class="node" onclick={()=>lab.inspect("version",row.key)}>
            <FileKey2 size={16}/><strong>{name(row)}</strong><span>{row.fields?.superseded?"Old version":"Version"}</span><ArrowUpRight size={12}/>
          </button>
          <span class="link"></span>
        {/each}
        <button class="node focus" onclick={()=>lab.inspect("blob",object.key)}>
          <Box size={16}/><strong>{manifests.has(object.key)?"Manifest":"Object"}</strong>
          <code>{brief(object.key,10)}</code><ArrowUpRight size={13}/>
        </button>
        {#each refs as ref}
          <div class="edge"><CornerDownRight size={16}/><button class="node" onclick={()=>{filter="";lab.objectKey=ref.id}}>{ref.name}<code>{brief(ref.id,9)}</code><ArrowRight size={13}/></button></div>
        {/each}
      </div>
      <p>File names come from the client. The server tracks object IDs and reference counts.</p>
      <h4>Related SQLite rows</h4>
      <div class="links">
        {#each related as {k,rows}}
          <button onclick={()=>lab.inspect(k,rows[0].key)} class="table">
            <Database size={12}/>{k}<span>{rows[0].count!=null?"Σ "+rows.reduce((n,r)=>n+(r.count??0),0):rows.length}</span><ArrowUpRight size={12}/>
          </button>
        {/each}
      </div>
    </section>
    <section class="binary">
      <h3><Box size={15}/>Stored bytes<span>{bytes(object.bytes)}</span></h3>
      <code class="key">{object.key}</code>
      <p>First {object.hex.length/2} bytes · Hex and ASCII</p>
      <div class="hex">
        {#each hex as line,i}
          <div><span>{(i*16).toString(16).padStart(4,"0")}</span><code>{line.match(/../g)?.join(" ")}</code><code>{ascii(line)}</code></div>
        {:else}<p>No preview at this step.</p>{/each}
      </div>
      {#if object.digest}<p>BLAKE3 prefix <code>{object.digest}</code></p>{/if}
      {#if jobs.length}
        <h4>In this trace</h4>
        <div class="row">{#each jobs as j}
          <button class="text-btn" onclick={()=>lab.locate(j.id)}>#{j.id} {j.op} · {bytes(j.bytes)}<ArrowUpRight size={12}/></button>
        {/each}</div>
      {/if}
    </section>
  {/if}
</div>

{#if relationships.length}
  <div class="connections stack">
    <div class="row">
      <h3><ListTree size={15}/>File references</h3>
      <span class="hint">{relationships.length} {relationships.length===1?"version":"versions"} using this object</span>
      {#if relationships.length>5}
        <span class="spacer"></span>
        <button class="text-btn" disabled={!page} onclick={()=>selection=page-1}>Previous</button>
        <span class="hint">{page+1} / {Math.ceil(relationships.length/5)}</span>
        <button class="text-btn" disabled={(page+1)*5>=relationships.length} onclick={()=>selection=page+1}>Next</button>
      {/if}
    </div>
    {#if frame?.frame}
      <details class="fold">
        <summary>How the laptop packed this file part</summary>
        <p class="hint">The file size comes from a client. The server can see the total length of the stored part.</p>
        <Framing items={[{name:frame.name,frame:frame.frame}]}/>
        <Source topic="framing" title="How Sync pads and splits a file part"/>
      </details>
    {/if}
    <StorageGraph {lab} links={relationships.slice(page*5,page*5+5)} {snapshot} run={lab.activeRun}/>
  </div>
{/if}
<style>
  .connections{border-top:1px solid var(--border);padding:16px 18px;font-size:12px}
  .objects{display:grid;grid-template-columns:minmax(200px,.72fr) minmax(250px,1fr) minmax(320px,1.42fr);font-size:12px}
  section{padding:18px;min-width:0;overflow:auto;height:415px}
  .selector{display:flex;flex-direction:column;gap:13px;padding:18px 12px}
  .selector>.row{padding-inline:6px;gap:6px}
  .selector>.row span,.binary h3 span{margin-left:auto;color:var(--secondary);font-size:12px;font-weight:500}
  .relationships,.binary{border-left:1px solid var(--border)}
  .binary{background:#fbfbfe}
  .filter,.list button,.node,.edge,.table,h3,.hex div{display:flex;align-items:center;gap:7px}
  .filter{color:var(--secondary);border:1px solid var(--border);padding:6px 9px;border-radius:7px;margin:0 5px}
  input{border:none;min-width:0;flex:1;font-size:12px}
  .list{overflow:auto}
  .list button{padding:10px 9px 8px;flex-wrap:wrap;gap:5px;width:100%;color:#525d79;border-radius:7px}
  .list button:hover,.table:hover,.node:hover{background:#f3f4fc;color:var(--primary)}
  .list button.chosen,.node.focus{background:var(--tint);color:var(--primary);border-color:#d4c8ff}
  .list button span{margin-left:auto;font-size:11px}
  .meter{width:100%;height:3px;background:#e9eaf2;border-radius:3px}
  .meter i{display:block;min-width:3px;height:3px;background:#8871ee;border-radius:4px}
  h4{font-weight:590;color:#3f4866;margin:18px 0 8px}
  .graph{padding-block:14px}
  .edge{padding:3px 0 0 15px;color:#848ca4}
  .link{display:block;margin-left:20px;height:16px;border-left:1px dashed #9b91d5}
  .node{flex:1;min-width:0;width:100%;padding:10px;border-radius:8px;border:1px solid var(--border);color:#4c597a}
  .node strong{min-width:0;text-overflow:ellipsis;white-space:nowrap;overflow:hidden;font-weight:570}
  .node span,.node code{margin-left:auto;font-size:11px}
  .node span{flex-shrink:0}
  p{font-size:12px;color:var(--secondary);line-height:1.58}
  .links{display:grid;grid-template-columns:repeat(auto-fill,minmax(125px,1fr));gap:6px}
  .table{border:1px solid var(--border);padding:7px;font-size:11px;border-radius:6px;color:#46638d;gap:4px;overflow-wrap:anywhere}
  .table span{margin-left:auto;font-weight:600}
  .key{display:block;overflow-wrap:anywhere;color:#616a83;margin:11px 0}
  .hex{background:#1d2239;border-radius:9px;color:#d7d9ef;margin:7px 0 10px;padding:12px;overflow:auto}
  .hex p,.hex span{color:#929abb;font:11px var(--mono)}
  .hex code{font-size:11px;white-space:pre;line-height:1.8}
  .hex code:last-child{color:#92dfca}
  @container workspace (max-width:860px){.objects{grid-template-columns:1fr 1.3fr}.binary{grid-column:1/-1;border-top:1px solid var(--border)}section{height:auto;max-height:370px}}
  @container workspace (max-width:520px){.objects{grid-template-columns:100%}.selector{max-height:220px}.relationships{border-top:1px solid var(--border)}}
</style>
