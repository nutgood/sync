<script lang="ts">
  import {ChevronRight,Folder,Server} from "@lucide/svelte";
  import {reason} from "./client";
  import type {Browser} from "./browser.svelte";
  import type {Crumb,NativeEntry} from "./types";
  import Spinner from "../ui/Spinner.svelte";

  let {browser,file,parent=$bindable()}:{browser:Browser;file:NativeEntry;parent?:number}=$props();
  let path=$state.raw<Crumb[]>([]);
  let choices=$state.raw<NativeEntry[]>();
  let problem=$state("");
  const id=$derived(path.at(-1)?.node??0);
  $effect(()=>{
    const controller=new AbortController();
    choices=undefined;
    problem="";
    parent=undefined;
    const node=id;
    void browser.api.list(node,false,controller.signal).then(({entries})=>{
      if(controller.signal.aborted)return;
      choices=entries.filter(e=>e.kind==="folder" && e.node!==file.node)
        .sort((a,b)=>a.name.localeCompare(b.name));
      parent=node;
    }).catch(e=>{if(!controller.signal.aborted)problem=reason(e);});
    return ()=>controller.abort();
  });
</script>

<div class="crumbs">
  <button type="button" class="inline" onclick={()=>path=[]}><Server size={14}/>{browser.api.library.name}</button>
  {#each path as part,i}
    <ChevronRight size={14}/>
    <button type="button" onclick={()=>path=path.slice(0,i+1)}>{part.name}</button>
  {/each}
</div>
<div class="folders">
  {#if problem}<p class="notice error">{problem}</p>
  {:else if !choices}<Spinner/>
  {:else}
    {#each choices as choice (choice.node)}
      <button type="button" onclick={()=>path=[...path,{node:choice.node,name:choice.name}]}>
        <Folder size={18}/><bdi>{choice.name}</bdi><ChevronRight size={16}/>
      </button>
    {:else}<p>No subfolders</p>{/each}
  {/if}
</div>
<style>
  .folders { min-height:130px; max-height:290px; overflow:auto }
  .folders button { display:flex; align-items:center; gap:11px; width:100%; border-bottom:1px solid var(--line); padding:13px 6px; font-weight:500 }
  .folders bdi { overflow:hidden; text-overflow:ellipsis; white-space:nowrap; text-align:left; flex:1 }
  .folders button:hover { background:var(--hover); color:var(--blue) }
  .folders p { color:var(--muted); text-align:center; margin:auto }
  .crumbs { margin-bottom:0 }
</style>
