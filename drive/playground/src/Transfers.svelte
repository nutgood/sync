<script lang="ts">
  import {Boxes, ArrowUpRight, ArrowDownToLine, RefreshCw, ChevronRight} from "@lucide/svelte";
  import type {Lab} from "./lab.svelte";
  import {bytes,quantity,space,type Run} from "./model";
  import {fileLinks,transferMetrics} from "./storage";
  import StorageGraph from "./StorageGraph.svelte";
  let {lab}:{lab:Lab}=$props();
  let open=$state(false);
  let copies=$state(3);
  let size=$state(2359296);
  let mode=$state("same");
  type Batch={nodes:string[];space:string;target:number;source:number;logical:number;size:number;outcome:Run};
  let batch=$state.raw<Batch>();
  let read=$state<{bytes:number;digest:string;metrics:ReturnType<typeof transferMetrics>}>();
  let group=$state.raw<{count:number;total:number;batched:number;direct:number;latency:number;run:Run}>();
  let selected=$state(0);
  let length=$state(256);
  let offset=$state(0);
  let current=$derived(lab.current!);
  let links=$derived.by(()=>{
    if(!batch||lab.scene!=="files"||!open)return [];
    const files=fileLinks(current);
    return batch.nodes.flatMap(node=>files.filter(link=>link.node===node&&link.space===batch!.space));
  });
  let target=$derived(current.devices[batch?.target??1]);
  let node=$derived(space(target,batch?.space??"")?.nodes.find(n=>n.id===batch?.nodes[selected]&&!n.deleted));
  let matches=$derived(links.find(l=>l.node===node?.id&&l.version.fields?.version_id===node?.version));
  let blocked=$derived(!matches||!target.online||!current.up);
  let batchRun=$derived(batch&&(
    lab.history.find(r=>r.events.some(e=>e.kind==="tx"&&e.ok&&e.ops?.some(c=>
      c.op==="put"&&c.table==="version"&&links.some(l=>l.version.key===c.key))))??batch.outcome));
  let metrics=$derived(batchRun&&transferMetrics(batchRun));
  let graphRun=$derived(group?.run??(read&&lab.history[0].title.startsWith("Read sample")?lab.history[0]:batchRun));
  let seq=$state(1);
  let writable=$derived(lab.selected&&["Owner","Admin","Editor","Writer"].includes(lab.selected.role));
  let connected=$derived(lab.auto&&current.up&&current.devices[lab.device].online);
  const patterns=[["same","Identical files"],["edit","Change one byte per file"],["different","Different files"]];
  async function smallFiles(){
    copies=5;size=64000;mode="different";
    if(await send())await readBatch();
  }
  async function readBatch(){
    if(!batch||blocked)return;
    const out=await lab.one("Read selection on "+target.label,{op:"read-many",nodes:batch.nodes,device:batch.target,space:batch.space,overlap:true});
    if(!out)return;
    const files=out.files as {bytes:number}[];
    const run=lab.history[0];
    const requests=run.events.filter(e=>e.kind==="request"&&e.device===target.label);
    group={count:files.length,total:files.reduce((n,f)=>n+f.bytes,0),latency:Number(out.latency),
      direct:requests.filter(e=>e.path?.endsWith("/chunks/read")).length,
      batched:requests.filter(e=>e.path?.endsWith("/chunks/read-batch")).length,run};
    read=undefined;
  }
  function inspectReads(){
    if(!group)return;
    const i=lab.history.indexOf(group.run);
    if(i<0)return;
    lab.show(i);
    const req=group.run.events.find(e=>e.path?.endsWith("/chunks/read-batch"));
    if(req)lab.locate(req.id);
    lab.go("traffic");
  }
  async function send(){
    const sid=lab.sid;
    const device=lab.device;
    const existing=new Set(lab.selected?.nodes.map(n=>n.name));
    while([...existing].some(n=>n.startsWith("Batch "+seq+"-")))seq++;
    const files=Array.from({length:copies},(_,i)=>({
      path:"/Batch "+seq+"-"+(i+1)+".bin",sample:size,
      variant:mode==="different"?i:0,edit:mode==="edit"?i:0
    }));
    const result=await lab.mutate((connected?"Send":"Queue")+" batch "+seq,{op:"put-many",space:sid,device,files});
    if(!result)return;
    const out=lab.history[0];
    const other=current.devices.findIndex((d,i)=>i!==device&&d.online&&space(d,sid));
    const target=other>=0?other:current.devices.findIndex((d,i)=>i!==device&&space(d,sid));
    batch={nodes:result[0].nodes as string[],source:device,target:target<0?device:target,
      space:sid,size,logical:copies*size,outcome:out};
    selected=0;read=undefined;group=undefined;offset=Math.floor(size/2);length=Math.min(size-offset,256);
    seq++;
    if(connected)lab.reveal("log",sid);
    else lab.pane="clients";
    return true;
  }
  async function fetchPart(full=false){
    if(!batch||!node)return;
    const reader=batch.target;
    const end=Math.min(node.size??0,offset+length);
    const out=await lab.one("Read sample "+(full?"file":"range")+" on "+target.label,
      {op:"read",device:reader,node:node.id,space:batch.space,...(full?{}:{start:offset,end})});
    if(!out)return;
    group=undefined;
    read={bytes:Number(out.bytes),digest:String(out.digest),metrics:transferMetrics(lab.history[0])};
  }
  function commit(){
    if(!batchRun||!metrics)return;
    const i=lab.history.indexOf(batchRun);
    if(i<0)return;
    lab.show(i);lab.changes(metrics.commits[0].id);lab.go("database");
  }
