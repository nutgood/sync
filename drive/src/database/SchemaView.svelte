<script lang="ts">
  import { KeyRound, Table2 } from "@lucide/svelte";
  import { mergeInfo, policy, type Merge, type Schema, type Table } from "./api";
  let {schema,tables,change,showSql=true}: {
    schema:Schema; tables:Table[]; change?:(table:string, column:string, policy:Merge)=>void; showSql?:boolean;
  } = $props();
</script>

<div class="schema">
  {#each tables as table (table.name)}
    <section>
      <h4 class="inline"><Table2 size={16}/><bdi>{table.name}</bdi></h4>
      {#if table.implicit}
        <p class="warning">SQLite rowids can change when two devices choose the same number. Use a declared key for permanent references.</p>
      {:else if table.autoincrement}
        <p class="warning">Automatic IDs leave gaps so devices can add related rows offline.</p>
      {:else if table.integer_key}
        <p class="warning">For independent inserts use <code>fsync_id()</code> in SQL, or leave the key at DEFAULT in the grid. SQLite’s next sequential number can collide offline.</p>
      {/if}
      {#each table.columns as col (col.name)}
        {const merge=$derived(policy(schema,table.name,col.name))}
        <div class="column">
          <span class="field"><bdi>{col.name}</bdi><small>{col.datatype || "ANY"}{col.required?" · required":""}</small></span>
          {#if col.key}
            <span class="key inline"><KeyRound size={13}/>Key {col.key}</span>
            <small class="help">Identifies the row across devices.</small>
          {:else}
            {#if change}
              <select aria-label={"Merge rule for "+table.name+"."+col.name} value={merge}
                onchange={(e)=>change?.(table.name,col.name,e.currentTarget.value as Merge)}>
                {#each Object.entries(mergeInfo) as [value,m]}<option {value}>{m.label}</option>{/each}
              </select>
            {:else}
              <span class="rule">{mergeInfo[merge].label}</span>
            {/if}
            <small class="help">{mergeInfo[merge].help}</small>
          {/if}
        </div>
      {/each}
    </section>
  {/each}
  {#if showSql}
    <details open={!tables.length}>
      <summary>Schema SQL · v{schema.version}</summary>
      <pre>{schema.ddl}</pre>
    </details>
  {/if}
</div>
<style>
  .schema{display:grid;gap:14px;min-width:0}
  section,details{padding-top:0;border:1px solid var(--line);border-radius:12px;min-width:0;overflow:hidden}
  h4,summary{font-size:13px;padding:10px 14px;background:#f5f7fb;margin:0;font-weight:610}
  h4 :global(svg){color:var(--blue)}
  bdi{overflow-wrap:anywhere}
  pre{overflow:auto;margin:0;padding:15px;font:13px/1.55 ui-monospace,monospace;background:#19243b;color:#f1f6ff;max-height:300px}
  .column{display:grid;grid-template-columns:minmax(100px,1fr) 127px 1.8fr;gap:10px;align-items:center;padding:8px 14px;border-top:1px solid var(--line)}
  .field{display:grid;gap:2px;font-size:13px;font-weight:560;overflow-wrap:anywhere}
  .field small{font-size:10.5px;font-weight:470}
  .key,.rule,select{font-size:12px;color:var(--blue);font-weight:560}
  .key{color:#8e6220}
  select{padding:6px 8px}
  .warning{padding:9px 12px;background:#fff8e9;color:#755012}
  small{color:var(--muted);font-size:12px}
  @media(max-width:610px){.column{grid-template-columns:1fr 110px;padding:10px;gap:4px}.help{grid-column:1/-1}}
</style>
