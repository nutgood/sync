<script lang="ts">
  import { ChevronDown, Download } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { sources } from "./data";
  import { clock, difference, fmt } from "./format";
  import { modes, pairReport } from "./spaces";

  let { zip }: { zip: boolean } = $props();
  const zipOptions = [
    { key: "downloadMs", label: "Save time" },
    { key: "reads", label: "Read requests" },
  ];
  const localOptions = [
    { key: "uploadMs", label: "To peer" },
    { key: "downloadMs", label: "Cold save" },
    { key: "publishedMs", label: "Publication" },
  ];
  let metric = $state("initial");
  let mode = $state("all");
  const measure = $derived(metric === "initial" ? (zip ? "downloadMs" : "uploadMs") : metric);
  const native = $derived(measure === "publishedMs");
  const choices = $derived(modes.filter(m => !native || m.layout === "native"));
  const results = $derived(pairReport(zip, measure, mode));
  const quantity = (n: number) => measure === "reads" ? fmt(n) : clock(n / 1000);
  const point = (v: number) => 50 + v / results.span * 50 + "%";
  const baseline = $derived(zip ? "space-zip-before" : "space-paired-before");
  const file = $derived("data:text/csv;charset=utf-8," + encodeURIComponent(sources[baseline]));
  function choose(key: string) {
    if (key === "publishedMs" && mode.startsWith("managed-")) mode = "all";
    metric = key;
  }
</script>

