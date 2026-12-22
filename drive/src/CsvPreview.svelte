<script lang="ts">
  import { AlignLeft, Table2 } from "@lucide/svelte";
  import { csvTable } from "./csv";

  let {text,name}: {text:string; name:string} = $props();
  const sheet = $derived(csvTable(text));
  let raw = $state(false);
  const numbers = $derived.by(() => {
    if (!sheet) return [];
    const {rows,columns} = sheet;
    return Array.from({length:columns},(_,column) => rows.length > 1 && rows.every((row,i) =>
      !i || !row[column] || /^[+-]?\d+(?:\.\d+)?%?$/.test(row[column])));
  });
</script>

{#if sheet}
  <div class="csv-preview">
    <div class="tools">
      <div class="switch">
        <button type="button" aria-pressed={!raw} onclick={() => raw = false}><Table2 size={15}/>Table</button>
        <button type="button" aria-pressed={raw} onclick={() => raw = true}><AlignLeft size={15}/>Text</button>
      </div>
      {#if !raw}
        <span>{sheet.clipped ? "Showing " : ""}{sheet.rows.length} {sheet.rows.length === 1 ? "row" : "rows"} · {sheet.columns} {sheet.columns === 1 ? "column" : "columns"}</span>
      {/if}
    </div>
    {#if raw}
      <pre>{text}</pre>
    {:else}
      {#if sheet.clipped}<div class="limit">Partial preview. Switch to Text for the full file.</div>{/if}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex (allow keyboard users to scroll wide sheets) -->
      <div class="sheet-scroll" role="region" aria-label="Table preview" tabindex="0">
        <table aria-label={name}>
          <thead>
            <tr>
              <th scope="col" aria-label="Row 1">1</th>
              {#each numbers as numeric,c}
                <th scope="col" class={{numeric}}><div>{sheet.rows[0][c] ?? ""}</div></th>
              {/each}
            </tr>
          </thead>
          <tbody>
            {#each sheet.rows.slice(1) as row,r}
              <tr>
                <th scope="row">{r + 2}</th>
                {#each numbers as numeric,c}
                  <td class={{numeric}}>{row[c] ?? ""}</td>
                {/each}
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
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
  thead th div { max-height:7em; overflow:auto }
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
