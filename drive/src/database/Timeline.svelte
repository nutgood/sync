<script lang="ts">
  import { untrack } from "svelte";
  import { ArrowDown, ArrowUp, Download, FileClock, GitMerge, History, Laptop, Play, Table2 } from "@lucide/svelte";
  import { message } from "../bridge";
  import { readable } from "../common";
  import Button from "../ui/Button.svelte";
  import DataGrid from "./DataGrid.svelte";
  import { type Change, type Client, type Historical, type Table, preview } from "./api";

  let {api, handle, revision, retryNeeded=$bindable(), retry, count, pending, tables, busy, download, initial}:{
    api:Client; handle:number; revision:number; count:number; pending:number; tables:Table[]; busy:boolean;
    retryNeeded:boolean; retry:()=>void; initial:string; download:(seq:number,written:boolean)=>void;
  }=$props();
  let entries=$state.raw<Change[]>([]);
  let cursors=$state.raw<number[]>([]);
  let entry=$state.raw<Change>();
  let written=$state(false);
  let text=$state(untrack(()=>initial));
  let result=$state.raw<Historical>();
  let reading=$state(false);
  let loading=$state(false);
  let failure=$state("");
  let listFailure=$state("");
  let nextRequest=0;
  const locked=$derived(busy||reading||loading);

  function label(c:Change) {
    const x=c.changes;
    if(c.rejected || !x) return "Skipped change";
    if(x.initial) return x.publication?"Shared copy":"Initial copy";
    return [
      x.inserted && x.inserted+" added",x.updated && x.updated+" edited",x.deleted && x.deleted+" removed",
      x.selected && x.selected+" chosen",x.combined && x.combined+" combined",
    ].filter(Boolean).join(" · ") || "Sequence update";
  }

  async function run() {
    if(!entry || !text.trim())return;
    const request=++nextRequest;
    failure="";result=undefined;reading=true;
    try {
      const reply=await api.send("historical",{handle,through:entry.seq,written,sql:text});
      if(request===nextRequest)result=reply;
    } catch(e) {
      if(request===nextRequest) failure=message(e);
    } finally {if(request===nextRequest)reading=false;}
  }
  function select(c:Change,device=false){
    entry=c;written=device;
    if(!text.trim())text=initial;
    void run();
  }
  $effect(()=>{
    void revision;
    const size=untrack(()=>count);
    const before=cursors.at(-1);
    let live=true;
    // Keep the alert mounted while retrying. A slow read must finish
    // before a later status update can retry it.
    loading=true; retryNeeded=false;
    const load=async()=>{
      const page=size?await api.send("history",{handle,before}):[];
      if(!live)return;
      entries=page;
      listFailure="";loading=false;
      if(!page.length){entry=undefined;result=undefined;}
      else if(!page.some(c=>c.seq===entry?.seq))select(page[0]);
    };
    void load().catch(e=>{
      if(live){listFailure=message(e);loading=false;retryNeeded=true;}
    });
    return ()=>{live=false;};
  });
</script>

