
<script lang="ts">
  import { ArrowUpRight, History, GitBranch, Eye, CheckCheck, RotateCcw } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { brief,bytes,type Version,type Command } from "./model";
  let {lab,device,node,space,versions=$bindable()}:{lab:Lab;device:number;space:string;node:string;versions:Version[]}=$props();
  let preview=$state<{id:string;content:string}>();
  let slot=$state(0);
  let sample=$state("Short summary");
  let derivative=$state<{id:string;slot:number;text:string}>();
  let heads=$derived(versions.filter(v=>v.head));
  let graph=$derived.by(()=>{
    const sorted=[...versions].reverse();
    const lanes=new Map<string,number>();
    const free:number[]=[];
    return sorted.map((version,i)=>{
      const available=version.parents.map(parent=>lanes.get(parent)).filter(lane=>lane!=null);
      for(const parent of version.parents){
        const lane=lanes.get(parent);
        if(lane!==undefined){lanes.delete(parent);free.push(lane)}
      }
      free.sort((a,b)=>a-b);
      const lane=free.shift()??lanes.size;
      lanes.set(version.id,lane);
      return {...version,x:i*88+48,y:30+lane*52};
    });
  });
  let bottom=$derived(Math.max(82,...graph.map(p=>p.y+41)));
  let width=$derived(graph.length*88+12);
  function author(v:Version){return lab.current!.devices.find(d=>d.id===v.device)?.label??brief(v.device,6)}
  function base(op:string,v:Version){return {op,device,node,version:v.id,space}}
  async function read(v:Version){
    const result=await lab.one("Read version #"+v.seq,base("read",v),false);
    if(result)preview={id:v.id,content:result.binary?bytes(Number(result.bytes))+" · binary · "+result.digest:String(result.text)};
  }
  async function apply(v:Version,op:"resolve"|"restore"){
    const commands:Command[]=[base(op,v),...lab.syncOrder(device),{op:"versions",device,node,space}];
    const result=await lab.run((op==="resolve"?"Resolve with":"Restore")+" #"+v.seq,commands);
    if(result){
      versions=result.at(-1)!.versions as Version[];preview=undefined;
      lab.pane="database";lab.selectedTable="version";lab.dbView="map";
      lab.focusKey=lab.current!.tables.version.rows.find(r=>r.fields?.version_id===versions[0]?.id)?.key??"";
    }
  }
  async function attachment(save:boolean){
    const target={device,node,space,slot};
    const result=await lab.run(save?"Replace a file preview":"Read a file preview",[
      ...(save?[{op:"preview-write",...target,text:sample},...lab.syncOrder(device)]:[]),
      {op:"preview-read",...target}
    ],false);
    if(result){
      const value=result.at(-1)!;
      derivative={id:String(value.version),slot:target.slot,text:value.text==null?"No preview for this version.":String(value.text)};
    }
  }
  function inspect(v:Version){
    lab.modal=null;
    lab.inspect("version",lab.current!.tables.version.rows.find(r=>r.fields?.version_id===v.id)?.key);
    lab.go("database");
  }
</script>

