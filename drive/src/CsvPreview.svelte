<script lang="ts">
  import { AlignLeft, ArrowDown, ArrowUp, ChevronsUpDown, ChevronLeft, ChevronRight, Search, Table2 } from "@lucide/svelte";
  import { columnName, parseSheet, type Separator } from "./csv";
  import IconButton from "./ui/IconButton.svelte";

  let {text,name,delimiter}: {text:string; name:string;delimiter:Separator} = $props();
  const sheet = $derived(parseSheet(text,delimiter));
  let raw = $state(false);
  let filter=$state("");
  let order=$state<{column:number;reverse:boolean}>();
  let start=$state(0);
  let scroll=$state<HTMLDivElement>();
  const perPage=$derived(Math.min(199,Math.floor(6400/(sheet?.columns||1))));
  const numbers = $derived.by(() => {
    if (!sheet) return [];
    const {rows,columns} = sheet;
    return Array.from({length:columns},(_,column) => rows.length > 1 && rows.every((row,i) =>
      !i || !row[column] || /^[+-]?\d+(?:\.\d+)?%?$/.test(row[column])));
  });
  const rows=$derived.by(()=>{
    if(!sheet) return [];
    const needle=filter.trim().toLowerCase();
    const rows=sheet.rows.slice(1).map((row,i)=>({row,line:i+2}))
      .filter(({row})=>!needle || row.some(v=>v.toLowerCase().includes(needle)));
    if(order){
      const {column,reverse}=order;
      const compare=new Intl.Collator(undefined,{sensitivity:"base",numeric:true}).compare;
      rows.sort((a,b)=>{
        const x=a.row[column]??"",y=b.row[column]??"";
        if (!x || !y) return Number(!x)-Number(!y);
        const value=numbers[column]?parseFloat(x)-parseFloat(y):compare(x,y);
        return reverse?-value:value;
      });
    }
    return rows;
  });
  function go(index:number){
    start=Math.max(0,index);
    if(scroll) scroll.scrollTop=0;
  }
  function sort(column:number){
    order=order?.column!==column?{column,reverse:false}:order.reverse?undefined:{column,reverse:true};
    go(0);
  }
</script>

