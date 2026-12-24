<script lang="ts">
  import { tick } from "svelte";
  import type { Pages } from "./pdf";
  let {pdf,index,highlight,zoom}:{pdf:Pages;index:number;highlight:string;zoom:number}=$props();
  const content=$derived(pdf.pageText(index));
  let host:HTMLElement;
  function parts(text:string,term:string){
    if(!term) return [text];
    // User text is literal. Render text nodes only, including for matches.
    const pattern=term.split(/\s+/).map(s=>s.replace(/[.*+?^$()|[\]{}\\]/g,"\\$&")).join("\\s+");
    const match=new RegExp(pattern,"iu").exec(text);
    return match?[text.slice(0,match.index),match[0],text.slice(match.index+match[0].length)]:[text];
  }
  $effect(()=>{
    const read=content;
    if(!highlight) return;
    let active=true;
    void read.then(async()=>{
      await tick();
      if(active) host.querySelector("mark")?.scrollIntoView({block:"center"});
    }).catch(()=>{});
    return ()=>{active=false;};
  });
</script>

<article bind:this={host} aria-label={"Text of page "+index} style:font-size={zoom*16+"px"}>
  {#await content}
    <p>Reading page…</p>
  {:then text}
    {#if text}
      <div>{#each parts(text,highlight) as part,i}{#if i%2}<mark>{part}</mark>{:else}{part}{/if}{/each}</div>
    {:else}
      <p>No selectable text on this page. Use the page layout to see scanned images.</p>
    {/if}
  {:catch}
    <p role="alert">This page couldn’t be read. Reopen the document and try again.</p>
  {/await}
</article>

<style>
  article{margin:0 auto;width:min(100%,52em);background:white;border-radius:5px;box-shadow:0 2px 18px #1b2a4010;line-height:1.7;padding:clamp(20px,5vw,68px);overflow-wrap:anywhere;user-select:text}
  article div{white-space:pre-wrap}
  mark{background:#ffe795;color:inherit;border-radius:2px}
</style>
