<script lang="ts">
  import { clock, sig } from "./data";
  import { cases } from "./clients";
  import { difference } from "./format";
  import Choice from "./Choice.svelte";
  import Pair from "./Pair.svelte";

  let {scope}: {scope: string} = $props();
  const sql = $derived(scope === "attachments");
  const data = $derived(cases(scope));
  let focus = $derived(data.choice.title);
  let direction = $derived(scope === "attachments" ? "saved_ms" :
    scope === "reads" || scope === "exports" ? "download_ms" : "visible_ms");
  const {browser, labels, steps} = $derived(data);
  const current = $derived(data.pairs.find(c => c.title === focus) ?? data.choice);
  const link = $derived(current.row);
  const field = $derived(steps.findIndex(step => step.key === direction));
  const speeds = $derived(current.timings.map(t => sig(current.mb / t.elapsed) + " MB/s"));
  const database = $derived(link.storage === "postgres-s3" ? "PostgreSQL 19 and RustFS" : "SQLite and local files");
  const elapsed = (ms: string | number) => clock(Number(ms) / 1000);
</script>

<div class="controls">
  <div class="network">
    <strong>{current.title}</strong>
    {#if link.profile === "fiber-narrow-fiber"}
      <span>Download · 1 Gbps → 3 Mbps for 100 s → 1 Gbps</span>
    {:else}
      <span>{+link.rtt_ms ? link.upload_mbps + " Mbps up · " + link.download_mbps + " Mbps down · " + link.rtt_ms + " ms RTT" : "Uncapped loopback"}</span>
    {/if}
  </div>
  <span class="hint">{database} · Median of {current.runs[0].length} trials</span>
</div>
<div class="two" aria-live="polite">
  <Pair
    title={steps[0].title}
    values={current.timings[0].values}
    format={elapsed}
    {labels}
    note={speeds[0] + (sql && current.commit ? " · Blob flushed in " + elapsed(current.commit) :
      current.local === null ? " · Includes receiver refresh" : " · Locally saved in " + elapsed(current.local))}
  />
  <Pair
    title={steps[1].title}
    values={current.timings[1].values}
    format={elapsed}
    {labels}
    tone="teal"
    note={speeds[1] + " · Every saved file verified" + (browser && !current.timings[1].compared ? " · Apps saved differently" : "")}
  />
</div>
<section class="panel series">
  <div class="section-head">
    <h2>{scope === "servers" ? "Current API compared with earlier API" :
      browser ? "SDK time compared with Drive" : sql ? "Blob time compared with rows" : "Change in elapsed time"}</h2>
    <Choice label="Timing comparison" options={steps} value={direction} select={v => (direction = v)} />
  </div>
  <table class="results" aria-label={steps[field].label + " time difference"}>
    <thead>
      <tr>
        <th scope="col">{scope === "servers" ? "App" : scope === "exports" ? "Browser" : "Link"}</th>
        {#each data.loads as name}<th scope="col">{name}</th>{/each}
      </tr>
    </thead>
    <tbody>
      {#each data.grid as line}
        <tr>
          <th scope="row">{line.network}</th>
          {#each line.cells as cell}
            <td>
              {#if cell}
                {const item = $derived(cell.timings[field])}
                <button
                  class={browser ? {gain: item.compared && item.change < -0.05, loss: item.compared && !item.within} :
                    {gain: item.change < -0.05, loss: item.change > 0.05}}
                  aria-label={cell.title + ", " + steps[field].label + " " + difference(item.change) + (browser && !item.compared ? ", saved differently" : "")}
                  aria-pressed={current === cell}
                  onclick={() => (focus = cell.title)}
                >{difference(item.change)}</button>
              {:else}
                <span aria-hidden="true">—</span><span class="sr-only">Not measured</span>
              {/if}
            </td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
  <p class="caption">
    {#if browser}<b>{data.within} of {data.total}</b> comparable medians met the 10% slowdown limit.{/if}
    {#if browser && data.skipped}The other {data.skipped} are downloads that the apps saved differently, shown without color.{/if}
    Negative values mean faster transfers. <span class="explore">Select a result to see both times.</span>
  </p>
</section>

<details>
  <summary>Method<span class="explore">&nbsp;and individual trials</span></summary>
  <div class="method">
    {#if scope === "links"}
      <p>
        Slow up used 2/20 Mbps up/down at 80 ms. Slow down used 100/3 Mbps at 100 ms.
        Switch changed from fiber to Slow down for 100 s after 70 MB, then back to fiber.
      </p>
      <p>
        Switch used twelve pairs of transfers. Only the download changed speed.
        Each fixed link used three pairs per size. One host simulated the links without packet loss.
      </p>
    {:else if scope === "servers"}
      <p>
        Each row holds the app fixed and switches between the earlier API binary (3a3f641)
        and the current build (535a83d). Both used the same web host, PostgreSQL 19,
        RustFS and a simulated gigabit link. Each installation had its own database and
        object prefix. The two binaries differ in code and build environment.
      </p>
      <p>
        Eight rounds rotated the four app and API combinations through every position twice.
        Each used the same input bytes and fresh Chromium profiles on disk. Each selection had
        24 files of 64 kB. The SDK saved separate files and Drive saved a ZIP.
      </p>
    {:else if scope === "exports"}
      <p>
        Both apps saved a single file or one ZIP containing 24 files of 64 kB.
        The example created the ZIP in application code with fflate. We tested Drive’s download fallback
        with the native save picker unavailable. Each download finished before verification.
      </p>
      <p>
        On each browser the apps took turns going first with the same inputs, API and link.
        Chromium 158 and WebKit used on-disk profiles. Playwright Firefox 148 used temporary
        contexts. Compare the apps within one browser. This separate test measures small exports.
      </p>
    {:else if browser}
      <p>
        {#if scope === "static"}
          The app loaded the ES module directly from its own server using the static ZIP.
        {:else}
          The app installed the SDK from a local npm archive and bundled it with Vite.
        {/if}
        {#if scope === "host"}
          This study used the API and web server built from 535a83d.
        {:else}
          This study used API 3a3f641 and web server 9f555ee.
        {/if}
        The SDK and Drive came from f1521f9. The example came from 3ba67a1.
        Each app ran on its own origin with the same API and inputs in separate Chromium profiles
        on disk. One host simulated the links without packet loss.
        The fiber row with S3 uses a local PostgreSQL 19 instance and one RustFS container.
      </p>
      <p>
        For each link and workload, the target is an SDK median at most 1.10 times Drive’s median
        in each direction. Local save time is shown separately.
        A selection contains 24 distinct 64 kB files. Drive saves a ZIP and the SDK writes
        to individual destinations. Drive also saves files up to 64 MiB through the browser
        download manager. Its extra work in those downloads can hide a slower SDK, so the
        limit skips them.
      </p>
    {:else if scope === "native"}
      <p>
        Each build ran two fresh Rust clients and its local API over HTTP. The original
        client wrote and saved files in order. The updated client used the native file helpers
        and one atomic write for a selection. The builds alternated which ran first.
      </p>
    {:else if sql}
      <p>
        Rows store the attachment in a single transaction with up to 2 MB per row.
        The blob version writes a separate object and commits its ID in a second write.
        Both use the same input in fresh browser profiles.
      </p>
      <p>
        Local time ends at the sender’s durable save. End to end includes that save, a flush,
        the receiving device’s database refresh and writing the attachment to disk.
        Both results were checked byte for byte after timing.
      </p>
    {:else if scope === "reads"}
      <p>
        These intermediate browser builds measure overlapping downloads, verification and durable
        cache replacement. Both versions verified the same byte ranges after saving.
      </p>
    {:else}
      <p>
        Each browser uploaded 24 files of 64 kB in one operation. The updated client grouped
        acknowledgements and registered independent files in parallel. Download timings include
        writing each file to its own destination.
      </p>
    {/if}
    <p>
      {#if !sql}
        Upload ends when the receiver sees every file. Download includes saving.
        {#if browser}
          Drive’s times also include its interface. The SDK’s end in application code. This can
          hide a small SDK slowdown in short transfers.
        {/if}
        We checked the saved files after timing.
      {/if}
      Rates use decimal MB.
      {#if scope === "servers" || scope === "native"}
        The trials ran one at a time.
      {:else if browser}
        Other experiments shared this host.
      {/if}
    </p>
    <table aria-label={"Trials for " + current.title}>
      <thead>
        <tr>
          <th scope="col">Trial</th>
          <th scope="col">{scope === "native" ? "Flushed" : "Local"}</th>
          <th scope="col">{sql ? "Flushed" : "Upload"}</th>
          <th scope="col">{sql ? "End to end" : "Download"}</th>
        </tr>
      </thead>
      <tbody>
        {#each current.runs as set, index}
          {#each set as run}
            <tr>
              <th scope="row">{labels[index]} {run.trial}</th>
              <td>{elapsed(run.local_ms || run.commit_ms)}</td>
              <td>{elapsed(sql ? run.commit_ms : run.visible_ms)}</td>
              <td>{elapsed(sql ? run.saved_ms : run.download_ms)}</td>
            </tr>
          {/each}
        {/each}
      </tbody>
    </table>
  </div>
</details>

<style>
  .network strong { color: var(--ink); font-size: 15px }
  .results th, .results td { text-align: center; padding: 3px; border-bottom: none }
  .results th:first-child { text-align: left; max-width: 9em; padding-left: 6px }
  .results button {
    width: 100%; min-height: 34px; padding: 3px 0; border-radius: 6px;
    background: var(--base); font-weight: 530; color: var(--secondary);
  }
  .results .gain { color: var(--good); background: color-mix(in srgb,var(--teal) 10%,var(--surface)) }
  .results .loss { color: var(--loss); background: color-mix(in srgb,var(--orange) 13%,var(--surface)) }
  .results button:hover { text-decoration: underline }
  .results button[aria-pressed="true"] { background: var(--blue); color: var(--surface); font-weight: 710 }
  .caption { margin: 10px 5px 2px }
  .caption b { color: var(--ink) }
  @media (max-width: 550px) {
    .results th, .results td { padding-inline: 1px; font-size: 11px }
    .results th:first-child { width: 18%; padding-left: 2px }
  }
  @media (pointer: coarse) {
    .results button { min-height: 44px }
  }
  @media print {
    .explore { display: none }
    .results button { min-height: 24px }
  }
</style>
