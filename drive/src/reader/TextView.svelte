<script lang="ts">
  import { tick } from "svelte";
  import { ChevronDown, ChevronUp, Search, WrapText } from "@lucide/svelte";
  import type { Item } from "../types";
  import IconButton from "../ui/IconButton.svelte";
  import CopyButton from "../ui/CopyButton.svelte";
  import Markdown from "./Markdown.svelte";
  import { language, formattedJson, parts, syntax } from "./text";

  let {file,text}:{file:Pick<Item,"name"|"media">;text:string}=$props();
  const label=$derived(language(file)??"Plain text");
  const code=$derived(syntax(file)==="code");
  const md=$derived(label==="Markdown");
  const json=$derived(label==="JSON"?formattedJson(text):undefined);
  let source=$state(false);
  const formatted=$derived(!source && (md || json!==undefined));
  const reading=$derived(md && formatted);
  const visible=$derived(formatted && json!==undefined?json:text);
  const lines=$derived(1+(visible.match(/\n/g)?.length??0));
  let query=$state("");
  let wrap=$state<boolean>();
  const wrapping=$derived(wrap??!code);
  const results=$derived(parts(visible,code,query));
  let current=$state(0);
  let field=$state<HTMLInputElement>();
  let view=$state<HTMLDivElement>();
  const numbers=$derived(!wrapping && lines<=12_000 ? Array.from({length:lines},(_,i)=>i+1).join("\n"):"");
  async function reveal(index:number){
    current=results.count?(index+results.count)%results.count:0;
    await tick();
    const match=view?.querySelector<HTMLElement>("mark.current");
    if(view&&match){
      const a=view.getBoundingClientRect(), b=match.getBoundingClientRect();
      if(b.top<a.top || b.bottom>a.bottom)view.scrollTop+=b.top-a.top-view.clientHeight/3;
      if(b.left<a.left || b.right>a.right)view.scrollLeft+=b.left-a.left-view.clientWidth/3;
    }
  }
  async function find(e:KeyboardEvent){
    if((e.metaKey || e.ctrlKey) && e.key.toLowerCase()==="f" && !e.altKey && !e.isComposing){
      e.preventDefault();
      if(reading)source=true;
      await tick();
      field?.focus();
      field?.select();
    }
  }
  function setSource(next:boolean){
    query=""; current=0; source=next;
    if(view)view.scrollTop=0;
  }
</script>

