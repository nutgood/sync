<script lang="ts">
  import { ArrowRight, ArrowUpRight, Star, Activity, Plus, Smartphone, Laptop, FileText, Database, GitMerge, Unplug, Check, Play, ListMusic } from "@lucide/svelte";
  import {brief,bytes,type ViewResult,type Command} from "./model";
  import type {Lab} from "./lab.svelte";
  import TableLinks from "./TableLinks.svelte";
  import Log from "./Log.svelte";
  let {lab}:{lab:Lab}=$props();
  let tab=$state("Event stream");
  let devices=$derived(lab.current!.devices.slice(0,2));
  let app=$derived(devices[0].application);
  let phone=$derived(devices[1].application);
  let connected=$derived(lab.current!.up&&devices.every(d=>d.online));
  let device=$state(0);
  let source=$derived(devices[device]);
  let rows=$derived(source.application?.index.rows??[]);
  let id=$state("");
  let recording=$derived(rows.find(r=>r.id===id)??rows[0]);
  let name=$state("Owls");
  let place=$state("Forest");
  let tag=$state("night");
  let note=$state("An owl calls from a nearby branch.");
  let rating=$state(4);
  let increment=$state(2);
  let message=$state("");
  let mode=$state("verify");
  let prefix=$state("");
  let min=$state(1);
  let limit=$state(10);
  let checked=$state<ViewResult>();
  let publication=$state<{manifest:string;seq:number;entries:number;bytes:number;pages:number}>();
  let verified=$derived(app&&phone&&app.count===phone.count&&app.entries.every((e,i)=>e.id===phone!.entries[i]?.id&&!e.pending)&&app.entries.length===phone.entries.length);
  async function open(){
    await lab.run("Set up the recording catalog",[{op:"app-open"},...lab.syncOrder(0)]);
    if(app)lab.reveal("log",app.space);
  }
  async function pair(){
    const stopLive=devices.flatMap((d,device)=>d.listening?[{op:"live",device,on:false}]:[]);
    const cmds:Command[]=[...stopLive,...lab.connections(false),{op:"app-play",count:1},{op:"app-play",device:1,count:2}];
    if(await lab.run("Count plays on disconnected clients",cmds,false))lab.pane="clients";
  }
  async function merge(){
    if(await lab.run("Reconcile play events",[...lab.connections(true),...lab.reconcile()]))lab.reveal("log",app!.space);
  }
  async function compact(){
    const v=await lab.mutate("Replace stream prefix with a snapshot",{op:"app-compact",device:0},true);
    if(v)message="Snapshot covers sequence "+v[0].through+". The reducer restarted at "+v[0].count+" plays.";
  }
  async function add(){
    const v=await lab.mutate("Add "+name,{op:"app-add",device,text:name.trim(),place:place.trim(),tag,note,stars:rating});
    if(v){id=String(v[0].id);message="Recording and attachment added on "+source.label+"."}
  }
  async function rate(stars:number){
    message="";
    id=recording.id;
    await lab.mutate("Set rating to "+stars,{op:"app-rate",device,node:id,stars});
  }
  async function inspect(invalid=false){
    const val=await lab.one(invalid?"Test a text rating":"Read attached note",{op:invalid?"app-invalid":"app-note",device,node:recording.id},false);
    if(val)message=invalid?"SDK rejected the write before sync. "+val.rejected:val.name+" — "+val.text;
  }
  async function publish(){
    const result=await lab.run("Publish byPlace from the laptop",[{op:"app-publish"},...lab.syncOrder(0)]);
    if(result){publication=result[0] as typeof publication;checked=undefined;lab.reveal("log",app!.space)}
  }
  async function query(after?:string){
    const v=await lab.one("Query the phone index",{op:"app-index",device:1,mode,place:prefix,min,limit,after},false);
    if(v)checked=v as unknown as ViewResult;
  }
  function go(seq:number){
    lab.reveal("log",app!.space+seq.toString(16).padStart(16,"0"),true);
  }
</script>

