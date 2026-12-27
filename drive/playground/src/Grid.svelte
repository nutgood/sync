
<script lang="ts">
  import type { Grid } from "./model";
  let {data,previous,bars=false}:{data:Grid;previous?:Grid;bars?:boolean}=$props();
  let max=$derived(data.columns.map((_,i)=>Math.max(1,...data.rows.map(r=>typeof r[i]==="number"?Math.abs(r[i] as number):0))));
  const format=(v:unknown)=>v===null?"NULL":typeof v==="string"?v:JSON.stringify(v);
</script>
<div class="result-grid">
  <table>
    <thead><tr>{#each data.columns as name}<th>{name}</th>{/each}</tr></thead>
    <tbody>
      {#each data.rows as row,i}
        <tr>
          {#each row as value,j}
            {const before=$derived(previous?.rows[i]?.[j])}
            {const changed=$derived(!!previous&&previous.columns[j]===data.columns[j]&&format(before)!==format(value))}
            <td class={{changed,missing:value===null}} title={changed&&before!==undefined?"Previously "+format(before):undefined}>
              {#if bars&&typeof value==="number"&&value>0}
                <i style:width={Math.min(100,value/max[j]*100)+"%"}></i>
              {/if}
              <span>{format(value)}</span>
            </td>
          {/each}
        </tr>
      {:else}
        <tr><td colspan={Math.max(1,data.columns.length)} class="missing">No rows</td></tr>
      {/each}
    </tbody>
  </table>
</div>
{#if data.more}<p>Showing up to 100 rows and 40 columns. Use LIMIT and OFFSET to page through the result.</p>{/if}
<style>
  .result-grid{max-height:290px;overflow:auto;border:1px solid var(--border);border-radius:8px;background:white;min-width:0;max-width:100%}
  table{width:100%;border-spacing:0;text-align:left;font:12px/1.55 var(--mono);color:#454e68}
  th,td{position:relative;padding:8px 11px;vertical-align:top;white-space:pre-wrap;min-width:60px;max-width:400px;overflow-wrap:anywhere}
  th{color:#535b74;background:#f5f6fa;position:sticky;top:0;z-index:1;white-space:nowrap;font-weight:580}
  th+th,td+td{border-left:1px solid #eef0f6}
  td{white-space:normal;border-top:1px solid #eef0f6}
  td i{position:absolute;left:0;top:5px;bottom:5px;display:block;border-radius:0 4px 4px 0;background:#e5defe}
  td span{white-space:pre-wrap;position:relative;display:block;min-width:min(8ch,100%)}
  td.changed{background:#e0f8ef;color:#08795b}
  .missing,p{color:var(--secondary);font-size:11px}
  p{margin-top:5px}
</style>
