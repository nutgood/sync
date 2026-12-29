<script lang="ts">
  import type { MarkedToken, Token } from "marked";
  import { ExternalLink, ImageOff } from "@lucide/svelte";
  import Spinner from "../ui/Spinner.svelte";
  import CopyButton from "../ui/CopyButton.svelte";
  import { OutdatedError } from "../release";
  import { previewMarkdown, type Preview } from "./markdown-preview";

  let {text}:{text:string}=$props();
  let tokens=$state.raw<Preview>();
  let attempt=$state(0);
  let article=$state<HTMLElement>();
  // The built-in lexer is used without extensions.
  const known=(parts:Token[])=>parts as MarkedToken[];
  const headings=$derived(known(Array.isArray(tokens)?tokens:[]).filter(t=>t.type==="heading"));
  function destination(href:string) {
    try {
      const url=new URL(href);
      if(/^https?:$/.test(url.protocol) && !url.username && !url.password) return url.href;
    } catch { /* Relative and malformed destinations stay as plain text. */ }
  }
  function jump(e:Event) {
    if(!article)return;
    const select=e.currentTarget as HTMLSelectElement;
    const heading=article.querySelectorAll("[data-section]")[Number(select.value)];
    if(heading) article.scrollTop+=heading.getBoundingClientRect().top-article.getBoundingClientRect().top-14;
    select.value="";
  }
  $effect(()=>{
    void attempt;
    tokens=undefined;
    return previewMarkdown(text, result=>tokens=result);
  });
</script>

