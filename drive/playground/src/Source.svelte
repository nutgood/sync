<script lang="ts">
  import {tick} from "svelte";
  import {Braces,CornerDownLeft, X} from "@lucide/svelte";
  import {examples,hasSource,tokens} from "./code";

  let {topic,title,caption="Read the Rust code"}:{topic:string;title?:string;caption?:string}=$props();
  let dialog=$state<HTMLDialogElement>();
  let page=$state(-1);
  let lines=$state<HTMLDivElement>();
  let wrap=$state(false);
  let files=$derived(page<0?[]:examples(topic));
  let current=$derived(files[page]);

  async function open(){
    page=0;
    await tick();
    dialog?.showModal();
  }
  function go(i:number){
    page=i;
    lines?.scrollTo(0,0);
  }
</script>

{#if topic&&hasSource(topic)}
  <button class="text-btn source" onclick={open}><Braces size={15}/>{caption}</button>
  {#if page>=0}
    <dialog class="code" aria-label="Sync source code" bind:this={dialog} onclose={()=>page=-1}>
      <div class="modal-header">
        <div class="stack">
          <div class="eyebrow">Rust source</div>
          <h2>{title??topic}</h2>
        </div>
        <button class="icon-btn" aria-label="Close code" onclick={()=>dialog?.close()}><X size={18}/></button>
      </div>
      {#if current}
        <div class="reader">
          <div class="picker" role="group" aria-label="Functions">
            {#each files as source,i}
              <button aria-pressed={page===i} onclick={()=>go(i)}><span>{source.role}</span><code>{source.name}</code></button>
            {/each}
          </div>
          <div class="body-code">
            <div class="file">
              <code>{current.path} · {current.line}</code>
              <button class="row" aria-pressed={wrap} onclick={()=>wrap=!wrap}><CornerDownLeft size={14}/>Wrap lines</button>
            </div>
            <!-- svelte-ignore a11y_no_noninteractive_tabindex (Keyboard users need to scroll the source in both directions.) -->
            <div class={["lines",{wrap}]} bind:this={lines} tabindex="0" role="region" aria-label="Rust code">
              <pre>{#each current.body.split("\n") as line,n}<code><span class="num" aria-hidden="true">{n+current.line}</span><span>{#each tokens(line) as part}<span class={part.style}>{part.text}</span>{/each}{"\n"}</span></code>{/each}</pre>
            </div>
          </div>
        </div>
      {/if}
      <p>These functions come from the copy of Sync that built this guide. A request can use only part of a function. See the request and the database records to find out what happened.</p>
    </dialog>
  {/if}
{/if}

<style>
  .source{justify-self:start;align-self:start}
  dialog.code{width:min(1090px,97vw);max-width:97vw;height:min(760px,94dvh);max-height:96dvh;overflow:hidden;text-align:left}
  dialog.code[open]{display:grid;grid-template-rows:auto minmax(0,1fr) auto}
  .modal-header{gap:12px}
  .modal-header .stack{gap:4px}
  h2{font-size:17px;overflow-wrap:anywhere}
  .reader{display:grid;grid-template-columns:minmax(150px,215px) minmax(0,1fr);min-height:0}
  .picker{overflow:auto;padding:9px 10px;min-width:0}
  .picker button{padding:8px 10px;border-radius:8px;text-align:left;display:grid;gap:3px;width:100%;font-weight:570;font-size:12.5px;overflow-wrap:anywhere}
  .picker button span{font-size:11px;color:#65718a;font-weight:480}
  .picker button:hover{background:var(--dim)}
  .picker button[aria-pressed=true]{color:#4a32b6;background:var(--tint)}
  .body-code{min-width:0;min-height:0;background:#171d32;color:#eff2ff;display:flex;flex-direction:column}
  .file{padding:10px 15px;display:flex;align-items:center;justify-content:space-between;background:#222a43;font-size:12px;gap:12px}
  .file button{color:#a8b2d4;gap:5px;white-space:nowrap;line-height:24px}
  .file button[aria-pressed=true],.file button:hover{color:white}
  .file code{overflow-wrap:anywhere}
  .lines{overflow:auto;overscroll-behavior:contain;padding:13px 0;flex:1;text-align:left}
  .lines:focus-visible{outline:2px solid #a391f7;outline-offset:-3px}
  .eyebrow{color:#6345d3;font-size:11px;text-transform:uppercase;font-weight:640;letter-spacing:.06em}
  .icon-btn{display:grid;place-items:center;width:34px;height:34px;border-radius:8px}
  .icon-btn:hover{background:var(--dim)}
  pre{background:transparent;color:inherit;white-space:pre;overflow:visible;overflow-wrap:normal;border:none;border-radius:0;max-height:none;padding:0;min-width:max-content;font:12.5px/1.6 var(--mono)}
  pre code{font:inherit;display:grid;grid-template-columns:52px 1fr;padding-right:14px}
  .wrap pre{min-width:0;white-space:pre-wrap;overflow-wrap:anywhere}
  pre code:hover{background:#252d48}
  .num{font-variant-numeric:tabular-nums;color:#98a4c3;text-align:right;padding-right:15px;user-select:none}
  .kw{color:#c6acff}
  .comment{color:#9ba8c1}
  .literal{color:#bde8aa}
  .name{color:#8edcfa}
  dialog p{padding:12px 20px;font-size:12px;line-height:1.55;color:#58627a;border-top:1px solid var(--border)}
  @media(max-width:740px){
    .reader{grid-template-columns:minmax(0,1fr);grid-template-rows:auto minmax(0,1fr)}
    .picker{display:flex;gap:5px;padding:6px}
    .picker button{padding:4px 9px;width:auto;white-space:nowrap;font-size:11px}
    .file{padding:7px 9px;font-size:11px}
    .num{padding-right:8px}
    pre code{grid-template-columns:35px 1fr}
    pre{font-size:11px}
    dialog p{padding:9px 12px;font-size:11px}
  }
</style>