<div class="versions stack">
  <div class="row">
    <GitBranch size={16}/><h3>Version graph</h3>
    <span class={["badge",{warn:heads.length>1}]}>{heads.length} {heads.length===1?"head":"heads"}</span>
    <span class="hint">Each line points from a parent to a later revision.</span>
  </div>
  <div class="plot">
    <div class="chart" style:width={width+"px"} style:height={bottom+"px"}>
      <svg width={width} height={bottom} aria-hidden="true">
        {#each graph as v}
          {#each v.parents as parent}
            {const p=$derived(graph.find(g=>g.id===parent))}
            {#if p}
              <path d={"M"+p.x+" "+p.y+" C"+(p.x+39)+" "+p.y+" "+(v.x-39)+" "+v.y+" "+v.x+" "+v.y} stroke={v.head?"#9074ee":"#bbc1db"} fill="none" stroke-width="2"/>
            {/if}
          {/each}
        {/each}
      </svg>
      {#each graph as v}
        <button class={["point",{head:v.head,choice:preview?.id===v.id}]} title={"Read version "+v.id} style:left={v.x+"px"} style:top={v.y+"px"} onclick={()=>read(v)}>
          <strong>#{v.seq}</strong><span>{author(v)}</span>
        </button>
      {/each}
    </div>
  </div>
  {#if preview}
    <div class="stack preview"><div class="row"><code>{brief(preview.id,12)}</code><button class="text-btn" onclick={()=>preview=undefined}>Hide preview</button></div><pre>{preview.content||"(empty file)"}</pre></div>
  {/if}
  <div class="entries">
    {#each versions as v}
      <div class="row rev">
        <strong>#{v.seq}</strong>
        <button class="text-btn" title={"Show "+v.id+" in SQLite"} onclick={()=>inspect(v)}><code>{brief(v.id,9)}</code><ArrowUpRight size={11}/></button>
        <span>{author(v)} · {bytes(v.size)}</span>
        {#if v.head}<span class="chip">Head</span>{/if}
        <div class="spacer"></div>
        {#if v.size!=null}
          <button class="text-btn" onclick={()=>read(v)}><Eye size={13}/>Read</button>
          {#if v.head&&heads.length>1}
            <button class="btn compact" onclick={()=>apply(v,"resolve")} disabled={!lab.current?.up||!lab.current?.devices[device].online}><CheckCheck size={14}/>Keep {author(v)}</button>
          {:else if !v.head}
            <button class="text-btn" onclick={()=>apply(v,"restore")} disabled={!lab.current?.up||!lab.current?.devices[device].online}><RotateCcw size={12}/>Restore</button>
          {/if}
        {/if}
      </div>
    {:else}<p class="hint">There are no committed versions yet.</p>{/each}
  </div>
  {#if !lab.guided&&heads.length===1&&heads[0].size!=null}
    <details>
      <summary>File previews</summary>
      <p class="hint">Each version can have two previews. Try a short line of text. You can replace it without editing the file. A new file version needs new previews.</p>
      <div class="row">
        <label class="row small">Slot<select bind:value={slot}><option value={0}>0</option><option value={1}>1</option></select></label>
        <input aria-label="Preview text" class="grow" maxlength="250" bind:value={sample}/>
        <button class="btn compact" disabled={!lab.current?.up||!lab.current.devices[device].online||!sample||lab.current.devices[device].account!==heads[0].author} onclick={()=>attachment(true)}>Save preview</button>
        <button class="btn compact" onclick={()=>attachment(false)}>Read preview</button>
      </div>
      {#if derivative&&derivative.id===heads[0].id&&slot===derivative.slot}
        <pre>{derivative.text}</pre>
      {/if}
    </details>
  {/if}
</div>
<style>
  summary{color:var(--primary);font-size:13px;cursor:pointer}
  details p{margin:9px 0}
  details input{min-width:100px;width:160px}

  .versions{gap:11px}
  .plot{overflow-x:auto;background:radial-gradient(#d4d8ec .65px,transparent .9px) 0 0 / 12px 12px,#fafbff;border-radius:10px;border:1px solid var(--border)}
  .chart{position:relative;margin:auto}
  .point{position:absolute;transform:translate(-50%,-15px);font-size:11px;text-align:center;color:#67708c;display:flex;align-items:center;flex-direction:column;gap:2px}
  .point strong{height:30px;min-width:39px;display:grid;place-items:center;border:2px solid #bec5df;border-radius:18px;background:white;font-size:12px}
  .head strong{background:#eeeaff;color:var(--primary);border-color:#9984ef}
  .choice strong,.point:hover strong{background:var(--primary);border-color:var(--primary);color:white}
  .entries{max-height:264px;overflow:auto}
  .rev{padding:8px 0;border-bottom:1px solid var(--border);color:var(--secondary);font-size:12px;min-height:45px}
  .rev strong{color:#434862}
  .preview{gap:5px}
  pre{max-height:140px}
</style>
