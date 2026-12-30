<script lang="ts">
  import { ChevronLeft, ChevronRight, Expand, Maximize, Minimize, Minus, Plus } from "@lucide/svelte";
  import type { View } from "./view.svelte";
  import type { Line } from "./xml";
  import Paper from "./Paper.svelte";
  import PdfPage from "./PdfPage.svelte";
  import PdfTools from "./PdfTools.svelte";
  import PdfText from "./PdfText.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import IconButton from "../ui/IconButton.svelte";

  let {view,presenting,finish}:{view:View;presenting:boolean;finish:()=>void}=$props();
  const sheet=$derived(view.kind==="spreadsheet" && view.basicVisible);
  const canTurn=$derived(view.basicVisible || !!view.pdf);
  const slide=$derived(view.kind==="presentation");
  const label=$derived(sheet?"Sheet":slide?"Slide":"Page");
  let area:HTMLDivElement;
  let width=$state(0);
  let height=$state(0);
  let zoom=$state(1);
  let fit=$state(false);
  let rotation=$state(0);
  let plain=$state(false);
  let highlight=$state("");
  let cover=$state("");
  const gap=$derived(presenting?0:width<650?20:54);
  const w=$derived(Math.max(1,width-gap));
  const h=$derived(Math.max(1,height-gap));
  const maxHeight=$derived(presenting || slide || fit?h:Math.max(h,w*2));
  const previewWidth=$derived(Math.min(w,slide?(presenting?w:1280):fit?960:842));
  const currentZoom=$derived(presenting?1:zoom);

  $effect(()=>{
    const thumb=view.cover?.image;
    if(thumb && !view.pdf && !view.basicVisible){
      cover=URL.createObjectURL(thumb);
      return ()=>{if(cover) URL.revokeObjectURL(cover); cover="";};
    }
  });
  $effect(()=>{
    void view.page;
    void presenting;
    area?.scrollTo(0,0);
  });
  function turn(value:number) {
    if(!canTurn || !Number.isInteger(value)) return;
    highlight="";
    view.page=Math.max(1,Math.min(view.count,value));
  }
  function key(e:KeyboardEvent){
    if(view.editor || e.defaultPrevented || e.altKey || e.metaKey || e.ctrlKey ||
      e.target instanceof HTMLInputElement || e.target instanceof HTMLSelectElement || document.querySelectorAll("dialog[open]").length>1) return;
    switch(e.key){
      case "PageDown": case "ArrowRight": turn(view.page+1);break;
      case "PageUp": case "ArrowLeft": turn(view.page-1);break;
      case " ": if(presenting) turn(view.page+1);else return;break;
      case "Home": turn(1);break;
      case "End": turn(view.count);break;
      default:return;
    }
    e.preventDefault();
  }
  function change(line:Line,text:string){line.write?.(text);view.editor?.changed();}
</script>

