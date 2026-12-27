<script lang="ts">
  import { ArrowRight, GitMerge, Unplug, Radio, Check, Link2, FolderOpen, Clock3, ArrowUpRight } from "@lucide/svelte";
  import type {Lab} from "./lab.svelte";
  import type {Command,RichText} from "./model";
  import DocEditor from "./DocEditor.svelte";
  import Rich from "./Rich.svelte";
  import TableLinks from "./TableLinks.svelte";
  let {lab}:{lab:Lab}=$props();
  let current=$derived(lab.current!);
  let devices=$derived(current.devices.slice(0,2));
  let first=$derived(devices[0].document);
  let second=$derived(devices[1].document);
  let watching=$derived(first??second);
  let root=$derived(watching?.space??current.home);
  let node=$derived(devices.flatMap(d=>d.spaces).find(s=>s.id===root)?.nodes.find(n=>n.id===watching?.node));
  let listening=$derived(devices.some(d=>d.listening));
  let connected=$derived(current.up&&devices.every(d=>d.online));
  let converged=$derived(first&&second&&JSON.stringify(first.content)===JSON.stringify(second.content));
  let path=$state("Field notes");
  let empty=$state(false);
  let tag=$state("First draft");
  let chosen=$state("");
  let copy=$state("Trip notes copy");
  let success=$state("");
  let archived=$state<RichText>();
  let active=$derived(chosen&&first?.tags.includes(chosen)?chosen:first?.tags[0]);
  let hints=$derived(lab.history.flatMap(entry=>[...entry.events].reverse().filter(e=>e.frame==="LIVE"||e.frame==="WELCOME"||e.op==="LiveChanged").map(e=>({entry,e}))).slice(0,4));
  const live=(on:boolean):Command[]=>[0,1].map(device=>({op:"live",on,device}));
  async function open(){
    const result=await lab.run("Open "+path,[{op:"doc-open",path:"/"+path.trim().replace(/^\/+/,""),empty},...lab.syncOrder(0)]);
    if(result){chosen="";archived=undefined;success="";lab.reveal("log",root)}
  }
  async function close(){
    if(await lab.run("Close document",[...listening?live(false):[],{op:"doc-close"}],false)){
      archived=undefined;chosen="";success="";
    }
  }
  async function channel(){
    await lab.run(listening?"Stop realtime":"Open realtime connections",listening?live(false):[...live(true),{op:"wait-live"},{op:"wait-live",device:1}],false);
    lab.pane="traffic";
  }
  async function editApart(){
    if(!first||!second)return;
    const before=first.text;
    const out=await lab.run("Edit both replicas offline",[
      ...listening?live(false):[],...lab.connections(false),
      {op:"doc-edit",base:first.content.frontier,text:"Watch "+before},
      {op:"doc-edit",device:1,base:second.content.frontier,text:before+" at 7"}
    ],false);
    if(out)lab.pane="clients";
  }
  async function merge(){
    await lab.run("Merge document replicas",[...lab.connections(true),...lab.reconcile()]);
    lab.reveal("log",root);
  }
  async function inspect(){
    const value=await lab.one("Read saved revision",{op:"doc-read-tag",text:active},false);
    archived=value as typeof archived;
  }
  async function write(op:string,text:string,title:string){
    const result=await lab.mutate(title,{op,text,device:0});
    if(!result)return;
    archived=undefined;
    if(op==="doc-tag")chosen=text;
    success=op==="doc-copy"?"Copied to /"+text+" in Studio with independent history.":op==="doc-restore"?"Restored as a new edit.":"Named revision saved.";
  }
  function locate(id:number){
    const i=lab.history.findIndex(r=>r.events.some(e=>e.id===id));
    if(i===-1)return;
    lab.show(i);lab.locate(id);lab.go("traffic");
  }
</script>

