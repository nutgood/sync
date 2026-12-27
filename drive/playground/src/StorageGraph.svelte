<script lang="ts">
  import {Box, File, Database, Layers, ArrowUpRight, ArrowLeft, ArrowRight} from "@lucide/svelte";
  import {brief,bytes,quantity,type Snapshot,type Run} from "./model";
  import type {FileLink} from "./storage";
  import type {Lab} from "./lab.svelte";
  let {lab,links,snapshot,run,live=false}:{lab:Lab;links:FileLink[];snapshot:Snapshot;run:Run;live?:boolean}=$props();
  let highlight=$state("");
  let page=$state(0);
  const limit=8;
  let ids=$derived([...new Set(links.flatMap(link=>link.parts.map(part=>part.id)))]);
  let pages=$derived(Math.max(1,Math.ceil(ids.length/limit)));
  let index=$derived(Math.min(page,pages-1));
  let chunks=$derived(ids.slice(index*limit,(index+1)*limit));
  let height=$derived(60*Math.max(links.length,chunks.length,1));
  let existing=$derived(new Set(run.start.objects.map(o=>o.key)));
  let objects=$derived(new Map(snapshot.objects.map(o=>[o.key,o])));
  let touched=$derived(new Set(run.events.filter(e=>e.kind==="object"&&e.op==="read").map(e=>e.key)));
  let refs=$derived(snapshot.tables.chunk_ref.rows);
  let selected=$derived(links.filter(v=>v.manifest===highlight||v.parts.some(p=>p.id===highlight)));
  let related=$derived(new Set(selected.flatMap(v=>[v.manifest,...v.parts.map(p=>p.id)])));
  function y(i:number,n:number){return (i+.5)*height/n}
  function open(table:string,key:string){
    if(live)lab.show(0);
    lab.inspect(table,key);lab.go("database");
  }
  function choose(id:string){
    if(live)lab.show(0);
    lab.objectKey=id;lab.pause();lab.go("objects");
  }
  function highlightLink(link:FileLink){
    return !highlight||highlight===link.manifest||link.parts.some(p=>p.id===highlight);
  }
</script>

