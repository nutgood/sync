
<script lang="ts">
  import { Check, Database, Play, ChevronRight, Network, LoaderCircle } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import {chapters as core,extensionChapters} from "./tour";
  let {lab}:{lab:Lab}=$props();
  let chapters=$derived(lab.tourExtensions?extensionChapters:core);
  let part=$derived(chapters.find(c=>c.title===lab.activeRun?.title));
  function display(title:string,table:string){
    const index=lab.history.findIndex(r=>r.title===title);
    if(index<0)return;
    lab.show(index);
    lab.inspect(table);
  }
</script>

<div class="stack exercises">
  <div class="chapters">
    {#each chapters as chapter,i}
      {const run=$derived(lab.history.find(r=>r.title===chapter.title))}
      <button onclick={()=>display(chapter.title,chapter.table)} aria-pressed={part===chapter} disabled={!run||!!lab.busy}>
        <span class={["step",{done:run&&!run.error}]}>
          {#if run&&!run.error}<Check size={12} strokeWidth={2.7}/>{:else if lab.busy===chapter.title}<span class="spinner"></span>{:else}{i+1}{/if}
        </span>
        {chapter.title}
      </button>
    {/each}
  </div>
  <div class="row">
    <p class="hint grow">{part?.summary??"Select a chapter to inspect its trace."}</p>
    <button class="btn compact" disabled={!!lab.busy} onclick={()=>{lab.pane="database";lab.dbView="map";lab.play()}}><Play size={14}/>Replay chapter</button>
    <button class="btn compact" onclick={()=>lab.go("api")}>Call list<ChevronRight size={14}/></button>
  </div>
</div>
<style>
  .chapters{display:grid;grid-template-columns:repeat(4,minmax(0,1fr));gap:7px}
  .chapters button{display:flex;align-items:center;gap:8px;border:1px solid var(--border);padding:10px;border-radius:8px;color:#4d5770;font-size:12px;font-weight:550}
  .chapters button[aria-pressed="true"],.chapters button:hover:enabled{background:#f2efff;color:#5638c3;border-color:#cdbffa}
  .step{background:var(--dim);color:#616b86;flex-shrink:0;display:grid;place-items:center;width:17px;height:17px;border-radius:50%;font-size:11px}
  .step.done{color:#038366;background:#d4f6ea}
  @container workspace (max-width:800px){.chapters{grid-template-columns:repeat(2,minmax(0,1fr))}}
  @container workspace (max-width:480px){.chapters button{padding:8px 6px;font-size:11px}.hint{flex-basis:100%}}
</style>
