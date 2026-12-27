<script lang="ts">
  import Keys from "./Keys.svelte";
  import {KeyRound,Database,HardDrive,Laptop,Network as NetworkIcon,Code2} from "@lucide/svelte";
  import type {Lab,ApiSet} from "./lab.svelte";
  import Api from "./Api.svelte";
  import DatabaseView from "./Database.svelte";
  import Objects from "./Objects.svelte";
  import Clients from "./Clients.svelte";
  import Traffic from "./Traffic.svelte";
  import Playback from "./Playback.svelte";
  let tabs=[["database","Database",Database],["traffic","Network",NetworkIcon],["objects","Object store",HardDrive],["clients","Clients",Laptop],["keys","Keys & signatures",KeyRound],["api","API explorer",Code2]] as const;
  let {lab,onTour=()=>{},explore,learning=false,onFocus=()=>lab.show(0)}:{
    lab:Lab;onTour?:(set:ApiSet)=>void;explore:(id:string)=>void;learning?:boolean;onFocus?:()=>void
  }=$props();
</script>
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
            <div class="step-note">{lab.frame?.device??"Server"} · {lab.frame?.title??"Start of trace"} <button class="text-btn" onclick={onFocus}>{learning?"Back to this step":"Back to live"}</button></div>
          {/if}
          {#if lab.pane==="database"}
            <DatabaseView {lab}/>
          {:else if lab.pane==="traffic"}
            <Traffic {lab}/>
          {:else if lab.pane==="objects"}
            <Objects {lab}/>
          {:else if lab.pane==="keys"}
            <Keys {lab}/>
          {:else if lab.pane==="clients"}
            <Clients {lab}/>
          {:else}
            <Api {lab} {onTour} {explore}/>
          {/if}
        </section>