<svelte:window onkeydown={find}/>
<div class="reader">
  <div class="bar">
    {#if md||json!==undefined}
      <div class="modes">
        <button type="button" aria-pressed={formatted} onclick={()=>setSource(false)}>{md?"Read":"Formatted"}</button>
        <button type="button" aria-pressed={source} onclick={()=>setSource(true)}>Source</button>
      </div>
    {/if}
    <span class="language">{label}</span>
    <div class="actions">
      {#if reading}
        <IconButton label="Find in source" onclick={async()=>{source=true;await tick();field?.focus();}}><Search size={16}/></IconButton>
      {:else}
        <div class="find">
          <Search size={15}/>
          <input type="search" maxlength="120" placeholder="Find" aria-label="Find in file" value={query}
            bind:this={field} oninput={e=>{query=e.currentTarget.value;void reveal(0);}}
            onkeydown={e=>{if(e.key==="Enter"){e.preventDefault();void reveal(current+(e.shiftKey?-1:1));}
              if(e.key==="Escape"&&query){e.stopPropagation();e.preventDefault();query="";}}}/>
          {#if query}
            <span role="status">{results.count?(current+1)+" / "+results.count+(results.more?"+":""):"No results"}</span>
            <IconButton label="Previous match" disabled={!results.count} onclick={()=>reveal(current-1)}><ChevronUp size={15}/></IconButton>
            <IconButton label="Next match" disabled={!results.count} onclick={()=>reveal(current+1)}><ChevronDown size={15}/></IconButton>
          {/if}
        </div>
        <IconButton label="Wrap lines" aria-pressed={wrapping} onclick={()=>wrap=!wrapping}><WrapText size={17}/></IconButton>
      {/if}
      <CopyButton {text} label={md||code?"Copy source":"Copy text"} class="small"/>
    </div>
  </div>
  {#if reading}
    <Markdown {text}/>
  {:else}
    <div class="body" bind:this={view}>
      {#if numbers}<div aria-hidden="true" class="numbers">{numbers}</div>{/if}
      <pre class={{wrapping,code}}>{#each results.pieces as part}{#if part.match!==undefined}<mark class={{current:part.match===current}}>{part.value}</mark>{:else if part.kind}<span class={part.kind}>{part.value}</span>{:else}{part.value}{/if}{/each}</pre>
    </div>
    <div class="foot"><span>{lines.toLocaleString()} {lines===1?"line":"lines"}</span><span>UTF-8</span>
      {#if label==="JSON"&&json===undefined}<span>Showing original text</span>{/if}
    </div>
  {/if}
</div>
<style>
  .reader{min-width:0;width:100%;height:min(66dvh,700px);background:white;display:flex;flex-direction:column;border:1px solid var(--line);border-radius:12px;overflow:hidden}
  .bar,.modes,.actions,.find,.foot{display:flex;align-items:center}
  .bar{gap:12px;flex-wrap:wrap;padding:8px 12px;background:#f7f9fd;border-bottom:1px solid var(--line)}
  .bar,.foot,.language{color:var(--muted);font-size:12px;font-weight:600}
  .modes{padding:3px;border-radius:9px;background:#e8eef8}
  .modes button{background:none;color:var(--muted);padding:6px 11px;border-radius:6px;font-weight:600;font-size:13px}
  .modes button[aria-pressed=true]{color:var(--ink);background:white;box-shadow:0 1px 3px #25376418}
  .actions{gap:6px;margin-left:auto;min-width:0;max-width:100%}
  .bar :global(.icon-button){width:30px;height:30px;flex-shrink:0}
  .bar :global(.icon-button[aria-pressed=true]){color:var(--blue);background:#e6eefb}
  .find{border:1px solid var(--line);border-radius:8px;background:white;height:32px;min-width:0;padding:0 4px 0 8px;gap:3px}
  .find:focus-within{outline:2px solid var(--blue)}
  .find input{border:none;box-shadow:none;outline:none;min-width:0;width:120px;padding:5px;font-size:13px}
  .find span{white-space:nowrap}
  .find :global(.icon-button){width:23px;height:25px}
  .body{display:flex;flex:1;min-height:0;overflow:auto;background:white;color:var(--ink);tab-size:4}
  .body pre,.numbers{max-height:none;white-space:pre;min-height:100%;height:max-content;overflow:visible;border:0;min-width:fit-content;border-radius:0;margin:0;padding:20px;font:14px/1.68 ui-monospace,monospace}
  .numbers{user-select:none;pointer-events:none;color:#72819d;text-align:right;background:#f9fafe;border-right:1px solid var(--line);padding-inline:12px}
  .body pre.wrapping{white-space:pre-wrap;overflow-wrap:anywhere;min-width:0}
  .body pre.wrapping:not(.code){font-family:inherit;font-size:15px;line-height:1.7}
  .foot{border-top:1px solid var(--line);gap:16px;padding:7px 15px;font-size:11px}
  .body :global(.comment){color:#63758b}
  .body :global(.number){color:#a04b17}
  .body :global(.string){color:#08745f}
  .body :global(.keyword){color:#6342a8}
  mark{background:#fff0a4;color:#422900}
  mark.current{background:#ffbd59;outline:1px solid #da9432}
  @media(max-width:620px){
    .language{display:none}
    .bar{gap:6px;padding:6px}
    .actions{gap:4px}
    .body pre{padding:12px;font-size:13px}
    .numbers{padding-inline:6px}
    .find input{width:90px}
    .find :global(svg:first-child){display:none}
  }
</style>
