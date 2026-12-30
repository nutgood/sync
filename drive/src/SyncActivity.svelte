<script lang="ts">
  import { ArrowDown, ArrowUp, Check, CloudOff, CircleAlert, RefreshCw, Radio } from "@lucide/svelte";
  import { readable } from "./common";
  import { needsAttention, type Transfers } from "./transfers";
  import type { SyncStatus } from "./types";

  let { status, summary, traffic, paused }: {
    status: SyncStatus | null; summary: string; traffic: Transfers; paused: boolean;
  } = $props();

  const caution = $derived(paused || needsAttention(status) || !status?.online);
  const count = $derived(status?.pending ?? 0);
  const active = $derived(traffic.uploading + traffic.downloading + traffic.publishing);
  const latest = $derived(Math.max(traffic.lastCheck, traffic.lastCommit));
  const clock = (ms: number) => new Date(ms).toLocaleTimeString(undefined, { timeStyle: "medium" });
  const hint = $derived.by(() => {
    if (paused) return "Sign in again to resume sync.";
    if (!status) return "Opening the local copy…";
    if (status.faults) return "Verification stopped in " + status.faults + (status.faults === 1 ? " space." : " spaces.");
    if (status.blocked) return status.blocked + (status.blocked === 1 ? " change needs review." : " changes need review.");
    const updates = status.updateRequired.length;
    if (updates) return "Sync is paused in " + updates + (updates === 1 ? " space." : " spaces.");
    if (status.storageFull) return "This browser has no storage left. Sync will continue once there is space.";
    if (status.documentErrors?.length) return "Sync could not read a document on this device. It will retry in a minute.";
    if (status.waitingForMemory?.length) return "A document needs more memory. Sync will retry in a minute.";
    if (!status.online) return "Changes stay on this device until the server responds.";
    if (traffic.delay && count && !active) return traffic.delay +
      (traffic.retryAt > Date.now() ? ". Retry after " + clock(traffic.retryAt) + "." : ". Sync will retry automatically.");
    if (traffic.publishing) return "Waiting for the server to confirm a signed change.";
    if (active) return active + (active === 1 ? " active request" : " active requests");
    if (traffic.preparing) return "Preparing this file on your device. Keep a Drive tab open until it’s saved.";
    if (count) return "Changes are saved locally and will publish in order.";
    if (traffic.checking) return "Comparing your copy with the server…";
    if (status.historyIncomplete?.length) return "This device can’t verify some earlier changes. This affects checkpoints only.";
    return status.realtime ? "Listening for changes from other devices." : "Checking periodically while live updates reconnect.";
  });
  const metrics = $derived([
    { up:true, rate:traffic.upRate, busy:traffic.uploading, total:traffic.up, last:traffic.lastUpload },
    { up:false, rate:traffic.downRate, busy:traffic.downloading, total:traffic.down, last:traffic.lastDownload },
  ]);
</script>

<section class="sync-activity" aria-label="Sync activity">
  <div class={["summary", {caution}]}>
    <div class="signal">
      {#if !status?.online || paused}<CloudOff size={18}/>
      {:else if caution}<CircleAlert size={18}/>
      {:else if active || count || traffic.checking}<RefreshCw size={17}/>
      {:else}<Check size={18}/>{/if}
    </div>
    <div>
      <strong role="status">{summary}</strong>
      <p>{hint}</p>
    </div>
  </div>
  <div class="rates">
    {#each metrics as {up, rate, busy, total, last}}
      <div class={["rate", {download:!up}]}>
        <div class="metric">
          {#if up}<ArrowUp size={15}/>{:else}<ArrowDown size={15}/>{/if}
          {up ? "Upload" : "Download"}
        </div>
        <strong>{rate ? readable(rate) + "/s" : busy ? "Measuring…" : "Idle"}</strong>
        <small>{readable(total)} {up ? "sent" : "received"}</small>
        {#if last}<small>Last at {clock(last)}</small>{/if}
      </div>
    {/each}
  </div>
  <dl>
    <div><dt>Pending changes</dt><dd>{count}{#if status?.bytes} · {readable(status.bytes)} remaining{/if}</dd></div>
    <div><dt>Live updates</dt><dd>
      {#if paused}Paused{:else if !status?.online}Offline{:else if status.realtime}<Radio size={14}/>Connected{:else}Reconnecting{/if}
    </dd></div>
    {#if latest}
      <div><dt>{latest === traffic.lastCommit ? "Last change published" : "Last successful check"}</dt>
        <dd title={new Date(latest).toLocaleString()}>{clock(latest)}</dd>
      </div>
    {:else if traffic.lastContact}
      <div><dt>Last server response</dt><dd title={new Date(traffic.lastContact).toLocaleString()}>{clock(traffic.lastContact)}</dd></div>
    {/if}
  </dl>
  <p class="caption">This session, across all spaces. Rates cover the last five seconds of file and app data. Uploads count once acknowledged.</p>
</section>

<style>
  .sync-activity { display:grid; gap:14px; font-variant-numeric:tabular-nums; min-width:0 }
  .summary { display:flex; align-items:center; gap:11px }
  .signal { display:grid; flex:none; place-items:center; width:36px; height:36px; background:#e2f6ed; color:#087351; border-radius:50% }
  .caution .signal { color:#975714; background:#fff2dc }
  .summary strong { font-size:16px; line-height:1.4 }
  .summary p,.caption { color:var(--muted); font-size:13px; line-height:1.45; margin:0 }
  .rates { display:grid; grid-template-columns:1fr 1fr; gap:10px }
  .rate { min-width:0; padding:13px 15px; display:grid; align-content:start; gap:3px; border:1px solid #dce4f8; border-radius:13px; background:#f5f8ff; color:#2955bc }
  .rate.download { color:#0b755e; background:#f2fbf8; border-color:#d3ede5 }
  .metric,dd { display:flex; align-items:center; gap:5px; font-size:13px; font-weight:600 }
  .rate strong { font-size:clamp(16px,4vw,20px); color:var(--ink); letter-spacing:-.02em; margin:2px 0 }
  small,.caption { font-size:12px; color:var(--muted) }
  dl,dt,dd { margin:0 }
  dl { display:grid; gap:8px }
  dl>div { display:flex; flex-wrap:wrap; justify-content:space-between; gap:4px 16px; font-size:13px }
  dt { color:var(--muted) }
  @media(max-width:410px) { .rate { padding:10px } .rates { gap:6px } }
</style>
