<script lang="ts">
  import { onDestroy } from "svelte";
  import { AlignLeft, ChevronDown, ChevronUp, File, RotateCw, Search, X } from "@lucide/svelte";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import type { Pages } from "./pdf";

  let {pdf,page=$bindable(),rotation=$bindable(),plain=$bindable(),highlight=$bindable()}:{
    pdf:Pages; page:number; rotation:number; plain:boolean; highlight:string;
  }=$props();

  let input:HTMLInputElement;
  let search=$state("");
  let note=$state("");
  let finding=$state(false);
  let previous=$state(0);
  let stalled=$state(false);
  let run=0;
  $effect(()=>pdf.watch(value=>stalled=value));
  $effect(()=>{if(previous && previous!==page) stop();});
  function stop(){
    ++run;
    previous=0;
    note="";
    highlight="";
    finding=false;
  }
  onDestroy(()=>{++run;});
  function shortcuts(event:KeyboardEvent){
    if((event.ctrlKey||event.metaKey) && event.key.toLowerCase()==="f" &&
       document.querySelectorAll("dialog[open]").length===1){
      event.preventDefault();
      input.select();
      input.focus();
    }
  }
  async function find(step:number){
    const term=search.trim().toLowerCase();
    if(!term || finding) return;
    const id=++run;
    const start=page;
    const first=start===previous?1:0;
    finding=true;
    try {
      for(let i=0;i<pdf.count;i++){
        const index=((start-1+step*(i+first))%pdf.count+pdf.count)%pdf.count+1;
        note="Searching page "+index;
        const content=await pdf.pageText(index);
        if(id!==run) return;
        if(page!==start){stop();return;}
        if(content.toLowerCase().replace(/\s+/g," ").includes(term.replace(/\s+/g," "))){
          page=previous=index;
          note="Found on page "+index;
          highlight=term;
          plain=true;
          return;
        }
      }
      note="No matching pages";
    } catch {if(id===run) note="Couldn’t read all pages";}
    finally {if(id===run) finding=false;}
  }
</script>

<svelte:window onkeydown={shortcuts}/>
<div class="pdf-tools">
  <form role="search" onsubmit={e=>{e.preventDefault();void find(1);}}>
    <Search size={15}/>
    <input type="search" bind:this={input} bind:value={search} oninput={stop}
      placeholder="Find in PDF" aria-label="Find in PDF" maxlength="200"
      onkeydown={e=>{if(e.key==="Enter"&&e.shiftKey){e.preventDefault();void find(-1);}}}/>
    {#if finding}
      <IconButton label="Stop searching" onclick={stop}><X size={15}/></IconButton>
    {:else}
      <IconButton label="Previous matching page" disabled={!search.trim()} onclick={()=>find(-1)}><ChevronUp size={16}/></IconButton>
      <IconButton label="Next matching page" disabled={!search.trim()} onclick={()=>find(1)}><ChevronDown size={16}/></IconButton>
    {/if}
  </form>
  {#if stalled}
    <span class="stalled" role="alert">Part of this PDF couldn’t be loaded. <Button class="small" onclick={()=>pdf.retry()}>Retry</Button></span>
  {:else}
    <span role="status">{note}</span>
  {/if}
  <div class="tools">
    <button class="mode" aria-label={plain?"Show page layout":"Show selectable text"} aria-pressed={plain} onclick={()=>plain=!plain}>
      {#if plain}<File size={17}/>{:else}<AlignLeft size={17}/>{/if}
      <span>{plain?"Page layout":"Text view"}</span>
    </button>
    <IconButton label="Rotate clockwise" disabled={plain} onclick={()=>rotation=(rotation+90)%360}><RotateCw size={17}/></IconButton>
  </div>
</div>

<style>
  .pdf-tools,form,.tools,.mode {display:flex;flex-direction:row;align-items:center}
  .pdf-tools {gap:14px;justify-content:space-between;padding:6px 18px;border-bottom:1px solid var(--line);background:white;font-size:13px;color:var(--muted)}
  .mode {gap:7px;font-weight:570;font-size:13px;padding:8px 10px;white-space:nowrap;border-radius:8px}
  .mode:hover,.mode[aria-pressed="true"]{background:#eef3ff;color:var(--blue)}
  form {width:min(480px,55vw);min-width:0;padding:0 4px 0 12px;background:#f2f5fa;border-radius:10px;gap:1px}
  form:focus-within {box-shadow:0 0 0 2px var(--blue)}
  form input {flex:1;min-width:0;padding:6px 8px;font-size:13px;box-shadow:none;outline:none;border:none;background:none}
  form :global(svg) {flex:none}
  [role="status"] {font-size:12px;margin-right:auto}
  [role="status"]:empty{display:none}
  .stalled {display:flex;align-items:center;gap:8px;font-size:12px;margin-right:auto}
  .tools {gap:2px}
  @media(max-width:710px) {
    .pdf-tools {flex-wrap:wrap;gap:4px;padding:5px 12px}
    form {flex:1;width:auto}
    .mode span {display:none}
    [role="status"],.stalled {order:3;width:100%;font-size:12px;text-align:center;justify-content:center}
  }
</style>