<div class="controls">
  <Choice label="Paired measure" options={zip ? zipOptions : localOptions} value={measure} select={choose} />
  <div class="select">
    <select aria-label="Storage mode" bind:value={mode}>
      <option value="all">{native ? "Both native modes" : "All storage modes"}</option>
      {#each choices as option}
        <option value={option.layout + "-" + option.privacy}>{option.label}</option>
      {/each}
    </select>
    <ChevronDown size={16} />
  </div>
</div>

<section class="panel comparison">
  <div class="lead">
    <div>
      <h2>{zip ? "Saving 24 files as one ZIP" : native ? "Files visible in the native directory" :
        measure === "uploadMs" ? "Upload until the second device sees every file" : "First save on the second device"}</h2>
      <p>{zip ? "Individual and grouped reads on the same network" : "Local connection, six pairs per storage mode and workload"}</p>
    </div>
    <div class="score">
      <b>{results.wins} / {results.count}</b>
      <span>{measure === "reads" ? "pairs with fewer reads" : "pairs completed faster"}</span>
    </div>
  </div>
  {#if zip}
    <div class="keys">
      <span><i class="old"></i>Individual reads</span>
      <span><i></i>Grouped reads</span>
    </div>
  {:else}
    <div class="keys">
      <span><i class="sample"></i>One pair</span>
      <span><i class="diamond"></i>Median change</span>
    </div>
  {/if}
  <div class={["line header", { zip }]}>
    <span>{zip ? "Link" : "Selection"}</span>
    <div class="axis">
      {#if zip}
        <span>0</span><span>{measure === "reads" ? "Requests" : "Elapsed"}</span><span>{quantity(results.max)}</span>
      {:else}
        <span>−{results.span}%</span><span>0%</span><span>+{results.span}%</span>
      {/if}
    </div>
    <span>Before</span><span>After</span><span>Change</span><span>{measure === "reads" ? "Fewer" : "Faster"}</span>
  </div>
  {#each results.groups as row}
    <div class={["line observation", { zip, loss: row.change > 0 }]}>
      <div class="dimension">
        <b>{row.label}</b>
        {#if zip}<span>{row.link}</span>{/if}
      </div>
      {#if zip}
        <div class="bars" aria-hidden="true">
          <div class="old" style:width={row.first / results.max * 100 + "%"}></div>
          <div style:width={row.next / results.max * 100 + "%"}></div>
        </div>
      {:else}
        <div class="strip" role="img" aria-label={"Time change by pair for " + row.label + " · " + row.values.map(difference).join(", ")}>
          <div class="zero"></div>
          {#each row.values as v, i}
            <i class="sample" style:left={point(v)} style:top={20 + (i % 3) * 30 + "%"} title={difference(v)}></i>
          {/each}
          <i class="diamond" style:left={point(row.change)}></i>
        </div>
      {/if}
      <span class="prior"><small>Before</small>{quantity(row.first)}</span>
      <strong class="after"><small>After</small>{quantity(row.next)}</strong>
      <strong class="delta"><small>Change</small>{difference(row.change)}</strong>
      <span class="wins"><small>{measure === "reads" ? "Fewer" : "Faster"}</small>{row.wins} / {row.values.length}</span>
    </div>
  {/each}
  <p class="note">Before and after show medians. Change is the median percentage change within each pair.
    {#if zip}
      Each selection contains 24 files of 64 kB. The save timer includes assembling the ZIP.
    {:else}
      Values left of zero took less time. Each dot represents a run against its matched baseline.
    {/if}
  </p>
</section>

<details class="panel technique">
  <summary>Builds and test method</summary>
  {#if zip}
    <p>The earlier build used individual reads. The next build grouped small reads across files.
      Both builds used the same Chromium runner and checked every saved file.
      The read count includes single and grouped HTTP requests for manifests and data during the save.
      The grouped client can still issue single reads.</p>
  {:else}
    <p>These runs compare the initial storage implementation with grouped uploads and concurrent
      native publication. They predate grouped downloads. The ZIP study tests that change separately.
      Publication starts at file selection and ends when every native file is visible.
      The 24-file case totals 1.536 MB.</p>
  {/if}
  <p>Each pair uses the same input, network, storage layout and privacy setting. Builds alternate
    which goes first. The CSV in the header contains the later measurements.</p>
  <a href={file} download={"sync-" + baseline + ".csv"}><Download size={16} />Earlier measurements · CSV</a>
</details>

<style>
  .lead, .axis, .keys, .keys span, .technique a { display: flex; align-items: center; gap: 8px }
  .lead, .axis { justify-content: space-between }
  .lead { gap: 15px; margin-bottom: 20px }
  .lead p, .score span { font-size: 13px; color: var(--dim) }
  .lead p { margin-top: 4px }
  .score { text-align: right; flex-shrink: 0 }
  .score b { display: block; font-size: 23px; line-height: 1.25; font-weight: 650; color: var(--link) }
  .keys { gap: 22px; margin-bottom: 15px; flex-wrap: wrap; color: var(--secondary); font-size: 13px }
  .keys i, .bars div { background: var(--blue); height: 9px; border-radius: 3px }
  .keys i { width: 18px }
  .keys .old, .bars .old { background: var(--old) }
  .line { display: grid; align-items: center; grid-template-columns: 92px minmax(100px, 1fr) 84px 84px 78px 70px; gap: 12px; text-align: right }
  .line.zip { grid-template-columns: minmax(145px, 20%) minmax(100px, 1fr) 82px 82px 78px 68px }
  .line > :first-child { text-align: left }
  .header { padding-bottom: 8px; color: var(--dim); font-size: 12px }
  .observation { border-top: 1px solid var(--line); min-height: 68px; padding-block: 10px }
  .dimension b, .after, .delta { font-weight: 610 }
  .dimension span { font-size: 11px; display: block; color: var(--dim) }
  .prior, .wins { color: var(--secondary) }
  .delta { color: var(--good) }
  .loss .delta { color: var(--loss) }
  .bars { display: grid; gap: 5px }
  .strip { height: 38px; position: relative; background: linear-gradient(var(--faint), var(--faint)) center / 100% 1px no-repeat }
  .zero { position: absolute; left: 50%; height: 100%; border-left: 1px solid var(--old) }
  .strip i { position: absolute; margin: -4px }
  i.sample { height: 8px; width: 8px; background: var(--old); border-radius: 50% }
  i.diamond { display: inline-block; height: 12px; width: 12px; border: 1.5px solid var(--surface); border-radius: 2px; transform: rotate(45deg); background: var(--blue) }
  .strip .diamond { top: 50%; margin: -6px }
  .technique { margin-top: 16px; font-size: 13px; color: var(--secondary) }
  .technique a { width: fit-content; color: var(--link) }
  .technique p, .technique a { margin-top: 10px }
  small { display: none }
  @media screen and (max-width: 920px) {
    .line, .line.zip { grid-template-columns: minmax(90px, 1fr) minmax(100px, 2fr) 65px 65px 60px 54px; font-size: 13px; gap: 8px }
    .header, .axis { font-size: 11px }
  }
  @media screen and (max-width: 720px) {
    .lead { align-items: start; flex-direction: column }
    .score { display: flex; gap: 8px; align-items: baseline }
    .score b { font-size: 19px }
    .keys { font-size: 12px; gap: 8px 18px }
    .line, .line.zip { grid-template-columns: repeat(4, minmax(0, 1fr)); gap: 5px; min-height: auto }
    .observation { padding-block: 12px }
    .header > span { display: none }
    .axis, .dimension, .bars, .strip { grid-column: 1 / -1 }
    .dimension { display: flex; align-items: baseline; justify-content: space-between; gap: 3px 10px; flex-wrap: wrap }
    .bars { margin: 4px 0 7px }
    .prior { text-align: left }
    small { display: block; color: var(--dim); font-size: 11px; font-weight: 400 }
  }
  @media print {
    .line, .line.zip { grid-template-columns: 128px 1fr 60px 60px 60px 57px; font-size: 12px; gap: 6px }
    .lead h2 { font-size: 16px }
    .dimension span { font-size: 10px }
    .technique { break-inside: avoid }
  }
</style>
