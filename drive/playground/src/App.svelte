<script lang="ts">
  import { onMount } from "svelte";
  import { CircleHelp, RotateCcw, Menu, X, CloudCheck, ArrowUpRight, Cable, Database, HardDrive, Laptop, Play, ArrowRight, Network as NetworkIcon, RefreshCw, FolderOpen, AlertCircle, ChevronDown, Check, Box, ChevronRight, FileText, Code2, Upload } from "@lucide/svelte";
  import Api from "./Api.svelte";
  import Tour from "./Tour.svelte";
  import {guide} from "./tour";
  import Files from "./Files.svelte";
  import Experiments from "./Experiments.svelte";
  import {encode} from "./save";
  import Network from "./Network.svelte";
  import DatabaseView from "./Database.svelte";
  import Objects from "./Objects.svelte";
  import Clients from "./Clients.svelte";
  import Traffic from "./Traffic.svelte";
  import Playback from "./Playback.svelte";
  import {Lab,type Pane} from "./lab.svelte";
  import {scenes} from "./scenes";
  import {bytes,fullPath,space,quantity} from "./model";
  const primary=new Lab();
  let guided=$state<Lab>();
  let starting=$state(false);
  let lab=$derived(guided??primary);
  async function tour(extensions:boolean){
    if(starting||primary.busy)return;
    starting=true;
    primary.pause();
    const run=primary.fork();
    await run.start();
    starting=false;
    if(!run.ready){primary.error=run.failure;return}
    run.tourExtensions=extensions;
    run.apiExtensions=extensions;
    guided=run;
    window.scrollTo({top:0});
    await guide(run);
  }
  function closeTour(){
    guided?.dispose();
    guided=undefined;
  }
  function explore(id:string){
    closeTour();primary.navigate(id)
  }
  let scene=$derived(scenes.find(x=>x.id===lab.scene)??scenes[0]);
  let covered=$derived(lab.covered);
  let calls=$derived(lab.referenceSet);
  let tabs=[["database","Database",Database],["traffic","Network",NetworkIcon],["objects","Object store",HardDrive],["clients","Clients",Laptop],["api","API explorer",Code2]] as const;
  let file=$state("hello.txt");
  let text=$state("Hello from my laptop!");

  let panel:HTMLDialogElement;
  let up=$derived(lab.current?.up);
  let connected=$derived(lab.current?.devices[lab.device].online&&up);
  let upload:HTMLInputElement=$state()!;

  let pending=$derived(lab.current?.devices.some(d=>d.pending>0));
  async function write(){
    const name=file.trim();
    if(!name){lab.error="Give the file a name.";return}
    const path=name.startsWith("/")?name:"/"+name;
    await lab.mutate((lab.auto&&connected?"Sync ":"Queue ")+name,{op:"put",device:lab.device,path,text,space:lab.sid});
  }
  async function uploadFile(){
    const files=Array.from(upload.files??[]);
    upload.value="";
    if(!files.length)return;
    if(files.some(f=>f.size>8*1024*1024)||files.length>12||files.reduce((n,f)=>n+f.size,0)>16*1024*1024){
      lab.error="Choose up to 12 files of at most 8 MiB each and 16 MiB combined.";return;
    }
    const session=lab.session;
    const instance=lab;
    const target={device:lab.device,space:lab.sid};
    try{
      const items=await Promise.all(files.map(async f=>({path:"/"+f.name,base64:await encode(f)})));
      if(instance!==lab||session!==lab.session)return;
      if(items.length===1)await lab.mutate("Upload "+files[0].name,{op:"put",...target,...items[0]});
      else await lab.mutate("Upload "+quantity(files.length,"file"),{op:"put-many",...target,files:items});
    }catch(e){if(instance===lab&&session===lab.session)lab.error=String(e)}
  }
  onMount(()=>{void primary.start();return ()=>{primary.dispose();guided?.dispose()}});
  $effect(()=>{
    if(lab.modal)panel?.showModal();
    else panel?.close();
  });
</script>

<header class="appbar">
  <div class="brand">
    <button class="icon mobile" aria-label="Open experiments" onclick={()=>lab.menu=!lab.menu}><Menu size={21}/></button>
    <svg viewBox="0 0 36 36" width="34" height="34" aria-hidden="true">
      <path d="m18 1 15 8.5v6.2L18 24 3 15.7V9.5Z" fill="#5738d8"/>
      <path d="M18 1 33 9.5 18 18 3 9.5Z" fill="#866cff"/>
      <path d="m3 20 15 8.4V35L3 26.6Z" fill="#866cff"/><path d="M33 20 18 28.4V35l15-8.4Z" fill="#5738d8"/>
      <path d="M3 9.5 18 18v6L3 15.7Z" fill="#7055ef"/>
    </svg>
    <span>Sync</span><i></i><span class="product">Playground</span>
  </div>
  <div class="header-tools">
    <span class="local"><span class="led"></span>Running in your browser</span>
    <button class="btn quiet" aria-label="How it works" onclick={()=>lab.modal="guide"}><CircleHelp size={16}/><span>How it works</span></button>
    <button class="btn" aria-label="Reset playground" disabled={starting} onclick={()=>{closeTour();primary.modal="reset"}}><RotateCcw size={15}/><span>Reset</span></button>
  </div>