{#if sheet}
  <div class="csv-preview">
    <div class="tools">
      <div class="switch">
        <button type="button" aria-pressed={!raw} onclick={() => raw = false}><Table2 size={15}/>Table</button>
        <button type="button" aria-pressed={raw} onclick={() => raw = true}><AlignLeft size={15}/>Text</button>
      </div>
      {#if !raw}
        <label class="filter"><Search size={16}/><input type="search" aria-label="Filter rows" placeholder="Filter rows" bind:value={filter} oninput={()=>go(0)}/></label>
        <span aria-live="polite">{filter.trim()?rows.length.toLocaleString()+" matches":sheet.rows.length.toLocaleString()+(sheet.rows.length===1?" row":" rows")} · {sheet.columns} {sheet.columns === 1 ? "column" : "columns"}</span>
      {/if}
    </div>
    {#if raw}
      <pre>{text}</pre>
    {:else}
      {#if sheet.clipped}<div class="limit">Partial preview. Filtering and sorting apply to the loaded records. Switch to Text for the full file.</div>{/if}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex (allow keyboard users to scroll wide sheets) -->
      <div class="sheet-scroll" role="region" aria-label="Table preview" tabindex="0" bind:this={scroll}>
        <table aria-label={name}>
          <thead>
            <tr>
              <th scope="col" aria-label="Row 1">1</th>
              {#each numbers as numeric,c}
                {const label=$derived(sheet.rows[0][c] || columnName(c))}
                <th scope="col" class={{numeric}} aria-sort={order?.column!==c?"none":order.reverse?"descending":"ascending"}>
                  <button type="button" class="sort" aria-label={"Sort by "+label} onclick={()=>sort(c)}><span>{label}</span>
                    {#if order?.column!==c}<ChevronsUpDown size={14}/>{:else if order.reverse}<ArrowDown size={14}/>{:else}<ArrowUp size={14}/>{/if}
                  </button>
                </th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each rows.slice(start,start+perPage) as {row,line}}
              <tr>
                <th scope="row">{line}</th>
                {#each numbers as numeric,c}
                  <td class={{numeric}}>{row[c] ?? ""}</td>
                {/each}
              </tr>
            {/each}
          </tbody>
        </table>
        {#if filter.trim() && !rows.length}<p class="no-rows">No matching rows</p>{/if}
      </div>
      {#if rows.length>perPage}
        <div class="paging">
          <span>Partial preview · {start+1}–{Math.min(start+perPage,rows.length)} of {rows.length.toLocaleString()}</span>
          <IconButton label="Previous rows" disabled={!start} onclick={()=>go(start-perPage)}><ChevronLeft size={16}/></IconButton>
          <IconButton label="Next rows" disabled={start+perPage>=rows.length} onclick={()=>go(start+perPage)}><ChevronRight size={16}/></IconButton>
        </div>
      {/if}
    {/if}
  </div>
{:else}
  <pre>{text}</pre>
{/if}

<style>
  .csv-preview { width:100%; min-width:0; display:flex; flex-direction:column; max-height:66dvh; background:white; border:1px solid var(--line); border-radius:12px; overflow:hidden }
  .tools { display:flex; align-items:center; justify-content:space-between; padding:11px 15px; flex-wrap:wrap; gap:10px; font-size:12px; color:var(--muted) }
  .switch { display:flex; padding:3px; gap:2px; border-radius:9px; background:#f0f3f8 }
  button { display:flex; align-items:center; justify-content:center; font-weight:560; gap:6px; padding:7px 12px; border-radius:7px }
  button:hover { color:var(--ink) }
  button[aria-pressed="true"] { background:white; color:var(--blue); box-shadow:0 1px 4px #18366b20 }
  .limit { padding:0 16px 12px; font-size:13px; color:var(--muted) }
  .csv-preview .sheet-scroll { overflow:auto; border-top:1px solid var(--line); outline-offset:-3px }
  .csv-preview pre { min-height:0; padding:18px; font-size:13px; border:0; border-top:1px solid var(--line); border-radius:0 }
  table { width:100%; border-collapse:separate; border-spacing:0; font-size:14px; line-height:1.5; font-variant-numeric:tabular-nums }
  th,td { padding:14px 19px; text-align:left; min-width:8em; max-width:38ch; white-space:pre-wrap; overflow-wrap:anywhere; vertical-align:top }
  tr > :not(:last-child) { border-right:1px solid var(--line) }
  thead th { position:sticky; top:0; background:#e2f5ee; color:#0e614c; font-weight:630; z-index:1 }
  .filter{display:flex;flex-direction:row;align-items:center;gap:7px;background:white;border:1px solid var(--line);border-radius:9px;padding:0 9px;min-width:0;flex:1 1 140px;max-width:290px}
  .filter:focus-within{outline:2px solid var(--blue)}
  .filter input[type="search"]{font-size:13px;padding:8px 0;border:none;box-shadow:none}
  .sort{padding:0;width:100%;justify-content:space-between;text-align:left;font-weight:640}
  .sort span{max-height:7em;overflow:auto;overflow-wrap:anywhere}
  .sort :global(svg){flex:none}
  .paging{display:flex;align-items:center;justify-content:flex-end;gap:3px;font-size:12px;color:var(--muted);border-top:1px solid var(--line);padding:6px 11px;flex:none}
  .paging span{margin-right:auto}
  .no-rows{padding:22px;text-align:center;color:var(--muted)}
  th:first-child { min-width:0; width:44px; padding-inline:12px; text-align:center; font-size:13px }
  tbody th { background:#f8f9fc; color:var(--muted); font-weight:450 }
  tbody :is(th,td) { border-top:1px solid var(--line) }
  tbody tr:hover td { background:#f5f9ff }
  .numeric { text-align:right }
  @media (max-width:600px) {
    .tools { padding:9px; gap:6px; font-size:11px }
    button { padding:6px 8px; font-size:12px; gap:4px }
    th,td { padding:12px 9px; min-width:5.7em; font-size:13px }
    th:first-child { width:29px; padding-inline:7px }
  }
</style>