<div class="stack">
  {#if !watching}
    <div class="row bottom">
      <label class="control grow">Document path in Studio<input bind:value={path} maxlength={144}/></label>
      <label class="row"><input type="checkbox" bind:checked={empty}/>Start blank</label>
      <button class="btn primary" disabled={!path.trim()||!connected} onclick={open}><FolderOpen size={15}/> Open document</button>
    </div>
    <div class="hint">{#if !connected}Connect the laptop, phone and server to start.{:else}Open an existing path or create a sample with styled text, a field, a list and a named revision. Try parallel edits while disconnected and watch the version vectors merge.{/if}</div>
  {:else}
    <div class="row between">
      <div class="row small">
        <h3>{node?.name??"Document"}</h3>
        {#if converged}<span class="badge"><Check size={13}/> Replicas agree</span>{:else}<span class="badge warn">Replicas differ</span>{/if}
        <button class="text-btn" onclick={close}>Close document</button>
      </div>
      <div class="row tight">
        <button class="btn" disabled={!connected&&!listening} onclick={channel}><Radio size={15}/>{listening?"Stop realtime":"Start realtime"}</button>
        <button class="btn" disabled={!converged} onclick={editApart}><Unplug size={14}/>Edit both offline</button>
        <button class="btn primary" disabled={!current.up} onclick={merge}><GitMerge size={15}/>Reconnect & merge</button>
      </div>
    </div>
    {#if listening}
      <div class="tip">
        Select text to send a live cursor. A matching revision shows the remote range. Selections expire after six seconds without an update.
        <div class="row small frames">
          {#each hints as {e}}
            <button class="chip" onclick={()=>locate(e.id)}>{e.device} {e.frame?(e.direction==="down"?"↓ ":"↑ ")+e.frame:e.op}<ArrowUpRight size={11}/></button>
          {/each}
        </div>
      </div>
    {/if}
    <div class="split">
      {#each devices as d,i}
        {#if d.document}
          {#key d.document.node}<DocEditor {lab} device={i} doc={d.document}/>{/key}
        {:else}<div class="tip warn">{d.label} · {d.documentError??"Waiting for this document."}</div>{/if}
      {/each}
    </div>
    {#if first}
      <details class="fold">
        <summary>Named versions & copies · {first.tags.length} saved</summary>
        <div class="stack">
          <div class="row bottom">
            <label class="control grow">Name this revision on laptop<input bind:value={tag} maxlength={80}/></label>
            <button class="btn" disabled={!tag.trim()||first.tags.includes(tag.trim())} onclick={()=>write("doc-tag",tag.trim(),"Save named version")}>Save version</button>
            <label class="control grow">Copy into Studio<input bind:value={copy} maxlength={96}/></label>
            <button class="btn" disabled={!copy.trim()} onclick={()=>write("doc-copy",copy.trim(),"Copy document")}>Make copy</button>
          </div>
          {#if active}
            <div class="row bottom">
              <label class="control grow">Saved version<select value={active} onchange={e=>{chosen=e.currentTarget.value;archived=undefined;success=""}}>{#each first.tags as name}<option>{name}</option>{/each}</select></label>
              <button class="btn" onclick={inspect}>Preview version</button>
              <button class="btn" onclick={()=>write("doc-restore",active!,"Restore named version")}>Restore version</button>
            </div>
          {/if}
          {#if archived}<div class="boxed stack"><Rich content={archived}/><span class="hint">{Object.entries(archived.fields).map(([k,v])=>k+" = "+v).join(" · ")} · {archived.items.join(", ")}</span></div>
          {:else if success}<div class="tip ok">{success}</div>{/if}
        </div>
      </details>
    {/if}
    <TableLinks {lab} tables={[["log",root],["devseq",root],["space_head",root],"checkpoint"]}/>
  {/if}
</div>
<style>
  .frames{margin-top:7px}.frames button{display:flex;align-items:center;gap:4px;background:white}
  .row h3{overflow-wrap:anywhere;min-width:0}
</style>
