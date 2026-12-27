<script lang="ts">
  import { ArrowDownToLine, Laptop, Smartphone, Unplug, CloudOff, ArrowUpFromLine, ChevronRight, Inbox } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import { bytes, type Pending, type Command } from "./model";
  import { download } from "./save";
  let {lab}:{lab:Lab}=$props();
  let device=$state(0);
  let file=$state("offline.txt");
  let text=$state("Take this note on the train.");
  let d=$derived(lab.current!.devices[device]);
  let q=$derived(d.outbox??[]);
  let retry=$state(false);
  let loss=$derived(lab.activeRun.events.find(e=>e.lost));
  let commits=$derived(lab.activeRun.events.filter(e=>e.kind==="tx"&&e.ok&&e.ops?.some(c=>c.table==="log"&&c.op==="put")));
  async function queue(){
    if(!file.trim())return;
    const list:Command[]=[];
    if(d.online)list.push({op:"online",device,on:false});
    list.push({op:"put",device,path:"/"+file.trim().replace(/^\/+/,""),text});
    if(await lab.run("Save offline on "+d.label,list,false)){lab.pane="clients";retry=false;}
  }
  async function connect(lose=false,resume=false){
    const list:Command[]=[{op:"online",device,on:true}];
    if(resume)list.push({op:"retry-blocked",device});
    if(lose)list.push({op:"lose-ack",device});
    list.push({op:"sync",device});
    if(lab.current?.devices[1-device].online)list.push({op:"sync",device:1-device});
    if(lose)list.push({op:"lose-ack",device,on:false});
    const ok=await lab.run(resume?"Retry blocked changes on "+d.label:lose?"Drop acknowledgement and recover":"Reconnect and catch up",list,!lose);
    retry=lose;
    if(loss)lab.locate(loss.id);
    else if(ok){lab.pane="database";lab.dbView="map";lab.selectedTable="space_head";lab.focusKey=lab.current!.home}
  }
  async function take(w:Pending){
    const v=await lab.one("Export staged files",{op:"export-pending",device,space:w.space,intent:w.intent},false);
    if(v)for(const f of v.files as {name:string;base64:string}[])download(f.name,f.base64);
  }
</script>

<div class="stack">
  <div class="split">
    <section class="stack">
      <div class="row">
        <div class="segments">{#each lab.current!.devices.slice(0,2) as item,i}
          <button aria-pressed={device===i} onclick={()=>device=i}>{#if i===0}<Laptop size={14}/>{:else}<Smartphone size={14}/>{/if}{item.label}</button>
        {/each}</div>
        <span class="hint">{d.online?"Online":"Offline"} · Studio</span>
      </div>
      <label class="control"><span>Offline file</span><input maxlength="175" bind:value={file}/></label>
      <label class="control"><span>Local contents</span><textarea rows={2} maxlength="32000" bind:value={text}></textarea></label>
      <div class="row"><button class="btn primary" onclick={queue} disabled={!file.trim()}><CloudOff size={15}/>{d.online?"Disconnect & save":"Queue another edit"}</button>
        <button class="btn" disabled={!lab.current?.up} onclick={()=>connect()}>Reconnect & sync<ChevronRight size={14}/></button></div>
    </section>
    <section class="boxed stack">
      <div class="row"><Inbox size={17}/><h3>{d.label} outbox</h3><span class="badge gray">{q.length} queued · {bytes(d.bytes)}</span></div>
      <div class="pending">
        {#each q as w}
          <div class="stack operation">
            <div class="row small"><strong>#{w.intent} {w.label}</strong><span class="chip">{w.blocked??w.state}</span><span class="hint">{bytes(w.bytes)}</span></div>
            <div class="row">
              {#if w.files}<button class="text-btn" onclick={()=>take(w)}><ArrowDownToLine size={12}/>Export staged</button>{/if}
              <button class="text-btn danger" onclick={()=>lab.one("Cancel queued change",{op:"cancel",device,space:w.space,intent:w.intent},false)}>Cancel write</button>
            </div>
          </div>
        {:else}
          <p class="hint">No queued changes. Save a file while disconnected to see the encrypted upload waiting here. The server will have no new rows until you reconnect.</p>
        {/each}
      </div>
      <div class="spacer"></div>
      {#if q.some(w=>w.blocked&&!w.recovery)}
        <p class="tip warn">{q.some(w=>w.blocked==="quota_exceeded")?"The file needs more space. Raise the limit in Spaces & quotas. Then try again.":"The server refused a change. Check the reason above before you try again."}</p>
        <button class="btn" disabled={!lab.current?.up} onclick={()=>connect(false,true)}>Retry blocked changes on {d.label}</button>
      {/if}
      <button class="btn" disabled={!lab.current?.up||!q.some(w=>!w.blocked)} onclick={()=>connect(true)}><Unplug size={14}/>Reconnect & lose one reply</button>
      <p class="hint">Drop the first successful log submission reply. Watch the SDK check what actually committed.</p>
    </section>
  </div>
  {#if retry&&loss}
    <div class="tip ok row"><strong>Reply lost · HTTP {loss.status}</strong>
      <span>{commits.length} log {commits.length===1?"commit":"commits"} · {q.length} still queued</span>
      <button class="text-btn" onclick={()=>lab.locate(loss!.id)}>Find lost reply</button>
      <button class="text-btn" onclick={()=>lab.inspect("log",commits.at(-1)?.ops?.find(c=>c.table==="log"&&c.op==="put")?.key)}>Inspect log</button>
    </div>
  {/if}
</div>
<style>
 .pending{max-height:180px;overflow:auto}
 .operation{border-top:1px solid var(--border);padding:10px 0;gap:4px;font-size:12px}
</style>
