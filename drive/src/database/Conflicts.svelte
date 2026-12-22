<script lang="ts">
  import { Check, CircleCheck, Download, GitBranch, GitMerge, Pencil, Split, Trash2 } from "@lucide/svelte";
  import Button from "../ui/Button.svelte";
  import ConflictEditor from "./ConflictEditor.svelte";
  import { display, type Cell, type Changes, type Snapshot, type Table } from "./api";
  let {snapshot,resolve,adjust,recover,busy,reader,tables,edited=$bindable()}:{
    edited:boolean; adjust:(index:number,values:Changes)=>void;
    tables:Table[];
    snapshot:Snapshot; recover:(index:number)=>void; resolve:(index:number,id?:string)=>void; busy:boolean; reader:boolean;
  }=$props();
  let confirm=$state("");
  let active=$state("");
  function start(guard:string){
    active=guard;
    confirm="";
    edited=true;
  }
</script>

{#snippet values(items:Cell[],table:string,column?:string,keyOnly=false)}
  {const columns=$derived(tables.find(t=>t.name===table)?.columns??[])}
  {const fields=$derived(keyOnly?columns.filter(c=>c.key).sort((a,b)=>a.key-b.key):columns)}
  <div class="values">
    {#each items as value,index}
      <div>
        <span class="field-label">{column??fields[index]?.name??""}</span>
        <bdi>{display(value)}</bdi>
        {#if value && typeof value==="object" && "blob" in value}
          <code>{value.blob}{value.bytes*2>value.blob.length?"…":""}</code>
        {/if}
      </div>
    {/each}
  </div>
{/snippet}

{#if snapshot.rejectedCount}
  <div class="summary">
    <h3>Skipped transactions · {snapshot.rejectedCount}</h3>
    <p>Other changes are still available. Each recovery file contains the original unencrypted change in CBOR.</p>
    {#each snapshot.rejected as item,i (item.id)}
      <article>
        <header><h4>Change {item.seq} · {item.pending?"This device":"Device "+item.device.slice(0,8)}</h4>
          <Button class="small" icon={Download} disabled={busy||edited} onclick={()=>recover(i)}>Export change</Button>
        </header>
        <p>{item.reason}</p>
      </article>
    {/each}
  </div>
{/if}
{#if !snapshot.conflictCount && !snapshot.rejectedCount && !snapshot.blockedCount}
  <div class="empty">
    <CircleCheck size={34}/>
    <h3>No unresolved conflicts</h3>
    <p>Concurrent values, duplicate inserts and rows blocked by constraints will appear here.</p>
  </div>
{:else if snapshot.conflictCount}
  <div class="summary">
    <h3>{snapshot.conflictCount} {snapshot.conflictCount===1?"conflict":"conflicts"} to review</h3>
    <p>{reader?"A writer can choose which values to keep.":"Your choice syncs to everyone in this space."}
      {#if snapshot.conflictCount>snapshot.conflicts.length}Showing the first {snapshot.conflicts.length}.{/if}</p>
  </div>
  {#each snapshot.conflicts as item,i}
    {const table=$derived(tables.find(t=>t.name===item.table))}
    <article>
      <header>
        <h4 class="inline"><GitBranch size={17}/><bdi>{item.table}{item.kind==="cell"?"."+item.column:""}</bdi></h4>
        <code>Key · {item.key.map(display).join(" / ")}</code>
      </header>
      {#if item.kind==="constraint"}
        <p class="problem">{item.reason}</p>
        <p>This row is kept outside the SQL results. Repair its values or restore a missing parent to bring it back.</p>
        {@render values(item.values,item.table)}
        {#if !reader}
          {#if confirm===JSON.stringify(item)}
            <div class="inline decisions">
              Discard this hidden row for everyone? Other inserts keep their data.
              <Button class="small" disabled={busy||edited} onclick={()=>confirm=""}>Cancel</Button>
              <Button class="small danger" disabled={busy||edited} onclick={()=>{confirm="";resolve(i);}}>Confirm discard</Button>
            </div>
          {:else}
            <div class="inline decisions">
              {#if table?.columns.some(c=>!c.key)}
                <Button class="small" icon={Pencil} disabled={busy||edited} onclick={()=>start(item.guard)}>Repair row</Button>
              {/if}
              <Button class="small danger" icon={Trash2} disabled={busy||edited} onclick={()=>confirm=JSON.stringify(item)}>Discard row</Button>
            </div>
          {/if}
        {/if}
      {:else}
        <p>{item.kind==="insert"?"Multiple inserts used the same key. Move one to a new key, keep one row or combine records of the same item.":item.kind==="key"?"Two devices moved this row to different keys. Choose where to keep it.":"Concurrent edits changed this value. Choose which one to keep."}</p>
        <div class="options">
          {#each item.options as option,n (option.id)}
            <div class="option">
              <div class="label">
                {#if option.initial}
                  <span title={option.id}>Initial copy · {option.id.split(":").at(-1)?.slice(0,6)}</span>
                {:else}
                  <span title={option.device}>Device {option.device.slice(0,8)}</span>
                {/if}
                {#if n===item.options.length-1}<span class="default">Current choice</span>{/if}
              </div>
              {@render values(option.values,item.table,item.kind==="cell"?item.column:undefined,item.kind==="key")}
              {#if !reader}
                <Button class="small" icon={Check} disabled={busy||edited} onclick={()=>resolve(i,option.id)}>
                  {item.kind==="insert"?"Keep this row":item.kind==="key"?"Use this key":"Keep this value"}
                </Button>
              {/if}
            </div>
          {/each}
        </div>
        {#if !reader && item.kind==="insert"}
          {#if confirm===item.guard}
            <p>Combining adds the starting counters, joins text and unites the sets. You can review any conflicting register values next.</p>
            <div class="inline decisions">
              <Button class="small" disabled={busy||edited} onclick={()=>confirm=""}>Cancel</Button>
              <Button class="small primary" disabled={busy||edited} onclick={()=>{confirm="";resolve(i,"combine");}}>Confirm combination</Button>
            </div>
          {:else}
            <div class="inline decisions">
              <Button class="small" icon={Split} disabled={busy||edited} onclick={()=>start(item.guard)}>{item.options.length===2?"Keep both rows":"Move current row"}</Button>
              <Button class="small" icon={GitMerge} disabled={busy||edited} onclick={()=>confirm=item.guard}>Combine rows</Button>
            </div>
          {/if}
        {/if}
      {/if}
      {#if edited && active===item.guard && table && (item.kind==="insert"||item.kind==="constraint")}
        <ConflictEditor {item} {table} {busy} cancel={()=>{edited=false;active="";}} save={values=>adjust(i,values)}/>
      {/if}
    </article>
  {/each}
{/if}

<style>
  .values .field-label{line-height:1.4;color:var(--muted);display:inline-block;min-width:66px;margin-right:12px;font-size:12px;font-weight:550;overflow-wrap:anywhere}
  .empty{text-align:center;padding:53px 15px;border-radius:14px;background:#f7fafc}
  .empty :global(svg){color:var(--green)}
  .empty h3{margin:13px 0 5px}
  .summary p{margin-top:3px}
  article{border:1px solid var(--line);border-radius:14px;padding:18px;display:grid;gap:12px;margin-top:12px}
  article>:global(.button){justify-self:start}
  h4{font-size:15px;overflow-wrap:anywhere;margin:0}
  h4 :global(svg){color:#b06c16}
  header,.label{display:flex;align-items:center;justify-content:space-between;gap:6px;flex-wrap:wrap}
  code,.label{font-size:12px;color:var(--muted);overflow-wrap:anywhere}
  header code{max-width:100%;max-height:64px;overflow:auto}
  .options{display:grid;gap:12px;grid-template-columns:repeat(auto-fit,minmax(min(280px,100%),1fr))}
  .option{border-radius:12px;background:#f4f7fc;padding:16px;min-width:0;display:flex;flex-direction:column;align-items:stretch;gap:15px}
  .option :global(.button){align-self:flex-start}
  .values{flex:1;font-size:15px;overflow-wrap:anywhere;white-space:pre-wrap;max-height:230px;overflow:auto}
  .values div+div{border-top:1px solid var(--line);margin-top:5px;padding-top:5px}
  .values code{display:block;word-break:break-all}
  .default{color:var(--blue);font-weight:570}
  .problem{color:#a33f26}.decisions{flex-wrap:wrap;gap:9px}
  @media(max-width:560px){article{padding:12px}.option{padding:12px}}
</style>
