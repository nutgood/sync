<script lang="ts">
  import { ChevronLeft, ChevronRight, Minus, Plus } from "@lucide/svelte";
  import { message } from "../bridge";
  import { load } from "../release";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import PdfPage from "../office/PdfPage.svelte";
  import PdfText from "../office/PdfText.svelte";
  import PdfTools from "../office/PdfTools.svelte";
  import type { Pages, RangeSource } from "../office/pdf";

  let {source}:{source:Blob|RangeSource}=$props();
  let pdf=$state.raw<Pages>();
  let failure=$state("");
  let width=$state(0), height=$state(0);
  let rotation=$state(0), zoom=$state(1), page=$state(1);
  let plain=$state(false), highlight=$state("");
  let view=$state<HTMLDivElement>();

  $effect(()=>{
    const value=source;
    let closed=false;
    let opened:Pages|undefined;
    void load(()=>import("../office/pdf")).then(async({openPdf})=>{
      if(closed)return;
      opened=await openPdf(value);
      if(closed)opened.dispose();
      else pdf=opened;
    }).catch(error=>{if(!closed)failure=message(error);});
    return ()=>{closed=true;opened?.dispose();};
  });
  $effect(()=>{void page;view?.scrollTo(0,0);});
</script>

{#if failure}
  <p role="alert">{failure}</p>
{:else if pdf}
  <div class="pages">
    <PdfTools {pdf} bind:page bind:rotation bind:plain bind:highlight/>
    <div class="viewport" bind:clientWidth={width} bind:clientHeight={height} bind:this={view}>
      {#if plain}
        <PdfText {pdf} index={page} {zoom} {highlight}/>
      {:else}
        <div class="paper">
          <PdfPage {pdf} index={page} width={Math.max(1,width-28)} height={Math.max(1,height-28)} {zoom} {rotation}/>
        </div>
      {/if}
    </div>
    <div class="foot">
      <IconButton label="Previous page" disabled={page<=1} onclick={()=>page--}><ChevronLeft size={16}/></IconButton>
      <span>Page {page} of {pdf.count}</span>
      <IconButton label="Next page" disabled={page>=pdf.count} onclick={()=>page++}><ChevronRight size={16}/></IconButton>
      <IconButton label="Zoom out" disabled={zoom<=0.5} onclick={()=>zoom-=0.25}><Minus size={16}/></IconButton>
      <button type="button" onclick={()=>zoom=1} title="Fit to page">{Math.round(zoom*100)}%</button>
      <IconButton label="Zoom in" disabled={zoom>=3} onclick={()=>zoom+=0.25}><Plus size={16}/></IconButton>
    </div>
  </div>
{:else}
  <Spinner/>
{/if}

<style>
  .pages{width:100%;height:100%;display:flex;flex-direction:column;min-width:0;overflow:hidden;background:#edf1f7}
  .viewport{position:relative;flex:1;min-height:0;display:flex;overflow:auto;padding:12px}
  .paper{margin:auto;flex:none}
  .foot{display:flex;align-items:center;justify-content:center;gap:3px;font-size:12px;color:var(--muted);border-top:1px solid var(--line);background:white;padding:2px}
  button{border:0;background:transparent;color:inherit;font:inherit;cursor:pointer}
</style>
