<script lang="ts">
  import { ChevronDown, Download } from "@lucide/svelte";
  import AlbumSharing from "./AlbumSharing.svelte";
  import Choice from "./Choice.svelte";
  import { sources } from "./data";
  import { comparison, index, phases, studies, time } from "./albums";
  import { difference, fmt, size } from "./format";

  let { study, select }: { study: string; select: (key: string) => void } = $props();
  let measure = $state("time");
  let focus = $state(1000);
  const operations = $state({ reader: "editRead", publisher: "import", sqlite: "editRead" });
  const group = $derived(study === "publisher" || study === "sqlite" ? study : "reader");
  const choices = $derived(phases[group]);
  const phase = $derived(operations[group]);
  const title = $derived(choices.find(p => p.key === phase)!.label);
  const chart = $derived(comparison(study, phase, measure, focus));
  const pick = $derived(chart.selected);
  const current = $derived(pick.current);
  const baseline = $derived(study === "sqlite" ? "reference-reader-before" : "reference-baseline");
  const csv = (name: keyof typeof sources) => "data:text/csv;charset=utf-8," + encodeURIComponent(sources[name]);
  const albums = (n: number) => fmt(n) + (n === 1 ? " album" : " albums");
</script>

<header class="intro">
  <div>
    {#if study === "sqlite"}
      <h1>Fewer SQLite writes</h1>
      <p>Readers save each page once. The server groups small cleanup jobs into one transaction.</p>
    {:else}
      <h1>One photo, many albums</h1>
      <p>Each album points to the same original. Follow a change from the owner to a reader.</p>
    {/if}
  </div>
  <Choice label="Album study" options={studies} value={study} {select} />
</header>
{#if study === "sharing"}
  <AlbumSharing />
{:else if study === "index"}
  <div class="two">
    <section class="panel">
      <h2>Building the index</h2>
      <div class="number">{fmt(index.total)} <span>links</span></div>
      <p class="note">{fmt(index.mean, 0)} links/s on average over {time(index.elapsed)}</p>
      <div class="rates" aria-label="Insertion speed per batch" role="img">
        {#each index.rates as rate}
          <div style:height={rate.speed * 100 / index.fastest + "%"}
            title={fmt(rate.start + 1) + "–" + fmt(rate.count) + " · " + fmt(rate.speed, 0) + " links/s"}></div>
        {/each}
      </div>
      <div class="axis note"><span>0</span><span>100,000 links per bar</span><span>2.1M</span></div>
      <p class="context">{size(index.bytes)} on disk after reopen, including {size(index.signed)} of signed records.</p>
    </section>
    <section class="panel">
      <h2>Deleting a popular photo</h2>
      <div class="number">{time(index.trash)} <span>to block access</span></div>
      <p class="note">One signed deletion affected {fmt(index.hot)} links.</p>
      <ol>
        <li><b>Check access</b><span>All {fmt(index.denied)} checks denied before cleanup. The 95th percentile was {fmt(index.blockedUs)} µs.</span></li>
        <li><b>Remove stale links</b><span>{time(index.cleanup)} across {fmt(index.pages)} pages in the background.</span></li>
        <li><b>Verify both directions</b><span>No links remained for the deleted photo. Another photo stayed readable.</span></li>
      </ol>
    </section>
  </div>
  <section class="panel table-panel">
    <h2>Read the same index in either direction</h2>
    <table>
      <thead><tr><th>Lookup</th><th>Links</th><th>Pages</th><th>Elapsed</th></tr></thead>
      <tbody>
        {#each index.scans as scan}
          <tr><td>{scan.name}</td><td>{fmt(+scan.row.n)}</td><td>{scan.row.pages}</td><td>{time(+scan.row.elapsedMs)}</td></tr>
        {/each}
      </tbody>
    </table>
  </section>
  <details>
    <summary>How the large index was measured</summary>
    <p>One local run of the server’s SQLite index using signed records. The first four lookups scan up to 128 keys per page. Counting verifies that each linked object is still current, up to 2,048 candidates per page. The test excludes login, network time, key delivery and app rendering.</p>
  </details>
{:else}
  <div class="controls">
    <div class="select">
      <select value={phase} aria-label="Album operation"
        onchange={e => operations[group] = e.currentTarget.value}>
        {#each choices as choice}<option value={choice.key}>{choice.label}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </div>
    <Choice label="Album measure" options={chart.measures} value={chart.metric} select={key => (measure = key)} />
  </div>
  <div class="two">
    <section class="panel">
      <div class="pair"><h2>Albums per photo</h2>
        <div class="legend"><span>Before</span><span>After</span></div>
      </div>
      <div class="rows">
        {#each chart.points as point}
          <button type="button" class="row" aria-pressed={focus === point.n} onclick={() => (focus = point.n)}
            aria-label={albums(point.n) + ", before " + point.a + ", after " + point.b}>
            <strong>{fmt(point.n)}</strong>
            <div class="stripes">
              <div><i style:width={point.then / chart.maximum * 100 + "%"}></i></div>
              <div><i style:width={point.now / chart.maximum * 100 + "%"}></i></div>
            </div>
            <div class="values"><span>{point.a}</span><b>{point.b}</b></div>
          </button>
        {/each}
      </div>
      <p class="note interactive">Select an album count to see the measurements.</p>
    </section>
    <section class="panel">
      <h2>{title}</h2>
      <div class="number">{pick.b} <span>at {albums(focus)}</span></div>
      <table class="summary-values">
        <thead><tr><th>Measure</th><th>Before</th><th>After</th></tr></thead>
        <tbody>
          {#each chart.measures as m}
            <tr>
              <td>{m.label}</td>
              <td>{m.format(pick.baseline[m.key])}</td>
              <td>{m.format(current[m.key])}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      <p class="note interval">
        Median change in time <strong>{difference(pick.change)}</strong> across pairs.
        The new build was quicker in {pick.faster} of {current.times.length}. Its times ranged from {time(current.min)} to {time(current.max)}.
      </p>
      <p class="context">
        {#if phase === "reconnect"}
          After a lost acknowledgement, the reader reopened SQLite and saved {fmt(current.resumed)} more {current.resumed === 1 ? "page" : "pages"}.
        {:else if phase === "cleanup"}
          Each transaction covers up to 128 records. No cleanup jobs remained.
        {:else if phase === "trash"}
          A single deletion left {fmt(current.backlog)} {current.backlog === 1 ? "link" : "links"} for cleanup.
        {:else if study === "publisher"}
          {fmt(current.commits)} commit {current.commits === 1 ? "request" : "requests"} · {fmt(current.deliveries)} delivery {current.deliveries === 1 ? "request" : "requests"}{phase === "import" ? " · " + fmt(current.signed) + " signed rows" : ""}
        {:else if phase === "trashRead"}
          The reader applied the new access policy across {fmt(current.pages)} {current.pages === 1 ? "page" : "pages"}.
        {:else}
          One photo · {fmt(current.paths)} {current.paths === 1 ? "path" : "paths"} in the response · {fmt(current.pages)} {current.pages === 1 ? "page" : "pages"}
        {/if}
      </p>
    </section>
  </div>
  <p class="caption">
    {#if study === "sqlite"}
      {#if phase === "cleanup"}
        The server processes up to eight jobs from one library together. The row limit stays at 128.
      {:else}
        Both builds batch updates. The second saves one SQLite commit per ordinary page.
      {/if}
    {:else}
      This study covers batching and incremental updates. See SQLite for later changes.
    {/if}
    Bars start at zero and show medians of eight paired runs per build.
    {#if chart.metric === "completed"}Both builds process the same records.{:else}Lower is better.{/if}
  </p>
  {#if chart.small.length}
    <section class="panel table-panel small-study">
      <h2>Small libraries · {title}</h2>
      <p class="note">Twelve new pairs per size compare the original build, before batching, with the latest one.</p>
      <table>
        <thead><tr><th>Albums</th><th>Original</th><th>Latest</th><th>Change</th><th>Faster</th></tr></thead>
        <tbody>
          {#each chart.small as sample}
            <tr>
              <td>{sample.n}</td><td>{time(sample.baseline.time)}</td>
              <td>{time(sample.current.time)}</td><td>{difference(sample.change)}</td>
              <td>{sample.faster}/{sample.current.times.length}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      <p class="note">Change is the median percentage across pairs. Faster counts pairs where the latest build took less time.</p>
      <a class="secondary" download="sync-reference-small-before.csv" href={csv("reference-small-before")}><Download size={14} /> Original CSV</a>
      <a class="secondary" download="sync-reference-small.csv" href={csv("reference-small")}><Download size={14} /> Latest CSV</a>
    </section>
  {:else if chart.control.length}
    <section class="panel table-panel">
      <h2>Publishing choices · {albums(focus)}</h2>
      <table>
        <thead><tr><th>Disclosure</th><th>Time</th><th>Requests</th><th>Body bytes</th></tr></thead>
        <tbody>
          {#each chart.control as row}
            <tr><td>{row.name}</td><td>{time(row.data.time)}</td><td>{fmt(row.data.requests)}</td><td>{size(row.data.bytes)}</td></tr>
          {/each}
        </tbody>
      </table>
      <p class="note">Private SQLite keeps the relationships encrypted. Indexed links reveal the associations. Shared reads also give members access to the photo.</p>
    </section>
  {/if}
  <details>
    <summary>What these times include</summary>
    <p>One publisher and one reader share a photo through every album. Each run includes the SDK, server and a fresh SQLite database on one host. Bytes count HTTP bodies in both directions.</p>
    <p>Remote tests add 150 ms per round trip. The builds alternate going first and use the same album order. Median changes within pairs can differ from the change between bars.</p>
    {#if study === "sqlite" && phase !== "cleanup"}
      <p>Both readers save each page and cursor before sending a receipt. The earlier build writes again to record success. The later build can retry on the next request. Compaction and older peers keep explicit retries.</p>
    {/if}
    {#if phase === "cleanup"}
      <p>Cleanup starts after access ends and the reader applies the deletion. Transactions count server write batches. Records count entries processed, including old deliveries.</p>
    {/if}
    <a class="secondary" download={"sync-" + baseline + ".csv"} href={csv(baseline)}><Download size={14} /> Earlier measurements</a>
  </details>
{/if}

<style>
  .select { max-width: 100% }
  .select select { width: 100%; text-overflow: ellipsis }
  .pair, .legend, .axis { display: flex; align-items: center; justify-content: space-between; flex-wrap: wrap; gap: 5px 10px }
  .legend { color: var(--dim); font-size: 12px }
  .legend span { display: inline-flex; align-items: center; gap: 5px }
  .legend span::before { content: ""; width: 9px; height: 9px; border-radius: 3px; background: var(--old) }
  .legend span + span::before { background: var(--blue) }
  .number { font-size: clamp(30px, 3vw, 40px); font-weight: 670; line-height: 1.2; letter-spacing: -.045em; margin: 12px 0 6px }
  .number span { color: var(--dim); font-size: 15px; font-weight: 500; letter-spacing: -.01em; white-space: nowrap }
  .rows { display: grid; gap: 4px; margin: 14px -9px 12px }
  .row { display: grid; grid-template-columns: 47px 1fr 86px; gap: 10px; border-radius: 10px; align-items: center; font-size: 14px; padding: 9px; text-align: left; color: var(--ink) }
  .row:hover { background: var(--base) }
  .row[aria-pressed=true] { background: var(--tint); box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--blue) 30%, transparent) }
  .stripes, .values { display: grid; gap: 6px }
  .stripes div { height: 9px; border-radius: 0 4px 4px 0; background: var(--base) }
  i { display: block; height: 100%; border-radius: inherit; background: var(--old) }
  .stripes div + div i { background: var(--blue) }
  .values { gap: 1px; font-size: 13px; color: var(--dim); text-align: right }
  .values b, td:last-child { color: var(--link); font-weight: 620 }
  .interval { margin-top: 14px }
  .interval strong { color: var(--ink); font-weight: 640 }
  .context { margin-top: 12px; color: var(--secondary); font-size: 14px; padding: 12px 14px; border-radius: 9px; background: var(--bg) }
  table { width: 100%; border-collapse: collapse; margin-top: 14px; font-size: 14px; text-align: right }
  .table-panel { margin-top: 18px }
  .table-panel p { margin-top: 10px }
  th, td { padding: 9px 0 9px 8px; border-bottom: 1px solid var(--faint); text-align: inherit }
  td { color: var(--secondary) }
  th { font-size: 12px; font-weight: 580; color: var(--dim) }
  td:first-child, th:first-child { text-align: left; padding-left: 0 }
  td:first-child { font-weight: 560; color: var(--ink) }
  .rates { display: flex; align-items: end; gap: 1%; height: 126px; margin: 18px 0 7px; border-bottom: 1px solid var(--line);
    background: linear-gradient(to bottom, var(--faint) 1px, transparent 1px) 0 0/100% 25% }
  .rates div { flex: 1; border-radius: 3px 3px 0 0; background: var(--teal) }
  ol { list-style: none; padding: 0; margin: 20px 0 0 }
  li { position: relative; padding: 0 0 13px 20px; border-left: 1px solid var(--line); margin-left: 4px; font-size: 14px }
  li:last-child { border: 0; padding-bottom: 0 }
  li::before { content: ""; width: 9px; height: 9px; position: absolute; left: -5px; top: 5px; border-radius: 50%; background: var(--teal); box-shadow: 0 0 0 4px var(--surface) }
  li span { display: block; color: var(--dim); margin-top: 2px; font-size: 13px }
  details p + p { margin-top: 6px }
  .secondary { margin-top: 10px }
  @media (max-width: 490px) {
    .row { gap: 7px; grid-template-columns: 40px minmax(0, 1fr) 69px; font-size: 13px }
    .values, .table-panel table { font-size: 12px }
    .table-panel th, .table-panel td { padding-left: 4px }
    .table-panel th { font-size: 11px }
    .table-panel th:first-child, .table-panel td:first-child { padding-left: 0 }
    .axis { font-size: 11px }
    .select { width: 100% }
  }
  @media print {
    .interactive { display: none }
    .row { padding: 6px 9px }
    .rows { gap: 0; margin-bottom: 0 }
    .number { font-size: 30px; margin-top: 6px }
    .context { font-size: 13px; padding: 8px 10px; margin-top: 8px }
    td, th { padding-block: 6px }
    .panel { padding: 12px 16px }
    .note, .caption, .table-panel, details { margin-top: 8px }
    .small-study table { margin-top: 6px; font-size: 13px }
    .small-study th, .small-study td { padding-block: 4px }
    .small-study p { margin-top: 5px }
    details { line-height: 1.35 }
  }
</style>
