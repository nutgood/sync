<script lang="ts">
  import { message } from "../bridge";
  import type { Pages } from "./pdf";
  import Spinner from "../ui/Spinner.svelte";
  let {pdf,index,width,height,zoom,rotation}:{pdf:Pages; index:number; width:number; height:number; zoom:number; rotation:number}=$props();
  let host:HTMLDivElement;
  let failure=$state("");
  let loading=$state(true);
  $effect(()=>{
    const token=new AbortController();
    const ratio=Math.min(2,devicePixelRatio);
    const available=width*zoom;
    const maxHeight=height*zoom;
    if(!width||!height) return;
    const canvas=document.createElement("canvas");
    canvas.setAttribute("aria-label","Page "+index);
    loading=true;
    failure="";
    void pdf.draw(canvas,index,available*ratio,maxHeight*ratio,token.signal,rotation).then(()=>{
      if(token.signal.aborted) return;
      canvas.style.width=Math.min(available,maxHeight*canvas.width/canvas.height)+"px";
      host.replaceChildren(canvas);
      loading=false;
    }).catch(err=>{if(!token.signal.aborted) {failure=message(err);loading=false;}});
    return ()=>{token.abort();};
  });
</script>

<div class="surface" bind:this={host}></div>
{#if failure}<p role="alert">{failure}</p>
{:else if loading}<span><Spinner/></span>{/if}

<style>
  .surface :global(canvas){background:white;display:block;box-shadow:0 1px 3px #1b2a401f,0 7px 30px #17294412}
  span{position:absolute;top:18px;left:20px;color:var(--blue)}
</style>
