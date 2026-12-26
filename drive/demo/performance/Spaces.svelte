<script lang="ts">
  import { ChevronDown, ArrowUp, ArrowDown, Download } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { sources } from "./data";
  import { clock, difference, size } from "./format";
  import SpacePairs from "./SpacePairs.svelte";
  import { bandwidth, networks, payloads, spaceReport, spaceStudies } from "./spaces";

  let { study, select }: { study: string; select: (key: string) => void } = $props();
  let network = $state("home");
  let payload = $state("100");
  let metric = $state("time");
  const report = $derived(spaceReport(network, payload, metric === "rate"));
  const pct = (value: number, base: number) => difference((value / base - 1) * 100);
  const before = "data:text/csv;charset=utf-8," + encodeURIComponent(sources["space-baseline"]);
</script>

<header class="intro">
  <div>
    <h1>Space transfers</h1>
    <p>One Drive upload, two devices. Compare privacy and storage choices on the same link.</p>
  </div>
  <Choice label="Space study" options={spaceStudies} value={study} {select} />
</header>
{#if study === "matrix"}
<div class="controls">
  <Choice label="Transfer measure" value={metric}
    options={[{ key: "time", label: "Time" }, { key: "rate", label: "Throughput" }]}
    select={(value) => (metric = value)} />
  <Choice label="Space selection" options={payloads} value={payload} select={key => (payload = key)} />
  <div class="select">
    <select bind:value={network} aria-label="Space network">
      {#each networks as key}<option value={key}>{bandwidth(key)}</option>{/each}
    </select>
    <ChevronDown size={16} />
  </div>
</div>

<div class="two">
  {#each report.charts as chart}
    <section class="panel bars">
      <div class="chart-heading">
        {#if chart.metric === "uploadMs"}<ArrowUp size={19} />{:else}<ArrowDown size={19} />{/if}
        <h2>{chart.title} <span>{chart.subtitle}</span></h2>
      </div>
      {#each chart.bars as bar, i}
        <div class="result" style:--color={"var(--" + bar.color + ")"}>
          <div class="pair"><b>{bar.name}</b><strong>{#if metric === "time"}<span class="print-speed">{bar.speed}</span>{/if}{bar.label}</strong></div>
          <div class="track" aria-hidden="true">
            <div class="measure" style:width={bar.mid / chart.maximum * 100 + "%"}></div>
            <div class="spread" style:left={bar.lo / chart.maximum * 100 + "%"}
              style:width={(bar.hi - bar.lo) / chart.maximum * 100 + "%"}></div>
          </div>
          <div class="pair note">
            <span>{bar.range}</span>
            <span class={{ gain: bar.change.startsWith("−"), loss: bar.change.startsWith("+") }}>
              {i === 0 ? "Reference" : bar.change + " time"}
            </span>
          </div>
        </div>
      {/each}
    </section>
  {/each}
</div>

<p class="caption">
  Median of {report.trials} runs. Thin lines span the fastest and slowest.
  Time changes compare each mode with managed E2EE.
  {payload === "batch" ? "24 × 64 kB files, saved as a ZIP." : "Decimal file sizes."}
</p>
<section class="panel details-panel">
  <h2>From selection to storage</h2>
  <p class="note">Each clock starts at file selection. Native spaces also publish a separate copy for external storage.</p>
  <div class="stats">
    {#each report.groups as group}
      <div class="stat" style:--color={"var(--" + group.color + ")"}>
        <h3><i></i>{group.label}</h3>
        <dl>
          <div><dt>First feedback</dt><dd>{group.feedback}</dd></div>
          <div><dt>Listed locally</dt><dd>{group.local}</dd></div>
          <div><dt>Published</dt><dd>{group.published}</dd></div>
          <div class="disk"><dt>Sync objects</dt><dd>{size(group.privateBytes)}</dd></div>
          <div><dt>Native copy</dt><dd>{group.externalBytes ? size(group.externalBytes) : "—"}</dd></div>
          <div><dt>Storage / input</dt><dd><b>{group.ratio}</b></dd></div>
        </dl>
      </div>
    {/each}
  </div>
</section>

<details class="panel explanation">
  <summary>Earlier build and test method</summary>
  <p>Each mode below compares the current median to one earlier run with the same workload.
    These runs were collected separately, so small differences can reflect host load.</p>
  <div class="stats">
    {#each report.groups as group}
      <div class="stat" style:--color={"var(--" + group.color + ")"}>
        <h3><i></i>{group.label}</h3>
        <dl>
          <div><dt>Earlier upload</dt><dd>{clock(group.beforeUpload / 1000)}</dd></div>
          <div><dt>Upload time</dt><dd>{pct(group.upload, group.beforeUpload)}</dd></div>
          <div class="disk"><dt>Earlier download</dt><dd>{clock(group.beforeDownload / 1000)}</dd></div>
          <div><dt>Download time</dt><dd>{pct(group.download, group.beforeDownload)}</dd></div>
        </dl>
      </div>
    {/each}
  </div>
  <p>Chromium ran Drive and Sync on separate origins with SQLite and local files.
    The network shaper controls upload, download and round-trip time. Local runs have no added delay.
    Upload ends when a paired device lists every selected file.
    Download includes the save. Content checks follow the timer.
    The batch test measures local listing without sampling first feedback.</p>
  <p>E2EE keeps file contents private from the server. Plaintext makes them readable to the server.
    Native E2EE publishes protected files with opaque names. Native plaintext publishes the original bytes.
    Storage counts Sync object and native file bytes, excluding database and filesystem overhead.</p>
  <a href={before} download="sync-space-baseline.csv"><Download size={16} />Earlier measurements · CSV</a>
</details>
{:else}
  {#key study}
    <SpacePairs zip={study === "zip"} />
  {/key}
{/if}
<style>
  .chart-heading, .pair, .stat h3, dl div, .explanation a {
    display: flex;
    gap: 8px;
    align-items: center;
  }
  .chart-heading { color: var(--link) }
  .chart-heading h2 { color: var(--ink) }
  .chart-heading span { font-size: 14px; margin-left: 4px }
  .pair, dl div { justify-content: space-between }
  .result { margin-top: 18px; font-size: 14px }
  .pair b { font-weight: 550 }
  .pair strong { font-size: 16px; font-weight: 660 }
  .pair.note { margin: 5px 0 0; font-size: 12px; line-height: 1.3 }
  .gain { color: var(--good) }
  .loss { color: var(--loss) }
  .track, .measure { height: 10px; border-radius: 4px }
  .track { position: relative; margin-top: 6px; background: var(--faint); overflow: visible }
  .measure { background: var(--color) }
  .spread {
    position: absolute;
    top: -2px;
    height: 14px;
    border-inline: 1.5px solid var(--ink);
    display: flex;
    align-items: center;
  }
  .spread::before { content: ""; height: 2px; width: 100%; background: var(--ink) }
  .caption { margin: 12px 2px 18px }
  .details-panel .note { margin-top: 4px }
  .stats { display: grid; grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 24px; margin-top: 20px }
  .stat h3 { color: var(--ink); font-weight: 600; font-size: 14px; margin: 0 0 8px }
  i { display: inline-block; width: 9px; height: 9px; background: var(--color); border-radius: 50% }
  dl { margin: 0; font-size: 13px }
  dl div { line-height: 1.95 }
  dt { color: var(--dim) }
  dd { margin: 0; color: var(--ink); font-weight: 520 }
  .disk { margin-top: 8px; padding-top: 8px; border-top: 1px solid var(--line) }
  .explanation { padding-block: 11px }
  .explanation p { margin-block: 13px; max-width: 105ch; line-height: 1.6 }
  .explanation a { color: var(--link); font-weight: 580; padding-block: 10px; width: fit-content }
  @media (max-width: 965px) {
    .stats { grid-template-columns: repeat(2, minmax(0,1fr)); gap: 20px 30px }
    .chart-heading { align-items: start }
    .chart-heading span { display: block; margin-left: 0; font-size: 13px }
    .chart-heading :global(svg) { margin-top: 2px }
    .intro { flex-wrap: wrap }
  }
  @media (max-width: 685px) {
    .chart-heading span { display: inline; margin-left: 4px }
    .result { margin-top: 15px }
    .controls .select, .select select { width: 100% }
    .controls :global(.choices) { width: 100% }
    .controls :global(.choices button) { padding-inline: 3px; font-size: 12px }
    .select select { font-size: 14px }
  }
  @media (max-width: 520px) {
    .stats { grid-template-columns: 1fr }
    .pair, .stat h3 { font-size: 13px }
    .pair strong { font-size: 14px }
    .pair.note { font-size: 11px }
  }
  @media (max-width: 375px) {
    .controls :global(.choices button) { padding-inline: 1px; font-size: 11px }
    .select select { font-size: 13px }
    .pair { flex-wrap: wrap; row-gap: 2px }
    .chart-heading span { display: block; margin-left: 0 }
  }
  .print-speed { display: none }
  @media print {
    .print-speed { display: inline; font-weight: 450; font-size: 11px; color: var(--dim); margin-right: 8px }
    .result { margin-top: 12px }
    .details-panel { padding: 13px }
    .stats { grid-template-columns: repeat(4, minmax(0,1fr)); gap: 14px; margin-top: 12px }
    .stat h3, .pair { font-size: 12px }
    dl, .note, .caption { font-size: 11px }
    .pair strong { font-size: 13px }
    dl div { line-height: 1.55 }
    .explanation { border: none; padding: 0; font-size: 11px }
    .explanation p { margin: 7px 0; max-width: none; line-height: 1.4 }
    .explanation summary, .explanation .stats, .explanation p:first-of-type, .explanation a { display: none }
  }
</style>
