<script lang="ts">
  import { onMount, tick } from "svelte";
  import { ChevronLeft, ChevronRight, Minus, Plus, SunMoon } from "@lucide/svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { message } from "../bridge";
  import type { Archive } from "./zip";
  import { picture } from "./packed";
  import { openBook, readChapter, type Book, type Block } from "./epub";

  let {archive}:{archive:Archive}=$props();
  let book=$state.raw<Book>();
  let chapter=$state(0);
  let anchor="";
  let view=$state<HTMLElement>();
  let content=$state.raw<Block[]>();
  let error=$state("");
  let font=$state(19), paper=$state(false);
  const links=$derived(new Map(book?.sections.map((s,i)=>[s.path,i])));

  onMount(()=>{
    const life=new AbortController();
    void openBook(archive,life.signal).then(data=>{
      if(!life.signal.aborted)book=data;
    }).catch(e=>{if(!life.signal.aborted)error=message(e);});
    return ()=>life.abort();
  });

  function scroll(){
    if(!view)return;
    const index=anchor && content?content.findIndex(n=>n.id===anchor):-1;
    const element=index>=0?view.querySelectorAll("[data-block]")[index]:undefined;
    if(element)view.scrollTop+=element.getBoundingClientRect().top-view.getBoundingClientRect().top-22;
    else view.scrollTop=0;
    anchor="";
  }

  function go(to:string){
    const [path,fragment]=to.split("#");
    const n=links.get(path);
    if(n===undefined)return;
    anchor=fragment;
    if(n===chapter)scroll();
    else chapter=n;
  }

  $effect(()=>{
    if(!book)return;
    const section=book.sections[chapter];
    const controller=new AbortController();
    const {signal}=controller;
    error="";
    content=undefined;
    void readChapter(archive,section.path,signal).then(async blocks=>{
      if(signal.aborted)return;
      content=blocks;
      await tick();
      if(!signal.aborted)scroll();
    }).catch(e=>{if(!signal.aborted)error=message(e);});
    return ()=>controller.abort();
  });

  function illustration(path:string){
    return (node:HTMLImageElement)=>{
      const controller=new AbortController();
      const {signal}=controller;
      let url="";
      const watch=new IntersectionObserver(entries=>{
        if(!entries.some(e=>e.isIntersecting))return;
        watch.disconnect();
        void archive.extract(path,signal,8*1024*1024).then(blob=>{
          if(signal.aborted)return;
          url=URL.createObjectURL(blob.slice(0,blob.size,picture(path)));
          node.src=url;
        }).catch(()=>{if(!signal.aborted && !node.alt)node.alt="Illustration unavailable";});
      },{rootMargin:"320px"});
      watch.observe(node);
      return ()=>{watch.disconnect();controller.abort();if(url)URL.revokeObjectURL(url);};
    };
  }
</script>

{#if book}
  <div class="toolbar">
    <select aria-label="Chapter" bind:value={chapter}>
      {#each book.sections as section,i}
        <option value={i}>{i+1} · {section.label}</option>
      {/each}
    </select>
    <div class="tools">
      <IconButton label="Smaller text" disabled={font<=13} onclick={()=>font-=2}><Minus size={15}/></IconButton>
      <span>{font}px</span>
      <IconButton label="Larger text" disabled={font>=31} onclick={()=>font+=2}><Plus size={15}/></IconButton>
      <IconButton label="Paper background" aria-pressed={paper} onclick={()=>paper=!paper}><SunMoon size={17}/></IconButton>
    </div>
  </div>
{/if}

{#if error}
  <div class="status" role="alert">{error}</div>
{:else if book && content}
  <article bind:this={view} aria-label="Book reader" class={{paper}} style:font-size={font+"px"}>
    <div class="body">
      {#if book.title || book.author}<div class="author">{[book.title,book.author].filter(Boolean).join(" · ")}</div>{/if}
      {#each content as block}
        {#if block.image}
          <img data-block alt={block.alt??""} {@attach illustration(block.image)}/>
        {:else}
          <svelte:element this={/^h[1-6]$/.test(block.tag)?block.tag:"p"} data-block class={block.tag} dir="auto">
            {#each block.runs as run}
              {#if run.to && links.has(run.to.split("#")[0])}
                <button type="button" onclick={()=>go(run.to!)}>{run.text}</button>
              {:else}
                <span class={{bold:run.bold,italic:run.italic,code:run.code}}>{run.text}</span>
              {/if}
            {/each}
          </svelte:element>
        {/if}
      {/each}
    </div>
  </article>
{:else}
  <div class="status"><Spinner/></div>
{/if}

{#if book}
  <div class="footer">
    <IconButton label="Previous chapter" disabled={chapter===0} onclick={()=>chapter--}><ChevronLeft size={17}/></IconButton>
    <span aria-live="polite">Section {chapter+1} of {book.sections.length}</span>
    <IconButton label="Next chapter" disabled={chapter+1===book.sections.length} onclick={()=>chapter++}><ChevronRight size={17}/></IconButton>
  </div>
{/if}
<style>
  .toolbar,.tools,.footer,.status{display:flex;align-items:center;gap:6px}
  .toolbar,.footer{background:#f8f9fc;padding:6px 14px;font-size:12px;color:var(--muted);flex:none}
  .toolbar{justify-content:space-between;border-bottom:1px solid var(--line)}
  .footer{justify-content:center;border-top:1px solid var(--line);gap:16px}
  .status{flex:1;justify-content:center;color:var(--muted);font-size:14px;padding:20px}
  .tools{flex:none;font-variant-numeric:tabular-nums}
  select{font-size:13px;min-width:0;padding:7px 12px;max-width:min(55%,360px)}
  article{min-height:0;flex:1;overflow:auto;color:#27314a;background:white;font-family:Georgia,"Times New Roman",serif;overflow-wrap:anywhere}
  article.paper{background:#fbf3e4;color:#423326}
  .body{width:min(100%,38em);margin:auto;padding:1.4em clamp(16px,5vw,46px) 2em}
  .author{font:550 12px/1.5 "Inter Variable",sans-serif;letter-spacing:.025em;color:var(--muted);margin:0 0 1.6em}
  .body :global([data-block]){font-family:inherit;color:inherit;line-height:1.65;font-size:1em;white-space:pre-line;margin:0 0 .86em}
  .body :global(.h1),.body :global(.h2),.body :global(.h3){font-size:1.45em;line-height:1.25;font-weight:650;margin:.8em 0 .62em;letter-spacing:-.018em}
  .body :global(.h1){font-size:1.87em}
  .body :global(.li){margin:.2em 0 .2em 1.4em;display:list-item}
  .body :global(.blockquote){margin:1em 0;padding-left:1.2em;border-left:3px solid #9fb1cd;font-style:italic}
  .body :global(.pre),.code{font:0.87em/1.6 monospace;white-space:pre-wrap}
  .body :global(.figcaption){font-size:.83em;font-style:italic;text-align:center}
  .body img{display:block;min-height:30px;max-width:100%;max-height:46dvh;object-fit:contain;margin:8px auto}
  .bold{font-weight:700}
  .italic{font-style:italic}
  button{padding:0;border:none;background:none;color:var(--blue);font:inherit;text-decoration:underline;cursor:pointer}
  @media(max-width:600px){.toolbar,.footer{padding:4px 7px}.tools{gap:2px}.tools span{display:none}select{padding:6px 7px}}
</style>