<section aria-label="Database history">
  <header>
    <div>
      <h3>Transaction history</h3>
      <p>Inspect a read-only copy on this device. Downloaded SQLite files contain unencrypted rows.</p>
    </div>
    {#if pending}<span class="pending">{pending} waiting for sync</span>{/if}
  </header>
  {#if listFailure}
    <div class="notice error row" role="alert">
      {listFailure}
      <Button class="small" disabled={locked} onclick={retry}>Retry history</Button>
    </div>
  {:else if !count}
    <div class="empty"><History size={25}/><h4>No verified transactions yet</h4><p>New changes appear here once the server acknowledges them.</p></div>
  {:else}
    <div class="versions">
      <aside>
        <div class="inline page">
          <strong>{count.toLocaleString()} verified</strong>
          <div class="inline">
            {#if cursors.length}<button disabled={locked} onclick={()=>cursors=cursors.slice(0,-1)} aria-label="Newer changes"><ArrowUp size={16}/>Newer</button>{/if}
            {#if entries.length && count>cursors.length*12+entries.length}
              <button disabled={locked} onclick={()=>cursors=[...cursors,entries.at(-1)!.seq]} aria-label="Older changes">Older<ArrowDown size={16}/></button>
            {/if}
          </div>
        </div>
        <div class="entries" role="group" aria-label="Verified transactions" aria-busy={loading}>
          {#each entries as c (c.seq)}
            <button aria-pressed={c.seq===entry?.seq} onclick={()=>select(c)} disabled={locked}>
              <span class="dot"></span>
              <span class="description">
                <strong>{label(c)}</strong>
                <small>#{c.seq} · Device {c.device.slice(0,7)} · {readable(c.bytes)}</small>
              </span>
            </button>
          {/each}
        </div>
      </aside>
      {#if entry}
        <div class="snapshot-body">
          <div class="row">
            <h4 class="inline"><FileClock size={17}/> Change #{entry.seq}</h4>
            <Button icon={Download} class="small" disabled={locked||!result} onclick={()=>entry&&download(entry.seq,written)}>Export this copy</Button>
          </div>
          <div class="mode" role="group" aria-label="Snapshot to inspect">
            <button disabled={locked} aria-pressed={!written} onclick={()=>entry&&select(entry)}><GitMerge size={15}/>Merged</button>
            <button disabled={locked||!entry.authored} aria-pressed={written} onclick={()=>entry&&select(entry,true)}><Laptop size={15}/>As written</button>
          </div>
          {#if entry.rejected}<p class="notice">Skipped during sync. {entry.rejected}</p>{/if}
          <p>{written?"This copy uses the writing device’s original inputs. Recover edits that a concurrent deletion removed from the merged view.":"Includes all accessible changes through this position. Deletions take priority over concurrent edits to the same row."}</p>
          <textarea spellcheck="false" autocapitalize="none" aria-label="Historical query" rows="3" bind:value={text} disabled={reading}
            onkeydown={e=>{if((e.metaKey||e.ctrlKey)&&e.key==="Enter"&&!locked){e.preventDefault();void run();}}}></textarea>
          <div class="row">
            <div class="tables">
              {#each tables as t}
                <button disabled={locked} onclick={()=>{text=preview(t);void run();}}><Table2 size={14}/><bdi>{t.name}</bdi></button>
              {/each}
            </div>
            <Button class="primary small" icon={Play} disabled={locked||!text.trim()} onclick={run}>Run query</Button>
          </div>
          {#if failure}
            <div class="notice error" role="alert">{failure}</div>
          {:else if result}
            <div class="metrics" role="status">
              <span>{result.rows} visible {result.rows===1?"row":"rows"}</span>
              <span>{result.conflicts} {result.conflicts===1?"conflict":"conflicts"}</span>
              <span>{result.rejected} skipped</span>
            </div>
            <DataGrid data={result.query}/>
          {:else if reading}
            <p role="status">Opening verified history…</p>
          {/if}
        </div>
      {/if}
    </div>
  {/if}
</section>
<style>
  section,.snapshot-body{display:grid;min-width:0;grid-template-columns:minmax(0,1fr);gap:14px}
  h3,h4{margin:0}.inline{gap:7px}
  header,.row,.page{display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap}
  p{color:var(--muted);font-size:13px;line-height:1.55}header p{margin-top:5px}
  .empty{display:grid;place-items:center;gap:12px;border-radius:12px;padding:48px 16px;background:#f7f9fd;text-align:center}
  .pending{color:#8b561b;font-size:13px;background:#fff1df;border-radius:12px;padding:5px 11px}
  .versions{display:grid;grid-template-columns:minmax(215px,29%) minmax(0,1fr);gap:22px;align-items:start}
  aside{border:1px solid var(--line);border-radius:14px;padding:12px 8px 8px;background:#fafbfd;min-width:0}
  .page{color:var(--muted);font-size:12px;padding:2px 7px 11px;gap:6px}
  .page button,.tables button,.mode button{display:inline-flex;gap:5px;align-items:center;color:var(--blue);font-size:12px;padding:4px 6px}
  .entries{display:grid;max-height:45dvh;overflow-y:auto;gap:4px;min-width:0}
  .entries button{text-align:left;display:flex;align-items:flex-start;justify-content:flex-start;gap:9px;padding:13px 11px;border-radius:10px;font-size:13px}
  .entries button:hover,.tables button{background:var(--hover)}
  .dot{flex:none;width:8px;height:8px;margin-top:4px;border-radius:50%;background:#bdc9d9}
  .entries button[aria-pressed=true] {background:#e5efff;color:var(--blue)}
  .entries button[aria-pressed=true] .dot{background:var(--blue)}
  .description{display:grid;gap:4px;line-height:1.4;overflow-wrap:anywhere}
  small{color:var(--muted);font-size:11px}
  .snapshot-body{gap:10px}.snapshot-body h4{font-size:16px}
  .mode{display:flex;border-radius:9px;gap:3px;background:#eef2f9;padding:4px}
  .mode button{justify-content:center;flex:1;border-radius:7px;padding:7px 4px;color:var(--muted);font-size:13px;font-weight:550}
  .mode button[aria-pressed=true]{background:white;color:var(--blue);box-shadow:0 1px 4px #21326216}
  textarea{background:#f7f9fd;border:1px solid var(--line);font:13px/1.55 ui-monospace,monospace;max-height:25dvh;padding:10px 14px}
  .tables{display:flex;flex-wrap:wrap;gap:5px;min-width:0;flex:1}
  .tables bdi{overflow-wrap:anywhere}.tables button{max-width:100%}
  .metrics{display:flex;flex-wrap:wrap;color:var(--muted);font-size:12px;gap:12px;margin-top:4px}
  @media(max-width:720px){
    .versions{grid-template-columns:minmax(0,1fr);gap:13px}
    .entries{display:flex;overflow-x:auto}.entries button{flex:none;max-width:250px}
    aside{padding:7px}.page{padding-bottom:6px}
  }
</style>
