<script lang="ts">
  import { Pencil } from "@lucide/svelte";
  import { display,type Query,type Cell } from "./api";
  let {data,edit,busy=false}:{data:Query; edit?:(row:Cell[])=>void;busy?:boolean}=$props();
</script>

<div class="frame">
  <div class="grid">
    <table>
      <thead><tr>{#if edit}<th aria-label="Actions"></th>{/if}{#each data.columns as col}<th><bdi>{col}</bdi></th>{/each}</tr></thead>
      <tbody>
        {#each data.rows as row,i}
          <tr>
            {#if edit}<td class="control"><button aria-label={"Edit row "+(i+1)} disabled={busy} onclick={()=>edit?.(row)}><Pencil size={15}/></button></td>{/if}
            {#each row as value}
              <td class={{muted:value===null,mono:typeof value==="number" || typeof value==="object"}}>
                {#if value && typeof value==="object" && "blob" in value}
                  <details><summary>{display(value)}</summary><code>{value.blob}{value.bytes>256?"…":""}</code></details>
                {:else}
                  <bdi>{display(value)}</bdi>
                {/if}
              </td>
            {/each}
          </tr>
        {/each}
      </tbody>
    </table>
    {#if !data.total}<p>No matching rows</p>{/if}
  </div>
  <small>{data.total>data.rows.length?"Showing the first "+data.rows.length+" of "+data.total:data.total} {data.total===1?"row":"rows"} · {data.columns.length} {data.columns.length===1?"column":"columns"}</small>
</div>
<style>
  .frame{min-width:0;display:grid;gap:7px;grid-template-columns:minmax(0,1fr)}
  .grid{max-height:42dvh;overflow:auto;border-radius:12px;border:1px solid var(--line)}
  table{border-collapse:separate;border-spacing:0;width:100%;font-size:13px}
  th,td{text-align:left;padding:11px 13px;max-width:380px;overflow-wrap:anywhere}
  th{font-size:12px;color:#4c5973;position:sticky;top:0;white-space:nowrap;font-weight:600;background:#f5f7fb}
  td{border-top:1px solid var(--line);white-space:pre-wrap;vertical-align:top}
  td+td,th+th{border-left:1px solid #edf0f5}
  tr:hover td{background:#f7faff}
  .mono{font:12px/1.65 ui-monospace,monospace}
  .muted{font-style:italic;color:var(--quiet)}
  .control{width:40px;padding:5px}
  button{width:30px;height:30px;color:var(--muted);display:grid;place-items:center}
  button:hover{color:var(--blue);background:var(--selected)}
  small,p{color:var(--muted)}p{text-align:center;padding:26px}
  details{min-width:100px}code{display:block;min-width:180px;max-width:270px;margin:6px 0;word-break:break-all}
</style>
