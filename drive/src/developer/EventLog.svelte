<script lang="ts">
  import { onMount } from "svelte";
  import { ChevronRight, RefreshCw, ShieldCheck } from "@lucide/svelte";
  import { message, type Bridge } from "../bridge";
  import { readable, short } from "../common";
  import type { LogPage, Space } from "../types";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { onChange } from "./live";

  let { bridge, space }: { bridge: Bridge; space: Space } = $props();
  let page = $state.raw<LogPage>();
  let loading = $state(false);
  let stale = $state(false);
  let error = $state("");
  let list = $state<HTMLDivElement>();

  function kinds(ops: string[]) {
    const result = new Map<string,number>();
    for (const op of ops) result.set(op, (result.get(op) ?? 0) + 1);
    return Array.from(result, ([op,n]) => n === 1 ? op : op + " × " + n).join(" · ");
  }

  async function load(more = false) {
    if (loading) { stale = true; return; }
    loading = true;
    stale = false;
    error = "";
    try {
      const after = more && page ? page.next : 0;
      const next = await bridge.call("logPage", { space:space.id, after });
      if (more && page && page.base === next.base) {
        next.entries = [...page.entries, ...next.entries];
      } else if (list) list.scrollTop = 0;
      page = next;
    } catch (e) { error = message(e); }
    finally { loading = false; }
  }

  onMount(() => {
    void load();
    return onChange(bridge, () => { stale = true; });
  });
</script>

<div class="header inline">
  <div>
    <strong class="inline"><ShieldCheck size={17} color="var(--green)"/>Verified log</strong>
    <p>Browse signed batches stored on this device.</p>
  </div>
  <IconButton label="Refresh log" disabled={loading} onclick={() => load()}><RefreshCw size={17}/></IconButton>
</div>
{#if error}<div class="notice error" role="alert">{error}</div>{/if}
{#if stale}
  <button class="text-button" disabled={loading} onclick={() => load()}>Changes received · Refresh log</button>
{/if}
{#if page}
  {#if page.base}
    <div class="notice">Earlier history through batch #{page.base} was compacted into a checkpoint.</div>
  {/if}
  <div class="batches" bind:this={list}>
    {#each page.entries as entry (entry.seq)}
      <details>
        <summary>
          <ChevronRight size={16}/><span class="seq">#{entry.seq}</span>
          <span class="kinds" title={kinds(entry.kinds)}>{kinds(entry.kinds) || "Empty batch"}</span>
          <code title={entry.device}>{short(entry.device)}</code>
          <span class="bytes">{readable(entry.bytes)}</span>
        </summary>
        <dl>
          <dt>Batch hash</dt><dd>{entry.head}</dd>
          <dt>Account</dt><dd>{entry.account}</dd>
          <dt>Device</dt><dd>{entry.device}</dd>
          <dt>Device batch</dt><dd>#{entry.deviceSeq}</dd>
          <dt>Operations</dt><dd>{entry.kinds.join(", ") || "None"}</dd>
        </dl>
      </details>
    {:else}
      <p class="empty-state">No retained batches on this device.</p>
    {/each}
    {#if page.next < page.through}
      <button class="text-button more" disabled={loading} onclick={() => load(true)}>Load more batches</button>
    {/if}
  </div>
  <div class="foot inline">
    <span>{page.entries.length} {page.entries.length === 1 ? "batch" : "batches"} shown</span>
    {#if loading}<Spinner size={16}/>{/if}
    <span>Verified through #{page.through}</span>
  </div>
{:else if loading}<div class="inline"><Spinner/>Reading the log…</div>{/if}

<style>
  .header,.foot { justify-content:space-between }
  .header strong { gap:6px; font-size:14px }
  .header p { margin-top:3px }
  .batches { border:1px solid var(--line); border-radius:12px; max-height:42dvh; overflow:auto; overscroll-behavior:contain }
  details+details { border-top:1px solid var(--line) }
  summary { display:grid; grid-template-columns:16px minmax(43px,auto) minmax(0,1fr) auto 69px; gap:10px; align-items:center;
    padding:13px; font-size:13px; list-style:none; overflow-wrap:anywhere; outline-offset:-3px }
  summary::-webkit-details-marker { display:none }
  summary:hover { background:var(--hover) }
  summary :global(svg),summary code,.foot,.bytes { color:var(--muted) }
  details[open] summary :global(svg) { transform:rotate(90deg) }
  .seq { font-weight:630; color:var(--blue); font-variant-numeric:tabular-nums }
  .kinds { overflow:hidden; white-space:nowrap; text-overflow:ellipsis; font-weight:520 }
  summary code,.bytes,.foot { font-size:12px }
  .bytes { text-align:right }
  dl { padding:14px; margin:0; display:grid; grid-template-columns:auto minmax(0,1fr); gap:10px 14px; background:#f6f8fc; font-size:12px }
  dt { font-weight:560; color:var(--muted) }
  dd { margin:0; overflow-wrap:anywhere; font-family:ui-monospace,monospace; user-select:all }
  .empty-state { padding:40px 12px; text-align:center }
  .more { display:flex; margin:10px auto }
  @media(max-width:530px) {
    summary { grid-template-columns:16px minmax(27px,auto) minmax(0,1fr) auto; gap:6px; padding:12px 9px }
    summary code { display:none }
    dl { padding:12px; font-size:11px; gap:8px 10px }
  }
</style>