</header>

<div class="body">
  {#if lab.menu}<button class="shade" aria-label="Close experiment list" onclick={()=>lab.menu=false}></button>{/if}
  <aside class={{visible:lab.menu}}>
    <nav aria-label="Experiments">
      <div class="kicker">Experiments</div>
      {#each scenes as item}
        {const Icon=$derived(item.icon)}
        <button class={{active:!guided&&lab.scene===item.id}} aria-current={!guided&&lab.scene===item.id?"page":undefined} disabled={starting} onclick={()=>explore(item.id)}><Icon size={17} strokeWidth={1.8}/>{item.title}</button>
      {/each}
    </nav>
    <button class="coverage" onclick={()=>lab.go("api")} title="See which reference calls have succeeded">
      <span class="coverage-heading"><Code2 size={16}/> API coverage <ChevronRight size={14}/></span>
      <span class="bar"><span style:width={covered/calls.length*100+"%"}></span></span>
      <span><strong>{covered} of {calls.length}</strong> {lab.tourExtensions?"optional":"core"} calls</span>
    </button>
  </aside>

  <main>
    {#if lab.failure}
      <div class="loader"><AlertCircle size={25}/><h2>Couldn’t start the sandbox</h2><p>{lab.failure}</p><button class="btn primary" onclick={()=>{if(guided)closeTour();else primary.start()}}>Restart</button></div>
    {:else if lab.ready&&lab.current&&lab.shown}
      <div class="workspace">
        <div class="intro">
          {#if guided}
          <div><h1>{lab.tourExtensions?"Extension tour":"Protocol tour"}</h1><p>{lab.finished?"Review the requests on a separate server.":"Running all "+calls.length+(lab.tourExtensions?" optional":" core")+" calls on a separate server."} Your workspace is preserved.</p></div>
          <button class="btn" onclick={closeTour}>Back to workspace</button>
          {:else}
          <div><h1>{scene.title}</h1><p>{scene.description}</p></div>
          <div class="intro-actions">
            <button class="btn quiet" onclick={()=>{lab.modal="files"}}><FolderOpen size={16}/>Browse files</button>
            <button class={["btn",{attention:pending}]} disabled={!!lab.busy||!up} onclick={()=>lab.sync()}><RefreshCw size={15}/>Sync now</button>
          </div>
          {/if}
        </div>
        <section class="card experiment">
          <Network {lab}/>
          {#if guided}<Tour {lab}/>
          {:else if lab.scene==="files"}
          <form class="quick" onsubmit={e=>{e.preventDefault();void write()}}>
            <label class="control from"><span>Write from</span>
              <div class="input-icon"><Laptop size={16} />
                <select aria-label="Write from" bind:value={lab.device}>{#each lab.current.devices as d,i}{#if d.id&&d.spaces.length}<option value={i}>{d.label}</option>{/if}{/each}</select><ChevronDown size={14}/>
              </div>
            </label>
            {#if lab.current.devices[lab.device].spaces.length>1}
              <label class="control from"><span>Space</span>
                <select value={lab.sid} onchange={e=>lab.chosen=e.currentTarget.value}>
                  {#each lab.current.devices[lab.device].spaces as s}<option value={s.id}>{s.name||s.id.slice(0,8)}</option>{/each}
                </select>
              </label>
            {/if}
            <label class="control file"><span>File name</span>
              <div class="input-icon"><FileText size={15}/><input aria-label="File name" required bind:value={file} maxlength={180}/></div>
            </label>
            <label class="control contents"><span>Contents</span><input aria-label="Contents" bind:value={text} maxlength={16000}/></label>
            <div class="action-pair">
              <button class="btn primary" disabled={!!lab.busy}>{#if lab.busy}<span class="spinner"></span>Working…{:else}{connected&&lab.auto?"Send & sync":"Save locally"}<ArrowRight size={16}/>{/if}</button>
              <button type="button" class="btn" aria-label="Upload a file" title="Upload one or more local files" disabled={!!lab.busy} onclick={()=>upload.click()}><Upload size={16}/></button>
              <input aria-label="File upload" type="file" multiple hidden bind:this={upload} onchange={uploadFile}/>
            </div>
          </form>
          {/if}
          <div hidden={!!guided}><Experiments lab={primary}/></div>
        </section>
        {#if lab.busy||starting}
          <div class="feedback" role="status"><span class="spinner"></span><span>{starting?"Starting isolated tour":lab.busy}…</span></div>
        {:else if lab.error}
          <div class="feedback error" role="alert"><AlertCircle size={16}/><span>{lab.error}</span><button class="icon" aria-label="Dismiss error" onclick={()=>lab.error=""}><X size={14}/></button></div>
        {:else if guided&&lab.finished}
          <div class="feedback" role="status"><Check size={16}/><strong>{covered} of {calls.length} calls verified</strong>Choose a chapter or a call to review the trace.</div>
        {:else if lab.last&&lab.index===0&&lab.activeRun.title===lab.last}
          <div class="feedback" role="status"><Check size={16}/><strong>{lab.last}</strong><span>{quantity(lab.activeRun.events.filter(e=>e.kind==="request").length,"request")} · {quantity(lab.activeRun.events.filter(e=>e.kind==="tx").length,"transaction")}{#if lab.activeRun.events.some(e=>e.kind==="frame")} · {quantity(lab.activeRun.events.filter(e=>e.kind==="frame").length,"frame")}{/if}</span><button class="icon" aria-label="Dismiss success" onclick={()=>lab.last=""}><X size={14}/></button></div>
        {/if}
        {#key lab}
        <section class="card inspector" id="inspector">
          <div class="tabs" role="group" aria-label="Inspector">
            {#each tabs as [id,title,Icon]}
              <button class={{active:id===lab.pane}} aria-pressed={id===lab.pane} onclick={()=>lab.pane=id}><Icon size={16}/>{title}
              {#if id==="traffic"}<span class="count">{lab.activeRun.events.filter(e=>e.kind==="request"||e.kind==="frame").length}</span>{/if}
              </button>
            {/each}
          </div>
          <Playback {lab}/>
          {#if !lab.end||lab.index}
            <div class="step-note">{lab.frame?.device??"Server"} · {lab.frame?.title??"Start of trace"} <button class="text-btn" onclick={()=>lab.show(0)}>Back to live</button></div>
          {/if}
          {#if lab.pane==="database"}
            <DatabaseView {lab}/>
          {:else if lab.pane==="traffic"}
            <Traffic {lab}/>
          {:else if lab.pane==="objects"}
            <Objects {lab}/>
          {:else if lab.pane==="clients"}
            <Clients {lab}/>
          {:else}
            <Api {lab} onTour={tour} {explore}/>
          {/if}
        </section>
        {/key}
      </div>
    {:else}
      <div class="loader"><span class="spinner"></span><h2>{lab.busy||"Starting Sync"}…</h2><p>Loading the WebAssembly server, SQLite and local devices.</p></div>
    {/if}
  </main>
</div>

<dialog class={{wide:lab.modal==="files"||lab.modal==="device"}} bind:this={panel} onclose={()=>lab.modal=null}>
  <div class="modal-header">
    <h2>{lab.modal==="guide"?"How it works":lab.modal==="reset"?"Reset playground?":lab.modal==="network"?"Network controls":"Browse files"}</h2>
    <button class="icon" aria-label="Close" onclick={()=>lab.modal=null}><X size={18}/></button>
  </div>
  <div class="modal-body">
    {#if lab.modal==="guide"}
      <p>A real Rust Sync server and separate SDK clients run in a WebAssembly worker inside this tab. Each client has its own store. The server uses an in-memory SQLite database and a separate object store.</p>
      <ol>
        <li>Send a file from the laptop, then open it on the phone.</li>
        <li>Use a device switch to queue offline edits. Reconnect and choose <strong>Sync now</strong>.</li>
        <li>In <strong>Database → Transactions</strong>, pick a cell to see row changes. Playback affects the inspector, while new actions use the live state.</li>
        <li>Use <strong>API explorer</strong> to run all 40 core or 19 optional calls on a separate server. Your current instance stays here.</li>
      </ol>
      <p>All identities are disposable. Use sample data. Closing or reloading the tab clears the entire instance.</p>
    {:else if lab.modal==="reset"}
      <p>This removes every demo file, account and trace in this tab and creates a new server and devices.</p>
      <div class="row"><button class="btn" onclick={()=>lab.modal=null}>Cancel</button><button class="btn primary" onclick={()=>lab.start()}>Reset everything</button></div>
    {:else if lab.modal==="network"&&lab.current}
      {#each lab.current.devices.slice(0,2) as d,i}
        <div class="row"><strong>{d.label}</strong><button class="btn" onclick={()=>lab.toggle(i)}>{d.online?"Disconnect":"Reconnect"}</button>
        <select aria-label={d.label+" latency"} value={d.latency} onchange={e=>lab.one("Change latency",{op:"delay",device:i,ms:+e.currentTarget.value})}>{#each [0,20,80,250,500] as ms}<option value={ms}>{ms} ms / request</option>{/each}</select></div>
      {/each}
      <label class="row"><input type="checkbox" bind:checked={lab.auto}/> Sync connected devices after writes</label>
      <button class="btn" onclick={()=>lab.toggleServer()}>{up?"Pause server":"Resume server"}</button>
    {:else if lab.current&&(lab.modal==="files"||lab.modal==="device")}
      <Files {lab}/>
    {/if}
  </div>
</dialog>