</script>
<details class="transfer" bind:open>
  <summary><ChevronRight size={15}/><Boxes size={15}/>Batch transfer &amp; chunk reuse
    <span>Generate files, compare storage and test range reads</span></summary>
  <div class="stack contents">
    <div class="row bottom">
      <label class="control"><span>Files</span><select aria-label="Batch file count" bind:value={copies}>
        {#each [1,2,3,4,5] as n}<option value={n}>{n}</option>{/each}
      </select></label>
      <label class="control grow"><span>Size per file</span><select bind:value={size}>
        {#each [1024,64000,131072,1048576,2359296,8388608] as n}<option value={n}>{bytes(n)}</option>{/each}
      </select></label>
      <label class="control grow"><span>Sample data</span><select aria-label="Batch pattern" disabled={copies<2} bind:value={mode}>
        {#each patterns as [id,title]}<option value={id}>{title}</option>{/each}
      </select></label>
      <button class="btn primary" disabled={!writable} onclick={send}>{connected?"Send batch":"Queue batch"} <span>{bytes(copies*size)}</span></button>
    </div>
    <p class="hint">One SDK transaction writes {quantity(copies,"file")} to {lab.selected?.name||"this space"} on {current.devices[lab.device].label}. Samples are repeatable. Send the same batch again to measure reuse.</p>
    <div class="row">
      <button class="btn compact" onclick={smallFiles} disabled={!connected||!writable||!current.devices.some((d,i)=>i!==lab.device&&d.online&&space(d,lab.sid))}>Try five small files</button>
      <span class="hint grow">Write 5 distinct samples, then overlap the reads on another device at a minimum of 20 ms per request.</span>
    </div>
    {#if batch&&batchRun&&metrics}
      <div class="boxed stack">
        <div class="row">
          <h3>Latest batch</h3>
          {#if metrics.commits.length&&lab.history.includes(batchRun)}
            <button class="text-btn" onclick={commit}>{quantity(metrics.commits.length,"log commit")}<ArrowUpRight size={13}/></button>
          {/if}
          <span class="spacer"></span>
          <span class="hint">{current.devices[batch.source].label} · {quantity(batch.nodes.length,"file")}</span>
        </div>
        <div class="metrics">
          {#each [["File data",batch.logical],["HTTP + frames sent",metrics.upload],["New object bytes",metrics.stored]] as [name,amount]}
            <div>
              <small>{name}</small>
              <strong>{bytes(Number(amount))}</strong>
              <div class="meter"><i style:width={Number(amount)/Math.max(1,metrics.upload,batch.logical,metrics.stored)*100+"%"}></i></div>
            </div>
          {/each}
        </div>
        <p class="hint">Totals for “{batchRun.title}” include protocol bodies and {quantity(metrics.objects,"new object")}. Object bytes include manifests and any encryption overhead.</p>
        {#if links.length&&graphRun}
          <StorageGraph {lab} {links} snapshot={current} run={graphRun} live/>
        {:else}
          <div class="row">
            <span class="hint grow">No matching server revisions yet. Check the outbox and sync this device.</span>
            <button class="btn compact" onclick={()=>lab.sync()}><RefreshCw size={13}/>Sync batch</button>
          </div>
        {/if}
      </div>
      {#if links.length}
        <div class="row bottom">
          <label class="control grow"><span>Read on {target.label}</span>
            <select aria-label="Sample to read" bind:value={selected} onchange={()=>read=undefined}>
              {#each batch.nodes as id,i}
                <option value={i}>{links.find(l=>l.node===id)?.name??"File "+(i+1)}</option>
              {/each}
            </select>
          </label>
          <label class="control amount"><span>Start byte</span><input type="number" min="0" max={batch.size-1} bind:value={offset} oninput={()=>read=undefined}/></label>
          <label class="control amount"><span>Byte count</span><input type="number" min="1" max={batch.size} bind:value={length} oninput={()=>read=undefined}/></label>
          <button class="btn" disabled={blocked||!Number.isInteger(offset)||!Number.isInteger(length)||offset<0||offset>=batch.size||length<1||length>batch.size} onclick={()=>fetchPart()}>Read byte range</button>
          <button class="btn" disabled={blocked} onclick={()=>fetchPart(true)}><ArrowDownToLine size={14}/>Read full file</button>
          {#if batch.nodes.length>1&&batch.size<=131072}
            <button class="btn" disabled={blocked} onclick={readBatch}>Read together</button>
          {/if}
        </div>
        {#if blocked}
          <p class="hint">Connect {target.label} and sync to read this file.</p>
        {:else if group}
          <div class="tip ok">
            {target.label} read <strong>{quantity(group.count,"file")} · {bytes(group.total)}</strong> at {group.latency} ms per request.
            The SDK issued <strong>{quantity(group.direct,"single read")}</strong> and <strong>{quantity(group.batched,"grouped read")}</strong>.
            {#if lab.history.includes(group.run)}
              <button class="text-btn" onclick={inspectReads}>Inspect grouped reads<ArrowUpRight size={12}/></button>
            {/if}
          </div>
        {:else if read}
          <div class="tip ok">
            {target.label} received <strong>{bytes(read.bytes)}</strong> of file data.
            The object store read <strong>{bytes(read.metrics.read)}</strong> and the server returned <strong>{bytes(read.metrics.download)}</strong> including protocol overhead.
            BLAKE3 prefix <code>{read.digest}</code>.
            <button class="text-btn" onclick={()=>lab.go("traffic")}>Inspect transfer<ArrowUpRight size={12}/></button>
          </div>
        {/if}
      {/if}
    {/if}
  </div>
</details>

<style>
  .transfer{margin:-22px 0 -7px;border-top:1px solid #eeeff5;padding-top:11px}
  .transfer[open]{margin-bottom:0}
  summary{display:flex;align-items:center;gap:7px;color:#515977;list-style:none;cursor:pointer;font-size:12px;font-weight:570}
  summary:hover{color:var(--primary)}
  summary::-webkit-details-marker{display:none}
  details[open] summary :global(svg:first-child){transform:rotate(90deg)}
  summary span{margin-left:auto;color:var(--secondary);font-weight:400}
  .contents{padding-top:16px}
  .primary span{font-weight:460;opacity:.87}
  .metrics{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:20px}
  .metrics>div{display:flex;flex-direction:column;gap:4px}
  small{color:#616b83;font-size:12px}
  strong{font-size:15px;font-variant-numeric:tabular-nums}
  .meter{height:5px;border-radius:5px;background:#ebebf5}
  i{display:block;height:100%;border-radius:5px;background:#8964d4}
  .metrics>div:nth-child(2) i{background:#578bea}
  .metrics>div:last-child i{background:#26ae8f}
  .amount{max-width:120px}
  .tip strong{font-size:inherit}.tip button{margin-left:6px}
  @container workspace (max-width:700px){
    .transfer{margin-top:-13px}
    summary span{display:none}
    .metrics{gap:9px}.metrics strong{font-size:13px}
    .metrics small{min-height:32px;font-size:11px}
    .amount{max-width:105px}
  }
</style>
