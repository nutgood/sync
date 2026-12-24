<script lang="ts">
  import { FileUp, Play, X } from "@lucide/svelte";
  import { readable } from "../common";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import type { Browser } from "./browser.svelte";
  import { reason } from "./client";
  import type { PendingUpload } from "./types";

  let {browser}:{browser:Browser}=$props();
  let uploads=$state.raw<PendingUpload[]>([]);
  let error=$state("");
  let confirm=$state("");
  let dropping=$state(false);
  let input:HTMLInputElement;
  let selected:PendingUpload|undefined;
  const busy=$derived(!!browser.transfer || dropping);
  $effect(()=>{
    if(!browser.writable || !browser.checked || busy)return;
    const {api,parent}=browser;
    let active=true;
    async function load(){
      try{
        const list=await api.request({op:"uploads"},"uploads");
        if(active)uploads=list.uploads.filter(item=>!parent || item.parent===parent);
      }catch{if(active)uploads=[];}
    }
    void load();
    const timer=setInterval(()=>{if(uploads.length && !document.hidden)void load();},30_000);
    return ()=>{active=false;clearInterval(timer);};
  });
  function choose(item:PendingUpload){
    selected=item;
    confirm="";
    input.value="";
    input.click();
  }
  async function resume(){
    const file=input.files?.[0];
    const item=selected;
    if(!file || !item || busy)return;
    error="";
    try{await browser.resume(item,file);}
    catch(e){if((e as Error)?.name!=="AbortError")error=reason(e);}
  }
  async function discard(upload:string){
    if(busy)return;
    error="";
    dropping=true;
    try{
      await browser.api.request({op:"cancel",upload},"done");
      uploads=uploads.filter(u=>u.upload!==upload);
      confirm="";
    }catch(e){error=reason(e);}
    finally{dropping=false;}
  }
</script>

<input type="file" hidden bind:this={input} aria-label="Choose original file" onchange={resume}/>
{#if uploads.length && !browser.transfer}
  <section aria-label="Unfinished uploads">
    <div class="title"><FileUp size={17}/><strong>Unfinished uploads</strong></div>
    <p>Choose the original file to continue in its original folder. Check that the upload has stopped in other tabs first.</p>
    {#if error}<div role="alert" class="notice error">{error}</div>{/if}
    {#each uploads as item (item.upload)}
      <div class="item">
        <div class="detail">
          <strong><bdi>{item.name}</bdi></strong>
          <small>{readable(item.offset)} of {readable(item.size)} saved · Expires {new Date(item.expires).toLocaleString(undefined,{dateStyle:"short",timeStyle:"short"})}</small>
          <progress aria-label={item.name} max={Math.max(item.size,1)} value={item.offset}></progress>
        </div>
        {#if confirm===item.upload}
          <div class="actions">
            <Button disabled={busy} onclick={()=>confirm=""}>Keep</Button>
            <Button class="danger" disabled={busy} onclick={()=>discard(item.upload)}>Discard upload</Button>
          </div>
        {:else}
          <div class="actions">
            <Button icon={Play} disabled={busy} onclick={()=>choose(item)}>Resume</Button>
            <IconButton label={"Discard upload of "+item.name} disabled={busy} onclick={()=>confirm=item.upload}><X size={17}/></IconButton>
          </div>
        {/if}
      </div>
    {/each}
  </section>
{/if}

<style>
  section {border:1px solid #d3e2fa; background:#f6f9ff; border-radius:14px; padding:16px; margin-bottom:18px; color:var(--ink); font-size:14px}
  .title,.item,.actions {display:flex; align-items:center; gap:8px}
  .title {color:#214f9c}
  p,small {font-size:13px; line-height:1.5; color:var(--muted)}
  p {margin:6px 0 10px}
  .item {gap:18px; border-top:1px solid #dbe6f7; padding-top:12px; margin-top:12px}
  .detail {display:grid; flex:1; gap:4px; min-width:0}
  .detail strong {overflow:hidden; text-overflow:ellipsis; white-space:nowrap}
  progress {margin-top:2px;width:min(100%,380px);height:5px;accent-color:var(--blue)}
  @media(max-width:610px){.item {display:grid;grid-template-columns:minmax(0,1fr);gap:10px}.actions {justify-content:end}}
</style>
