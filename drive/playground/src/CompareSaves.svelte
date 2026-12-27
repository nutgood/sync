<script lang="ts">
  import { ArrowUpRight, Check, RefreshCw } from "@lucide/svelte";
  import { brief, quantity } from "./model";
  import { compareRecords, type VersionRecord } from "./versions";
  import type { Target } from "./guide/lesson";

  let { first, second, labels, open }: {
    first: VersionRecord;
    second: VersionRecord;
    labels: [string, string];
    open: (target: Target) => void;
  } = $props();
  let comparisons = $derived(compareRecords(first, second));
  let active = $state("");
  let field = $derived(comparisons.find(item => item.id === active) ??
    comparisons.find(item => item.id === "parts" && item.same !== undefined) ?? comparisons[0]);
</script>

<div class="saves">
  <div class="summary" role="group" aria-label="Compare the two saves">
    <div class="line heading"><span>Server record</span><span>{labels[0]}</span><span>{labels[1]}</span><span>Match</span></div>
    {#each comparisons as item}
      <button class="line" aria-pressed={item === field} onclick={() => active = item.id}>
        <span>{item.name}</span>
        {#each item.columns as fields}
          <code>{fields.length > 1 ? quantity(fields.length, "part") : fields.length ? brief(fields[0].value, 7) : "—"}</code>
        {/each}
        {#if item.same === undefined}
          <small>—</small>
        {:else if item.same}
          <small class="same"><Check size={12}/>Same</small>
        {:else}
          <small class="different"><RefreshCw size={11}/>Different</small>
        {/if}
      </button>
    {/each}
  </div>
  <div class="details">
    <p>{field.explain}</p>
    {#if field.same === undefined}
      <p>{field.id === "epoch"
        ? "The log on display does not show both saves."
        : "This step has no separate part IDs for at least one save. A small file can fit inside its list."}</p>
    {/if}
    <div class="origins">
      {#each field.columns as fields, i}
        <div>
          <span>{labels[i]} · {field.name}</span>
          {#each fields as value, j}
            <button onclick={() => open(value.target)} aria-label={"See " + labels[i] + " in the database · " + field.name + (fields.length > 1 ? " " + (j+1) : "")}>
              <code>{value.value}</code><ArrowUpRight size={13}/>
            </button>
          {:else}
            <small>No record here</small>
          {/each}
        </div>
      {/each}
    </div>
  </div>
</div>

<style>
  .saves { container-type:inline-size; min-width:0; background:white; border:1px solid var(--border); border-radius:11px; overflow:hidden; text-align:left; color:#39435e; font-size:13px; line-height:1.45 }
  .line { display:grid; align-items:center; grid-template-columns:1.35fr 1fr 1fr 84px; text-align:left; width:100%; padding:8px 14px; gap:7px; overflow-wrap:anywhere }
  .heading { background:#f1f3f9; font-weight:570; color:#55607b; font-size:12px }
  .summary button { border-top:1px solid #edf0f5 }
  .summary button:hover, .summary [aria-pressed=true] { background:var(--tint); color:#5031c2 }
  .summary [aria-pressed=true] { box-shadow:inset 3px 0 var(--primary); font-weight:560 }
  code { font:12px/1.4 var(--mono); min-width:0; overflow-wrap:anywhere }
  small { font-size:11px }
  .line small { display:flex; align-items:center; justify-content:center; gap:4px; border-radius:6px; font-weight:560; padding:3px 2px }
  .line span:last-child { text-align:center }
  .same { background:#def6ed; color:#08654e }
  .different { background:#fff0d8; color:#85460c }
  .details { padding:12px 14px; display:grid; gap:8px; border-top:1px solid var(--border) }
  .details p { margin:0; color:#45516d; font:inherit }
  .origins { display:grid; grid-template-columns:repeat(2,minmax(0,1fr)); gap:8px; font-size:11px; font-weight:560 }
  .origins>div { min-width:0; max-height:150px; overflow:auto; padding:2px }
  .origins button { margin-top:3px; display:flex; align-items:center; gap:6px; background:#f5f6fc; padding:5px 7px; border-radius:6px; text-align:left; color:#553bc2; width:100% }
  .origins button:hover { background:#ebe9ff }
  .origins small { display:block; color:var(--secondary) }
  .origins code { font-size:11px; flex:1 }
  @container (max-width:430px) {
    .line { grid-template-columns:minmax(0,1fr) minmax(0,.85fr) minmax(0,.85fr) 62px; padding:7px 9px; gap:4px; font-size:11px }
    .summary code, small { font-size:10px }
    .line :global(svg) { display:none }
    .origins { grid-template-columns:1fr }
    .details { padding:10px; font-size:12px }
  }
  @container (max-width:320px) {
    .line { grid-template-columns:minmax(0,1fr) 68px }
    .line code,.line.heading span:nth-child(2),.line.heading span:nth-child(3) { display:none }
  }
</style>
