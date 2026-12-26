<script lang="ts">
  import { ChevronDown, Download } from "@lucide/svelte";
  import Choice from "./Choice.svelte";
  import { sources } from "./data";
  import { comparison, index, measures, phases, studies, time } from "./albums";
  import { fmt, size } from "./format";

  let { study, select }: { study: string; select: (key: string) => void } = $props();
  let measure = $state("time");
  let focus = $state(1000);
  let reader = $state("editRead");
  let publisher = $state("import");
  const writing = $derived(study === "publisher");
  const choices = $derived(writing ? phases.publisher : phases.reader);
  const phase = $derived(writing ? publisher : reader);
  const title = $derived(choices.find(p => p.key === phase)!.label);
  const chart = $derived(comparison(phase, measure, focus));
  const pick = $derived(chart.selected);
  const current = $derived(pick.current);
  const labels = $derived([
    { name: "Elapsed", old: time(pick.baseline.time), now: time(current.time) },
    { name: "Requests", old: fmt(pick.baseline.requests), now: fmt(current.requests) },
    { name: "Body bytes", old: size(pick.baseline.bytes), now: size(current.bytes) },
  ]);
  const before = "data:text/csv;charset=utf-8," + encodeURIComponent(sources["reference-baseline"]);
  const albums = (n: number) => fmt(n) + (n === 1 ? " album" : " albums");
</script>

<header class="intro">
  <div>
    <h1>One photo, many albums</h1>
    <p>Each album points to the same original. Follow a change from the owner to a reader.</p>
  </div>
  <Choice label="Album study" options={studies} value={study} {select} />
</header>
{#if study === "index"}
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
        onchange={e => writing ? publisher = e.currentTarget.value : reader = e.currentTarget.value}>
        {#each choices as choice}<option value={choice.key}>{choice.label}</option>{/each}
      </select>
      <ChevronDown size={16} />
    </div>
    <Choice label="Album measure" options={measures} value={measure} select={key => (measure = key)} />
  </div>
  <div class="two">
    <section class="panel">
      <div class="pair"><h2>Albums per photo</h2>
        <div class="legend"><span>Earlier</span><span>Current</span></div>
      </div>
      <div class="rows">
        {#each chart.points as point}
          <button type="button" class="row" aria-pressed={focus === point.n} onclick={() => (focus = point.n)}
            aria-label={albums(point.n) + ", earlier " + point.a + ", current " + point.b}>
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
        <thead><tr><th>Measure</th><th>Earlier</th><th>Current</th></tr></thead>
        <tbody>
          {#each labels as cell}
            <tr><td>{cell.name}</td><td>{cell.old}</td><td>{cell.now}</td></tr>
          {/each}
        </tbody>
      </table>
      <p class="note interval">The later build took less time in {pick.faster} of {current.times.length} pairs.
        Its range was {time(current.min)} to {time(current.max)}.</p>
      <p class="context">
        {#if phase === "reconnect"}
          After a lost acknowledgement, the reader reopened SQLite and saved {fmt(current.resumed)} more {current.resumed === 1 ? "page" : "pages"}.
        {:else if phase === "cleanup"}
          {fmt(current.completed)} records processed in {fmt(current.pages)} pages. No background work remained.
        {:else if phase === "trash"}
          A single deletion left {fmt(current.backlog)} {current.backlog === 1 ? "link" : "links"} for cleanup.
        {:else if writing}
          {fmt(current.commits)} commit {current.commits === 1 ? "request" : "requests"} · {fmt(current.deliveries)} delivery {current.deliveries === 1 ? "request" : "requests"}{phase === "import" ? " · " + fmt(current.signed) + " signed rows" : ""}
        {:else if phase === "trashRead"}
          The reader applied the new access policy across {fmt(current.pages)} {current.pages === 1 ? "page" : "pages"}.
        {:else}
          One photo · {fmt(current.paths)} {current.paths === 1 ? "path" : "paths"} in the response · {fmt(current.pages)} {current.pages === 1 ? "page" : "pages"}
        {/if}
      </p>
    </section>
  </div>
  <p class="caption">Bars show medians of eight paired runs per build on the same host. All bars start at zero. Smaller is better.</p>
  {#if chart.control.length}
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
    <p>One publisher and one reader with access through every album. Each experiment starts with one metadata record and a fresh SQLite database. The clocks include the SDK, server and database. Requests and bytes cover HTTP bodies in both directions, excluding headers and background notifications.</p>
    <p>Remote operations add 150 ms per round trip. Resume loses the first acknowledgement, reopens the saved view and finishes from that cursor. Each pair used the same album order. The starting build alternated between trials.</p>
    <a class="secondary" download="sync-reference-baseline.csv" href={before}><Download size={14} /> Earlier measurements</a>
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
    .number { font-size: 30px }
    .context { font-size: 13px; padding: 8px 10px }
    td, th { padding-block: 6px }
    .table-panel { margin-top: 12px }
  }
</style>