{#if links.length}
  <div class="storage-map">
    <div class="viewport">
      <div class="chart">
        <div class="columns">
          <h5><File size={13}/> Client files</h5>
          <h5><Layers size={13}/> Manifests</h5>
          <h5><Box size={13}/> Data chunks</h5>
        </div>
        <div class="drawing" style:height={height+"px"}>
          <svg viewBox={"0 0 1000 "+height} preserveAspectRatio="none" aria-hidden="true">
            {#each links as link,i}
              {const from=$derived(y(i,links.length))}
              <g class={{dim:!highlightLink(link)}}>
                <path d={"M256 "+from+" H373"} class="input"/>
                <circle cx="364" cy={from} r="3.5"/>
                {#each chunks as id,j}
                  {#if link.parts.some(p=>p.id===id)}
                    {const to=$derived(y(j,chunks.length))}
                    <path class={{dim:!!highlight&&id!==highlight&&highlight!==link.manifest,hot:highlight===link.manifest||highlight===id}}
                      d={"M627 "+from+" C692 "+from+", 685 "+to+", 748 "+to}/>
                  {/if}
                {/each}
              </g>
            {/each}
          </svg>
          {#each links as link,i}
            {const pos=$derived(y(i,links.length)+"px")}
            <button class={["file-link","item",{dim:!highlightLink(link)}]} style:top={pos}
              title={"Open version row for "+link.name}
              onpointerenter={()=>highlight=link.manifest} onpointerleave={()=>highlight=""}
              onfocus={()=>highlight=link.manifest} onblur={()=>highlight=""}
              onclick={()=>open("version",link.version.key)}>
              <File size={16}/>
              <span><strong>{link.name}</strong><small>{link.size!=null?bytes(link.size):"Version row"}{link.version.fields?.superseded?" · historical":""}</small></span>
              <ArrowUpRight size={13}/>
            </button>
            <div class={["manifest","item",{dim:!highlightLink(link),read:touched.has(link.manifest)}]} style:top={pos}>
              <button class="target" title={"Open manifest "+link.manifest}
                onpointerenter={()=>highlight=link.manifest} onpointerleave={()=>highlight=""}
                onfocus={()=>highlight=link.manifest} onblur={()=>highlight=""}
                onclick={()=>choose(link.manifest)}>
                <Layers size={16}/>
                <span><code>{brief(link.manifest,10)}</code><small>{bytes(objects.get(link.manifest)?.bytes)} · {link.parts.length?quantity(link.parts.length,"edge"):"inline"}</small></span>
              </button>
              <button class="db" title="Open manifest state" aria-label={"Inspect manifest for "+link.name}
                onclick={()=>open("mstate",snapshot.tables.mstate.rows.find(r=>r.key.endsWith(link.manifest))?.key??"")}><Database size={14}/></button>
            </div>
          {/each}
          {#each chunks as id,j}
            {const counts=$derived(refs.filter(r=>r.key.endsWith(id)))}
            {const shared=$derived(counts.reduce((n,r)=>n+(r.count??0),0))}
            <div class={["chunk","item",{dim:!!highlight&&!related.has(id),read:touched.has(id)}]} style:top={y(j,chunks.length)+"px"}>
              <button class="target" title={"Open data chunk "+id} onpointerenter={()=>highlight=id} onpointerleave={()=>highlight=""}
                onfocus={()=>highlight=id} onblur={()=>highlight=""} onclick={()=>choose(id)}>
                <Box size={16}/>
                <span><code>{brief(id,9)}</code><small>{bytes(objects.get(id)?.bytes)} · {touched.has(id)?"read":existing.has(id)?"existing":"new"}</small></span>
              </button>
              <button class="db" disabled={!counts.length} title={quantity(shared,"reference")+" · inspect chunk_ref"}
                aria-label={"Inspect reference count for chunk "+(index*limit+j+1)}
                onclick={()=>open("chunk_ref",counts[0].key)}>×{shared}</button>
            </div>
          {:else}
            <p class="inline">{links.every(l=>objects.has(l.manifest))?"The content fits in the manifest.":"No chunk edges at this step."}</p>
          {/each}
        </div>
      </div>
    </div>
    <div class="row graph-caption">
      <span>Names come from clients. The server stores IDs and reference counts.</span>
      {#if pages>1}
        <button class="icon" aria-label="Previous data chunks" disabled={!index} onclick={()=>page=index-1}><ArrowLeft size={13}/></button>
        {index+1} / {pages}
        <button class="icon" aria-label="Next data chunks" disabled={index+1===pages} onclick={()=>page=index+1}><ArrowRight size={13}/></button>
      {/if}
    </div>
  </div>
{/if}

<style>
  .storage-map{min-width:0;overflow:hidden}
  .viewport{overflow:auto;padding:3px 0;scrollbar-width:thin}
  .chart{min-width:610px}
  .columns{display:grid;grid-template-columns:repeat(3,25.6%);justify-content:space-between}
  h5{display:flex;gap:6px;align-items:center;font-size:11px;font-weight:590;color:#626b87;margin:0 0 3px}
  .drawing{position:relative}
  svg{width:100%;height:100%;position:absolute;inset:0;overflow:visible}
  path{fill:none;stroke:#5bbca6;stroke-opacity:.53;stroke-width:1.7;vector-effect:non-scaling-stroke}
  circle{fill:#a592e4}path.input{stroke:#9278da;stroke-dasharray:4 3}
  path.hot{stroke:#08987d;stroke-width:2;stroke-opacity:1}
  .item,.target{display:flex;align-items:center;gap:8px;min-width:0;color:#5840ba;text-align:left}
  .item{position:absolute;left:0;width:25.6%;height:47px;transform:translateY(-50%);border-radius:9px;border:1px solid #dcd5f7;background:#f7f5ff;box-shadow:0 2px 3px #24265005;overflow:hidden}
  .file-link,.target{padding:6px 10px}
  .target{flex:1;height:100%;padding-right:0;color:inherit}
  .item span{flex:1;min-width:0}
  .file-link:hover,.item:has(button:hover){box-shadow:inset 0 0 0 1px currentColor}
  .manifest{left:37.2%;background:#eef6ff;border-color:#c6ddf7;color:#386fa8}
  .chunk{left:74.4%;background:#eefaf7;border-color:#b8e6da;color:#0e7c6b}
  .item.read{box-shadow:inset 0 0 0 1px currentColor}
  .item :global(svg){flex-shrink:0}
  .db{padding:5px;border-radius:6px;background:#fff9;line-height:1;font-size:12px;font-weight:600;margin-right:6px}
  .db:hover{background:white}
  .dim{opacity:.38}
  .item,.dim{transition:opacity .15s}
  .item code,.item strong,.item small{font-size:12px;line-height:1.5;font-weight:580;display:block;white-space:nowrap;text-overflow:ellipsis;overflow:hidden}
  .item small,.inline,.graph-caption{font:11px/1.5 var(--font);color:#596783}
  .inline{position:absolute;right:0;top:50%;width:25%;transform:translateY(-50%)}
  .graph-caption{gap:5px}
  .graph-caption span{margin-right:auto}
  .graph-caption button{height:24px;width:24px}
  @container workspace (max-width:860px){.file-link,.target{padding-left:7px;gap:5px}.item code{font-size:11px}.item small{font-size:10px}}
</style>