<div class="stack">
  <div class="row between">
    <div class="segments">{#each ["Event stream","Metadata","Index","Signed log"] as name}
      <button aria-pressed={tab===name} onclick={()=>{tab=name;message=""}}>{name}</button>
    {/each}</div>
    {#if app}<span class="row small muted"><ListMusic size={15}/> Field recordings · {app.index.total} tracks</span>{/if}
  </div>
  {#if tab==="Signed log"}
    <Log {lab}/>
  {:else if !app}
    <div class="split">
      <div class="boxed stack">
        <h3>Field recordings</h3>
        <p class="hint">Create a catalog with three example records and attachments. Play counts are small events in an application-defined stream. Each device folds them into a total.</p>
        <div class="row"><button class="btn primary" disabled={!connected} onclick={open}>Start catalog <ArrowRight size={15}/></button>
          {#if !connected}<span class="muted">Connect both devices and the server.</span>{/if}
        </div>
      </div>
      <div class="boxed stack">
        <h3>Explore the application data</h3>
        <p class="hint">Change a rating offline. Publish the location index and verify it on the phone. Open a signed log batch on either device and compare its contents with the server’s view.</p>
      </div>
    </div>
    {#if devices[0].applicationError}<div class="tip warn">{devices[0].applicationError}</div>{/if}
  {:else if tab==="Event stream"}
    <div class="row between">
      <span class="row small"><Activity size={15}/>plays · v1 <span class={["badge",{warn:!verified}]}>{verified?"Same events":"Waiting to merge"}</span></span>
      <div class="row tight">
        <button class="btn" disabled={!phone} onclick={pair}><Unplug size={14}/>Play on both offline</button>
        <button class="btn primary" disabled={!lab.current!.up} onclick={merge}><GitMerge size={15}/>Reconnect & merge</button>
      </div>
    </div>
    <div class="split">
      {#each devices as d,i}
        {const s=$derived(d.application)}
        <div class="boxed stack">
          <div class="row between">
            <div class="row small">{#if i}<Smartphone size={15}/>{:else}<Laptop size={15}/>{/if}<h3>{d.label}</h3>
              <small class="muted">{d.online?"Online":"Offline"}</small>
            </div>
            {#if s}<strong class="plays">{s.count} {s.count===1?"play":"plays"}</strong>{/if}
          </div>
          {#if s}
            <div class="chain">
              {#each s.entries as e}
                {const mine=$derived(e.device===devices[0].id)}
                <button class={{draft:e.pending,fromLaptop:mine}} disabled={e.pending} title={"Event "+e.id} onclick={()=>go(e.seq)}>
                  <span>{e.through?"Snapshot":mine?"Laptop":"Phone"}</span>
                  <strong>{e.through?"=":"+"}{e.value}</strong>
                  <small>{e.pending?"Queued":e.through?"to #"+e.through:"#"+e.seq}</small>
                </button>
              {/each}
            </div>
            <div class="row between">
              <span class="hint">Verified through #{s.verified}</span>
              <button class="btn compact" aria-label={"Play on "+d.label} onclick={()=>lab.mutate("Play on "+d.label,{op:"app-play",device:i,count:increment})} disabled={!Number.isInteger(increment)||increment<1||increment>500}><Play size={12}/> Add {increment}</button>
            </div>
            {#if s.entries.length===64}<small>Showing the first 64 stream entries. Totals include the full stream.</small>{/if}
          {:else}<p class="hint">{d.applicationError??"Waiting for the first sync."}</p>{/if}
        </div>
      {/each}
    </div>
    <div class="row bottom">
      <label class="control plays-in">Plays per event<input type="number" min="1" max="500" bind:value={increment}/></label>
      <div class="grow hint">A regular entry adds plays. A snapshot replaces the earlier entries with a starting total. Select a committed entry to see its encrypted batch.</div>
      <button class="btn compact" disabled={!connected||!verified} onclick={compact}>Compact stream</button>
    </div>
    {#if message}<div class="tip ok">{message}</div>{/if}
    <TableLinks {lab} tables={[["log",app.space],["space_head",app.space],["position",app.space]]}/>
  {:else if tab==="Metadata"}
    <div class="row between">
      <div class="segments">{#each devices as d,i}<button aria-pressed={device===i} onclick={()=>{device=i;message=""}}>{d.label}</button>{/each}</div>
      <span class="hint">place · text &nbsp; stars · integer &nbsp; notes · blob reference &nbsp; tags · list</span>
    </div>
    <div class="split">
      <div class="boxed stack">
        {#each rows as r}
          <button class={["record",{selected:r.id===recording?.id}]} onclick={()=>{id=r.id;message=""}}>
            <span>{r.name}</span><small>{r.place}</small><span>{r.stars} ★</span>
          </button>
        {:else}<p class="hint">No records here yet.</p>{/each}
      </div>
      {#if recording}
        <div class="boxed stack">
          <h3>{recording.name}</h3>
          <div class="row small">
            {#each [1,2,3,4,5] as n}
              <button class="star" aria-label={"Rate "+n} aria-pressed={n===recording.stars} onclick={()=>rate(n)}><Star size={18} fill={n<=recording.stars?"currentColor":"none"}/></button>
            {/each}
            <button class="text-btn" onclick={()=>inspect(true)}>Try a text rating</button>
          </div>
          <div class="row"><button class="btn compact" onclick={()=>inspect()}><FileText size={14}/> Read attached note</button></div>
          {#if message}<div class="tip">{message}</div>{/if}
        </div>
      {/if}
    </div>
    <details class="fold"><summary>Add a recording</summary>
      <div class="stack">
        <div class="row">
          <label class="control grow">Name<input bind:value={name} maxlength={100}/></label>
          <label class="control grow">Place<input bind:value={place} maxlength={92}/></label>
          <label class="control grow">Tag<input bind:value={tag} maxlength={96}/></label>
          <label class="control grow">Stars<input type="number" bind:value={rating} min="1" max="5"/></label>
        </div>
        <div class="row bottom">
          <label class="control grow">Attachment<input bind:value={note} maxlength={4096}/></label>
          <button class="btn primary" disabled={!name.trim()||name.includes("/")||!place.trim()||!Number.isInteger(rating)||rating<1||rating>5} onclick={add}>Add recording</button>
        </div>
      </div>
    </details>
    <TableLinks {lab} tables={[["log",app.space],["version",app.space],"blob"]}/>
  {:else}
    <div class="row between">
      <span class="hint">byPlace · ordered by place, rating, then node ID.</span>
      <button class="btn" disabled={!connected} onclick={publish}>Publish index</button>
    </div>
    {#if publication}
      <div class="tip ok row">
        <span>{publication.entries} entries · {publication.pages} sealed pages · {bytes(publication.bytes)} covering #{publication.seq}</span>
        <button class="text-btn" onclick={()=>{lab.show(0);lab.objectKey=publication!.manifest;lab.go("objects")}}>Open root {brief(publication.manifest)} <ArrowUpRight size={13}/></button>
      </div>
    {/if}
    <div class="row bottom">
      <label class="control grow">Read method<select bind:value={mode}><option value="verify">Verify root</option><option value="prefer">Prefer published</option><option value="local">Local index</option></select></label>
      <label class="control grow">Location<select bind:value={prefix}><option value="">Any</option>{#each Array.from(new Set(app.index.rows.map(r=>r.place))) as p}<option>{p}</option>{/each}</select></label>
      <label class="control grow">Minimum stars<select disabled={!prefix} bind:value={min}>{#each [1,2,3,4,5] as i}<option value={i}>{i}+</option>{/each}</select></label>
      <label class="control grow">Page size<select bind:value={limit}>{#each [1,2,5,10] as i}<option value={i}>{i}</option>{/each}</select></label>
      <button class="btn primary" onclick={()=>query()}>Query on phone</button>
    </div>
    {#if checked}
      <div class="boxed stack">
        <div class="row between">
          <div class="row small"><strong>{checked.source}</strong> · {checked.matching} of {checked.total} match · {checked.pages} index pages read</div>
          <span class="muted">Phone at #{checked.seq}{checked.published?" · publication #"+checked.published:""}</span>
        </div>
        {#each checked.rows as r}<div class="row"><strong class="grow">{r.name}</strong><span>{r.place}</span><span class="chip">{r.stars} ★</span><code>{brief(r.id)}</code></div>{:else}<p class="hint">No matches on this page.</p>{/each}
        {#if checked.next}<div class="row"><button class="text-btn" onclick={()=>query(checked!.next)}>Next page <ArrowRight size={14}/></button><code>{brief(checked.next,12)}</code></div>{/if}
      </div>
    {:else}<p class="hint">The laptop publishes encrypted pages. The phone can query them, rebuild the root and verify that the results agree with its own records.</p>{/if}
    <TableLinks {lab} tables={[["log",app.space],["space_manifest",app.space],"mstate"]}/>
  {/if}
</div>
<style>
 .chain{display:flex;align-items:center;gap:8px;overflow-x:auto;padding:3px}
 .chain button{flex-shrink:0;display:grid;justify-items:center;gap:4px;position:relative;min-width:70px;min-height:66px;font-size:11px;border:1px solid #c2defc;border-radius:9px;padding:6px 9px;color:#1f619d;background:#e4f3ff}
 .chain button:not(:last-child):after{content:"";position:absolute;top:50%;height:2px;right:-9px;width:8px;background:#c7cbe4}
 .chain button.fromLaptop{background:#eeebff;color:#5a3dbb;border-color:#d5cafa}
 .chain button.draft{border:1px dashed currentColor;background:transparent;opacity:1}
 .chain button:hover:enabled{border-color:currentColor}
 .chain button strong{font-size:16px}
 .chain small{font-size:10px}
 .plays{font-size:20px;letter-spacing:-.025em}
 .plays-in{width:117px;font-size:12px}
 .record{display:grid;grid-template-columns:1.3fr 1fr auto;align-items:center;gap:10px;border-radius:7px;padding:8px;border:1px solid var(--border);background:white;color:#525b75;overflow-wrap:anywhere}
 .record.selected{border-color:#b4a8ff;background:#f5f3ff;color:#5036be}
 .record small{font-size:12px}
 .star{color:#d28b17}
 code,h3{overflow-wrap:anywhere}
</style>