<svelte:window onkeydown={key}/>
{#if view.pdf && view.kind==="pdf"}
  <PdfTools pdf={view.pdf} bind:page={view.page} bind:rotation bind:plain bind:highlight/>
{/if}
<div class={["pages",{presenting,sheet}]} bind:this={area} bind:clientWidth={width} bind:clientHeight={height}>
  {#if view.current}
    <div class={["page",{sheet,slide}]} style:font-size={sheet?(14*currentZoom)+"px":undefined}
      style:width={sheet?"100%":(Math.min(previewWidth,maxHeight*(slide?16/9:.758))*currentZoom)+"px"}>
      <Paper page={view.current} {slide} changed={view.editor ? change : undefined}/>
    </div>
  {:else if view.pdf && plain}
    <PdfText pdf={view.pdf} index={view.page} {highlight} zoom={currentZoom}/>
  {:else if view.pdf}
    <div class="pdf"><PdfPage pdf={view.pdf} index={view.page} width={previewWidth} height={maxHeight} zoom={currentZoom} {rotation}/></div>
  {:else if cover}
    <img class="first" src={cover} alt="First page" style:max-width={w+"px"} style:max-height={h+"px"}/>
  {:else if view.failure}
    <div class="unavailable"><b>Preview unavailable</b><p>{view.failure}</p></div>
  {:else if view.original && !view.reading && !view.preparing}
    <div class="unavailable"><b>{view.original.ext.toUpperCase()} file</b>
      <p>Preview this file with Office in your browser or download the original to open it locally.</p>
    </div>
  {:else if !view.reading && !view.preparing}
    <div class="unavailable"><b>No text preview</b><p>Try the full layout or download the original file.</p></div>
  {:else}
    <div class="loading"><Spinner size={24}/> Opening {view.kind}…</div>
  {/if}
</div>
<footer class={{presenting}}>
  <div class="pagination">
    <IconButton label={"Previous "+label.toLowerCase()} disabled={!canTurn || view.page===1} onclick={()=>turn(view.page-1)}><ChevronLeft size={18}/></IconButton>
    {#if sheet && view.basic}
      <select aria-label="Sheet" value={view.page} onchange={e=>turn(Number(e.currentTarget.value))}>
        {#each view.basic.pages as p,i}<option value={i+1}>{p.title}</option>{/each}
      </select>
    {:else if view.kind==="pdf"}
      <label class="jump">
        <span>Page</span>
        <input type="number" disabled={!canTurn} min="1" max={view.count} value={view.page} aria-label="Go to page"
          onchange={e=>{turn(e.currentTarget.valueAsNumber);e.currentTarget.value=String(view.page);}}/>
        <span class="of">of</span> {view.count}
      </label>
    {:else}
      <span aria-live="polite">{label} {view.page} <span class="of">of</span> {view.count}</span>
    {/if}
    <IconButton label={"Next "+label.toLowerCase()} disabled={!canTurn || view.page===view.count} onclick={()=>turn(view.page+1)}><ChevronRight size={18}/></IconButton>
  </div>
  {#if presenting}
    <IconButton label="End presentation" onclick={finish}><Minimize size={18}/></IconButton>
  {:else}
    <div class="zoom">
      <IconButton label="Zoom out" disabled={zoom<=.5} onclick={()=>zoom-=.25}><Minus size={16}/></IconButton>
      <button title="Reset zoom" aria-label="Reset zoom" onclick={()=>zoom=1}>{Math.round(zoom*100)}%</button>
      <IconButton label="Zoom in" disabled={zoom>=3} onclick={()=>zoom+=.25}><Plus size={16}/></IconButton>
      {#if !sheet && !slide && !plain}
        <IconButton label={fit?"Fit width":"Fit page"} onclick={()=>{zoom=1;fit=!fit;}}>
          {#if fit}<Expand size={16}/>{:else}<Maximize size={16}/>{/if}
        </IconButton>
      {/if}
    </div>
  {/if}
</footer>

<style>
  .pages{position:relative;flex:1;min-height:0;min-width:0;overflow:auto;overscroll-behavior:contain;display:flex;align-items:flex-start;box-sizing:border-box;padding:27px;background:#eef1f6}
  .pages.sheet,.pages.presenting{padding:0}
  .pages.presenting{background:#11131a}
  .page,.pdf,.first{margin:auto;flex:none}
  .page:not(.sheet),.first{box-shadow:0 1px 3px #1b2a401f,0 7px 30px #17294412}
  .page{container-type:inline-size}
  .page.sheet{min-height:100%;margin:0}
  .first{object-fit:contain}
  footer,.pagination,.zoom,.loading{display:flex;align-items:center;justify-content:center;gap:7px}
  footer{flex:none;background:white;border-top:1px solid var(--line);padding:7px 14px;color:#465269;font-size:13px;font-weight:530;font-variant-numeric:tabular-nums;user-select:none}
  .zoom{gap:4px;margin-left:5px}
  .zoom::before{content:"";width:1px;background:var(--line);height:20px;margin-right:6px}
  .zoom button{min-width:43px;text-align:center}
  .pagination .of{font-weight:420;color:var(--muted)}
  .jump{flex-direction:row;gap:6px;align-items:center}
  .jump input{width:64px;font-size:13px;padding:5px 7px;text-align:center;border-radius:7px}
  @media(max-width:520px){
    .jump{gap:4px}
    .jump span:first-child{display:none}
    .jump input{width:48px;padding:5px 2px}
  }
  .pagination select{padding:6px 8px;max-width:16em;font-size:13px;border-color:var(--line)}
  .unavailable,.loading{color:var(--muted);margin:auto;font-size:14px}
  .unavailable{text-align:center;padding:20px;max-width:435px}
  .unavailable b{color:var(--ink);font-size:18px}
  footer.presenting{position:absolute;bottom:16px;left:50%;transform:translateX(-50%);background:#101321e6;color:white;border-radius:24px;border:0;opacity:.08;transition:opacity .2s}
  footer.presenting:hover,footer.presenting:focus-within{opacity:1}
  footer.presenting :global(.icon-button),footer.presenting .of{color:white}
  footer.presenting :global(.icon-button:hover){background:#ffffff20}
  @media(max-width:650px){
    .pages{padding:10px}
    footer{gap:3px;justify-content:space-between;padding:8px 5px max(8px,env(safe-area-inset-bottom));font-size:12px}
    .pagination,.zoom{gap:0;margin:0}
    .zoom::before{display:none}
    .pagination select{max-width:30vw}
    .zoom button{min-width:36px}
    footer.presenting{opacity:.84}
  }
</style>