{#snippet rich(parts:Token[],depth:number)}
  {#each known(parts) as t}
    {#if depth>24}
      {t.raw}
    {:else if t.type==="heading"}
      <svelte:element this={"h"+Math.min(6,Math.max(1,t.depth))} data-section={depth===0?"":undefined}>
        {@render rich(t.tokens,depth+1)}
      </svelte:element>
    {:else if t.type==="paragraph"}
      <p>{@render rich(t.tokens,depth+1)}</p>
    {:else if t.type==="text" && t.tokens}
      {@render rich(t.tokens,depth+1)}
    {:else if t.type==="strong"}
      <strong>{@render rich(t.tokens,depth+1)}</strong>
    {:else if t.type==="em"}
      <em>{@render rich(t.tokens,depth+1)}</em>
    {:else if t.type==="del"}
      <del>{@render rich(t.tokens,depth+1)}</del>
    {:else if t.type==="blockquote"}
      <blockquote>{@render rich(t.tokens,depth+1)}</blockquote>
    {:else if t.type==="list"}
      {#if t.ordered}
        <ol start={t.start || 1}>{@render rich(t.items,depth+1)}</ol>
      {:else}
        <ul>{@render rich(t.items,depth+1)}</ul>
      {/if}
    {:else if t.type==="list_item"}
      <li class={{task:t.task}}>{@render rich(t.tokens,depth+1)}</li>
    {:else if t.type==="checkbox"}
      <input type="checkbox" aria-label="Task" disabled checked={t.checked}/>
    {:else if t.type==="codespan"}
      <code>{t.text}</code>
    {:else if t.type==="code"}
      <div class="example">
        <div><span>{t.lang || "Code"}</span><CopyButton text={t.text} class="small" label="Copy code"/></div>
        <pre><code>{t.text}</code></pre>
      </div>
    {:else if t.type==="link"}
      {const href=$derived(destination(t.href))}
      {#if href}
        <a {href} title={href} target="_blank" rel="noopener noreferrer nofollow">
          {@render rich(t.tokens,depth+1)}<ExternalLink size={12}/>
        </a>
      {:else}
        {@render rich(t.tokens,depth+1)}
      {/if}
    {:else if t.type==="image"}
      <span class="blocked" title="Images do not load in Markdown"><ImageOff size={15}/> {t.text || "Image"}</span>
    {:else if t.type==="table"}
      <div class="table">
        <table><thead><tr>
          {#each t.header as cell}<th scope="col" style:text-align={cell.align??"left"}>{@render rich(cell.tokens,depth+1)}</th>{/each}
        </tr></thead>
        <tbody>
          {#each t.rows as row}
            <tr>{#each row as cell}<td style:text-align={cell.align??"left"}>{@render rich(cell.tokens,depth+1)}</td>{/each}</tr>
          {/each}
        </tbody></table>
      </div>
    {:else if t.type==="hr"}
      <hr/>
    {:else if t.type==="br"}
      <br/>
    {:else if t.type==="html"}
      <code>{t.text}</code>
    {:else if t.type==="text" || t.type==="escape"}
      {t.text}
    {/if}
  {/each}
{/snippet}

{#if tokens===undefined}
  <div class="pending"><Spinner/> Reading Markdown…</div>
{:else if typeof tokens==="string"}
  {#if tokens==="unavailable"}
    <div class="notice retry">
      <span role="status">Markdown preview couldn’t start. Showing source text.</span>
      <button type="button" class="button" onclick={()=>attempt++}>Retry preview</button>
    </div>
  {:else if tokens==="outdated"}
    <p class="notice" role="status">{new OutdatedError().message} Showing source text.</p>
  {:else}
    <p class="notice">This document is too complex for a formatted preview. Showing source text.</p>
  {/if}
  <pre>{text}</pre>
{:else}
  {#if headings.length>1}
    <div class="index">
      <select aria-label="Jump to heading" onchange={jump}>
        <option value="">Jump to heading</option>
        {#each headings as t,i}<option value={i}>{t.text.slice(0,100)}</option>{/each}
      </select>
    </div>
  {/if}
  <article aria-label="Markdown preview" bind:this={article}>
    {@render rich(tokens,0)}
  </article>
{/if}
<style>
  article{background:white;width:100%;min-height:0;overflow:auto;padding:24px clamp(18px,6vw,68px) 36px;color:#243250;line-height:1.7;overflow-wrap:anywhere;font-size:15px}
  .pending{min-height:220px;display:flex;align-items:center;justify-content:center;gap:9px}
  .retry{display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;margin:12px}
  .index{padding:7px 16px;border-bottom:1px solid var(--line);background:white}
  .index select{font-size:12px;max-width:280px;padding:6px 10px}
  article :global(:is(h1,h2,h3,h4,h5,h6)){margin:1.1em 0 .4em;line-height:1.3;font-weight:700;color:var(--ink)}
  article :global(:is(h1,h2,h3,h4,h5,h6):first-child){margin-top:0}
  article :global(h1){font-size:1.92em}
  article :global(h2){font-size:1.4em}
  article :global(h3){font-size:1.16em}
  article p{font-size:inherit;margin:.7em 0;color:inherit}
  blockquote{margin:1em 0;padding:.4em 1em;background:#f4f7fd;border-left:4px solid #7d9ce9;border-radius:0 6px 6px 0}
  blockquote p{margin:0}
  .blocked{color:var(--muted);font-size:14px}
  a{color:var(--blue);text-underline-offset:3px}
  a :global(svg){margin-left:3px}
  ul,ol{padding-left:1.5em}
  .task{list-style:none}
  .task input{margin:0 6px 0 -1.45em;accent-color:var(--green)}
  code{padding:2px 5px;border-radius:4px;background:#eef2f9;color:#1e4976;white-space:pre-wrap;overflow-wrap:anywhere}
  .example{margin:14px 0;border-radius:10px;overflow:hidden;border:1px solid var(--line)}
  .example>div{background:#f4f7fc;display:flex;align-items:center;justify-content:space-between;gap:8px;font-size:12px;color:var(--muted);padding:5px 10px}
  .example pre{background:#f8faff;padding:14px;min-height:0;border:none;max-height:35vh;border-radius:0;font:13px/1.6 ui-monospace,monospace;white-space:pre;overflow:auto;margin:0}
  .example code{white-space:pre;color:inherit;background:none;padding:0}
  .table{overflow:auto}
  table{border-collapse:collapse;min-width:65%;font-size:14px}
  th,td{border:1px solid var(--line);padding:8px 13px;vertical-align:top;min-width:70px}
  th{background:#eff4fc}
  hr{border:none;border-top:1px solid var(--line);margin:20px 0}
  @media(max-width:520px){article{font-size:14px;padding:18px}}
</style>
